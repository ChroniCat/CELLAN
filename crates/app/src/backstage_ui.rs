//! 「文件」后台视图（Backstage）与「选项」偏好设置对话框独立窄接口模块（M2-3a）。
//!
//! 遵循纯 `Ctx -> Vec<Action>` 动作返回模式：
//! - 后台页仅读取轻量快照 [`BackstageCtx`]，通过返回 [`Vec<BackstageAction>`] 委派全部文件/模板/协作/加密写操作；
//! - 选项对话框仅借用偏好与计算模式窄视图 [`OptionsCtx`]，通过返回 [`Vec<OptionsAction>`] 委派落盘与异步任务；
//! - 本模块生产代码对顶层应用结构体完全不可见（0 反向耦合），无任何裸写工作簿调用。

use std::path::PathBuf;

use eframe::egui::{self, Align2, FontId, Key, Rect, Sense, Stroke, Vec2};

use crate::error_opts::ErrorCheckOptions;
use crate::home_page::paint_template_card;
use crate::i18n::{self, pick};
use crate::ui_icons::{self, Icon};
use crate::{
    HomeRecentEntry, dlg_section, paint_fitted_label, session_lock, templates, theme, ui_kit,
    ui_prefs, update,
};

pub(crate) struct BackstageShareInfo {
    pub(crate) state: crate::members_ui::ShareState,
    pub(crate) hosting: bool,
    pub(crate) peer_count: usize,
    pub(crate) addr: Option<String>,
    pub(crate) secret: String,
    pub(crate) doc_name: String,
}

pub(crate) fn clean_copy_ext(has_vba: bool) -> &'static str {
    if has_vba { "xlsm" } else { "xlsx" }
}

pub(crate) struct BackstageCtx {
    pub(crate) page: u8,
    pub(crate) wb_path: Option<PathBuf>,
    pub(crate) wb_title: Option<String>,
    pub(crate) has_vba: bool,
    pub(crate) sheet_count: usize,
    pub(crate) cell_count: usize,
    pub(crate) link_count: usize,
    pub(crate) file_size_txt: Option<String>,
    pub(crate) has_encryption: bool,
    pub(crate) has_file_sharing_password: bool,
    pub(crate) read_only_recommended: bool,
    pub(crate) recent_entries: Vec<HomeRecentEntry>,
    pub(crate) share: Option<BackstageShareInfo>,
    /// 仅「新建」页需要。
    pub(crate) my_templates: Vec<crate::my_templates::Item>,
}

pub(crate) enum BackstageAction {
    SelectPage(u8),
    Close,
    GoHome,
    OpenOptions,
    OpenBackupCenter,
    BackupNow,
    OpenVersionHistory,
    OpenEditHistory,
    OpenRecovery,
    SaveAs,
    ExportPdf,
    ExportImage,
    ExportCleanCopy,
    WorkbookSlimmer,
    ProtectSheet,
    #[allow(dead_code)]
    CheckUpdate,
    #[allow(dead_code)]
    RegisterFileAssoc,
    ClearOpenPassword,
    OpenEncryptDialog,
    OpenFileSharingDialog,
    OpenBatchConvert,
    CreateFromTemplate(usize),
    UseMyTemplate(String),
    ManageTemplates,
    SaveAsTemplate,
    BrowseOpen,
    OpenRecent(PathBuf),
    PrintPreview,
    SaveSharedOriginal,
    PromoteHost,
    ConfirmStop,
    OpenMembers,
    OpenNewWindow,
    CopyShareInvite(String),
    LeaveSession,
    OpenFirewall,
    CloseCurrentTab,
}

/// 「文件」后台全屏视图渲染；通过 `render_audit` 回调嵌入信息页审计卡片以避免持有宿主借用。
pub(crate) fn show_backstage(
    ctx: &egui::Context,
    bs: &BackstageCtx,
    render_audit: impl FnOnce(&mut egui::Ui, &mut bool),
) -> Vec<BackstageAction> {
    let screen = ctx.screen_rect();
    let top = ui_kit::TITLE_H;
    let mut close = ctx.input(|i| i.key_pressed(Key::Escape));
    let mut actions = Vec::new();
    let mut render_audit = Some(render_audit);
    let bs_pal = theme::palette();
    let bs_home_col = bs_pal.brand_ink();

    egui::Area::new(egui::Id::new("backstage"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(screen.left(), top))
        .show(ctx, |ui| {
            let h = (screen.height() - top).max(100.0);
            ui.set_min_size(Vec2::new(screen.width(), h));
            let full = Rect::from_min_size(ui.min_rect().min, Vec2::new(screen.width(), h));
            ui.painter().rect_filled(full, 0.0, bs_pal.dialog_bg);
            let _block = ui.interact(full, egui::Id::new("bs_block"), Sense::click());
            let mica_active = crate::wps_chrome::title_bar_mica_active_opt(ctx)
                .unwrap_or_else(crate::win_chrome::is_mica_active);
            let nav_w = crate::home_page::home_rail_width(full.width());
            let mini_nav = nav_w < 100.0;
            let nav = Rect::from_min_size(full.min, Vec2::new(nav_w, h));
            ui.painter().rect_filled(nav, 0.0, bs_pal.rail_bg_mica(mica_active));
            ui.painter().rect_filled(
                Rect::from_min_max(
                    egui::pos2(nav.right(), nav.top()),
                    egui::pos2(nav.right() + 1.0, nav.bottom()),
                ),
                0.0,
                bs_pal.card_border,
            );
            // 返回按钮（统一圆角与简洁矢量箭头）
            let back = Rect::from_min_size(nav.min + Vec2::new(10.0, 10.0), Vec2::splat(32.0));
            let bresp = ui.interact(back, egui::Id::new("bs_back"), Sense::click());
            let back_hov = ui_kit::anim_hover(ui.ctx(), bresp.id.with("hov"), bresp.hovered());
            if back_hov > 0.0 {
                ui.painter().rect(
                    back,
                    f32::from(crate::tokens::surface::PILL_R),
                    ui_kit::lerp_color(egui::Color32::TRANSPARENT, bs_pal.hover_on_page, back_hov),
                    Stroke::new(
                        1.0_f32,
                        ui_kit::lerp_color(egui::Color32::TRANSPARENT, bs_pal.card_border, back_hov),
                    ),
                    egui::StrokeKind::Inside,
                );
            }
            if bresp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let bc = back.center();
            let arrow_ink = ui_kit::lerp_color(bs_pal.text_weak, bs_pal.text, 0.72 + 0.28 * back_hov);
            let arrow_st = Stroke::new(1.75_f32, arrow_ink);
            let tip = egui::pos2(bc.x - 5.0, bc.y);
            ui.painter().add(egui::epaint::Shape::Path(
                egui::epaint::PathShape::line(
                    vec![
                        egui::pos2(bc.x - 0.2, bc.y - 4.6),
                        tip,
                        egui::pos2(bc.x - 0.2, bc.y + 4.6),
                    ],
                    arrow_st,
                ),
            ));
            ui.painter().line_segment(
                [egui::pos2(tip.x + 0.8, bc.y), egui::pos2(bc.x + 5.2, bc.y)],
                arrow_st,
            );
            ui_kit::a11y_name(&bresp, pick("返回", "Back"), true, None);
            ui_kit::focus_ring(ui, &bresp, back, f32::from(crate::tokens::surface::PILL_R));
            if bresp.on_hover_text(pick("返回（Esc）", "Back (Esc)")).clicked() {
                close = true;
            }
            let items: [(&str, u8, Icon); 9] = [
                (pick("主页", "Home"), 7, Icon::Home),
                (pick("信息", "Info"), 0, Icon::About),
                (pick("新建", "New"), 1, Icon::NewFile),
                (pick("打开", "Open"), 2, Icon::Open),
                (pick("打印", "Print"), 3, Icon::Print),
                (pick("导出", "Export"), 4, Icon::PdfExport),
                (pick("共享", "Share"), 5, Icon::Share),
                (pick("选项", "Options"), 8, Icon::Settings),
                (pick("关闭", "Close"), 6, Icon::Close),
            ];
            let mut y = nav.top() + 56.0;
            let (selected_fill, selected_ink) = ui_kit::active_tab_colors(bs_pal);
            let nav_item_r = f32::from(crate::tokens::surface::CARD_R);
            for (label, page, icon) in items {
                let pad_x = if mini_nav { 8.0 } else { 10.0 };
                let r = Rect::from_min_size(
                    egui::pos2(nav.left() + pad_x, y),
                    Vec2::new((nav.width() - pad_x * 2.0).max(28.0), 34.0),
                );
                let resp = ui.interact(r, egui::Id::new(("bs_nav", page)), Sense::click());
                let active = bs.page == page;
                ui_kit::a11y_name(&resp, label, true, Some(active));
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if active {
                    ui.painter().rect_filled(r, nav_item_r, selected_fill);
                    ui.painter().rect_filled(
                        Rect::from_min_max(
                            egui::pos2(r.left() + 1.0, r.top() + 7.0),
                            egui::pos2(r.left() + 4.0, r.bottom() - 7.0),
                        ),
                        1.5,
                        bs_pal.accent,
                    );
                } else if resp.hovered() {
                    ui.painter().rect_filled(r, nav_item_r, bs_pal.hover_on_page);
                }
                let ic_col = if active {
                    selected_ink
                } else if page == 7 {
                    bs_home_col
                } else {
                    bs_pal.text_weak
                };
                let txt_col = if active {
                    selected_ink
                } else if page == 7 {
                    bs_home_col
                } else {
                    bs_pal.text
                };
                let icon_cx = if mini_nav { r.center().x } else { r.left() + 20.0 };
                ui_icons::draw_mono(
                    ui.painter(),
                    Rect::from_center_size(
                        egui::pos2(icon_cx, r.center().y),
                        Vec2::splat(15.0),
                    ),
                    icon,
                    ic_col,
                );
                if !mini_nav {
                    let lbl_r = Rect::from_min_max(
                        egui::pos2(r.left() + 36.0, r.top()),
                        egui::pos2((r.right() - 8.0).max(r.left() + 40.0), r.bottom()),
                    );
                    paint_fitted_label(
                        ui.painter(),
                        lbl_r,
                        label,
                        if active || page == 7 {
                            ui_kit::medium_in(ctx, 12.0)
                        } else {
                            FontId::proportional(12.0)
                        },
                        txt_col,
                    );
                }
                ui_kit::tab_focus_ring(ui, &resp, r, nav_item_r, active);
                let resp = if mini_nav {
                    resp.on_hover_text(label)
                } else {
                    resp
                };
                if resp.clicked() {
                    if page == 7 {
                        actions.push(BackstageAction::GoHome);
                    } else if page == 8 {
                        actions.push(BackstageAction::OpenOptions);
                    } else {
                        actions.push(BackstageAction::SelectPage(page));
                    }
                }
                y += if page == 7 { 42.0 } else { 37.0 };
            }

            // 内容区（全页面裹入纵向 ScrollArea，窄/矮窗口下绝不裁切底部内容）
            let content = Rect::from_min_max(
                egui::pos2(nav.right() + 44.0, nav.top() + 32.0),
                egui::pos2(full.right() - 36.0, full.bottom() - 20.0),
            );
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(content)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);
                    egui::ScrollArea::vertical()
                        .id_salt(("backstage_content", bs.page))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                    let name = bs
                        .wb_path
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .map(|s| s.to_string_lossy().to_string())
                        .or_else(|| {
                            bs.wb_title
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| pick("未命名.xlsx", "Untitled.xlsx").into());
                    match bs.page {
                        0 => {
                            ui.label(
                                egui::RichText::new(pick("文档信息", "Workbook Info"))
                                    .font(ui_kit::ui_bold_in(ctx, 20.0))
                                    .color(bs_pal.text),
                            );
                            ui.add_space(6.0);
                            let path = bs
                                .wb_path
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| pick("未保存", "Unsaved").into());
                            ui_kit::dialog_card_frame(bs_pal)
                                .inner_margin(egui::Margin::symmetric(14, 12))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 4.0;
                                    ui.label(
                                        egui::RichText::new(&name)
                                            .font(ui_kit::medium_in(ctx, 14.0))
                                            .color(bs_pal.text),
                                    );
                                    ui.label(egui::RichText::new(path).size(12.0).color(bs_pal.text_weak));
                                    ui.add_space(4.0);
                                    ui.separator();
                                    ui.add_space(6.0);
                                    let sheet_val = if i18n::is_en() {
                                        bs.sheet_count.to_string()
                                    } else {
                                        format!("{} 张", bs.sheet_count)
                                    };
                                    let cell_val = if i18n::is_en() {
                                        bs.cell_count.to_string()
                                    } else {
                                        format!("{} 个", bs.cell_count)
                                    };
                                    let link_val = bs.link_count.to_string();
                                    let mut stats: Vec<(&str, String)> = vec![
                                        (pick("工作表", "Sheets"), sheet_val),
                                        (pick("当前工作表单元格", "Cells (active sheet)"), cell_val),
                                        (pick("外部链接", "External Links"), link_val),
                                    ];
                                    if let Some(size_txt) = bs.file_size_txt.as_deref() {
                                        stats.push((pick("文件大小", "File Size"), size_txt.to_owned()));
                                    }
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 24.0;
                                        ui.spacing_mut().item_spacing.y = 8.0;
                                        for (k, v) in stats {
                                            ui.vertical(|ui| {
                                                ui.set_min_width(88.0);
                                                ui.spacing_mut().item_spacing.y = 2.0;
                                                ui.label(
                                                    egui::RichText::new(k)
                                                        .size(ui_kit::T_SMALL)
                                                        .color(bs_pal.text_weak),
                                                );
                                                ui.label(
                                                    egui::RichText::new(v)
                                                        .font(ui_kit::medium_in(ctx, ui_kit::T_H2))
                                                        .color(bs_pal.text),
                                                );
                                            });
                                        }
                                    });
                                });
                            ui.add_space(8.0);
                            ui_kit::dialog_card_frame(bs_pal)
                                .inner_margin(egui::Margin::symmetric(14, 12))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 8.0;
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(pick(
                                                "版本与文档管理",
                                                "Versions & Document Management",
                                            ))
                                            .font(ui_kit::medium_in(ctx, ui_kit::T_H2))
                                            .color(bs_pal.text),
                                        );
                                        let (ir, iresp) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                                        ui_icons::draw_mono(
                                            ui.painter(),
                                            Rect::from_center_size(ir.center(), Vec2::splat(14.0)),
                                            Icon::About,
                                            bs_pal.text_weak,
                                        );
                                        iresp.on_hover_text(pick(
                                            "本地备份中心支持定时增量快照与异常恢复；本地版本历史按保存时间恢复整份文件，与下方单元格级编辑审计相互独立。",
                                            "Local Backup Center provides incremental snapshots and crash recovery; Local Version History restores full file snapshots by save time, separate from cell-level edit auditing below.",
                                        ));
                                    });
                                    ui.label(
                                        egui::RichText::new(pick(
                                            "本地版本历史按保存时间恢复整份文件，与下方单元格级编辑审计相互独立。",
                                            "Local Version History restores full file snapshots by save time, separate from cell-level edit auditing below.",
                                        ))
                                        .size(ui_kit::T_SMALL)
                                        .color(bs_pal.text_weak),
                                    );
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                                        if ui_kit::primary_button(ui, pick("另存为…", "Save As…")).clicked() {
                                            actions.push(BackstageAction::SaveAs);
                                            close = true;
                                        }
                                        if ui_kit::secondary_button(ui, pick("存为模板…", "Save as Template…"))
                                            .on_hover_text(pick(
                                                "存进模板库，以后从首页或「新建」直接套用",
                                                "Reuse it later from Home or New",
                                            ))
                                            .clicked()
                                        {
                                            actions.push(BackstageAction::SaveAsTemplate);
                                            close = true;
                                        }
                                        if ui_kit::secondary_button(ui, pick("导出 PDF…", "Export PDF…")).clicked() {
                                            actions.push(BackstageAction::ExportPdf);
                                            close = true;
                                        }
                                        if ui_kit::secondary_button(ui, pick("本地备份中心…", "Backup Center…")).clicked() {
                                            actions.push(BackstageAction::OpenBackupCenter);
                                            close = true;
                                        }
                                        if ui_kit::secondary_button(ui, pick("立即备份", "Back Up Now")).clicked() {
                                            actions.push(BackstageAction::BackupNow);
                                            close = true;
                                        }
                                        let history = if bs.wb_path.is_some() {
                                            pick("本地版本历史…", "Version History…")
                                        } else {
                                            pick("编辑记录…", "Edit History…")
                                        };
                                        if ui_kit::secondary_button(ui, history).clicked() {
                                            actions.push(if bs.wb_path.is_some() {
                                                BackstageAction::OpenVersionHistory
                                            } else {
                                                BackstageAction::OpenEditHistory
                                            });
                                            close = true;
                                        }
                                        if ui_kit::secondary_button(ui, pick("文档恢复…", "AutoRecover…")).clicked() {
                                            actions.push(BackstageAction::OpenRecovery);
                                            close = true;
                                        }
                                    });
                                });
                            ui.add_space(8.0);
                            ui_kit::dialog_card_frame(bs_pal)
                                .inner_margin(egui::Margin::symmetric(14, 12))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 8.0;
                                    ui.label(
                                        egui::RichText::new(pick(
                                            "权限与密码保护",
                                            "Permissions & Encryption",
                                        ))
                                        .font(ui_kit::medium_in(ctx, ui_kit::T_H2))
                                        .color(bs_pal.text),
                                    );
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                                        if ui_kit::secondary_button(ui, pick("保护工作表…", "Protect Sheet…")).clicked() {
                                            actions.push(BackstageAction::ProtectSheet);
                                            close = true;
                                        }
                                        if bs.has_encryption {
                                            if ui_kit::secondary_button(ui, pick("修改密码…", "Change Password…")).clicked() {
                                                actions.push(BackstageAction::OpenEncryptDialog);
                                            }
                                            if ui_kit::secondary_button(ui, pick("取消打开密码…", "Remove Password…")).clicked() {
                                                actions.push(BackstageAction::ClearOpenPassword);
                                            }
                                            ui.label(
                                                egui::RichText::new(pick(
                                                    "已设置打开密码（保存后为加密文件）",
                                                    "Open password set (encrypted on save)",
                                                ))
                                                .size(12.0)
                                                .color(bs_pal.accent),
                                            );
                                        } else if ui_kit::secondary_button(ui, pick("用密码加密…", "Encrypt with Password…")).clicked() {
                                            actions.push(BackstageAction::OpenEncryptDialog);
                                        }
                                        let sharing_btn = if bs.has_file_sharing_password || bs.read_only_recommended {
                                            pick("修改密码与只读建议（已启用）…", "Modify Password & Read-Only (Active)…")
                                        } else {
                                            pick("修改密码与只读建议…", "Modify Password & Read-Only…")
                                        };
                                        if ui_kit::secondary_button(ui, sharing_btn).clicked() {
                                            actions.push(BackstageAction::OpenFileSharingDialog);
                                            close = true;
                                        }
                                    });
                                    if let Some(cb) = render_audit.take() {
                                        ui.add_space(4.0);
                                        // The audit section draws its own horizontal separator.
                                        cb(ui, &mut close);
                                    }
                                });
                        }
                        1 => {
                            ui.label(
                                egui::RichText::new(pick("新建工作簿", "New Workbook"))
                                    .font(ui_kit::ui_bold_in(ctx, 20.0))
                                    .color(bs_pal.text),
                            );
                            ui.add_space(12.0);
                            if !bs.my_templates.is_empty() {
                                let heading = |text: &str| {
                                    egui::RichText::new(text.to_owned())
                                        .font(ui_kit::medium_in(ctx, 13.0))
                                        .color(bs_pal.text)
                                };
                                ui.horizontal(|ui| {
                                    ui.label(heading(pick("我的模板", "My Templates")));
                                    ui.add_space(8.0);
                                    if ui_kit::link_button(ui, pick("管理模板", "Manage")).clicked() {
                                        actions.push(BackstageAction::ManageTemplates);
                                        close = true;
                                    }
                                });
                                ui.add_space(8.0);
                                let card = Vec2::new(224.0, 132.0);
                                let cols = ((ui.available_width() + 14.0) / (card.x + 14.0)) as usize;
                                if let Some(crate::my_templates::Event::Use(file)) =
                                    crate::my_templates::cards(ui, &bs.my_templates, cols, card, 14.0, false)
                                {
                                    actions.push(BackstageAction::UseMyTemplate(file));
                                    close = true;
                                }
                                ui.add_space(6.0);
                                ui.label(heading(pick("内置模板", "Built-in Templates")));
                                ui.add_space(8.0);
                            }
                            let presets = crate::my_templates::PresetVisibility::current(ctx);
                            let previews = templates::previews();
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(14.0, 14.0);
                                for (ti, tpl) in templates::ALL.iter().enumerate() {
                                    if !presets.allows(tpl) {
                                        continue;
                                    }
                                    let (_, card_r) = ui.allocate_space(Vec2::new(224.0, 132.0));
                                    let id = egui::Id::new(("backstage_builtin", tpl.preset_id));
                                    let resp = ui.interact(card_r, id, Sense::click());
                                    ui_kit::a11y_name(&resp, tpl.display_name(), true, None);
                                    if resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    paint_template_card(
                                        ui.painter(),
                                        ti,
                                        card_r,
                                        tpl,
                                        &previews[ti],
                                        resp.hovered(),
                                    );
                                    ui_kit::focus_ring(ui, &resp, card_r, 10.0);
                                    if resp.clicked() {
                                        actions.push(BackstageAction::CreateFromTemplate(ti));
                                        close = true;
                                    }
                                }
                            });
                        }
                        2 => {
                            ui.label(
                                egui::RichText::new(pick("打开", "Open"))
                                    .font(ui_kit::ui_bold_in(ctx, 20.0))
                                    .color(bs_pal.text),
                            );
                            ui.add_space(6.0);
                            if ui_kit::primary_button(ui, pick("浏览…", "Browse…")).clicked() {
                                actions.push(BackstageAction::BrowseOpen);
                                close = true;
                            }
                            ui.add_space(12.0);
                            ui.label(
                                egui::RichText::new(pick("最近使用的工作簿", "Recent Workbooks"))
                                    .font(ui_kit::medium_in(ctx, 13.0))
                                    .color(bs_pal.text),
                            );
                            for ent in bs.recent_entries.iter().take(12) {
                                let row_w = ui.available_width().min(620.0).max(240.0);
                                let r = ui.allocate_exact_size(
                                    Vec2::new(row_w, 30.0),
                                    Sense::click(),
                                );
                                if r.1.hovered() {
                                    ui.painter().rect_filled(r.0, 5.0, bs_pal.hover);
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let split_x = r.0.left() + (row_w * 0.48).clamp(160.0, 268.0);
                                paint_fitted_label(
                                    ui.painter(),
                                    Rect::from_min_max(
                                        egui::pos2(r.0.left() + 10.0, r.0.top()),
                                        egui::pos2(split_x - 10.0, r.0.bottom()),
                                    ),
                                    &ent.name,
                                    ui_kit::medium_in(ctx, 12.0),
                                    bs_pal.text,
                                );
                                paint_fitted_label(
                                    ui.painter(),
                                    Rect::from_min_max(
                                        egui::pos2(split_x, r.0.top()),
                                        egui::pos2(r.0.right() - 10.0, r.0.bottom()),
                                    ),
                                    &ent.short_dir,
                                    FontId::proportional(11.0),
                                    bs_pal.text_weak,
                                );
                                if r.1.on_hover_text(ent.path.display().to_string()).clicked() {
                                    actions.push(BackstageAction::OpenRecent(ent.path.clone()));
                                    close = true;
                                }
                            }
                        }
                        3 => {
                            ui.label(
                                egui::RichText::new(pick("打印", "Print"))
                                    .font(ui_kit::ui_bold_in(ctx, 20.0))
                                    .color(bs_pal.text),
                            );
                            ui.add_space(10.0);
                            if ui_kit::primary_button(ui, pick("打印预览", "Print Preview")).clicked() {
                                actions.push(BackstageAction::PrintPreview);
                                close = true;
                            }
                        }
                        4 => {
                            ui.label(
                                egui::RichText::new(pick("导出", "Export"))
                                    .font(ui_kit::ui_bold_in(ctx, 20.0))
                                    .color(bs_pal.text),
                            );
                            ui.add_space(10.0);
                            ui.horizontal_wrapped(|ui| {
                                if ui_kit::primary_button(ui, pick("创建 PDF", "Create PDF")).clicked() {
                                    actions.push(BackstageAction::ExportPdf);
                                    close = true;
                                }
                                if ui_kit::secondary_button(ui, pick("导出高清图片…", "Export HD Image…")).clicked() {
                                    actions.push(BackstageAction::ExportImage);
                                    close = true;
                                }
                                if ui_kit::secondary_button(
                                    ui,
                                    pick("批量格式转换…", "Batch Convert Files…"),
                                )
                                .clicked()
                                {
                                    actions.push(BackstageAction::OpenBatchConvert);
                                    close = true;
                                }
                                if ui_kit::secondary_button(
                                    ui,
                                    pick("工作簿瘦身…", "Workbook Slimmer…"),
                                )
                                .clicked()
                                {
                                    actions.push(BackstageAction::WorkbookSlimmer);
                                    close = true;
                                }
                                let clean_copy_lbl = if bs.has_vba {
                                    pick(
                                        "导出对外副本（无审计记录）(.xlsm)…",
                                        "Export Clean Copy (No Audit) (.xlsm)…",
                                    )
                                } else {
                                    pick(
                                        "导出对外副本（无审计记录）(.xlsx)…",
                                        "Export Clean Copy (No Audit) (.xlsx)…",
                                    )
                                };
                                if ui_kit::secondary_button(ui, clean_copy_lbl).clicked() {
                                    actions.push(BackstageAction::ExportCleanCopy);
                                    close = true;
                                }
                            });
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(pick(
                                    "对外干净副本会剥离所有内嵌编辑审计记录与历史痕迹，适合发给外部客户、甲方或供应商。",
                                    "A clean copy strips all embedded edit audit logs and revision metadata—ideal for sending externally.",
                                ))
                                .size(12.0)
                                .color(bs_pal.text_weak),
                            );
                        }
                        5 => {
                            ui.label(
                                egui::RichText::new(pick("共享当前表格（局域网）", "Share This Workbook (LAN)"))
                                    .font(ui_kit::ui_bold_in(ctx, 20.0))
                                    .color(bs_pal.text),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(pick(
                                    "仅共享当前工作簿，其他文件不可见。停止共享后，启用自动协作的共享盘成员可能接任。",
                                    "Only this workbook is shared. When the host stops sharing, another member using automatic collaboration on a shared drive may take over.",
                                ))
                                .size(12.0)
                                .color(bs_pal.text_weak),
                            );
                            ui.add_space(10.0);
                            if let Some(share) = &bs.share
                                && share.state != crate::members_ui::ShareState::Live
                            {
                                ui.colored_label(bs_pal.warn_fg, share.state.message());
                                ui.add_space(8.0);
                                ui.horizontal_wrapped(|ui| {
                                    if share.state == crate::members_ui::ShareState::Lost
                                        && ui_kit::primary_action_sized(
                                            ui,
                                            pick("接任主持人", "Take Over as Host"),
                                            Vec2::from(crate::tokens::dialog::ACTION_MIN),
                                        ).clicked()
                                    {
                                        actions.push(BackstageAction::PromoteHost);
                                        close = true;
                                    }
                                    if ui_kit::secondary_button(ui, pick("打开协作面板", "Open Collaboration Panel")).clicked() {
                                        actions.push(BackstageAction::OpenMembers);
                                        close = true;
                                    }
                                });
                            } else if let Some(share) = &bs.share {
                                ui.label(
                                    egui::RichText::new(if i18n::is_en() {
                                        format!(
                                            "{} · {} online",
                                            if share.hosting { "Hosting Live Session" } else { "Connected" },
                                            share.peer_count.max(1)
                                        )
                                    } else {
                                        format!(
                                            "{} · 在线 {} 人",
                                            if share.hosting { "正在共享当前文件" } else { "已加入协作" },
                                            share.peer_count.max(1)
                                        )
                                    })
                                    .size(14.0)
                                    .color(bs_pal.accent),
                                );
                                if share.secret.is_empty() {
                                    ui.label(pick(
                                        "请打开并解锁共享目录中的原文件加入协作。",
                                        "Open and unlock the original file in the shared folder to join.",
                                    ));
                                } else if let Some(addr) = share.addr.as_deref() {
                                    let link = session_lock::format_share_link(addr, &share.secret);
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{}{link}",
                                                pick("共享链接：", "Share Link: ")
                                            ))
                                            .monospace()
                                            .size(12.0)
                                            .color(bs_pal.text),
                                        );
                                        if ui_kit::secondary_button(ui, pick("复制邀请", "Copy Invite")).clicked() {
                                            let msg = session_lock::format_share_invite_message(
                                                &share.doc_name,
                                                addr,
                                                &share.secret,
                                            );
                                            actions.push(BackstageAction::CopyShareInvite(msg));
                                        }
                                    });
                                }
                                ui.add_space(8.0);
                                ui.horizontal_wrapped(|ui| {
                                    if crate::members_ui::save_shared_button(ui) {
                                        actions.push(BackstageAction::SaveSharedOriginal);
                                        close = true;
                                    }
                                    if ui_kit::primary_button(ui, pick("打开协作面板", "Open Collaboration Panel")).clicked() {
                                        actions.push(BackstageAction::OpenMembers);
                                        close = true;
                                    }
                                    if ui_kit::secondary_button(
                                        ui,
                                        pick("加入其他共享表格…", "Join Another Shared Workbook…"),
                                    )
                                    .clicked()
                                    {
                                        actions.push(BackstageAction::OpenMembers);
                                        close = true;
                                    }
                                    if ui_kit::secondary_button(
                                        ui,
                                        if share.hosting {
                                            pick("停止共享", "Stop Sharing")
                                        } else {
                                            pick("断开协作", "Disconnect")
                                        },
                                    )
                                    .clicked()
                                    {
                                        actions.push(if share.hosting {
                                            BackstageAction::ConfirmStop
                                        } else {
                                            BackstageAction::LeaveSession
                                        });
                                        close = true;
                                    }
                                });
                            } else {
                                ui.horizontal(|ui| {
                                    if ui_kit::primary_button(ui, pick("共享当前文件…", "Share This Workbook…")).clicked() {
                                        actions.push(BackstageAction::OpenMembers);
                                        close = true;
                                    }
                                    if ui_kit::secondary_button(
                                        ui,
                                        pick("加入其他用户共享的表格…", "Join a Shared Workbook…"),
                                    )
                                    .clicked()
                                    {
                                        actions.push(BackstageAction::OpenMembers);
                                        close = true;
                                    }
                                });
                            }
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                if ui_kit::secondary_button(ui, pick("放行防火墙", "Allow in Firewall")).clicked() {
                                    actions.push(BackstageAction::OpenFirewall);
                                }
                                if ui_kit::secondary_button(ui, pick("新建窗口", "New Window")).clicked() {
                                    actions.push(BackstageAction::OpenNewWindow);
                                }
                            });
                        }
                        _ => {
                            ui.label(
                                egui::RichText::new(pick("关闭", "Close"))
                                    .font(ui_kit::ui_bold_in(ctx, 20.0))
                                    .color(bs_pal.text),
                            );
                            ui.add_space(10.0);
                            if ui_kit::primary_button(ui, pick("关闭当前工作簿", "Close Current Workbook")).clicked() {
                                actions.push(BackstageAction::CloseCurrentTab);
                                close = true;
                            }
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(pick(
                                    "有未保存的改动时会先提示保存。",
                                    "You will be prompted to save if there are unsaved changes.",
                                ))
                                .size(12.0)
                                .color(bs_pal.text_weak),
                            );
                        }
                    }
                    });
                },
            );
        });

    if close {
        actions.push(BackstageAction::Close);
    }
    actions
}

// ============================================================================
// 「选项」统一偏好设置对话框
// ============================================================================

pub(crate) struct OptionsCtx<'a> {
    pub(crate) open: &'a mut bool,
    pub(crate) tab: &'a mut u8,
    pub(crate) prefs: &'a mut ui_prefs::UiPrefs,
    pub(crate) autosave: &'a mut bool,
    pub(crate) ec: &'a mut ErrorCheckOptions,
    pub(crate) manual_calc: &'a mut bool,
    pub(crate) wb_calc_manual: &'a mut bool,
    pub(crate) calc_iterate: &'a mut bool,
    pub(crate) calc_max_iterations: &'a mut u32,
    pub(crate) calc_max_change: &'a mut f64,
    pub(crate) my_name: &'a str,
    pub(crate) wheel_scroll_lines: u32,
    pub(crate) has_wb_path: bool,
}

pub(crate) enum OptionsAction {
    SavePrefs,
    SaveErrorCheck,
    ResetIgnoredErrors,
    CalcSettingsChanged,
    RecalcAll,
    CheckUpdate,
    RegisterFileAssoc,
    OpenBackupCenter,
    OpenRecovery,
    OpenVersionHistory,
    OpenProfileDialog,
}

/// 选项「保存与恢复」说明文案：明确区分后台自动写回、关闭前弹窗确认（不静默写回）以及独立的自动恢复草稿开关。
pub(crate) fn save_recovery_options_note(autorecover_enabled: bool) -> &'static str {
    if autorecover_enabled {
        pick(
            "这里的个人默认设置不改变当前共享会话。共享原件的自动保存在工作簿左上角单独设置。开启后会在后台写回原文件，关闭后不会静默写入，关表时有修改会先询问。自动保存与自动恢复草稿相互独立，异常退出恢复草稿会定期保存在独立恢复区。",
            "Your personal default does not change active shared sessions. Use the switch at the top left of a shared workbook to change AutoSave for everyone. AutoSave writes to the original in the background. When off, closing a modified workbook prompts for confirmation. AutoSave and AutoRecover are independent. Recovery drafts are saved separately.",
        )
    } else {
        pick(
            "这里的个人默认设置不改变当前共享会话。共享原件的自动保存在工作簿左上角单独设置。开启后会在后台写回原文件，关闭后不会静默写入，关表时有修改会先询问。自动保存与自动恢复草稿相互独立。当前已关闭自动恢复草稿，不会生成异常退出恢复草稿。",
            "Your personal default does not change active shared sessions. Use the switch at the top left of a shared workbook to change AutoSave for everyone. AutoSave writes to the original in the background. When off, closing a modified workbook prompts for confirmation. AutoSave and AutoRecover are independent. AutoRecover is off, so no crash-recovery drafts will be created.",
        )
    }
}

/// 「选项」统一偏好设置对话框（主题 / 自动保存与恢复 / 公式与错误检查 / 编辑与滚动 / 协作与更新）。
pub(crate) fn show_options_dialog(
    ctx: &egui::Context,
    opts: &mut OptionsCtx<'_>,
) -> Vec<OptionsAction> {
    if !*opts.open {
        return Vec::new();
    }
    let mut open = true;
    let mut prefs_dirty = false;
    let mut ec_dirty = false;
    let mut reset_errors = false;
    let mut calc_dirty = false;
    let mut do_recalc = false;
    let mut do_check_update = false;
    let mut do_register_file_assoc = false;
    let mut do_open_backup_center = false;
    let mut do_open_recovery = false;
    let mut do_open_history = false;
    let mut do_open_profile = false;

    ui_kit::window(ctx, pick("CELLAN 选项", "CELLAN Options"), 700.0)
        .id_salt("cellan_options_dialog")
        .open(&mut open)
        .resizable(false)
        .scrollable(false)
        .show(ctx, |ui| {
            let pal = theme::palette();
            let tab_labels = [
                pick("常规与主题", "General & Theme"),
                pick("保存与恢复", "Save & Recovery"),
                pick("公式", "Formulas"),
                pick("更新与协作", "Updates & Collab"),
                pick("错误检查", "Error Checking"),
            ];
            let body_h = ui_kit::body_height_above_footer(ui).min(640.0);
            let mut body = ui_kit::dialog_side_tabs(ui, opts.tab, &tab_labels, body_h);
            egui::ScrollArea::vertical()
                .id_salt(("options_tab_body", *opts.tab))
                .auto_shrink([false, false])
                .show(&mut body, |ui| {
                // 给滚动条让位，右侧控件不贴边。
                ui.set_max_width(ui.available_width() - 10.0);
                match *opts.tab {
                0 => {
                    let cur_accent = theme::AppAccent::from_u8(opts.prefs.accent);
                    dlg_section(ui, pick("界面主题", "Theme"));
                    let gap = 8.0;
                    let cols = if ui.available_width() >= 450.0 { 5 } else { 2 };
                    let width =
                        ((ui.available_width() - gap * (cols - 1) as f32) / cols as f32).floor();
                    for row in theme::AppTheme::CHOICES.chunks(cols) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for &t in row {
                                let selected = opts.prefs.theme == t as u8;
                                let (card, resp) =
                                    ui.allocate_exact_size(Vec2::new(width, 50.0), Sense::click());
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let fill = if selected {
                                    pal.accent_tint
                                } else if resp.hovered() {
                                    pal.hover
                                } else {
                                    pal.card_bg
                                };
                                ui.painter().rect(
                                    card,
                                    5.0,
                                    fill,
                                    Stroke::new(
                                        if selected { 1.5_f32 } else { 1.0_f32 },
                                        if selected { pal.accent } else { pal.card_border },
                                    ),
                                    egui::StrokeKind::Inside,
                                );
                                // The swatch uses the candidate theme's worksheet, header and selection colors
                                // (for Follow System, split Light/Dark preview so auto-follow is obvious at a glance).
                                let swatch = Rect::from_min_max(
                                    card.min + Vec2::new(8.0, 7.0),
                                    egui::pos2(card.right() - 8.0, card.top() + 23.0),
                                );
                                if t == theme::AppTheme::System {
                                    let light_s = theme::palette_for_accent(theme::AppTheme::Light, cur_accent);
                                    let dark_s = theme::palette_for_accent(theme::AppTheme::Dark, cur_accent);
                                    let mid_x = swatch.center().x;
                                    let left_sw = Rect::from_min_max(
                                        swatch.min,
                                        egui::pos2(mid_x, swatch.bottom()),
                                    );
                                    let right_sw = Rect::from_min_max(
                                        egui::pos2(mid_x, swatch.top()),
                                        swatch.max,
                                    );
                                    ui.painter().rect_filled(left_sw, 2.0, light_s.grid_bg);
                                    ui.painter().rect_filled(right_sw, 2.0, dark_s.grid_bg);
                                    let left_head = Rect::from_min_size(
                                        left_sw.min,
                                        Vec2::new(left_sw.width(), 4.0),
                                    );
                                    let right_head = Rect::from_min_size(
                                        right_sw.min,
                                        Vec2::new(right_sw.width(), 4.0),
                                    );
                                    ui.painter().rect_filled(left_head, 1.0, light_s.header_bg);
                                    ui.painter().rect_filled(right_head, 1.0, dark_s.header_bg);
                                    ui.painter().vline(
                                        mid_x,
                                        swatch.y_range(),
                                        Stroke::new(1.0_f32, pal.card_border),
                                    );
                                    ui.painter().rect_stroke(
                                        swatch,
                                        2.0,
                                        Stroke::new(1.0_f32, pal.card_border),
                                        egui::StrokeKind::Inside,
                                    );
                                } else {
                                    let sample = theme::palette_for_accent(t, cur_accent);
                                    ui.painter().rect_filled(swatch, 2.0, sample.grid_bg);
                                    let head = Rect::from_min_size(
                                        swatch.min,
                                        Vec2::new(swatch.width(), 4.0),
                                    );
                                    ui.painter().rect_filled(head, 1.0, sample.header_bg);
                                    for n in 1..4 {
                                        let x = swatch.left() + swatch.width() * n as f32 / 4.0;
                                        ui.painter().vline(
                                            x,
                                            swatch.y_range(),
                                            Stroke::new(1.0_f32, sample.grid_line),
                                        );
                                    }
                                    let cell = Rect::from_min_size(
                                        head.left_bottom(),
                                        Vec2::new(
                                            swatch.width() / 4.0,
                                            swatch.height() - head.height(),
                                        ),
                                    );
                                    ui.painter().rect(
                                        cell,
                                        1.0,
                                        sample.header_sel,
                                        Stroke::new(1.0_f32, sample.accent),
                                        egui::StrokeKind::Inside,
                                    );
                                    ui.painter().rect_stroke(
                                        swatch,
                                        2.0,
                                        Stroke::new(1.0_f32, sample.card_border),
                                        egui::StrokeKind::Inside,
                                    );
                                }
                                let label = Rect::from_min_max(
                                    egui::pos2(swatch.left(), swatch.bottom() + 2.0),
                                    card.max - Vec2::new(5.0, 2.0),
                                );
                                paint_fitted_label(
                                    ui.painter(),
                                    label,
                                    t.label(),
                                    ui_kit::medium_in(ctx, 12.0),
                                    pal.text,
                                );
                                ui_kit::a11y_name(&resp, t.label(), true, Some(selected));
                                ui_kit::focus_ring(ui, &resp, card, 5.0);
                                if resp.clicked() && !selected {
                                    opts.prefs.theme = t as u8;
                                    prefs_dirty = true;
                                }
                            }
                        });
                    }
                    if opts.prefs.theme == theme::AppTheme::System as u8 {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(if i18n::is_en() {
                                format!(
                                    "Following system theme: {} (updates automatically with Windows Dark/High Contrast)",
                                    theme::AppTheme::System.resolve().label()
                                )
                            } else {
                                format!(
                                    "当前已跟随系统主题：{}（Windows 切换深色或高对比度时自动同步）",
                                    theme::AppTheme::System.resolve().label()
                                )
                            })
                            .size(11.0)
                            .color(pal.text_weak),
                        );
                    }
                    ui.add_space(6.0);
                    dlg_section(ui, pick("主题强调色", "Accent Color"));
                    let swatch_cols = if ui.available_width() >= 420.0 { 4 } else { 2 };
                    let swatch_w =
                        ((ui.available_width() - gap * (swatch_cols - 1) as f32) / swatch_cols as f32).floor();
                    for row in theme::AppAccent::ALL.chunks(swatch_cols) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for &accent in row {
                                let selected = cur_accent == accent;
                                let (card, resp) =
                                    ui.allocate_exact_size(Vec2::new(swatch_w, 34.0), Sense::click());
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let fill = if selected {
                                    pal.accent_tint
                                } else if resp.hovered() {
                                    pal.hover
                                } else {
                                    pal.card_bg
                                };
                                ui.painter().rect(
                                    card,
                                    6.0,
                                    fill,
                                    Stroke::new(
                                        if selected { 1.5_f32 } else { 1.0_f32 },
                                        if selected { pal.accent } else { pal.card_border },
                                    ),
                                    egui::StrokeKind::Inside,
                                );
                                let dot_center = egui::pos2(card.left() + 16.0, card.center().y);
                                let dot_color = accent.swatch_color(pal.theme.is_dark());
                                ui.painter().circle_filled(dot_center, 7.5, dot_color);
                                ui.painter().circle_stroke(
                                    dot_center,
                                    7.5,
                                    Stroke::new(
                                        1.0_f32,
                                        if pal.theme == theme::AppTheme::HighContrast {
                                            pal.text
                                        } else {
                                            pal.card_border
                                        },
                                    ),
                                );
                                if selected {
                                    let tick_col = theme::palette_for_accent(
                                        if pal.theme.is_dark() {
                                            theme::AppTheme::Dark
                                        } else {
                                            theme::AppTheme::Light
                                        },
                                        accent,
                                    )
                                    .on_accent();
                                    ui.painter().add(egui::epaint::Shape::Path(
                                        egui::epaint::PathShape::line(
                                            vec![
                                                egui::pos2(dot_center.x - 3.2, dot_center.y + 0.2),
                                                egui::pos2(dot_center.x - 0.8, dot_center.y + 2.6),
                                                egui::pos2(dot_center.x + 3.5, dot_center.y - 2.3),
                                            ],
                                            Stroke::new(1.6_f32, tick_col),
                                        ),
                                    ));
                                }
                                let label_r = Rect::from_min_max(
                                    egui::pos2(card.left() + 29.0, card.top() + 2.0),
                                    egui::pos2(card.right() - 6.0, card.bottom() - 2.0),
                                );
                                paint_fitted_label(
                                    ui.painter(),
                                    label_r,
                                    accent.label(),
                                    ui_kit::medium_in(ctx, 12.0),
                                    pal.text,
                                );
                                ui_kit::a11y_name(&resp, accent.label(), true, Some(selected));
                                ui_kit::focus_ring(ui, &resp, card, 6.0);
                                if resp.clicked() && !selected {
                                    opts.prefs.accent = accent as u8;
                                    prefs_dirty = true;
                                }
                            }
                        });
                    }
                    if theme::AppTheme::from_u8(opts.prefs.theme).resolve()
                        == theme::AppTheme::HighContrast
                    {
                        ui.add_space(2.0);
                        ui.label(
                            egui::RichText::new(pick(
                                "高对比度模式下自动保持固定黄/蓝无障碍配色，切换回其他主题时生效所选强调色。",
                                "High Contrast mode preserves fixed accessible yellow/blue colors; selected accent applies in other themes.",
                            ))
                            .size(11.0)
                            .color(pal.text_weak),
                        );
                    }
                    ui.add_space(8.0);
                    dlg_section(ui, pick("界面语言 / Language", "Interface Language"));
                    let cur_lang = i18n::AppLang::from_u8(opts.prefs.lang);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for lang in i18n::AppLang::CHOICES {
                            let selected = cur_lang == lang;
                            let lbl = lang.choice_label();
                            let w = if lang == i18n::AppLang::Auto { 118.0 } else { 96.0 };
                            let (btn_rect, resp) =
                                ui.allocate_exact_size(Vec2::new(w, 28.0), Sense::click());
                            if resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let hov = ui_kit::anim_hover(ctx, resp.id.with("lang_hov"), !selected && resp.hovered());
                            let fill = if selected {
                                pal.accent_tint
                            } else {
                                ui_kit::lerp_color(pal.card_bg, pal.hover, hov)
                            };
                            ui.painter().rect(
                                btn_rect,
                                f32::from(crate::tokens::surface::CONTROL_R),
                                fill,
                                Stroke::new(
                                    if selected { 1.5_f32 } else { 1.0_f32 },
                                    if selected { pal.accent } else { pal.card_border },
                                ),
                                egui::StrokeKind::Inside,
                            );
                            ui.painter().text(
                                btn_rect.center(),
                                Align2::CENTER_CENTER,
                                lbl,
                                ui_kit::medium_in(ctx, 12.0),
                                pal.text,
                            );
                            ui_kit::a11y_name(
                                &resp,
                                &format!("{} {}", pick("界面语言", "Interface Language"), lang.key()),
                                true,
                                Some(selected),
                            );
                            ui_kit::focus_ring(ui, &resp, btn_rect, f32::from(crate::tokens::surface::CONTROL_R));
                            if resp.clicked() && !selected {
                                opts.prefs.lang = lang as u8;
                                i18n::set_current_lang(lang);
                                prefs_dirty = true;
                            }
                        }
                    });
                    if cur_lang == i18n::AppLang::Auto {
                        ui.add_space(2.0);
                        ui.label(
                            egui::RichText::new(if i18n::is_en() {
                                format!(
                                    "Following Windows UI language: {} (changes take effect immediately)",
                                    cur_lang.resolved_label()
                                )
                            } else {
                                format!(
                                    "当前已跟随系统语言：{}（切换后即时生效，无需重启）",
                                    cur_lang.resolved_label()
                                )
                            })
                            .size(11.0)
                            .color(pal.text_weak),
                        );
                    }
                    ui.add_space(8.0);
                    dlg_section(ui, pick("界面缩放", "Interface Scale"));
                    let cur_scale = ui_prefs::clamp_ui_scale_pct(opts.prefs.ui_scale_pct);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for pct in ui_prefs::UI_SCALE_PRESETS {
                            let selected = cur_scale == pct;
                            let lbl = format!("{pct}%");
                            let (btn_rect, resp) =
                                ui.allocate_exact_size(Vec2::new(72.0, 28.0), Sense::click());
                            if resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let hov = ui_kit::anim_hover(ctx, resp.id.with("scale_hov"), !selected && resp.hovered());
                            let fill = if selected {
                                pal.accent_tint
                            } else {
                                ui_kit::lerp_color(pal.card_bg, pal.hover, hov)
                            };
                            ui.painter().rect(
                                btn_rect,
                                f32::from(crate::tokens::surface::CONTROL_R),
                                fill,
                                Stroke::new(
                                    if selected { 1.5_f32 } else { 1.0_f32 },
                                    if selected { pal.accent } else { pal.card_border },
                                ),
                                egui::StrokeKind::Inside,
                            );
                            ui.painter().text(
                                btn_rect.center(),
                                Align2::CENTER_CENTER,
                                &lbl,
                                ui_kit::medium_in(ctx, 12.0),
                                pal.text,
                            );
                            ui_kit::a11y_name(
                                &resp,
                                &format!("{} {pct}%", pick("界面缩放", "Interface Scale")),
                                true,
                                Some(selected),
                            );
                            ui_kit::focus_ring(ui, &resp, btn_rect, f32::from(crate::tokens::surface::CONTROL_R));
                            if resp.clicked() && !selected {
                                opts.prefs.ui_scale_pct = pct;
                                prefs_dirty = true;
                            }
                        }
                        if !ui_prefs::UI_SCALE_PRESETS.contains(&cur_scale) {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{}{cur_scale}%",
                                    pick("当前：", "Current: ")
                                ))
                                .size(11.0)
                                .color(pal.text_weak),
                            );
                        }
                    });
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(pick(
                            "按比例缩放功能区、菜单与面板字体（叠加在系统 DPI 之上，独立于工作表缩放）。",
                            "Scales ribbon, menus, and panel typography on top of OS DPI, independent of worksheet zoom.",
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    );
                    ui.add_space(8.0);
                    dlg_section(ui, pick("画布与功能区", "Canvas & Ribbon"));
                    let cur_density = if opts.prefs.grid_density <= 2 {
                        opts.prefs.grid_density
                    } else {
                        1
                    };
                    let density_title = pick("画布行高密度", "Worksheet Row Density");
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        ui.label(
                            egui::RichText::new(density_title)
                                .size(12.0)
                                .color(pal.text),
                        );
                        let density_opts: [(u8, &str); 3] = [
                            (0, pick("紧凑", "Compact")),
                            (1, pick("标准", "Standard")),
                            (2, pick("舒适", "Comfortable")),
                        ];
                        for (code, lbl) in density_opts {
                            let selected = cur_density == code;
                            let btn_w = if i18n::is_en() { 86.0 } else { 64.0 };
                            let (btn_rect, resp) =
                                ui.allocate_exact_size(Vec2::new(btn_w, 28.0), Sense::click());
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let hov = ui_kit::anim_hover(ctx, resp.id.with("dens_hov"), !selected && resp.hovered());
                            let fill = if selected {
                                pal.accent_tint
                            } else {
                                ui_kit::lerp_color(pal.card_bg, pal.hover, hov)
                            };
                            let ctrl_r = f32::from(crate::tokens::surface::CONTROL_R);
                            ui.painter().rect(
                                btn_rect,
                                ctrl_r,
                                fill,
                                Stroke::new(
                                    if selected { 1.5_f32 } else { 1.0_f32 },
                                    if selected { pal.accent } else { pal.card_border },
                                ),
                                egui::StrokeKind::Inside,
                            );
                            ui.painter().text(
                                btn_rect.center(),
                                Align2::CENTER_CENTER,
                                lbl,
                                ui_kit::medium_in(ctx, 12.0),
                                pal.text,
                            );
                            ui_kit::a11y_name(
                                &resp,
                                &format!("{density_title} {lbl}"),
                                true,
                                Some(selected),
                            );
                            ui_kit::focus_ring(ui, &resp, btn_rect, ctrl_r);
                            if resp.clicked() && !selected {
                                opts.prefs.grid_density = code;
                                prefs_dirty = true;
                            }
                        }
                    });
                    if ui
                        .checkbox(
                            &mut opts.prefs.paper_canvas_in_dark,
                            pick(
                                "深色模式下保留亮色表格纸张",
                                "Keep light paper worksheet canvas in Dark mode",
                            ),
                        )
                        .on_hover_text(pick(
                            "深色主题下仅框架与弹窗使用深色，表格画布保留亮色纸张底色便于报表核对。",
                            "Keeps app chrome dark while rendering the worksheet grid on a light paper background.",
                        ))
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    if ui
                        .checkbox(
                            &mut opts.prefs.compact_ribbon,
                            pick("单行精简功能区", "Single-line simplified ribbon"),
                        )
                        .on_hover_text(pick(
                            "将顶部功能区收拢为单行高频工具栏，为表格画布释放更多纵向空间。",
                            "Collapses the ribbon into a single-line toolbar for more vertical spreadsheet space.",
                        ))
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    if ui
                        .checkbox(
                            &mut opts.prefs.tabular_nums,
                            pick("等宽数字", "Tabular Numerals"),
                        )
                        .on_hover_text(pick(
                            "数值、货币、百分比与日期单元格采用等宽数字排版，确保财务报表小数点与千分位纵向对齐。",
                            "Uses tabular numerals for numeric, currency, percentage, and date cells so decimals align vertically.",
                        ))
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    if ui
                        .checkbox(
                            &mut opts.prefs.mica_backdrop,
                            pick("Win11 云母透明材质", "Win11 Mica Backdrop"),
                        )
                        .on_hover_text(pick(
                            "在 Windows 11 22H2+ 本地桌面下为标题栏与导航侧栏启用原生云母（Mica）半透明材质；旧版系统、远程桌面与高对比度模式自动安全降级。",
                            "Enables native Windows 11 22H2+ Mica translucent material for the title bar and navigation rail; gracefully falls back on older Windows, RDP, and High Contrast.",
                        ))
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    ui.add_space(8.0);
                    dlg_section(ui, pick("编辑与浏览", "Editing & Navigation"));
                    if ui
                        .checkbox(
                            &mut opts.prefs.autocomplete,
                            pick("输入时显示本列已有内容的候选（预判输入）", "Suggest existing values from this column as I type"),
                        )
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    if ui
                        .checkbox(
                            &mut opts.prefs.flash_fill_source_totals,
                            pick("智能填充包含源列汇总公式结果（兼容 WPS）", "Include source totals in Flash Fill (WPS compatibility)"),
                        )
                        .on_hover_text(pick(
                            "默认跳过源列中的纵向汇总。开启后可按汇总结果填充，仍会跳过合计标签、表格合计行和目标列已有公式。",
                            "Use results of vertical aggregates in the source. Total labels, table totals and existing destination formulas remain protected.",
                        ))
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    if ui
                        .checkbox(
                            &mut opts.prefs.flash_fill_preview,
                            pick("连续输入两个示例后预览智能填充", "Preview Flash Fill after two examples"),
                        )
                        .on_hover_text(pick(
                            "在同一列连续输入两个示例，按 Enter 换行后查看灰色建议。再按 Enter 填充，按 Esc 取消。",
                            "Enter two examples in the same column. After moving down, press Enter to accept the gray suggestions or Esc to dismiss.",
                        ))
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    if ui
                        .checkbox(
                            &mut opts.prefs.smooth_scroll,
                            pick("使用平滑滚动", "Enable smooth scrolling"),
                        )
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    ui.label(
                        egui::RichText::new(if i18n::is_en() {
                            format!(
                                "Windows wheel setting: {}",
                                if opts.wheel_scroll_lines == u32::MAX {
                                    "1 screen per notch".to_string()
                                } else {
                                    format!("{} lines per notch", opts.wheel_scroll_lines)
                                }
                            )
                        } else {
                            format!(
                                "Windows 滚轮设置：{}",
                                if opts.wheel_scroll_lines == u32::MAX {
                                    "每次滚动一屏".to_string()
                                } else {
                                    format!("每次滚动 {} 行", opts.wheel_scroll_lines)
                                }
                            )
                        })
                        .size(11.0)
                        .color(pal.text_weak),
                    );
                }
                1 => {
                    dlg_section(ui, pick("保存与恢复", "Save & Recovery"));
                    if ui
                        .checkbox(
                            &mut opts.prefs.autorecover,
                            pick(
                                "启用自动恢复草稿（独立于自动保存，含未命名工作簿）",
                                "Enable AutoRecover drafts (independent of AutoSave; includes untitled workbooks)",
                            ),
                        )
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    ui.add_enabled_ui(opts.prefs.autorecover, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(pick("恢复草稿保存间隔", "AutoRecover save interval"));
                            let mut secs = opts.prefs.autorecover_secs as f64;
                            if ui_kit::spin(ui, &mut secs, 10.0, 600.0, 10.0, 72.0) {
                                opts.prefs.autorecover_secs = secs as u32;
                                prefs_dirty = true;
                            }
                            ui.label(pick("秒", "sec"));
                        })
                    });
                    ui.add_space(4.0);
                    if ui
                        .checkbox(
                            opts.autosave,
                            pick(
                                "开启自动保存（个人默认设置）",
                                "Enable AutoSave by default for my workbooks",
                            ),
                        )
                        .changed()
                    {
                        opts.prefs.autosave = *opts.autosave;
                        prefs_dirty = true;
                    }
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(save_recovery_options_note(opts.prefs.autorecover))
                            .size(11.0_f32)
                            .color(pal.text_weak),
                    );
                    if ui_kit::secondary_button(ui, pick("查看恢复草稿…", "View AutoRecover Drafts…")).clicked() {
                        do_open_recovery = true;
                    }
                    ui.separator();
                    dlg_section(ui, pick("本地增量备份中心", "Local Incremental Backup Center"));
                    if ui
                        .checkbox(
                            &mut opts.prefs.backup_enabled,
                            pick(
                                "启用本地定时增量备份（含未命名工作簿）",
                                "Enable timed local incremental backups (including untitled workbooks)",
                            ),
                        )
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    ui.add_enabled_ui(opts.prefs.backup_enabled, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(pick("定时备份间隔", "Backup interval"));
                            let mut mins = ((opts.prefs.backup_interval_secs.clamp(60, 3600) + 59) / 60) as f64;
                            if ui_kit::spin(ui, &mut mins, 1.0, 60.0, 1.0, 68.0) {
                                opts.prefs.backup_interval_secs =
                                    ((mins.round() as u32).clamp(1, 60)) * 60;
                                prefs_dirty = true;
                            }
                            ui.label(pick("分钟", "min"));
                        });
                    });
                    if ui
                        .checkbox(
                            &mut opts.prefs.backup_on_save,
                            pick(
                                "保存工作簿时留存历史快照",
                                "Keep history snapshots on workbook save",
                            ),
                        )
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    ui.label(
                        egui::RichText::new(pick(
                            "手动保存均会记录快照；连续自动保存在定时备份间隔内可能合并或跳过。",
                            "Manual saves always record a snapshot; consecutive auto-saves may coalesce or skip within the backup interval cooldown.",
                        ))
                        .size(11.0_f32)
                        .color(pal.text_weak),
                    );
                    ui.horizontal(|ui| {
                        ui.label(pick("空间上限", "Max storage"));
                        let mut max_mb = opts.prefs.backup_max_mb.clamp(128, 10240) as f64;
                        if ui_kit::spin(ui, &mut max_mb, 128.0, 10240.0, 128.0, 82.0) {
                            opts.prefs.backup_max_mb = (max_mb.round() as u32).clamp(128, 10240);
                            prefs_dirty = true;
                        }
                        ui.label("MB");
                        ui.add_space(10.0);
                        ui.label(pick("单文档保留", "Per doc"));
                        let mut max_ver = opts.prefs.backup_max_versions.clamp(5, 500) as f64;
                        if ui_kit::spin(ui, &mut max_ver, 5.0, 500.0, 5.0, 68.0) {
                            opts.prefs.backup_max_versions = (max_ver.round() as u32).clamp(5, 500);
                            prefs_dirty = true;
                        }
                        ui.label(pick("个版本", "versions"));
                    });
                    ui.horizontal(|ui| {
                        ui.label(pick("保留天数（0 为永久）", "Retention days (0 = forever)"));
                        let mut days = opts.prefs.backup_retain_days.min(3650) as f64;
                        if ui_kit::spin(ui, &mut days, 0.0, 3650.0, 5.0, 72.0) {
                            opts.prefs.backup_retain_days = (days.round() as u32).min(3650);
                            prefs_dirty = true;
                        }
                        ui.label(pick("天", "days"));
                    });
                    if ui_kit::secondary_button(ui, pick("打开本地备份中心…", "Open Local Backup Center…")).clicked() {
                        do_open_backup_center = true;
                    }
                    ui.separator();
                    if ui
                        .checkbox(
                            &mut opts.prefs.local_history,
                            pick("保存本地版本历史", "Keep local version history"),
                        )
                        .changed()
                    {
                        prefs_dirty = true;
                    }
                    if ui.add_enabled_ui(opts.has_wb_path, |ui| {
                        ui_kit::secondary_button(ui, pick(
                            "查看当前工作簿版本历史…",
                            "View Version History for Current Workbook…",
                        ))
                    }).inner.clicked()
                    {
                        do_open_history = true;
                    }
                }
                2 => {
                    dlg_section(ui, pick("公式计算模式", "Formula Calculation Mode"));
                    ui.horizontal(|ui| {
                        let mut manual = *opts.manual_calc;
                        ui.radio_value(&mut manual, false, pick("自动重算", "Automatic"));
                        ui.radio_value(&mut manual, true, pick("手动重算", "Manual"));
                        if *opts.manual_calc != manual {
                            *opts.manual_calc = manual;
                            *opts.wb_calc_manual = manual;
                            calc_dirty = true;
                            if !manual {
                                do_recalc = true;
                            }
                        }
                        if ui_kit::secondary_button(ui, pick("立即重算（F9）", "Calculate Now (F9)")).clicked() {
                            do_recalc = true;
                        }
                    });
                    ui.add_space(8.0);
                    dlg_section(ui, pick("迭代计算", "Iterative Calculation"));
                    if ui
                        .checkbox(opts.calc_iterate, pick("启用迭代计算", "Enable iterative calculation"))
                        .changed()
                    {
                        calc_dirty = true;
                        if !*opts.manual_calc {
                            do_recalc = true;
                        }
                    }
                    ui.add_enabled_ui(*opts.calc_iterate, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(pick("最多迭代次数", "Maximum Iterations"));
                            let mut max_iter = (*opts.calc_max_iterations).clamp(1, 32_767) as f64;
                            if ui_kit::spin(ui, &mut max_iter, 1.0, 32_767.0, 10.0, 88.0) {
                                let clamped = (max_iter.round() as u32).clamp(1, 32_767);
                                if *opts.calc_max_iterations != clamped {
                                    *opts.calc_max_iterations = clamped;
                                    calc_dirty = true;
                                    if !*opts.manual_calc {
                                        do_recalc = true;
                                    }
                                }
                            }
                            ui.add_space(12.0);
                            ui.label(pick("最大误差", "Maximum Change"));
                            let mut max_change = if opts.calc_max_change.is_finite()
                                && *opts.calc_max_change > 0.0
                            {
                                *opts.calc_max_change
                            } else {
                                0.001
                            };
                            if ui_kit::spin_exact(ui, &mut max_change, 1e-10, 1e6, 0.0001, 96.0)
                                && max_change.is_finite()
                                && max_change > 0.0
                            {
                                *opts.calc_max_change = max_change;
                                calc_dirty = true;
                                if !*opts.manual_calc {
                                    do_recalc = true;
                                }
                            }
                        });
                    });
                    ui.label(
                        egui::RichText::new(pick(
                            "用于现金清扫、平均余额利息等循环引用模型，设置随当前工作簿保存。",
                            "For circular financial models (cash sweep, interest); saved per workbook.",
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    );
                }
                4 => {
                    dlg_section(ui, pick("后台错误检查", "Background Error Checking"));
                    ec_dirty |= opts.ec.background_controls(ui);
                    ui.add_space(8.0);
                    dlg_section(ui, pick("检查规则", "Error Checking Rules"));
                    ec_dirty |= opts.ec.rule_checkboxes(ui);
                    ui.add_space(8.0);
                    reset_errors = ui_kit::secondary_button(
                        ui,
                        pick("重置本表忽略的错误", "Reset ignored errors on this sheet"),
                    ).clicked();
                }
                _ => {
                    dlg_section(ui, pick("协作显示名", "Collaboration Display Name"));
                    ui.horizontal(|ui| {
                        let name = egui::RichText::new(opts.my_name).color(pal.text);
                        if ui_kit::secondary_button(ui, pick("修改显示名…", "Change Name…")).clicked() {
                            do_open_profile = true;
                        }
                        ui.add(egui::Label::new(name).truncate())
                            .on_hover_text(opts.my_name);
                    });
                    ui.add_space(8.0);
                    dlg_section(ui, pick("版本更新与默认应用", "Updates & File Associations"));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!(
                            "{}{} v{}",
                            pick("当前版本：", "Version: "),
                            update::APP_NAME,
                            update::VERSION
                        ));
                        if ui_kit::secondary_button(ui, pick("立即检查更新", "Check for Updates")).clicked() {
                            do_check_update = true;
                        }
                        if ui_kit::secondary_button(ui, pick("设为默认应用", "Set as Default App")).clicked() {
                            do_register_file_assoc = true;
                        }
                    });
                    ui.label(
                        egui::RichText::new(pick(
                            "发现签名验证通过的新版本时，必须点击「立即更新」。请在重启前保存所有修改。",
                            "When a signed update is verified, you must click Update Now. Save your changes before restarting.",
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    );
                }
                }
                ui_kit::scroll_to_focused_control(ui);
            });
            ui_kit::footer(ui, |ui| {
                if ui_kit::primary_button(ui, pick("完成", "Done")).clicked() {
                    open = false;
                }
            });
        });

    let mut actions = Vec::new();
    if prefs_dirty {
        actions.push(OptionsAction::SavePrefs);
    }
    if ec_dirty {
        actions.push(OptionsAction::SaveErrorCheck);
    }
    if reset_errors {
        actions.push(OptionsAction::ResetIgnoredErrors);
    }
    if calc_dirty {
        actions.push(OptionsAction::CalcSettingsChanged);
    }
    if do_recalc {
        actions.push(OptionsAction::RecalcAll);
    }
    if do_check_update {
        actions.push(OptionsAction::CheckUpdate);
    }
    if do_register_file_assoc {
        actions.push(OptionsAction::RegisterFileAssoc);
    }
    if do_open_profile {
        actions.push(OptionsAction::OpenProfileDialog);
    }
    if do_open_backup_center {
        *opts.open = false;
        actions.push(OptionsAction::OpenBackupCenter);
    }
    if do_open_recovery {
        *opts.open = false;
        actions.push(OptionsAction::OpenRecovery);
    }
    if do_open_history {
        *opts.open = false;
        actions.push(OptionsAction::OpenVersionHistory);
    }
    if !open {
        *opts.open = false;
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backstage_escape_emits_close_action() {
        let egui_ctx = egui::Context::default();
        let bs = BackstageCtx {
            page: 0,
            wb_path: None,
            wb_title: None,
            has_vba: false,
            sheet_count: 1,
            cell_count: 0,
            link_count: 0,
            file_size_txt: None,
            has_encryption: false,
            has_file_sharing_password: false,
            read_only_recommended: false,
            recent_entries: Vec::new(),
            share: None,
            my_templates: Vec::new(),
        };
        let mut audit_rendered = false;
        let mut actions = Vec::new();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0))),
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = egui_ctx.run(raw, |ctx| {
            actions = show_backstage(ctx, &bs, |_ui, _close| {
                audit_rendered = true;
            });
        });
        assert!(audit_rendered, "信息页应调用审计卡片渲染回调");
        assert!(actions.iter().any(|a| matches!(a, BackstageAction::Close)));
    }

    #[test]
    fn options_dialog_noop_when_closed_and_renders_when_open() {
        let egui_ctx = egui::Context::default();
        let mut open = false;
        let mut tab = 0u8;
        let mut prefs = ui_prefs::UiPrefs::default();
        let mut autosave = false;
        let mut ec = ErrorCheckOptions::default();
        let mut manual = false;
        let mut wb_manual = false;
        let mut calc_iterate = false;
        let mut calc_max_iterations = 100u32;
        let mut calc_max_change = 0.001f64;
        let _ = egui_ctx.run(egui::RawInput::default(), |ctx| {
            let mut octx = OptionsCtx {
                open: &mut open,
                tab: &mut tab,
                prefs: &mut prefs,
                autosave: &mut autosave,
                ec: &mut ec,
                manual_calc: &mut manual,
                wb_calc_manual: &mut wb_manual,
                calc_iterate: &mut calc_iterate,
                calc_max_iterations: &mut calc_max_iterations,
                calc_max_change: &mut calc_max_change,
                my_name: "Alice",
                wheel_scroll_lines: 3,
                has_wb_path: false,
            };
            assert!(show_options_dialog(ctx, &mut octx).is_empty());
        });

        open = true;
        let _ = egui_ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0))),
                ..Default::default()
            },
            |ctx| {
                let mut octx = OptionsCtx {
                    open: &mut open,
                    tab: &mut tab,
                    prefs: &mut prefs,
                    autosave: &mut autosave,
                    ec: &mut ec,
                    manual_calc: &mut manual,
                    wb_calc_manual: &mut wb_manual,
                    calc_iterate: &mut calc_iterate,
                    calc_max_iterations: &mut calc_max_iterations,
                    calc_max_change: &mut calc_max_change,
                    my_name: "Alice",
                    wheel_scroll_lines: 3,
                    has_wb_path: false,
                };
                assert!(show_options_dialog(ctx, &mut octx).is_empty());
            },
        );
        assert!(open);
    }

    fn collect_painted_texts(ctx: &egui::Context, out: &egui::FullOutput) -> Vec<String> {
        let mut texts = Vec::new();
        fn walk(shape: &egui::epaint::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(t) => texts.push(t.galley.text().to_string()),
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        walk(s, texts);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut texts);
        }
        let _ = ctx;
        texts
    }

    #[test]
    fn options_error_checking_tab_toggles_whitespace_and_resets_ignored_errors() {
        let _env = crate::test_env::TestEnv::new("options-error-checking");
        let egui_ctx = egui::Context::default();
        egui_ctx.enable_accesskit();
        i18n::set_current_lang(i18n::AppLang::ZhCn);
        let mut opts = OptionsCtx {
            open: &mut true, tab: &mut 0,
            prefs: &mut ui_prefs::UiPrefs::default(), ec: &mut ErrorCheckOptions::default(),
            autosave: &mut false, manual_calc: &mut false, wb_calc_manual: &mut false,
            calc_iterate: &mut false, calc_max_iterations: &mut 100, calc_max_change: &mut 0.001,
            my_name: "", wheel_scroll_lines: 3, has_wb_path: false,
        };
        let render = |opts: &mut OptionsCtx<'_>, click: Option<egui::Pos2>| {
            let mut actions = Vec::new();
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200., 1000.))),
                ..Default::default()
            };
            if let Some(pos) = click {
                input.events.push(egui::Event::PointerMoved(pos));
                for pressed in [true, false] {
                    input.events.push(egui::Event::PointerButton {
                        pos, button: egui::PointerButton::Primary, pressed,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
            }
            let out = egui_ctx.run(input, |ctx| actions.extend(show_options_dialog(ctx, opts)));
            (out, actions)
        };
        let position = |out: &egui::FullOutput, label: &str| {
            let tree = out.platform_output.accesskit_update.as_ref().unwrap();
            let node = tree.nodes.iter().map(|(_, node)| node)
                .find(|node| node.label() == Some(label))
                .unwrap_or_else(|| panic!("missing control {label}"));
            let b = node.bounds().unwrap();
            egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32)
        };
        render(&mut opts, None);
        let (general, _) = render(&mut opts, None);
        render(&mut opts, Some(position(&general, "错误检查")));
        assert_eq!(*opts.tab, 4);
        let (settings, _) = render(&mut opts, None);
        let pos = position(&settings, "单元格内容前后有空字符串（空格等空白字符）");
        let (_, actions) = render(&mut opts, Some(pos));
        assert!(matches!(actions.as_slice(), [OptionsAction::SaveErrorCheck]));
        assert!(!opts.ec.rules.whitespace);
        assert!(opts.ec.rules.number_as_text);
        let (settings, _) = render(&mut opts, None);
        let (_, actions) = render(&mut opts, Some(position(&settings, "重置本表忽略的错误")));
        assert!(matches!(actions.as_slice(), [OptionsAction::ResetIgnoredErrors]));
    }

    #[test]
    fn info_page_removes_app_integration_and_options_wires_default_app() {
        let egui_ctx = egui::Context::default();
        let bs = BackstageCtx {
            page: 0,
            wb_path: None,
            wb_title: None,
            has_vba: false,
            sheet_count: 1,
            cell_count: 0,
            link_count: 0,
            file_size_txt: None,
            has_encryption: false,
            has_file_sharing_password: false,
            read_only_recommended: false,
            recent_entries: Vec::new(),
            share: None,
            my_templates: Vec::new(),
        };
        let mut info_out = egui::FullOutput::default();
        for _ in 0..2 {
            info_out = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0))),
                    ..Default::default()
                },
                |ctx| {
                    let _ = show_backstage(ctx, &bs, |_ui, _close| {});
                },
            );
        }
        let info_texts = collect_painted_texts(&egui_ctx, &info_out);
        let joined = info_texts.join("\n");
        assert!(!joined.contains("应用与系统集成"), "信息页不应保留应用级系统集成区块");
        assert!(!joined.contains("设为默认应用"), "信息页不应保留设为默认应用按钮");
        assert!(
            joined.contains("按保存时间恢复整份文件"),
            "信息页应简明说明本地版本历史与编辑审计的区别：{joined}"
        );

        // 选项 → 更新与协作（tab 3）包含「设为默认应用」并正确触发 RegisterFileAssoc
        let mut open = true;
        let mut tab = 3u8;
        let mut prefs = ui_prefs::UiPrefs::default();
        let mut autosave = false;
        let mut ec = ErrorCheckOptions::default();
        let mut manual = false;
        let mut wb_manual = false;
        let mut calc_iterate = false;
        let mut calc_max_iterations = 100u32;
        let mut calc_max_change = 0.001f64;
        let mut opt_out = egui::FullOutput::default();
        for _ in 0..2 {
            opt_out = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0))),
                    ..Default::default()
                },
                |ctx| {
                    let mut octx = OptionsCtx {
                        open: &mut open,
                        tab: &mut tab,
                        prefs: &mut prefs,
                        autosave: &mut autosave,
                        ec: &mut ec,
                        manual_calc: &mut manual,
                        wb_calc_manual: &mut wb_manual,
                        calc_iterate: &mut calc_iterate,
                        calc_max_iterations: &mut calc_max_iterations,
                        calc_max_change: &mut calc_max_change,
                        my_name: "Alice",
                        wheel_scroll_lines: 3,
                        has_wb_path: false,
                    };
                    let _ = show_options_dialog(ctx, &mut octx);
                },
            );
        }
        let mut btn_pos = None;
        fn find_text_pos(shape: &egui::epaint::Shape, needle: &str, found: &mut Option<egui::Pos2>) {
            match shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == needle => {
                    *found = Some(t.pos + t.galley.size() * 0.5);
                }
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        find_text_pos(s, needle, found);
                    }
                }
                _ => {}
            }
        }
        for clipped in &opt_out.shapes {
            find_text_pos(&clipped.shape, "设为默认应用", &mut btn_pos);
        }
        let pos = btn_pos.expect("选项→更新与协作必须展示「设为默认应用」按钮");
        let mut emitted = Vec::new();
        for pressed in [true, false] {
            let _ = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0))),
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ctx| {
                    let mut octx = OptionsCtx {
                        open: &mut open,
                        tab: &mut tab,
                        prefs: &mut prefs,
                        autosave: &mut autosave,
                        ec: &mut ec,
                        manual_calc: &mut manual,
                        wb_calc_manual: &mut wb_manual,
                        calc_iterate: &mut calc_iterate,
                        calc_max_iterations: &mut calc_max_iterations,
                        calc_max_change: &mut calc_max_change,
                        my_name: "Alice",
                        wheel_scroll_lines: 3,
                        has_wb_path: false,
                    };
                    emitted.extend(show_options_dialog(ctx, &mut octx));
                },
            );
        }
        assert!(
            emitted.iter().any(|a| matches!(a, OptionsAction::RegisterFileAssoc)),
            "点击选项中的「设为默认应用」应触发 OptionsAction::RegisterFileAssoc"
        );
    }

    #[test]
    fn options_dialog_exposes_follow_system_theme_and_ui_scale_presets() {
        use egui::accesskit::{Role, Toggled};
        let egui_ctx = egui::Context::default();
        egui_ctx.enable_accesskit();
        let mut open = true;
        let mut tab = 0u8;
        let mut prefs = ui_prefs::UiPrefs {
            theme: theme::AppTheme::Light as u8,
            ui_scale_pct: 100,
            ..ui_prefs::UiPrefs::default()
        };
        let mut autosave = false;
        let mut ec = ErrorCheckOptions::default();
        let mut manual = false;
        let mut wb_manual = false;
        let mut calc_iterate = false;
        let mut calc_max_iterations = 100u32;
        let mut calc_max_change = 0.001f64;
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0));
        let mut run = |events: Vec<egui::Event>, prefs: &mut ui_prefs::UiPrefs| {
            let mut actions = Vec::new();
            let out = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let mut octx = OptionsCtx {
                        open: &mut open,
                        tab: &mut tab,
                        prefs,
                        autosave: &mut autosave,
                        ec: &mut ec,
                        manual_calc: &mut manual,
                        wb_calc_manual: &mut wb_manual,
                        calc_iterate: &mut calc_iterate,
                        calc_max_iterations: &mut calc_max_iterations,
                        calc_max_change: &mut calc_max_change,
                        my_name: "Alice",
                        wheel_scroll_lines: 3,
                        has_wb_path: false,
                    };
                    actions = show_options_dialog(ctx, &mut octx);
                },
            );
            (out, actions)
        };

        let _ = run(Vec::new(), &mut prefs);
        let (out, _) = run(Vec::new(), &mut prefs);
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let find_btn = |label: &str| {
            let node = tree
                .nodes
                .iter()
                .map(|(_, n)| n)
                .find(|n| n.role() == Role::Button && n.label() == Some(label))
                .unwrap_or_else(|| panic!("missing options control `{label}`"));
            let b = node.bounds().expect("button should have bounds");
            (
                egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32),
                node.toggled(),
            )
        };

        for label in ["跟随系统", "浅色", "护眼豆沙绿", "深色夜间", "高对比度"] {
            let _ = find_btn(label);
        }
        for pct in ui_prefs::UI_SCALE_PRESETS {
            let (_, toggled) = find_btn(&format!("界面缩放 {pct}%"));
            assert_eq!(
                toggled,
                Some(if pct == 100 { Toggled::True } else { Toggled::False })
            );
        }

        // 点击「跟随系统」与「125%」应更新偏好并触发保存动作
        let (sys_pos, _) = find_btn("跟随系统");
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
        let (_, acts1) = run(click(sys_pos), &mut prefs);
        assert_eq!(prefs.theme, theme::AppTheme::System as u8);
        assert!(acts1.iter().any(|a| matches!(a, OptionsAction::SavePrefs)));

        let (out2, _) = run(Vec::new(), &mut prefs);
        let tree2 = out2.platform_output.accesskit_update.as_ref().unwrap();
        let scale_node = tree2
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.role() == Role::Button && n.label() == Some("界面缩放 125%"))
            .unwrap();
        let sb = scale_node.bounds().unwrap();
        let scale_pos = egui::pos2(((sb.x0 + sb.x1) * 0.5) as f32, ((sb.y0 + sb.y1) * 0.5) as f32);
        let (_, acts2) = run(click(scale_pos), &mut prefs);
        assert_eq!(prefs.ui_scale_pct, 125);
        assert!(acts2.iter().any(|a| matches!(a, OptionsAction::SavePrefs)));
    }

    #[test]
    fn options_formula_tab_toggles_iterative_calculation_and_requests_recalc() {
        let egui_ctx = egui::Context::default();
        let mut open = true;
        let mut tab = 2u8;
        let mut prefs = ui_prefs::UiPrefs::default();
        let mut autosave = false;
        let mut ec = ErrorCheckOptions::default();
        let mut manual = false;
        let mut wb_manual = false;
        let mut calc_iterate = false;
        let mut calc_max_iterations = 100u32;
        let mut calc_max_change = 0.001f64;
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0));
        let mut out = egui::FullOutput::default();
        for _ in 0..2 {
            out = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    let mut octx = OptionsCtx {
                        open: &mut open,
                        tab: &mut tab,
                        prefs: &mut prefs,
                        autosave: &mut autosave,
                        ec: &mut ec,
                        manual_calc: &mut manual,
                        wb_calc_manual: &mut wb_manual,
                        calc_iterate: &mut calc_iterate,
                        calc_max_iterations: &mut calc_max_iterations,
                        calc_max_change: &mut calc_max_change,
                        my_name: "Alice",
                        wheel_scroll_lines: 3,
                        has_wb_path: false,
                    };
                    let _ = show_options_dialog(ctx, &mut octx);
                },
            );
        }
        let texts = collect_painted_texts(&egui_ctx, &out).join("\n");
        assert!(texts.contains("启用迭代计算"), "{texts}");
        assert!(texts.contains("最多迭代次数"), "{texts}");
        assert!(texts.contains("最大误差"), "{texts}");

        let mut chk_pos = None;
        fn find_pos(shape: &egui::epaint::Shape, needle: &str, found: &mut Option<egui::Pos2>) {
            match shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == needle => {
                    *found = Some(t.pos + t.galley.size() * 0.5);
                }
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        find_pos(s, needle, found);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out.shapes {
            find_pos(&clipped.shape, "启用迭代计算", &mut chk_pos);
        }
        let pos = chk_pos.expect("missing 启用迭代计算 checkbox");
        let mut actions = Vec::new();
        for pressed in [true, false] {
            let _ = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ctx| {
                    let mut octx = OptionsCtx {
                        open: &mut open,
                        tab: &mut tab,
                        prefs: &mut prefs,
                        autosave: &mut autosave,
                        ec: &mut ec,
                        manual_calc: &mut manual,
                        wb_calc_manual: &mut wb_manual,
                        calc_iterate: &mut calc_iterate,
                        calc_max_iterations: &mut calc_max_iterations,
                        calc_max_change: &mut calc_max_change,
                        my_name: "Alice",
                        wheel_scroll_lines: 3,
                        has_wb_path: false,
                    };
                    actions.extend(show_options_dialog(ctx, &mut octx));
                },
            );
        }
        assert!(calc_iterate, "clicking 启用迭代计算 must enable calc_iterate");
        assert!(actions.iter().any(|a| matches!(a, OptionsAction::CalcSettingsChanged)));
        assert!(actions.iter().any(|a| matches!(a, OptionsAction::RecalcAll)));
    }

    #[test]
    fn options_general_tab_switches_interface_language_live() {
        use egui::accesskit::{Role, Toggled};

        i18n::set_current_lang(i18n::AppLang::ZhCn);
        let egui_ctx = egui::Context::default();
        egui_ctx.enable_accesskit();
        let mut prefs = ui_prefs::UiPrefs::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0));

        let run = |events: Vec<egui::Event>, prefs: &mut ui_prefs::UiPrefs| {
            let mut open = true;
            let mut tab = 0u8;
            let mut autosave = false;
            let mut ec = ErrorCheckOptions::default();
            let mut manual = false;
            let mut wb_manual = false;
            let mut calc_iterate = false;
            let mut calc_max_iterations = 100u32;
            let mut calc_max_change = 0.001f64;
            let mut actions = Vec::new();
            let out = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let mut octx = OptionsCtx {
                        open: &mut open,
                        tab: &mut tab,
                        prefs,
                        autosave: &mut autosave,
                        ec: &mut ec,
                        manual_calc: &mut manual,
                        wb_calc_manual: &mut wb_manual,
                        calc_iterate: &mut calc_iterate,
                        calc_max_iterations: &mut calc_max_iterations,
                        calc_max_change: &mut calc_max_change,
                        my_name: "Alice",
                        wheel_scroll_lines: 3,
                        has_wb_path: false,
                    };
                    actions = show_options_dialog(ctx, &mut octx);
                },
            );
            (out, actions)
        };

        let _ = run(Vec::new(), &mut prefs);
        let (out, _) = run(Vec::new(), &mut prefs);
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let find_btn = |label: &str| {
            let node = tree
                .nodes
                .iter()
                .map(|(_, n)| n)
                .find(|n| n.role() == Role::Button && n.label() == Some(label))
                .unwrap_or_else(|| panic!("missing language button `{label}`"));
            let b = node.bounds().expect("button should have bounds");
            (
                egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32),
                node.toggled(),
            )
        };
        assert_eq!(find_btn("界面语言 auto").1, Some(Toggled::True));
        let (en_pos, en_toggled) = find_btn("界面语言 en-US");
        assert_eq!(en_toggled, Some(Toggled::False));

        let click = vec![
            egui::Event::PointerMoved(en_pos),
            egui::Event::PointerButton {
                pos: en_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: en_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let (_, acts) = run(click, &mut prefs);
        assert_eq!(prefs.lang, i18n::AppLang::EnUs as u8);
        assert!(i18n::is_en());
        assert!(acts.iter().any(|a| matches!(a, OptionsAction::SavePrefs)));

        // Re-render in English and verify visible English copy immediately updates
        let (en_out, _) = run(Vec::new(), &mut prefs);
        let en_texts = collect_painted_texts(&egui_ctx, &en_out).join("\n");
        assert!(en_texts.contains("Interface Language"), "{en_texts}");
        assert!(en_texts.contains("Theme"), "{en_texts}");

        i18n::set_current_lang(i18n::AppLang::ZhCn);
    }

    #[test]
    fn options_general_tab_exposes_accent_swatches_density_paper_dark_and_compact_ribbon() {
        use egui::accesskit::{Role, Toggled};

        i18n::set_current_lang(i18n::AppLang::ZhCn);
        let egui_ctx = egui::Context::default();
        egui_ctx.enable_accesskit();
        let mut prefs = ui_prefs::UiPrefs::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 800.0));

        let run = |events: Vec<egui::Event>, prefs: &mut ui_prefs::UiPrefs, open: &mut bool| {
            let mut tab = 0u8;
            let mut autosave = false;
            let mut ec = ErrorCheckOptions::default();
            let mut manual = false;
            let mut wb_manual = false;
            let mut calc_iterate = false;
            let mut calc_max_iterations = 100u32;
            let mut calc_max_change = 0.001f64;
            let mut actions = Vec::new();
            let out = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let mut octx = OptionsCtx {
                        open,
                        tab: &mut tab,
                        prefs,
                        autosave: &mut autosave,
                        ec: &mut ec,
                        manual_calc: &mut manual,
                        wb_calc_manual: &mut wb_manual,
                        calc_iterate: &mut calc_iterate,
                        calc_max_iterations: &mut calc_max_iterations,
                        calc_max_change: &mut calc_max_change,
                        my_name: "Alice",
                        wheel_scroll_lines: 3,
                        has_wb_path: false,
                    };
                    actions = show_options_dialog(ctx, &mut octx);
                },
            );
            (out, actions)
        };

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

        let mut open = true;
        let _ = run(Vec::new(), &mut prefs, &mut open);
        let (out, _) = run(Vec::new(), &mut prefs, &mut open);
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let find_btn = |tree: &egui::accesskit::TreeUpdate, label: &str| {
            let node = tree
                .nodes
                .iter()
                .map(|(_, n)| n)
                .find(|n| n.role() == Role::Button && n.label() == Some(label))
                .unwrap_or_else(|| panic!("missing options button `{label}`"));
            let b = node.bounds().expect("button should have bounds");
            (
                egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32),
                node.toggled(),
            )
        };

        // 4 accent presets exist with Cobalt selected by default
        assert_eq!(find_btn(tree, "极光钴蓝").1, Some(Toggled::True));
        for lbl in ["极光青碧", "电光靛蓝", "冷翠玉绿"] {
            assert_eq!(find_btn(tree, lbl).1, Some(Toggled::False));
        }

        // Click Aurora Indigo accent
        let (indigo_pos, _) = find_btn(tree, "电光靛蓝");
        let (_, acts_accent) = run(click(indigo_pos), &mut prefs, &mut open);
        assert_eq!(prefs.accent, theme::AppAccent::Indigo as u8);
        assert!(acts_accent.iter().any(|a| matches!(a, OptionsAction::SavePrefs)));

        // Click Comfortable grid density ("画布行高密度 舒适")
        let (out2, _) = run(Vec::new(), &mut prefs, &mut open);
        let tree2 = out2.platform_output.accesskit_update.as_ref().unwrap();
        assert_eq!(find_btn(tree2, "画布行高密度 标准").1, Some(Toggled::True));
        let (comf_pos, _) = find_btn(tree2, "画布行高密度 舒适");
        let (_, acts_density) = run(click(comf_pos), &mut prefs, &mut open);
        assert_eq!(prefs.grid_density, 2);
        assert!(acts_density.iter().any(|a| matches!(a, OptionsAction::SavePrefs)));

        // Click checkboxes for paper_canvas_in_dark and compact_ribbon
        let (out3, _) = run(Vec::new(), &mut prefs, &mut open);
        let find_text_center = |out: &egui::FullOutput, needle: &str| -> egui::Pos2 {
            let mut found = None;
            fn walk(shape: &egui::epaint::Shape, needle: &str, found: &mut Option<egui::Pos2>) {
                match shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == needle => {
                        *found = Some(t.pos + t.galley.size() * 0.5);
                    }
                    egui::epaint::Shape::Vec(v) => {
                        for s in v {
                            walk(s, needle, found);
                        }
                    }
                    _ => {}
                }
            }
            for cs in &out.shapes {
                walk(&cs.shape, needle, &mut found);
            }
            found.unwrap_or_else(|| panic!("missing checkbox label `{needle}`"))
        };

        let paper_pos = find_text_center(&out3, "深色模式下保留亮色表格纸张");
        let (_, acts_paper) = run(click(paper_pos), &mut prefs, &mut open);
        assert!(prefs.paper_canvas_in_dark);
        assert!(acts_paper.iter().any(|a| matches!(a, OptionsAction::SavePrefs)));

        let compact_pos = find_text_center(&out3, "单行精简功能区");
        let (_, acts_compact) = run(click(compact_pos), &mut prefs, &mut open);
        assert!(prefs.compact_ribbon);
        assert!(acts_compact.iter().any(|a| matches!(a, OptionsAction::SavePrefs)));

        // Pressing Esc cleanly closes the Options dialog
        let _ = run(
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut prefs,
            &mut open,
        );
        assert!(!open, "Esc must close Options dialog");
    }

    #[test]
    fn options_general_tab_exposes_tabular_nums_and_mica_backdrop_toggles() {
        i18n::set_current_lang(i18n::AppLang::ZhCn);
        let egui_ctx = egui::Context::default();
        let mut prefs = ui_prefs::UiPrefs::default();
        assert!(prefs.tabular_nums);
        assert!(prefs.mica_backdrop);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 820.0));

        let run = |events: Vec<egui::Event>, prefs: &mut ui_prefs::UiPrefs| {
            let mut open = true;
            let mut tab = 0u8;
            let mut autosave = false;
            let mut ec = ErrorCheckOptions::default();
            let mut manual = false;
            let mut wb_manual = false;
            let mut calc_iterate = false;
            let mut calc_max_iterations = 100u32;
            let mut calc_max_change = 0.001f64;
            let mut actions = Vec::new();
            let out = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let mut octx = OptionsCtx {
                        open: &mut open,
                        tab: &mut tab,
                        prefs,
                        autosave: &mut autosave,
                        ec: &mut ec,
                        manual_calc: &mut manual,
                        wb_calc_manual: &mut wb_manual,
                        calc_iterate: &mut calc_iterate,
                        calc_max_iterations: &mut calc_max_iterations,
                        calc_max_change: &mut calc_max_change,
                        my_name: "Alice",
                        wheel_scroll_lines: 3,
                        has_wb_path: false,
                    };
                    actions = show_options_dialog(ctx, &mut octx);
                },
            );
            (out, actions)
        };

        let find_text_center = |out: &egui::FullOutput, needle: &str| -> egui::Pos2 {
            let mut found = None;
            fn walk(shape: &egui::epaint::Shape, needle: &str, found: &mut Option<egui::Pos2>) {
                match shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == needle => {
                        *found = Some(t.pos + t.galley.size() * 0.5);
                    }
                    egui::epaint::Shape::Vec(v) => {
                        for s in v {
                            walk(s, needle, found);
                        }
                    }
                    _ => {}
                }
            }
            for cs in &out.shapes {
                walk(&cs.shape, needle, &mut found);
            }
            found.unwrap_or_else(|| panic!("missing options checkbox `{needle}`"))
        };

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

        let _ = run(Vec::new(), &mut prefs);
        let (out, _) = run(Vec::new(), &mut prefs);
        let tnum_pos = find_text_center(&out, "等宽数字");
        let (_, acts_tnum) = run(click(tnum_pos), &mut prefs);
        assert!(!prefs.tabular_nums, "clicking 等宽数字 must toggle tabular_nums off");
        assert!(acts_tnum.iter().any(|a| matches!(a, OptionsAction::SavePrefs)));

        let (out2, _) = run(Vec::new(), &mut prefs);
        let mica_pos = find_text_center(&out2, "Win11 云母透明材质");
        let (_, acts_mica) = run(click(mica_pos), &mut prefs);
        assert!(!prefs.mica_backdrop, "clicking Win11 云母透明材质 must toggle mica_backdrop off");
        assert!(acts_mica.iter().any(|a| matches!(a, OptionsAction::SavePrefs)));

        // Verify English labels render cleanly too.
        i18n::set_current_lang(i18n::AppLang::EnUs);
        let (en_out, _) = run(Vec::new(), &mut prefs);
        let en_texts = collect_painted_texts(&egui_ctx, &en_out).join("\n");
        assert!(en_texts.contains("Tabular Numerals"), "{en_texts}");
        assert!(en_texts.contains("Win11 Mica Backdrop"), "{en_texts}");

        i18n::set_current_lang(i18n::AppLang::ZhCn);
    }

    #[test]
    fn iterative_options_keep_unedited_submicro_change_and_commit_a_smaller_delta() {
        use egui::{Event as E, Modifiers as M};
        use sheetcore::{Workbook, xlsx};
        let env = crate::test_env::TestEnv::new("m2-options-submicro");
        let pointer = |pos, pressed| E::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: M::NONE,
        };
        let key = |key, pressed, modifiers| E::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        for (case, initial, typed, want) in [
            ("blur", 1e-7, None, 1e-7),
            ("tiny", 1e-10, Some("0.0000000002"), 2e-10),
            ("normal", 0.001, Some("0.002"), 0.002),
        ] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut wb = Workbook::new_blank();
            wb.calc_iterate = true;
            wb.calc_max_iterations = 100;
            wb.calc_max_change = initial;
            let mut open = true;
            let mut tab = 2u8;
            let mut prefs = ui_prefs::UiPrefs::default();
            let mut autosave = false;
            let mut ec = ErrorCheckOptions::default();
            let mut manual = false;
            let mut actions = Vec::new();
            let mut t = 0.;
            let mut frame = |events: Vec<E>| {
                t += 0.05;
                let modifiers = match events.first() {
                    Some(E::Key { modifiers, .. }) => *modifiers,
                    _ => M::NONE,
                };
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(1024., 720.),
                        )),
                        time: Some(t),
                        events,
                        modifiers,
                        ..Default::default()
                    },
                    |ctx| {
                        let mut octx = OptionsCtx {
                            open: &mut open,
                            tab: &mut tab,
                            prefs: &mut prefs,
                            autosave: &mut autosave,
                            ec: &mut ec,
                            manual_calc: &mut manual,
                            wb_calc_manual: &mut wb.calc_manual,
                            calc_iterate: &mut wb.calc_iterate,
                            calc_max_iterations: &mut wb.calc_max_iterations,
                            calc_max_change: &mut wb.calc_max_change,
                            my_name: "Test",
                            wheel_scroll_lines: 3,
                            has_wb_path: false,
                        };
                        actions.extend(show_options_dialog(ctx, &mut octx));
                    },
                )
            };
            for _ in 0..4 {
                let _ = frame(vec![]);
            }
            fn right(shape: &egui::Shape) -> Option<egui::Pos2> {
                match shape {
                    egui::Shape::Text(t)
                        if matches!(t.galley.text(), "最大误差" | "Maximum Change") =>
                    {
                        Some(t.pos + egui::vec2(t.galley.size().x, t.galley.size().y / 2.))
                    }
                    egui::Shape::Vec(v) => v.iter().find_map(right),
                    _ => None,
                }
            }
            let out = frame(vec![]);
            let label = out
                .shapes
                .iter()
                .find_map(|s| right(&s.shape))
                .expect("visible Maximum Change label");
            let p = label + egui::vec2(28., 0.);
            let _ = frame(vec![E::PointerMoved(p)]);
            for down in [true, false] {
                let _ = frame(vec![pointer(p, down)]);
            }
            let _ = frame(vec![]);
            let edit_id = ctx
                .memory(|m| m.focused())
                .expect("maximum change text editor must have focus");
            if let Some(text) = typed {
                for down in [true, false] {
                    let _ = frame(vec![key(egui::Key::A, down, M::COMMAND | M::CTRL)]);
                }
                let _ = frame(vec![E::Text(text.into())]);
                for down in [true, false] {
                    let _ = frame(vec![key(egui::Key::Enter, down, M::NONE)]);
                }
            } else {
                let q = label - egui::vec2(12., 0.);
                let _ = frame(vec![E::PointerMoved(q)]);
                for down in [true, false] {
                    let _ = frame(vec![pointer(q, down)]);
                }
            }
            let _ = frame(vec![]);
            assert!(!ctx.memory(|m| m.has_focus(edit_id)));
            drop(frame);
            assert_eq!(wb.calc_max_change, want, "{case}");
            assert_eq!(wb.calc_max_iterations, 100);
            assert_eq!(
                actions
                    .iter()
                    .any(|a| matches!(a, OptionsAction::CalcSettingsChanged)),
                typed.is_some()
            );
            assert_eq!(
                actions
                    .iter()
                    .any(|a| matches!(a, OptionsAction::RecalcAll)),
                typed.is_some()
            );
            let path = env.path(&format!("max-change-{case}.xlsx"));
            xlsx::save_atomic(&path, &wb).unwrap();
            let read = xlsx::load(&path).unwrap();
            assert!(read.calc_iterate);
            assert_eq!(read.calc_max_change, want);
        }
    }
}

#[cfg(test)]
mod m5p2d_edits_1157;
