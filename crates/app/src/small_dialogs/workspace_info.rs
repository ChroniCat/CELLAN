//! 工作区与信息类弹窗（零 `SheetApp` 耦合）：
//! - QAT 撤销 / 重做历史列表弹窗 (`draw_undo_history_popup`)
//! - 账户与本机身份窗口 (`account_window`, `apply_display_name`)
//! - 关于软件窗口 (`about_window`)
//! - 使用帮助与快捷键指南窗口 (`help_window`)
//! - 并排比较只读视图窗格 / 独立窗口 / 文件选择 (`draw_compare_pane`, `show_compare_window`, `open_compare`)

use crate::app_state::{
    DeleteSheetConfirm, NameOnboardingDialog, RenderCacheState, StatusHistoryEntry, StatusLevel,
};
use crate::doc_session::{DocCollabState, DocCompareState, TabSlot};
use crate::{
    about_version_detail_text, about_version_pill_text, clean_user_name, net, session_lock, theme,
    ui_icons, ui_kit, ui_prefs, update,
};
use eframe::egui::{self, Align2, Color32, FontId, Key, Rect, Sense, Stroke, Vec2};
use sheetcore::model::Workbook;
use std::path::Path;

/// QAT 撤销 / 重做历史列表弹出窗。
///
/// 若用户点击了某条历史项，返回 `Some((redo, steps))` 供宿主调用 `apply_undo_steps`。
pub(crate) fn draw_undo_history_popup(
    ctx: &egui::Context,
    popup: &mut Option<(bool, egui::Pos2)>,
    undo: &sheetcore::undo::UndoStack,
) -> Option<(bool, usize)> {
    let Some((is_undo, pos)) = *popup else {
        return None;
    };
    let labels = if is_undo {
        undo.undo_labels(30)
    } else {
        undo.redo_labels(30)
    };
    if labels.is_empty() {
        *popup = None;
        return None;
    }
    let en = crate::i18n::is_en();
    let hover_id = egui::Id::new("undo_hist_hover");
    let mut pick: Option<usize> = None;
    let mut hover_idx: Option<usize> = None;
    let area = egui::Area::new(egui::Id::new("qat_undo_history"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                ui.set_width(if en { 230.0_f32 } else { 210.0_f32 });
                let pal = theme::palette();
                let cur_hover: Option<usize> = ui.data(|d| d.get_temp::<usize>(hover_id));
                ui.scope(|ui| {
                    let base_widgets = ui.visuals().widgets.clone();
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("undo_hist_scroll")
                        .max_height(260.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            for (idx, lbl) in labels.iter().enumerate() {
                                let (r, resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), 22.0),
                                    Sense::click(),
                                );
                                if resp.hovered() {
                                    hover_idx = Some(idx);
                                }
                                let highlighted = cur_hover.is_some_and(|h| idx <= h);
                                if highlighted {
                                    ui.painter().rect_filled(r, 3.0, pal.accent_tint);
                                }
                                ui.painter().text(
                                    egui::pos2(r.left() + 8.0, r.center().y),
                                    Align2::LEFT_CENTER,
                                    crate::i18n::tr_dyn(lbl),
                                    FontId::proportional(11.0),
                                    pal.text,
                                );
                                if resp.clicked() {
                                    pick = Some(idx + 1);
                                }
                            }
                        });
                });
                ui.data_mut(|d| match hover_idx {
                    Some(h) => d.insert_temp::<usize>(hover_id, h),
                    None => {
                        let _ = d.remove_temp::<usize>(hover_id);
                    }
                });
                if hover_idx != cur_hover {
                    ui.ctx().request_repaint();
                }
                ui.separator();
                let n = hover_idx.map(|h| h + 1).unwrap_or(1);
                let summary = if en {
                    let verb = if is_undo { "Undo" } else { "Redo" };
                    let unit = if n == 1 { "Action" } else { "Actions" };
                    format!("{verb} {n} {unit}")
                } else {
                    let verb = if is_undo { "撤销" } else { "重做" };
                    format!("{verb} {n} 项操作")
                };
                ui.label(
                    egui::RichText::new(summary)
                        .size(11.0)
                        .color(theme::palette().text_weak),
                );
            });
        });
    if let Some(steps) = pick {
        ctx.data_mut(|d| d.remove_temp::<usize>(hover_id));
        *popup = None;
        return Some((!is_undo, steps));
    }
    if ctx.input(|i| i.key_pressed(Key::Escape))
        || (ctx.input(|i| i.pointer.any_click())
            && ctx
                .input(|i| i.pointer.interact_pos())
                .is_some_and(|p| !area.response.rect.contains(p)))
    {
        ctx.data_mut(|d| d.remove_temp::<usize>(hover_id));
        *popup = None;
    }
    None
}

/// 窄上下文：`apply_display_name` 仅需接触用户身份、偏好、协作会话与停放标签心跳。
pub(crate) struct DisplayNameCtx<'a> {
    pub(crate) my_name: &'a mut String,
    pub(crate) prefs: &'a mut ui_prefs::UiPrefs,
    pub(crate) collab: &'a mut DocCollabState,
    pub(crate) net: Option<&'a net::Net>,
    pub(crate) wb_path: Option<&'a Path>,
    pub(crate) tabs: &'a mut [TabSlot],
    pub(crate) profile_msg: &'a mut String,
    pub(crate) status: &'a mut String,
}

/// 应用右上角账户窗口里的显示名。
///
/// 名字同时用于协作光标、编辑占用卡、修订记录和本机 UI；改名后立即广播给
/// 在线参与者，下一次启动从 ui.ini 恢复。空名字不覆盖当前值。
pub(crate) fn apply_display_name(ctx: &mut DisplayNameCtx<'_>, raw: &str) -> bool {
    let en = crate::i18n::is_en();
    let name = clean_user_name(raw);
    if name.is_empty() {
        *ctx.profile_msg = crate::i18n::pick("显示名称不能为空", "Display name cannot be empty").into();
        return false;
    }
    if name == *ctx.my_name {
        if ctx.prefs.user_name.trim().is_empty() || !ctx.prefs.name_onboarded {
            ctx.prefs.user_name = name.clone();
            ctx.prefs.name_onboarded = true;
            ctx.prefs.save();
        }
        ctx.profile_msg.clear();
        *ctx.status = crate::i18n::pick("显示名称未改变", "Display name unchanged").into();
        return true;
    }
    *ctx.my_name = name.clone();
    ctx.prefs.user_name = name.clone();
    ctx.prefs.name_onboarded = true;
    ctx.prefs.save();
    // 名字变了，下一帧必须重发光标，否则别人看到的还是旧名字。
    ctx.collab.last_cursor = None;
    if let Some(me) = ctx.collab.peer.as_ref().map(|p| p.site) {
        if let Some(e) = ctx.collab.peers_list.iter_mut().find(|e| e.0 == me) {
            e.1 = name.clone();
        }
    }
    let hosting = ctx.net.map(|n| n.hosting).unwrap_or(false);
    if let Some(net) = ctx.net {
        net.rename(&name);
    }
    // 宿主刷新占用卡，后加入的人从卡里读到的也是新名字（优先通知后台心跳线程，避免阻塞 UI 或与后台心跳竞态）。
    if hosting {
        if let Some(hb) = ctx.collab.host_heartbeat.as_ref() {
            hb.update_user_name(ctx.my_name.clone());
        } else if let (Some(path), Some(net)) = (ctx.wb_path, ctx.net) {
            let ips = session_lock::local_lan_ips();
            let addr = format!("{}:{}", ips[0], net.port);
            let hosts: Vec<String> = ips.iter().map(|ip| format!("{ip}:{}", net.port)).collect();
            let _ = session_lock::write_session_full(
                path,
                &addr,
                &hosts,
                ctx.my_name,
                &net.session_id,
                net.started_ms,
                &net.lock_secret,
                net.host_peer_count(),
            );
            session_lock::refresh_election(path, &net.session_id);
            ctx.collab.lock_beat = Some(std::time::Instant::now());
        }
    }
    for tab in ctx.tabs.iter_mut() {
        if let TabSlot::Parked(doc) = tab {
            if let Some(net) = &doc.core.net {
                doc.state.collab.last_cursor = None;
                if let Some(me) = doc.state.collab.peers_list.iter_mut().find(|p| p.0 == net.site) {
                    me.1 = name.clone();
                }
                net.rename(&name);
            }
            if let Some(hb) = doc.state.collab.host_heartbeat.as_ref() {
                hb.update_user_name(ctx.my_name.clone());
            }
        }
    }
    ctx.profile_msg.clear();
    *ctx.status = if en {
        format!("Display name changed to \"{name}\"")
    } else {
        format!("显示名称已改为「{name}」")
    };
    true
}

/// 右上角账户窗口：设置本机在协作/修订里显示的名字。
///
/// 若用户触发了保存（按钮或 Enter），返回 `Some(draft)` 供调用方执行 `apply_display_name`。
pub(crate) fn account_window(
    ctx: &egui::Context,
    my_name: &str,
    profile_open: &mut bool,
    profile_draft: &mut String,
    profile_msg: &str,
    about_open: &mut bool,
) -> Option<String> {
    if !*profile_open {
        return None;
    }
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut save = false;
    let mut about = false;
    let initial = my_name
        .chars()
        .next()
        .unwrap_or('U')
        .to_uppercase()
        .to_string();
    ui_kit::window(ctx, tr("账户与本机身份", "Account & Display Name"), 440.0)
        .open(&mut open)
        .show(ctx, |ui| {
            let pal = theme::palette();
            let card_w = ui.available_width();
            let (card_r, _) = ui.allocate_exact_size(Vec2::new(card_w, 58.0), Sense::hover());
            let p = ui.painter();
            p.rect(
                card_r,
                8.0,
                pal.card_bg,
                Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );
            let ac = egui::pos2(card_r.left() + 30.0, card_r.center().y);
            p.circle_filled(ac, 20.5, pal.accent_tint);
            p.circle_filled(ac, 17.5, pal.accent);
            p.text(
                ac,
                egui::Align2::CENTER_CENTER,
                &initial,
                ui_kit::ui_bold_in(ctx, 14.0),
                pal.on_accent(),
            );
            let name_clip = Rect::from_min_max(
                egui::pos2(card_r.left() + 60.0, card_r.top() + 8.0),
                egui::pos2(card_r.right() - 14.0, card_r.bottom() - 8.0),
            );
            let cur_disp = super::elide_middle(my_name, 30);
            p.with_clip_rect(name_clip.intersect(p.clip_rect())).text(
                egui::pos2(card_r.left() + 60.0, card_r.center().y),
                egui::Align2::LEFT_CENTER,
                &cur_disp,
                ui_kit::medium_in(ctx, 14.0),
                pal.text,
            );

            ui.add_space(8.0);
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("显示名称", "Display Name"));
                ui.add_space(6.0);
                let resp = ui_kit::text_input(
                    ui,
                    profile_draft,
                    tr("输入显示名称", "Enter display name"),
                );
                save = ui_kit::text_edit_enter_submitted(ui, &resp);
                ui_kit::autofocus(ui, &resp);
            });
            if !profile_msg.is_empty() {
                ui.add_space(8.0);
                ui_kit::state_banner(ui, ui_kit::StateKind::Error, profile_msg, "");
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                open = false;
            }
            ui_kit::footer_split(
                ui,
                |ui| {
                    let ab_txt = if en {
                        format!("About {} {}", update::APP_NAME, about_version_pill_text())
                    } else {
                        format!("关于 {} {}", update::APP_NAME, about_version_pill_text())
                    };
                    let ab_font = ui_kit::medium_in(ui.ctx(), 12.0);
                    let tw = ui
                        .painter()
                        .layout_no_wrap(ab_txt.clone(), ab_font.clone(), Color32::PLACEHOLDER)
                        .size()
                        .x;
                    let (ab_r, ab_resp) =
                        ui.allocate_exact_size(Vec2::new(tw + 38.0, 30.0), Sense::click());
                    if ab_resp.hovered() {
                        ui.painter().rect_filled(ab_r, 6.0, pal.hover);
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    ui_kit::draw_brand_logo(
                        ui.painter(),
                        Rect::from_center_size(
                            egui::pos2(ab_r.left() + 15.0, ab_r.center().y),
                            Vec2::splat(15.0),
                        ),
                    );
                    ui.painter().text(
                        egui::pos2(ab_r.left() + 29.0, ab_r.center().y),
                        egui::Align2::LEFT_CENTER,
                        ab_txt,
                        ab_font,
                        pal.text_weak,
                    );
                    if ab_resp.clicked() {
                        about = true;
                    }
                },
                |ui| {
                    // right_to_left: 先放「取消」（最右），再放「保存」（位于其左侧）=> [保存] [取消]
                    if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                        open = false;
                    }
                    if ui_kit::primary_button(ui, tr("保存", "Save")).clicked() {
                        save = true;
                    }
                },
            );
        });
    let save_draft = (open && !about && save).then(|| profile_draft.clone());
    if about {
        *profile_open = false;
        *about_open = true;
    }
    if !open {
        *profile_open = false;
    }
    save_draft
}

/// 纯矢量圆形错误图标（圆圈 + 居中 ×），在非纯色/色弱视角下与三角形警告及圆形信息图标清晰区分。
pub(crate) fn draw_status_error_vector(p: &egui::Painter, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height());
    if s < 6.0 {
        return;
    }
    let c = rect.center();
    let r = s * 0.41;
    let st = Stroke::new((s * 0.105).clamp(1.1, 1.6), color);
    p.circle_stroke(c, r, st);
    let d = s * 0.17;
    p.line_segment([egui::pos2(c.x - d, c.y - d), egui::pos2(c.x + d, c.y + d)], st);
    p.line_segment([egui::pos2(c.x + d, c.y - d), egui::pos2(c.x - d, c.y + d)], st);
}

/// 按状态栏消息级别绘制对应矢量图标。
pub(crate) fn draw_status_level_icon(
    p: &egui::Painter,
    rect: Rect,
    level: StatusLevel,
    color: Color32,
) {
    match level {
        StatusLevel::Error => draw_status_error_vector(p, rect, color),
        StatusLevel::Warn => ui_icons::draw_warn_vector(p, rect, color),
        StatusLevel::Info => ui_icons::draw_info_vector(p, rect, color),
    }
}

/// 状态栏「消息历史」弹窗的用户操作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StatusHistoryPopupAction {
    CopyAll,
    CopyOne(String),
    Clear,
}

/// 记录刚因外部点击而关闭消息历史弹窗的帧号，避免点击状态栏同一按钮立刻重新弹出。
pub(crate) fn status_history_closed_pass_id() -> egui::Id {
    egui::Id::new("status_history_closed_pass")
}

/// 记录刚打开消息历史弹窗的 pass 号，避免同 pass 内被触发打开的点击立刻判为外部点击关闭。
pub(crate) fn status_history_opened_pass_id() -> egui::Id {
    egui::Id::new("status_history_opened_pass")
}

/// 状态栏紧凑「消息历史」弹出面板（最新在前，支持单条复制、全部复制、清空）。
pub(crate) fn draw_status_history_popup(
    ctx: &egui::Context,
    open: &mut bool,
    anchor: Option<egui::Pos2>,
    entries: &std::collections::VecDeque<StatusHistoryEntry>,
) -> Option<StatusHistoryPopupAction> {
    if !*open {
        return None;
    }
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let screen = ctx.screen_rect();
    let popup_w = (if en { 420.0_f32 } else { 396.0_f32 }).min((screen.width() - 16.0).max(240.0));
    let raw_pos = anchor.unwrap_or_else(|| egui::pos2(screen.left() + 12.0, screen.bottom() - 28.0));
    let px = raw_pos
        .x
        .clamp(screen.left() + 8.0, (screen.right() - popup_w - 8.0).max(screen.left() + 8.0));
    let bottom_y = (raw_pos.y - 6.0).clamp(screen.top() + 80.0, screen.bottom() - 8.0);

    let mut action: Option<StatusHistoryPopupAction> = None;
    let mut close_now = false;

    let area = egui::Area::new(egui::Id::new("status_history_popup"))
        .order(egui::Order::Foreground)
        .pivot(egui::Align2::LEFT_BOTTOM)
        .fixed_pos(egui::pos2(px, bottom_y))
        .show(ctx, |ui| {
            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                ui.set_width(popup_w);
                let pal = theme::palette();
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(tr("消息历史", "Message History"))
                            .font(ui_kit::medium_in(ctx, 13.0))
                            .color(pal.text),
                    );
                    if !entries.is_empty() {
                        ui.label(
                            egui::RichText::new(if en {
                                format!("(Last {})", entries.len())
                            } else {
                                format!("（最近 {} 条）", entries.len())
                            })
                            .size(11.0)
                            .color(pal.text_weak),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::close_icon_button(ui, tr("关闭", "Close")).clicked() {
                            close_now = true;
                        }
                        if !entries.is_empty() {
                            if ui_kit::compact_danger_button(ui, tr("清空", "Clear"))
                                .on_hover_text(tr("清空全部历史消息", "Clear all message history"))
                                .clicked()
                            {
                                action = Some(StatusHistoryPopupAction::Clear);
                            }
                            if ui_kit::compact_button(ui, tr("复制全部", "Copy All"))
                                .on_hover_text(tr(
                                    "复制所有历史消息到剪贴板",
                                    "Copy all messages to clipboard",
                                ))
                                .clicked()
                            {
                                action = Some(StatusHistoryPopupAction::CopyAll);
                            }
                        }
                    });
                });
                ui.separator();
                if entries.is_empty() {
                    ui.add_space(10.0);
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            egui::RichText::new(tr("暂无状态消息记录", "No status messages yet"))
                                .size(12.0)
                                .color(pal.text_weak),
                        );
                    });
                    ui.add_space(10.0);
                } else {
                    ui.scope(|ui| {
                        let base_widgets = ui.visuals().widgets.clone();
                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("status_history_scroll")
                            .max_height(240.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.visuals_mut().widgets = base_widgets;
                                ui.spacing_mut().item_spacing.y = 6.0;
                                for (idx, entry) in entries.iter().rev().enumerate() {
                                    let (fg, bg) = match entry.level {
                                        StatusLevel::Error => (pal.err_fg, pal.err_bg),
                                        StatusLevel::Warn => (pal.warn_fg, pal.warn_bg),
                                        StatusLevel::Info => (pal.info_fg, pal.card_bg),
                                    };
                                    egui::Frame::NONE
                                        .fill(bg)
                                        .stroke(Stroke::new(
                                            1.0_f32,
                                            match entry.level {
                                                StatusLevel::Info => pal.card_border,
                                                StatusLevel::Warn => pal.warn_border(),
                                                StatusLevel::Error => pal.err_border(),
                                            },
                                        ))
                                        .corner_radius(egui::CornerRadius::same(6))
                                        .inner_margin(egui::Margin::symmetric(8, 6))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.horizontal(|ui| {
                                                let (ir, _) = ui.allocate_exact_size(
                                                    Vec2::splat(13.0),
                                                    Sense::hover(),
                                                );
                                                draw_status_level_icon(
                                                    ui.painter(),
                                                    ir,
                                                    entry.level,
                                                    fg,
                                                );
                                                let level_lbl = if en {
                                                    match entry.level {
                                                        StatusLevel::Info => "Info",
                                                        StatusLevel::Warn => "Warning",
                                                        StatusLevel::Error => "Error",
                                                    }
                                                } else {
                                                    entry.level.label()
                                                };
                                                ui.label(
                                                    egui::RichText::new(level_lbl)
                                                        .font(ui_kit::medium_in(ctx, 11.0))
                                                        .color(fg),
                                                );
                                                ui.label(
                                                    egui::RichText::new(&entry.timestamp)
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        let copy_id = egui::Id::new((
                                                            "status_hist_copy",
                                                            idx,
                                                        ));
                                                        if ui
                                                            .push_id(copy_id, |ui| {
                                                                ui_kit::compact_button(
                                                                    ui,
                                                                    tr("复制", "Copy"),
                                                                )
                                                            })
                                                            .inner
                                                            .clicked()
                                                        {
                                                            action = Some(
                                                                StatusHistoryPopupAction::CopyOne(
                                                                    crate::i18n::tr_status(&entry.text),
                                                                ),
                                                            );
                                                        }
                                                    },
                                                );
                                            });
                                            ui.add_space(2.0);
                                            let display_text = crate::i18n::tr_status(&entry.text);
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&display_text)
                                                        .size(12.0)
                                                        .color(pal.text),
                                                )
                                                .wrap(),
                                            );
                                        });
                                }
                            });
                    });
                }
            });
        });

    let cur_pass = ctx.cumulative_pass_nr();
    let opened_this_pass = ctx
        .data(|d| d.get_temp::<u64>(status_history_opened_pass_id()))
        .is_some_and(|p| p == cur_pass);
    let (escape_pressed, outside_click) = ctx.input(|i| {
        let outside = !opened_this_pass
            && i.pointer.any_click()
            && i.pointer
                .interact_pos()
                .is_some_and(|p| !area.response.rect.contains(p));
        (i.key_pressed(Key::Escape), outside)
    });
    if close_now || escape_pressed || outside_click {
        *open = false;
        if outside_click {
            ctx.data_mut(|d| {
                d.insert_temp(status_history_closed_pass_id(), cur_pass);
            });
        }
        ctx.request_repaint();
    }
    action
}

/// 合并丢内容确认弹窗的用户选择。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MergeConfirmChoice {
    ConfirmDiscard,
    JoinText,
    Cancel,
}

/// 合并单元格丢内容确认模态弹窗。
pub(crate) fn merge_confirm_window(
    ctx: &egui::Context,
    kind: crate::MergeKind,
    anchor_display: &str,
    loss: usize,
) -> Option<MergeConfirmChoice> {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut choice: Option<MergeConfirmChoice> = None;
    let across = kind == crate::MergeKind::Across;
    let join_only = kind == crate::MergeKind::JoinText;
    let title = if join_only {
        tr("确认拼接显示文本", "Confirm Join Displayed Text")
    } else if across {
        tr("确认跨越合并", "Confirm Merge Across")
    } else {
        tr("确认合并单元格", "Confirm Merge Cells")
    };
    let width = if across {
        if en { 460.0_f32 } else { 440.0_f32 }
    } else if en {
        520.0_f32
    } else {
        476.0_f32
    };
    ui_kit::window(ctx, title, width)
        .open(&mut open)
        .show(ctx, |ui| {
            let pal = theme::palette();
            egui::Frame::NONE
                .fill(pal.warn_bg)
                .stroke(Stroke::new(1.0_f32, pal.warn_border()))
                .corner_radius(egui::CornerRadius::same(crate::tokens::surface::PILL_R))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_top(|ui| {
                        let (ir, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        ui_icons::draw_warn_vector(ui.painter(), ir, pal.warn_fg);
                        ui.vertical(|ui| {
                            let lead = if join_only {
                                tr(
                                    "所有单元格的显示文本将以空格分隔，合并到左上角。",
                                    "Displayed text from all cells will be joined with spaces into the upper-left cell.",
                                )
                                .to_string()
                            } else if across {
                                if en {
                                    let cells = if loss == 1 { "cell" } else { "cells" };
                                    format!(
                                        "Merge Across keeps only the leftmost cell in each row. Values in {loss} other non-empty {cells} will be cleared."
                                    )
                                } else {
                                    format!(
                                        "跨越合并每行仅保留最左侧单元格的内容，其余 {loss} 个非空单元格的内容将被清除。"
                                    )
                                }
                            } else if en {
                                let cells = if loss == 1 { "cell" } else { "cells" };
                                format!(
                                    "Merging cells keeps only the upper-left value and discards values in {loss} other non-empty {cells}."
                                )
                            } else {
                                format!(
                                    "合并单元格仅保留左上角单元格的内容，其余 {loss} 个非空单元格的内容将被清除。"
                                )
                            };
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(lead)
                                        .font(ui_kit::medium_in(ctx, 13.0))
                                        .color(pal.text),
                                )
                                .wrap(),
                            );
                        });
                    });
                });
            ui.add_space(8.0);
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let shown = super::elide_middle(anchor_display, 36);
                    let keep_lbl = if join_only {
                        if en {
                            format!("Current upper-left display: \"{shown}\"")
                        } else {
                            format!("当前左上角显示：「{shown}」")
                        }
                    } else if across {
                        if en {
                            format!("Leftmost value kept in first row: \"{shown}\"")
                        } else {
                            format!("首行最左侧保留内容：「{shown}」")
                        }
                    } else if en {
                        format!("Upper-left value to keep: \"{shown}\"")
                    } else {
                        format!("将保留的左上角内容：「{shown}」")
                    };
                    ui.add(
                        egui::Label::new(egui::RichText::new(keep_lbl).size(12.0).color(pal.text))
                            .wrap(),
                    )
                    .on_hover_text(anchor_display);
                    ui.add_space(3.0);
                    ui.label(
                        egui::RichText::new(if join_only {
                            if en {
                                let cells = if loss == 1 { "cell" } else { "cells" };
                                format!("{loss} additional non-empty {cells} will be joined")
                            } else {
                                format!("左上角以外参与拼接的非空单元格共 {loss} 个")
                            }
                        } else if en {
                            let cells = if loss == 1 { "cell" } else { "cells" };
                            format!("Non-empty {cells} to be cleared: {loss}")
                        } else {
                            format!("将被清除的非空单元格：{loss} 个")
                        })
                        .size(12.0)
                        .color(pal.warn_fg),
                    );
                });
            ui.add_space(6.0);
            if !across {
                ui.label(
                    egui::RichText::new(tr(
                        "拼接只保留当前显示的文本和精度。公式将不再计算，数值和带格式的文本也会转为静态文本。",
                        "Joining preserves only the currently displayed text and precision. Formulas will no longer calculate, and numbers or formatted values become static text.",
                    ))
                    .color(pal.warn_fg),
                );
            }
            ui.label(
                egui::RichText::new(tr(
                    "批注保留在原单元格。合并后可使用 Ctrl+Z 撤销。",
                    "Comments remain in their original cells. Press Ctrl+Z to undo after merging.",
                ))
                .size(11.0)
                .color(pal.text_weak),
            );
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                choice = Some(MergeConfirmChoice::Cancel);
            }
            ui_kit::footer(ui, |ui| {
                // right_to_left：最右「取消」，左侧「拼接显示文本并合并」，最左「确认合并（清除其余内容）」
                if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                    choice = Some(MergeConfirmChoice::Cancel);
                }
                if !across {
                    let join_lbl = tr("拼接显示文本并合并", "Join Text & Merge");
                    let join_clicked = if join_only {
                        ui_kit::primary_button(ui, join_lbl).clicked()
                    } else {
                        ui_kit::secondary_button(ui, join_lbl).clicked()
                    };
                    if join_clicked {
                        choice = Some(MergeConfirmChoice::JoinText);
                    }
                }
                if !join_only
                    && ui_kit::primary_button(
                        ui,
                        tr("确认合并（清除其余内容）", "Merge (Discard Others)"),
                    )
                    .clicked()
                {
                    choice = Some(MergeConfirmChoice::ConfirmDiscard);
                }
            });
        });
    if !open && choice.is_none() {
        choice = Some(MergeConfirmChoice::Cancel);
    }
    choice
}

/// 删除非空工作表确认弹窗的用户选择。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeleteSheetConfirmChoice {
    ConfirmDelete,
    Cancel,
}

/// 非空工作表删除确认模态弹窗。
pub(crate) fn delete_sheet_confirm_window(
    ctx: &egui::Context,
    dlg: &DeleteSheetConfirm,
) -> Option<DeleteSheetConfirmChoice> {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut choice: Option<DeleteSheetConfirmChoice> = None;
    let title = if en {
        format!("Delete Sheet \"{}\"?", dlg.sheet_name)
    } else {
        format!("确认删除工作表「{}」？", dlg.sheet_name)
    };
    ui_kit::window(ctx, &title, 436.0)
        .open(&mut open)
        .show(ctx, |ui| {
            let pal = theme::palette();
            egui::Frame::NONE
                .fill(pal.err_bg)
                .stroke(Stroke::new(1.0_f32, pal.err_border()))
                .corner_radius(egui::CornerRadius::same(7))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_top(|ui| {
                        let (ir, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        ui_icons::draw_warn_vector(ui.painter(), ir, pal.err_fg);
                        ui.vertical(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(if en {
                                        format!("Delete worksheet \"{}\"?", dlg.sheet_name)
                                    } else {
                                        format!("确认删除工作表「{}」？", dlg.sheet_name)
                                    })
                                    .font(ui_kit::medium_in(ctx, 13.0))
                                    .color(pal.text),
                                )
                                .wrap(),
                            );
                            let summary = if en {
                                let mut parts = Vec::new();
                                if dlg.has_cells {
                                    parts.push("cell data".to_string());
                                }
                                if dlg.chart_count > 0 {
                                    let u = if dlg.chart_count == 1 { "chart" } else { "charts" };
                                    parts.push(format!("{} {u}", dlg.chart_count));
                                }
                                if dlg.pivot_count > 0 {
                                    let u = if dlg.pivot_count == 1 {
                                        "PivotTable"
                                    } else {
                                        "PivotTables"
                                    };
                                    parts.push(format!("{} {u}", dlg.pivot_count));
                                }
                                if dlg.comment_count > 0 {
                                    let u = if dlg.comment_count == 1 {
                                        "comment"
                                    } else {
                                        "comments"
                                    };
                                    parts.push(format!("{} {u}", dlg.comment_count));
                                }
                                if dlg.image_count > 0 {
                                    let u = if dlg.image_count == 1 { "image" } else { "images" };
                                    parts.push(format!("{} {u}", dlg.image_count));
                                }
                                if dlg.textbox_count > 0 {
                                    let u = if dlg.textbox_count == 1 {
                                        "text box"
                                    } else {
                                        "text boxes"
                                    };
                                    parts.push(format!("{} {u}", dlg.textbox_count));
                                }
                                parts.join(", ")
                            } else {
                                dlg.content_summary()
                            };
                            if !summary.is_empty() {
                                ui.add_space(3.0);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(if en {
                                            format!("This sheet contains: {summary}.")
                                        } else {
                                            format!("该工作表包含：{summary}。")
                                        })
                                        .size(12.0)
                                        .color(pal.err_fg),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                    });
                });
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(tr(
                        "删除后引用此工作表的公式将显示 #REF!。单机模式下支持按 Ctrl+Z 撤销恢复。",
                        "Formulas referencing this sheet will show #REF!. Press Ctrl+Z to undo in single-user mode.",
                    ))
                    .size(12.0)
                    .color(pal.text_weak),
                )
                .wrap(),
            );
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                choice = Some(DeleteSheetConfirmChoice::Cancel);
            }
            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                    choice = Some(DeleteSheetConfirmChoice::Cancel);
                }
                if ui_kit::danger_button(ui, tr("确认删除", "Delete Sheet"), true).clicked()
                    && choice.is_none()
                {
                    choice = Some(DeleteSheetConfirmChoice::ConfirmDelete);
                }
            });
        });
    if !open {
        choice = Some(DeleteSheetConfirmChoice::Cancel);
    }
    choice
}

pub(crate) fn embed_confirm_window(ctx: &egui::Context, target: &str) -> Option<bool> {
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut confirmed = None;
    ui_kit::window(ctx, tr("嵌入单元格", "Embed Picture"), 420.0)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(tr(
                "嵌入图片将覆盖此单元格的原有内容。",
                "Embedding this picture replaces the cell's contents.",
            ));
            ui.add(egui::Label::new(target).wrap());
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                confirmed = Some(false);
            }
            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                    confirmed = Some(false);
                }
                if ui_kit::danger_button(ui, tr("覆盖", "Replace"), true).clicked()
                    && confirmed.is_none()
                {
                    confirmed = Some(true);
                }
            });
        });
    if open { confirmed } else { Some(false) }
}

/// 首次「设置协作显示名」引导弹窗的用户选择。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NameOnboardingChoice {
    SaveAndContinue(String),
    UseDefault,
    Cancel,
}

/// 首次协作或批注前的「设置协作显示名」引导模态弹窗。
pub(crate) fn name_onboarding_window(
    ctx: &egui::Context,
    current_default: &str,
    dlg: &mut NameOnboardingDialog,
) -> Option<NameOnboardingChoice> {
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut choice: Option<NameOnboardingChoice> = None;
    ui_kit::window(ctx, tr("设置协作显示名", "Set Display Name"), 436.0)
        .open(&mut open)
        .show(ctx, |ui| {
            let pal = theme::palette();
            ui.add(
                egui::Label::new(
                    egui::RichText::new(tr(
                        "在协作会话与单元格批注中，同事会看到你的显示名。建议设为真实姓名或常用昵称，随时可在右上角账户或共享面板修改。",
                        "Colleagues will see your display name in live collaboration and cell comments. Use your real name or preferred nickname — you can change it anytime from Account or Share.",
                    ))
                    .size(12.0)
                    .color(pal.text_weak),
                )
                .wrap(),
            );
            ui.add_space(8.0);
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(tr("当前默认名：", "Current default:"))
                            .size(12.0)
                            .color(pal.text_weak),
                    );
                    let disp = super::elide_middle(current_default, 32);
                    ui.label(
                        egui::RichText::new(disp)
                            .font(ui_kit::medium_in(ctx, 12.0))
                            .color(pal.text),
                    )
                    .on_hover_text(current_default);
                });
            });
            ui.add_space(8.0);
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("你的显示名", "Your Display Name"));
                ui.add_space(6.0);
                let resp = ui_kit::text_input(
                    ui,
                    &mut dlg.draft,
                    tr(
                        "输入姓名或昵称（例如：王敏、李明）",
                        "Enter your name or nickname (e.g., Alex, Jordan)",
                    ),
                );
                if resp.changed() {
                    dlg.error.clear();
                }
                if ui_kit::text_edit_enter_submitted(ui, &resp) {
                    choice = Some(NameOnboardingChoice::SaveAndContinue(dlg.draft.clone()));
                }
                ui_kit::autofocus(ui, &resp);
            });
            if !dlg.error.is_empty() {
                ui.add_space(8.0);
                ui_kit::state_banner(ui, ui_kit::StateKind::Error, &dlg.error, "");
            }
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                choice = Some(NameOnboardingChoice::Cancel);
            }
            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(ui, tr("暂用默认名", "Use Default")).clicked() {
                    choice = Some(NameOnboardingChoice::UseDefault);
                }
                if ui_kit::primary_button(ui, tr("保存并继续", "Save & Continue")).clicked() {
                    choice = Some(NameOnboardingChoice::SaveAndContinue(dlg.draft.clone()));
                }
            });
        });
    if !open {
        choice = Some(NameOnboardingChoice::Cancel);
    }
    choice
}

/// 关于软件对话框。
pub(crate) fn about_window(ctx: &egui::Context, about_open: &mut bool) {
    if !*about_open {
        return;
    }
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut close = false;
    let title = if en {
        format!("About {}", update::APP_NAME)
    } else {
        format!("关于 {}", update::APP_NAME)
    };
    ui_kit::window(ctx, &title, if en { 560.0_f32 } else { 536.0_f32 })
        .open(&mut open)
        .show(ctx, |ui| {
            let pal = theme::palette();
            let w = ui.available_width();
            let (hero, _) = ui.allocate_exact_size(Vec2::new(w, 64.0), Sense::hover());
            let p = ui.painter();
            p.rect(
                hero,
                8.0,
                pal.card_bg,
                Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );
            ui_kit::draw_brand_logo(
                p,
                Rect::from_center_size(
                    egui::pos2(hero.left() + 34.0, hero.center().y),
                    Vec2::splat(36.0),
                ),
            );
            let title_font = ui_kit::ui_bold_in(ctx, 20.0);
            let name_w = p
                .layout_no_wrap(
                    update::APP_NAME.to_string(),
                    title_font.clone(),
                    Color32::PLACEHOLDER,
                )
                .size()
                .x;
            p.text(
                egui::pos2(hero.left() + 66.0, hero.center().y - 10.0),
                egui::Align2::LEFT_CENTER,
                update::APP_NAME,
                title_font,
                pal.text,
            );
            let pill_font = ui_kit::medium_in(ctx, 11.0);
            let pill_text = about_version_pill_text();
            let pill_w = (p
                .layout_no_wrap(pill_text.clone(), pill_font.clone(), Color32::PLACEHOLDER)
                .size()
                .x
                + 18.0)
                .max(50.0);
            let vpill = Rect::from_min_size(
                egui::pos2(hero.left() + 66.0 + name_w + 10.0, hero.center().y - 20.0),
                Vec2::new(pill_w, 20.0),
            );
            p.rect(
                vpill,
                10.0,
                pal.info_bg,
                Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );
            p.text(
                vpill.center(),
                egui::Align2::CENTER_CENTER,
                pill_text,
                pill_font.clone(),
                pal.info_fg,
            );
            let subtitle = if en {
                about_version_detail_text().replace("版本 ", "Version ")
            } else {
                about_version_detail_text()
            };
            {
                let popup = ui.id().with("about_build_revision");
                let badge = ui.interact(vpill, popup.with("badge"), Sense::click());
                ui_kit::a11y_name(&badge, tr("显示构建信息", "Show build information"), true, None);
                ui_kit::focus_ring(ui, &badge, vpill, 10.0);
                if badge.clicked() {
                    ui.memory_mut(|m| m.toggle_popup(popup));
                }
                if ui.memory(|m| m.is_popup_open(popup)) {
                    let pop_pos = egui::pos2(vpill.left(), vpill.bottom() + 4.0);
                    let area = egui::Area::new(popup.with("area"))
                        .order(egui::Order::Tooltip)
                        .fixed_pos(pop_pos)
                        .show(ui.ctx(), |ui| {
                            ui_kit::popup_frame(ui.style())
                                .inner_margin(egui::Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(&subtitle)
                                            .size(11.0)
                                            .color(pal.text),
                                    );
                                });
                        });
                    let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    let outside = ui.input(|i| i.pointer.any_pressed())
                        && ui.input(|i| {
                            i.pointer.interact_pos().is_some_and(|p| {
                                !vpill.contains(p) && !area.response.rect.contains(p)
                            })
                        });
                    if esc || outside {
                        ui.memory_mut(|m| m.close_popup());
                    }
                } else {
                    badge.on_hover_text(&subtitle);
                }
            }

            ui.painter().text(
                egui::pos2(hero.left() + 66.0, hero.center().y + 13.0),
                egui::Align2::LEFT_CENTER,
                subtitle,
                FontId::proportional(11.0),
                pal.text_weak,
            );

            ui.add_space(8.0);
            let (sec_r, _) = ui.allocate_exact_size(Vec2::new(w, 18.0), Sense::hover());
            ui_kit::paint_medium(
                ui.painter(),
                egui::pos2(sec_r.left(), sec_r.center().y),
                egui::Align2::LEFT_CENTER,
                tr("常用快捷键", "Keyboard Shortcuts"),
                12.0,
                pal.text,
            );
            ui.add_space(4.0);
            #[derive(Clone, Copy)]
            enum ShortcutSpec<'a> {
                Single(&'a str),
                Pair(&'a str, &'a str),
                KeyPlusText(&'a str, &'a str),
            }
            let pairs = [
                (tr("保存 / 另存为", "Save / Save As"), ShortcutSpec::Pair("Ctrl+S", "F12")),
                (tr("复制 / 粘贴", "Copy / Paste"), ShortcutSpec::Pair("Ctrl+C", "Ctrl+V")),
                (tr("撤销 / 重做", "Undo / Redo"), ShortcutSpec::Pair("Ctrl+Z", "Ctrl+Y")),
                (tr("加粗 / 斜体", "Bold / Italic"), ShortcutSpec::Pair("Ctrl+B", "Ctrl+I")),
                (tr("单元格格式", "Format Cells"), ShortcutSpec::Single("Ctrl+1")),
                (tr("查找与替换", "Find & Replace"), ShortcutSpec::Single("Ctrl+F")),
                (tr("功能区提示", "Ribbon KeyTips"), ShortcutSpec::Single("Alt")),
                (
                    tr("视图缩放", "Zoom"),
                    ShortcutSpec::KeyPlusText("Ctrl", tr("+ 滚轮", "+ Wheel")),
                ),
            ];
            let cols = if w >= 440.0 { 2 } else { 1 };
            let row_count = pairs.len().div_ceil(cols);
            let row_h = 30.0;
            let pad_x = 12.0;
            let pad_y = 6.0;
            let grid_h = row_count as f32 * row_h + pad_y * 2.0;
            let (box_r, _) = ui.allocate_exact_size(Vec2::new(w, grid_h), Sense::hover());
            let rp = ui.painter();
            rp.rect(
                box_r,
                8.0,
                pal.surface_subtle(),
                Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );
            let inner_w = (box_r.width() - pad_x * 2.0).max(120.0);
            let col_gap = if cols == 2 { 24.0 } else { 0.0 };
            let col_w = (inner_w - col_gap * (cols - 1) as f32) / cols as f32;
            let key_col_w = 114.0_f32.min(col_w * 0.56);
            if cols == 2 {
                let mid_x = box_r.left() + pad_x + col_w + col_gap * 0.5;
                rp.line_segment(
                    [
                        egui::pos2(mid_x, box_r.top() + pad_y + 4.0),
                        egui::pos2(mid_x, box_r.bottom() - pad_y - 4.0),
                    ],
                    Stroke::new(1.0_f32, pal.chrome_separator()),
                );
            }
            let cap_width = |label: &str| -> f32 {
                (rp.layout_no_wrap(label.to_string(), FontId::monospace(11.0), Color32::PLACEHOLDER)
                    .size()
                    .x
                    + 12.0)
                    .max(28.0)
            };
            for (ri, row_pair) in pairs.chunks(cols).enumerate() {
                let row_top = box_r.top() + pad_y + ri as f32 * row_h;
                if ri > 0 {
                    rp.line_segment(
                        [
                            egui::pos2(box_r.left() + pad_x, row_top),
                            egui::pos2(box_r.right() - pad_x, row_top),
                        ],
                        Stroke::new(1.0_f32, pal.chrome_separator()),
                    );
                }
                for (ci, (desc, spec)) in row_pair.iter().enumerate() {
                    let cell = Rect::from_min_size(
                        egui::pos2(box_r.left() + pad_x + ci as f32 * (col_w + col_gap), row_top),
                        Vec2::new(col_w, row_h),
                    );
                    rp.text(
                        egui::pos2(cell.left(), cell.center().y),
                        egui::Align2::LEFT_CENTER,
                        *desc,
                        FontId::proportional(12.0),
                        pal.text,
                    );
                    // 键帽列定宽左齐，确保多行快捷键左边缘齐整；双快捷键拆成独立键帽，非键盘动作不套键帽壳
                    let mut x = cell.right() - key_col_w;
                    let cy = cell.center().y;
                    match *spec {
                        ShortcutSpec::Single(k) => {
                            let kw = cap_width(k).min(key_col_w);
                            let kb = Rect::from_min_size(egui::pos2(x, cy - 10.0), Vec2::new(kw, 20.0));
                            ui_kit::paint_keycap(rp, kb, k, pal, false);
                        }
                        ShortcutSpec::Pair(k1, k2) => {
                            let w1 = cap_width(k1);
                            let w2 = cap_width(k2);
                            let kb1 = Rect::from_min_size(egui::pos2(x, cy - 10.0), Vec2::new(w1, 20.0));
                            ui_kit::paint_keycap(rp, kb1, k1, pal, false);
                            x += w1;
                            rp.text(
                                egui::pos2(x + 5.0, cy),
                                egui::Align2::CENTER_CENTER,
                                "/",
                                FontId::proportional(11.0),
                                pal.text_weak,
                            );
                            x += 10.0;
                            let kb2 = Rect::from_min_size(
                                egui::pos2(x, cy - 10.0),
                                Vec2::new(w2.min((cell.right() - x).max(24.0)), 20.0),
                            );
                            ui_kit::paint_keycap(rp, kb2, k2, pal, false);
                        }
                        ShortcutSpec::KeyPlusText(k, suffix) => {
                            let w1 = cap_width(k);
                            let kb = Rect::from_min_size(egui::pos2(x, cy - 10.0), Vec2::new(w1, 20.0));
                            ui_kit::paint_keycap(rp, kb, k, pal, false);
                            rp.text(
                                egui::pos2(x + w1 + 5.0, cy),
                                egui::Align2::LEFT_CENTER,
                                suffix,
                                FontId::proportional(11.0),
                                pal.text_weak,
                            );
                        }
                    }
                }
            }
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(tr(
                    "内嵌字体遵循 SIL OFL 1.1；第三方开源组件许可详见随包 THIRD_PARTY_NOTICES.txt。",
                    "Embedded fonts are licensed under SIL OFL 1.1. See THIRD_PARTY_NOTICES.txt for third-party open-source notices.",
                ))
                .size(11.0)
                .color(pal.text_weak),
            );
            if ui.input(|i| i.key_pressed(egui::Key::Escape) || i.key_pressed(egui::Key::Enter)) {
                close = true;
            }
            if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                close = true;
            }
        });
    if !open || close {
        *about_open = false;
    }
}

/// 使用帮助与快捷键指南窗口（独立于「关于」对话框）。
pub(crate) fn help_window(ctx: &egui::Context, help_open: &mut bool, about_open: &mut bool) {
    if !*help_open {
        return;
    }
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut close = false;
    let mut open_about = false;
    let title = if en {
        format!("{} Help & Keyboard Shortcuts", update::APP_NAME)
    } else {
        format!("{} 使用帮助与快捷键", update::APP_NAME)
    };
    ui_kit::window(ctx, &title, if en { 620.0_f32 } else { 580.0_f32 })
        .open(&mut open)
        .show(ctx, |ui| {
            let pal = theme::palette();
            let sections: &[(&str, &[(&str, &str)])] = if en {
                &[
                    (
                        "Editing & Entry",
                        &[
                            ("Edit active cell / toggle Enter and Edit modes", "F2"),
                            ("New / Edit comment", "Shift+F2"),
                            ("Fill all selected cells with current entry", "Ctrl+Enter"),
                            ("Enter legacy array formula (CSE)", "Ctrl+Shift+Enter"),
                            ("Insert line break in cell", "Alt+Enter"),
                            ("Pick from drop-down list in column", "Alt+↓"),
                            ("Fill Down / Fill Right (incl. single cell)", "Ctrl+D / Ctrl+R"),
                            ("Repeat last action", "F4 / Ctrl+Y"),
                        ],
                    ),
                    (
                        "Formatting, Rows & Columns",
                        &[
                            ("Bold / Italic / Underline / Strikethrough", "Ctrl+B / I / U / 5"),
                            ("Currency / Percent / Date / General format", "Ctrl+Shift+4 / 5 / 3 / ~"),
                            ("Insert / Delete cells, rows, or columns", "Ctrl+Shift+= / Ctrl+-"),
                            ("Hide rows / Hide columns", "Ctrl+9 / Ctrl+0"),
                            ("Group / Ungroup rows or columns", "Shift+Alt+→ / ←"),
                        ],
                    ),
                    (
                        "Formulas, Navigation & Collaboration",
                        &[
                            ("Go To Special / Select visible cells only", "Ctrl+G (F5) / Alt+;"),
                            ("Select precedents / Select dependents", "Ctrl+[ / Ctrl+]"),
                            ("Group multiple worksheets for editing", "Ctrl+Click / Shift+Click tab"),
                            ("AutoSave & Theme settings", "File → Options"),
                        ],
                    ),
                ]
            } else {
                &[
                    (
                        "编辑与录入",
                        &[
                            ("编辑单元格 / 切换输入与编辑模式", "F2"),
                            ("新建 / 编辑批注", "Shift+F2"),
                            ("填满当前所有选中区域", "Ctrl+Enter"),
                            ("登记旧式数组公式 (CSE)", "Ctrl+Shift+Enter"),
                            ("单元格内换行", "Alt+Enter"),
                            ("列出本列已有值", "Alt+↓"),
                            ("向下 / 向右填充（支持单格）", "Ctrl+D / Ctrl+R"),
                            ("重复上一步操作", "F4 / Ctrl+Y"),
                        ],
                    ),
                    (
                        "格式与行列操作",
                        &[
                            ("加粗 / 斜体 / 下划线 / 删除线", "Ctrl+B / I / U / 5"),
                            ("货币 / 百分比 / 日期 / 常规格式", "Ctrl+Shift+4 / 5 / 3 / ~"),
                            ("插入 / 删除单元格或行列", "Ctrl+Shift+= / Ctrl+-"),
                            ("隐藏行 / 隐藏列", "Ctrl+9 / Ctrl+0"),
                            ("创建组 / 取消组合", "Shift+Alt+→ / ←"),
                        ],
                    ),
                    (
                        "公式、定位与协作",
                        &[
                            ("定位条件 / 仅选可见单元格", "Ctrl+G (F5) / Alt+;"),
                            ("跳转到引用单元格 / 被引用单元格", "Ctrl+[ / Ctrl+]"),
                            ("成组编辑多张工作表", "Ctrl+点击 / Shift+点击表标签"),
                            ("自动保存与主题设置", "文件 → 选项"),
                        ],
                    ),
                ]
            };
            ui.scope(|ui| {
                let base_widgets = ui.visuals().widgets.clone();
                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("help_shortcuts_scroll")
                    .max_height(390.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.visuals_mut().widgets = base_widgets;
                        for (sec_idx, (title, items)) in sections.iter().enumerate() {
                            if sec_idx > 0 {
                                ui.add_space(8.0);
                            }
                            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui_kit::dialog_section_title(ui, *title);
                                ui.add_space(4.0);
                                let w = ui.available_width();
                                for (desc, key) in *items {
                                    let (rr, _) =
                                        ui.allocate_exact_size(Vec2::new(w, 25.0), Sense::hover());
                                    let rp = ui.painter();
                                    rp.text(
                                        egui::pos2(rr.left() + 4.0, rr.center().y),
                                        Align2::LEFT_CENTER,
                                        *desc,
                                        FontId::proportional(12.0),
                                        pal.text,
                                    );
                                    let kf = FontId::monospace(11.0);
                                    let kw = (rp
                                        .layout_no_wrap(
                                            (*key).to_string(),
                                            kf,
                                            Color32::PLACEHOLDER,
                                        )
                                        .size()
                                        .x
                                        + 16.0)
                                        .max(64.0);
                                    let kb = Rect::from_min_size(
                                        egui::pos2(rr.right() - kw - 4.0, rr.center().y - 10.0),
                                        Vec2::new(kw, 20.0),
                                    );
                                    ui_kit::paint_keycap(rp, kb, key, pal, false);
                                }
                            });
                        }
                    });
            });
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                close = true;
            }
            ui_kit::footer_split(
                ui,
                |ui| {
                    let about_lbl = if en {
                        format!("About {}", update::APP_NAME)
                    } else {
                        "关于本软件".to_string()
                    };
                    if ui_kit::secondary_button(ui, &about_lbl).clicked() {
                        open_about = true;
                    }
                },
                |ui| {
                    if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                        close = true;
                    }
                },
            );
        });
    if !open || close || open_about {
        *help_open = false;
    }
    if open_about {
        *about_open = true;
    }
}

/// 窄上下文：并排比较视图窗格与独立窗口需要交换工作簿与 CF 缓存，但不接触完整应用。
pub(crate) struct CompareWindowCtx<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) sheet_idx: &'a mut usize,
    pub(crate) scroll: &'a mut Vec2,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) compare: &'a mut DocCompareState,
    pub(crate) caches: &'a mut RenderCacheState,
    pub(crate) status: &'a mut String,
}

pub(crate) trait CompareWindowHost {
    fn compare_ctx_mut(&mut self) -> CompareWindowCtx<'_>;
    fn draw_comparison_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context);
}

/// 把比较工作簿临时换进状态里画一帧，再换回来（主/副窗格各自持久化 cf_stats、cf_cache 与 Rules，不再每帧清空）。
pub(crate) fn draw_compare_pane<H: CompareWindowHost>(
    host: &mut H,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
) {
    let swapped = {
        let c = host.compare_ctx_mut();
        let Some(mut cmp) = c.compare.compare.take() else {
            return;
        };
        if cmp.0.sheets.get(cmp.1).is_none_or(|sh| sh.is_hidden()) {
            let Some(active) = cmp.0.visible_active_sheet() else {
                c.compare.compare = Some(cmp);
                return;
            };
            cmp.1 = active;
            cmp.2 = Vec2::ZERO;
            c.compare.interaction = None;
        }
        let (cmp_sheet, cmp_scroll) = (cmp.1, cmp.2);
        std::mem::swap(c.wb, cmp.0.as_mut());
        let saved_sheet = *c.sheet_idx;
        let saved_scroll = *c.scroll;
        let saved_sel = *c.sel;
        let saved_sel_end = *c.sel_end;
        let mut cmp_cf_gen = c.caches.normal_page_breaks.compare_cf_gen;
        let mut cmp_cf_stats = std::mem::take(&mut c.caches.normal_page_breaks.compare_cf_stats);
        let mut cmp_cf_cache = c.caches.normal_page_breaks.compare_cf_cache.take();
        let mut cmp_cf_inputs: Box<crate::grid_render_cache::Rules> = c
            .caches
            .normal_page_breaks
            .compare_cf_inputs
            .take()
            .unwrap_or_default();
        std::mem::swap(&mut c.caches.cf_stats_gen, &mut cmp_cf_gen);
        std::mem::swap(&mut c.caches.cf_stats, &mut cmp_cf_stats);
        std::mem::swap(&mut c.caches.cf_cache, &mut cmp_cf_cache);
        std::mem::swap(&mut c.caches.cf_inputs, &mut *cmp_cf_inputs);
        *c.sheet_idx = cmp_sheet;
        *c.scroll = cmp_scroll;
        *c.sel = (0, 0);
        *c.sel_end = (0, 0);
        if c.compare.compare_sync {
            c.scroll.y = saved_scroll.y;
        }
        (
            cmp,
            saved_sheet,
            saved_scroll,
            saved_sel,
            saved_sel_end,
            cmp_cf_gen,
            cmp_cf_stats,
            cmp_cf_cache,
            cmp_cf_inputs,
        )
    };
    let (
        mut cmp,
        saved_sheet,
        saved_scroll,
        saved_sel,
        saved_sel_end,
        mut cmp_cf_gen,
        mut cmp_cf_stats,
        mut cmp_cf_cache,
        mut cmp_cf_inputs,
    ) = swapped;

    host.draw_comparison_grid(ui, ctx);

    let c = host.compare_ctx_mut();
    let used_scroll = *c.scroll;
    std::mem::swap(c.wb, cmp.0.as_mut());
    cmp.2 = used_scroll;
    *c.sheet_idx = saved_sheet;
    *c.scroll = saved_scroll;
    *c.sel = saved_sel;
    *c.sel_end = saved_sel_end;
    std::mem::swap(&mut c.caches.cf_stats_gen, &mut cmp_cf_gen);
    std::mem::swap(&mut c.caches.cf_stats, &mut cmp_cf_stats);
    std::mem::swap(&mut c.caches.cf_cache, &mut cmp_cf_cache);
    std::mem::swap(&mut c.caches.cf_inputs, &mut *cmp_cf_inputs);
    c.caches.normal_page_breaks.compare_cf_gen = cmp_cf_gen;
    c.caches.normal_page_breaks.compare_cf_stats = cmp_cf_stats;
    c.caches.normal_page_breaks.compare_cf_cache = cmp_cf_cache;
    c.caches.normal_page_breaks.compare_cf_inputs = Some(cmp_cf_inputs);
    c.compare.compare = Some(cmp);
}

/// 独立窗口里的比较视图。
pub(crate) fn show_compare_window<H: CompareWindowHost>(host: &mut H, ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let title = {
        let c = host.compare_ctx_mut();
        if c.compare.compare.is_none() || !c.compare.compare_window {
            return;
        }
        let doc_title = c
            .compare
            .compare
            .as_ref()
            .map(|cmp| cmp.0.title())
            .unwrap_or_default();
        if en {
            format!("Compare - {doc_title}")
        } else {
            format!("比较 - {doc_title}")
        }
    };
    let vp = egui::ViewportId::from_hash_of("sheet_compare");
    let builder = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size([1000.0, 720.0])
        .with_min_inner_size([420.0, 300.0]);
    let mut closed = false;
    if std::env::var("SC_DUMP").is_ok() {
        eprintln!("[win] 打开独立比较窗口");
    }
    ctx.show_viewport_immediate(vp, builder, |ctx, _class| {
        egui::TopBottomPanel::top("cmp_bar").show(ctx, |ui| {
            let c = host.compare_ctx_mut();
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(tr("只读视图", "Read-Only View")).small());
                if let Some(cmp) = c.compare.compare.as_mut()
                    && cmp.0.sheets.len() > 1
                {
                    let mut pick = cmp.1;
                    let sheets = &cmp.0.sheets;
                    let cur_name = sheets.get(pick).filter(|s| !s.is_hidden()).map_or("", |s| s.name.as_str());
                    ui_kit::combo_box_custom(ui, "cmp_sheet", cur_name, 160.0, |ui, close| {
                        for (i, sh) in sheets.iter().enumerate().filter(|(_, s)| !s.is_hidden()) {
                            if ui_kit::combo_option_row(ui, &sh.name, pick == i, 140.0).clicked() {
                                pick = i;
                                *close = true;
                            }
                        }
                    });
                    if cmp.1 != pick {
                        cmp.1 = pick;
                        cmp.2 = Vec2::ZERO;
                        c.compare.interaction = None;
                    }
                }
                let mut sync = c.compare.compare_sync;
                if ui
                    .checkbox(&mut sync, tr("同步纵向滚动", "Synchronous Vertical Scrolling"))
                    .changed()
                {
                    c.compare.compare_sync = sync;
                }
            });
        });
        egui::CentralPanel::default().show(ctx, |ui| {
            draw_compare_pane(host, ui, ctx);
        });
        if ctx.input(|i| i.viewport().close_requested()) {
            closed = true;
        }
    });
    if closed {
        close_compare(host);
    }
}

pub(crate) fn close_compare<H: CompareWindowHost>(host: &mut H) {
    let c = host.compare_ctx_mut();
    c.compare.compare_window = false;
    c.compare.loading = None;
    if let Some((old_wb, _, _)) = c.compare.compare.take() {
        crate::recalc_sched::drop_large_workbook_and_collect(*old_wb);
    }
    c.compare.interaction = None;
    c.caches.normal_page_breaks.reset_compare_cache();
    *c.status = crate::i18n::pick("已关闭比较窗口", "Compare window closed").into();
}

/// 选一个文件放到右半边并排比较。
pub(crate) fn open_compare(
    compare: &mut DocCompareState,
    status: &mut String,
    asker: crate::file_password::Asker,
    wake: Option<egui::Context>,
) {
    let tr = crate::i18n::pick;
    let picked = crate::native_dialog::FileDialog::new()
        .add_filter(tr("Excel 文件", "Excel Files"), &["xlsx", "xlsm", "xls"])
        .set_title(tr(
            "选择要并排比较的文件",
            "Select File to Compare Side by Side",
        ))
        .pick_file();
    if let Some(path) = picked {
        start_compare_load(compare, status, path, asker, wake);
    }
}

/// 在后台读取比较文件；大文件或网络盘文件不能占住界面线程。
pub(crate) fn start_compare_load(
    compare: &mut DocCompareState,
    status: &mut String,
    path: std::path::PathBuf,
    asker: crate::file_password::Asker,
    wake: Option<egui::Context>,
) {
    let (tx, result) = std::sync::mpsc::channel();
    let source = path.clone();
    crate::bg_gate::spawn_named("cellan-compare-load", move || {
        let ask = |path: &std::path::Path, wrong| asker.ask(path, wrong);
        let loaded = sheetcore::other_book::load_workbook(&source, &ask)
            .and_then(|(book, diag)| {
                let cached = crate::open_formulas::diag_allows_cached_open(&diag);
                sheetcore::formula::deps::SnapshotReads::comparison(book, diag, cached)
            })
            .map(Box::new)
            .map_err(|e| e.to_string());
        let _ = tx.send(loaded);
        if let Some(ctx) = wake {
            ctx.request_repaint();
        }
    });
    *status = if crate::i18n::is_en() {
        format!("Opening file to compare: {}", path.display())
    } else {
        format!("正在打开比较文件：{}", path.display())
    };
    compare.loading = Some(crate::doc_session::CompareLoad { path, result });
}

/// 接收后台读取结果。随文档保存，读取期间切到其他标签也不会错放到别的工作簿。
pub(crate) fn poll_compare_load(
    compare: &mut DocCompareState,
    caches: &mut RenderCacheState,
    status: &mut String,
) {
    let en = crate::i18n::is_en();
    let Some(load) = compare.loading.as_ref() else { return };
    let loaded = match load.result.try_recv() {
        Err(std::sync::mpsc::TryRecvError::Empty) => return,
        Ok(loaded) => loaded,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            Err(crate::i18n::pick("读取文件时出错", "The file could not be read").to_owned())
        }
    };
    let Some(load) = compare.loading.take() else { return };
    match loaded {
        Ok(wb) => {
            let n = wb.sheets.len();
            let Some(active) = wb.visible_active_sheet() else {
                *status = crate::i18n::pick(
                    "比较文件没有可见工作表，保留原视图。",
                    "The comparison file has no visible worksheets. The previous view is unchanged.",
                ).into();
                crate::recalc_sched::drop_large_workbook_and_collect(*wb);
                return;
            };
            if let Some((old_wb, _, _)) = compare.compare.replace((wb, active, Vec2::ZERO)) {
                crate::recalc_sched::drop_large_workbook_and_collect(*old_wb);
            }
            compare.interaction = None;
            caches.normal_page_breaks.reset_compare_cache();
            *status = if en {
                let unit = if n == 1 { "sheet" } else { "sheets" };
                format!(
                    "Comparing side by side: {} ({n} {unit}, read-only)",
                    load.path.display()
                )
            } else {
                format!("并排比较：{}（{n} 张表，只读）", load.path.display())
            };
        }
        Err(e) => {
            *status = if en {
                format!("Open failed: {e}")
            } else {
                format!("打开失败：{e}")
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn about_and_help_windows_close_on_escape_without_sheet_app() {
        let ctx = egui::Context::default();
        let mut about_open = true;
        let mut help_open = true;

        let mut esc = egui::RawInput::default();
        esc.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(esc.clone(), |ctx| {
            about_window(ctx, &mut about_open);
        });
        assert!(!about_open, "about_window should close on Escape");

        let _ = ctx.run(esc, |ctx| {
            help_window(ctx, &mut help_open, &mut about_open);
        });
        assert!(!help_open, "help_window should close on Escape");
        assert!(!about_open);
    }

    #[test]
    fn undo_history_popup_closes_when_stack_empty_or_escape() {
        let ctx = egui::Context::default();
        let undo = sheetcore::undo::UndoStack::default();
        let mut popup = Some((true, egui::pos2(10.0, 20.0)));
        let mut picked = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            picked = draw_undo_history_popup(ctx, &mut popup, &undo);
        });
        assert!(picked.is_none());
        assert!(popup.is_none(), "empty undo stack should auto-dismiss popup");
    }

    #[test]
    fn apply_display_name_rejects_blank_and_updates_name() {
        let _env = TestEnv::new("ws_info_display_name");
        let mut my_name = "旧名字".to_string();
        let mut prefs = ui_prefs::UiPrefs::default();
        let mut collab = DocCollabState::new_blank();
        let mut tabs = Vec::new();
        let mut profile_msg = String::new();
        let mut status = String::new();
        {
            let mut dctx = DisplayNameCtx {
                my_name: &mut my_name,
                prefs: &mut prefs,
                collab: &mut collab,
                net: None,
                wb_path: None,
                tabs: &mut tabs,
                profile_msg: &mut profile_msg,
                status: &mut status,
            };
            assert!(!apply_display_name(&mut dctx, "  \n\t "));
            assert!(!dctx.profile_msg.is_empty());
            assert!(apply_display_name(&mut dctx, "  张三\n "));
        }
        assert_eq!(my_name, "张三");
        assert_eq!(prefs.user_name, "张三");
        assert!(profile_msg.is_empty());
        assert!(status.contains("张三"));
    }

    #[test]
    fn account_window_renders_headless_and_closes_on_escape() {
        let ctx = egui::Context::default();
        let mut profile_open = true;
        let mut draft = "测试用户".to_string();
        let mut about_open = false;
        let mut esc = egui::RawInput::default();
        esc.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut saved = None;
        let _ = ctx.run(esc, |ctx| {
            saved = account_window(
                ctx,
                "测试用户",
                &mut profile_open,
                &mut draft,
                "",
                &mut about_open,
            );
        });
        assert!(saved.is_none());
        assert!(!profile_open);
    }

    #[test]
    fn status_classifier_visibility_and_history_popup_work() {
        use crate::app_state::{
            STATUS_HISTORY_CAP, StatusLevel, classify_status_message, status_message_visibility,
        };
        use std::collections::VecDeque;

        assert_eq!(classify_status_message("保存失败：磁盘已满"), StatusLevel::Error);
        assert_eq!(classify_status_message("解析错误"), StatusLevel::Error);
        assert_eq!(classify_status_message("无法连接主持人"), StatusLevel::Error);
        assert_eq!(classify_status_message("合并冲突"), StatusLevel::Error);

        assert_eq!(classify_status_message("协作期间不能撤销或重做整表结构"), StatusLevel::Warn);
        assert_eq!(classify_status_message("找不到来源表 销售"), StatusLevel::Warn);
        assert_eq!(classify_status_message("协作连接中断，重连后再插入图表"), StatusLevel::Warn);
        assert_eq!(classify_status_message("警告：超出上限"), StatusLevel::Warn);
        assert_eq!(classify_status_message("李四：插入 1 行（本地撤销记录已清空）"), StatusLevel::Warn);
        assert_eq!(classify_status_message("当前版本暂不支持此功能"), StatusLevel::Warn);
        assert_eq!(classify_status_message("已合并选区"), StatusLevel::Info);

        // Error is sticky
        assert_eq!(status_message_visibility(StatusLevel::Error, 9999.0, true), (true, 1.0, None));
        // Warn lasts 12s with fade during final 1s (11..12s)
        let (vis_w0, a_w0, rem_w0) = status_message_visibility(StatusLevel::Warn, 5.0, true);
        assert!(vis_w0 && (a_w0 - 1.0).abs() < 1e-4 && rem_w0.is_some());
        let (vis_wf, a_wf, _) = status_message_visibility(StatusLevel::Warn, 11.5, true);
        assert!(vis_wf && (a_wf - 0.5).abs() < 0.05);
        assert_eq!(status_message_visibility(StatusLevel::Warn, 12.0, true).0, false);
        // Info lasts 8s with fade during final 1s (7..8s)
        let (vis_i0, a_i0, _) = status_message_visibility(StatusLevel::Info, 3.0, true);
        assert!(vis_i0 && (a_i0 - 1.0).abs() < 1e-4);
        let (vis_if, a_if, _) = status_message_visibility(StatusLevel::Info, 7.5, true);
        assert!(vis_if && (a_if - 0.5).abs() < 0.05);
        assert_eq!(status_message_visibility(StatusLevel::Info, 8.0, true).0, false);

        // History ring buffer popup renders cleanly and closes on Escape
        let mut entries = VecDeque::new();
        for i in 0..(STATUS_HISTORY_CAP + 5) {
            if entries.len() >= STATUS_HISTORY_CAP {
                entries.pop_front();
            }
            entries.push_back(StatusHistoryEntry {
                level: if i % 3 == 0 {
                    StatusLevel::Error
                } else if i % 3 == 1 {
                    StatusLevel::Warn
                } else {
                    StatusLevel::Info
                },
                text: format!("消息 #{i}"),
                timestamp: "12:00:00".into(),
            });
        }
        assert_eq!(entries.len(), STATUS_HISTORY_CAP);
        let ctx = egui::Context::default();
        let mut open = true;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0))),
                ..Default::default()
            },
            |ctx| {
                let act = draw_status_history_popup(
                    ctx,
                    &mut open,
                    Some(egui::pos2(40.0, 740.0)),
                    &entries,
                );
                assert!(act.is_none());
            },
        );
        assert!(open);
        let mut esc = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0))),
            ..Default::default()
        };
        esc.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(esc, |ctx| {
            let _ = draw_status_history_popup(ctx, &mut open, None, &entries);
        });
        assert!(!open);
    }

    #[test]
    fn status_history_popup_closes_on_outside_click_without_deadlock() {
        let mut entries = std::collections::VecDeque::new();
        entries.push_back(StatusHistoryEntry {
            level: StatusLevel::Info,
            text: "已打开，已复用公式缓存".into(),
            timestamp: "23:00:29".into(),
        });

        let screen = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0));
        let outside_pos = egui::pos2(900.0, 120.0);
        let ctx = egui::Context::default();
        let mut open = true;

        // Frame 1: initial paint establishes popup rect near bottom-left.
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                let _ = draw_status_history_popup(
                    ctx,
                    &mut open,
                    Some(egui::pos2(40.0, 740.0)),
                    &entries,
                );
            },
        );
        assert!(open);

        // Frame 2: pointer down outside popup (not yet a click).
        let mut down = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(0.1),
            ..Default::default()
        };
        down.events.push(egui::Event::PointerMoved(outside_pos));
        down.events.push(egui::Event::PointerButton {
            pos: outside_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(down, |ctx| {
            let _ = draw_status_history_popup(
                ctx,
                &mut open,
                Some(egui::pos2(40.0, 740.0)),
                &entries,
            );
        });
        assert!(open);

        // Frame 3: pointer release outside popup triggers `outside_click`.
        // Previously deadlocked by calling `ctx.cumulative_pass_nr()` inside `ctx.data_mut`.
        let mut up = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(0.15),
            ..Default::default()
        };
        up.events.push(egui::Event::PointerButton {
            pos: outside_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut observed_pass = None;
        let mut closed_pass = None;
        let _ = ctx.run(up, |ctx| {
            observed_pass = Some(ctx.cumulative_pass_nr());
            let _ = draw_status_history_popup(
                ctx,
                &mut open,
                Some(egui::pos2(40.0, 740.0)),
                &entries,
            );
            closed_pass = ctx.data(|d| d.get_temp::<u64>(status_history_closed_pass_id()));
        });
        assert!(!open, "outside click should close status history popup");
        assert_eq!(
            closed_pass, observed_pass,
            "closing pass number must be recorded so same-pass toggle button does not reopen it"
        );

        // Same-pass open guard: if marked opened on the current pass, an outside click must not
        // dismiss it immediately.
        let mut reopened = true;
        let mut down2 = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(0.3),
            ..Default::default()
        };
        down2.events.push(egui::Event::PointerMoved(outside_pos));
        down2.events.push(egui::Event::PointerButton {
            pos: outside_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(down2, |ctx| {
            let _ = draw_status_history_popup(
                ctx,
                &mut reopened,
                Some(egui::pos2(40.0, 740.0)),
                &entries,
            );
        });
        let mut up2 = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(0.35),
            ..Default::default()
        };
        up2.events.push(egui::Event::PointerButton {
            pos: outside_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(up2, |ctx| {
            let cur_pass = ctx.cumulative_pass_nr();
            ctx.data_mut(|d| {
                d.insert_temp(status_history_opened_pass_id(), cur_pass);
            });
            let _ = draw_status_history_popup(
                ctx,
                &mut reopened,
                Some(egui::pos2(40.0, 740.0)),
                &entries,
            );
        });
        assert!(
            reopened,
            "popup marked opened on the current pass must ignore same-pass outside clicks"
        );
    }

    #[test]
    fn safety_confirm_and_onboarding_windows_render_and_cancel_on_escape() {
        let ctx = egui::Context::default();
        let mut esc = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0))),
            ..Default::default()
        };
        esc.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });

        let mut merge_choice = None;
        let _ = ctx.run(esc.clone(), |ctx| {
            merge_choice = merge_confirm_window(ctx, crate::MergeKind::Standard, "销售额", 3);
        });
        assert_eq!(merge_choice, Some(MergeConfirmChoice::Cancel));

        let del_info = DeleteSheetConfirm {
            wb_epoch: 1,
            sheet_idx: 1,
            sheet_identity: 42,
            sheet_name: "预算表".into(),
            has_cells: true,
            chart_count: 1,
            pivot_count: 0,
            comment_count: 2,
            image_count: 0,
            textbox_count: 0,
        };
        assert!(del_info.is_non_empty());
        assert!(del_info.content_summary().contains("单元格数据"));
        assert!(del_info.content_summary().contains("1 个图表"));
        let mut del_choice = None;
        let _ = ctx.run(esc.clone(), |ctx| {
            del_choice = delete_sheet_confirm_window(ctx, &del_info);
        });
        assert_eq!(del_choice, Some(DeleteSheetConfirmChoice::Cancel));

        let mut ob_dlg = NameOnboardingDialog {
            draft: String::new(),
            error: String::new(),
            pending: crate::app_state::NameOnboardingAction::StartHost { open_members: false },
        };
        let mut ob_choice = None;
        let _ = ctx.run(esc, |ctx| {
            ob_choice = name_onboarding_window(ctx, "Administrator@WORKPC", &mut ob_dlg);
        });
        assert_eq!(ob_choice, Some(NameOnboardingChoice::Cancel));
    }

    #[test]
    fn about_window_renders_without_rollback_controls() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0))),
            ..Default::default()
        };
        let mut about_open = true;
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(raw.clone(), |ctx| {
                about_window(ctx, &mut about_open);
            }));
        }
        let mut texts = Vec::new();
        for cs in &out.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains(update::APP_NAME), "{joined}");
        assert!(!joined.contains("回滚到上一版本"), "{joined}");
        assert!(!joined.contains("版本回滚备份"), "{joined}");
        assert!(!joined.contains("Roll Back"), "{joined}");
    }

    #[test]
    fn about_window_splits_paired_keycaps_and_keeps_version_contract() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0))),
            ..Default::default()
        };
        let mut about_open = true;
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(raw.clone(), |ctx| {
                about_window(ctx, &mut about_open);
            }));
        }
        let mut texts = Vec::new();
        for cs in &out.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        // Release admission version contract preserved
        assert!(texts.iter().any(|t| t == &about_version_pill_text()), "{texts:?}");
        assert!(texts.iter().any(|t| t == &about_version_detail_text()), "{texts:?}");
        // Paired shortcuts split into individual keycaps and mouse wheel kept outside keycap
        assert!(texts.iter().any(|t| t == "Ctrl+Z"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Ctrl+Y"), "{texts:?}");
        assert!(!texts.iter().any(|t| t == "Ctrl+Z / Ctrl+Y"), "paired shortcuts must be split into separate keycaps");
        assert!(texts.iter().any(|t| t == "Ctrl"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "+ 滚轮"), "{texts:?}");
        assert!(!texts.iter().any(|t| t == "Ctrl+滚轮"), "mouse wheel action should not be wrapped inside one keycap");
    }
}

#[cfg(test)]
mod m5p2d_sync;
