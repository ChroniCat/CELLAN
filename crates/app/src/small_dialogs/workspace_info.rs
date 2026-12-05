//! 工作区与信息类弹窗（零 `SheetApp` 耦合）：
//! - QAT 撤销 / 重做历史列表弹窗 (`draw_undo_history_popup`)
//! - 账户与本机身份窗口 (`account_window`, `apply_display_name`)
//! - 关于软件窗口 (`about_window`)
//! - 使用帮助与快捷键指南窗口 (`help_window`)
//! - 并排比较只读视图窗格 / 独立窗口 / 文件选择 (`draw_compare_pane`, `show_compare_window`, `open_compare`)

use crate::app_state::RenderCacheState;
use crate::doc_session::{DocCollabState, DocCompareState, TabSlot};
use crate::{
    about_version_detail_text, about_version_pill_text, clean_user_name, net, session_lock, theme,
    ui_kit, ui_prefs, update,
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
    let mut pick: Option<usize> = None;
    let mut hover_idx: Option<usize> = None;
    let area = egui::Area::new(egui::Id::new("qat_undo_history"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                ui.set_width(210.0);
                let pal = theme::palette();
                let cur_hover: Option<usize> =
                    ui.data(|d| d.get_temp(egui::Id::new("undo_hist_hover")));
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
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
                                lbl,
                                FontId::proportional(11.0),
                                pal.text,
                            );
                            if resp.clicked() {
                                pick = Some(idx + 1);
                            }
                        }
                    });
                ui.data_mut(|d| d.insert_temp(egui::Id::new("undo_hist_hover"), hover_idx));
                ui.separator();
                let n = hover_idx.map(|h| h + 1).unwrap_or(1);
                let verb = if is_undo { "撤销" } else { "重做" };
                ui.label(
                    egui::RichText::new(format!("{verb} {n} 项操作"))
                        .size(11.0)
                        .color(theme::palette().text_weak),
                );
            });
        });
    if let Some(steps) = pick {
        *popup = None;
        return Some((!is_undo, steps));
    }
    if ctx.input(|i| i.key_pressed(Key::Escape))
        || (ctx.input(|i| i.pointer.any_click())
            && ctx
                .input(|i| i.pointer.interact_pos())
                .is_some_and(|p| !area.response.rect.contains(p)))
    {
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
    let name = clean_user_name(raw);
    if name.is_empty() {
        *ctx.profile_msg = "显示名称不能为空".into();
        return false;
    }
    if name == *ctx.my_name {
        ctx.profile_msg.clear();
        *ctx.status = "显示名称未改变".into();
        return true;
    }
    *ctx.my_name = name.clone();
    ctx.prefs.user_name = name.clone();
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
            if let Some(hb) = doc.state.collab.host_heartbeat.as_ref() {
                hb.update_user_name(ctx.my_name.clone());
            }
        }
    }
    ctx.profile_msg.clear();
    *ctx.status = format!("显示名称已改为「{name}」");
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
    let mut open = true;
    let mut save = false;
    let mut about = false;
    let initial = my_name
        .chars()
        .next()
        .unwrap_or('U')
        .to_uppercase()
        .to_string();
    ui_kit::window(ctx, "账户与本机身份", 440.0)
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
            p.circle_filled(ac, 17.5, ui_kit::BRAND_NAVY);
            p.text(
                ac,
                egui::Align2::CENTER_CENTER,
                &initial,
                ui_kit::ui_bold_in(ctx, 14.0),
                Color32::WHITE,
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

            ui.add_space(6.0);
            let (lbl_r, _) = ui.allocate_exact_size(Vec2::new(card_w, 18.0), Sense::hover());
            ui_kit::paint_medium(
                ui.painter(),
                egui::pos2(lbl_r.left(), lbl_r.center().y),
                egui::Align2::LEFT_CENTER,
                "显示名称",
                12.0,
                pal.text,
            );
            let resp = ui_kit::text_input(ui, profile_draft, "输入显示名称");
            ui_kit::autofocus(ui, &resp);
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                save = true;
            }
            if !profile_msg.is_empty() {
                ui.colored_label(pal.err_fg, profile_msg);
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                open = false;
            }
            ui_kit::footer_split(
                ui,
                |ui| {
                    let ab_txt = format!("关于 {} {}", update::APP_NAME, about_version_pill_text());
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
                    if ui_kit::secondary_button(ui, "取消").clicked() {
                        open = false;
                    }
                    if ui_kit::primary_button(ui, "保存").clicked() {
                        save = true;
                    }
                },
            );
        });
    let save_draft = if save {
        Some(profile_draft.clone())
    } else {
        None
    };
    if about {
        *profile_open = false;
        *about_open = true;
    }
    if !open {
        *profile_open = false;
    }
    save_draft
}

/// 关于软件对话框。
pub(crate) fn about_window(ctx: &egui::Context, about_open: &mut bool) {
    if !*about_open {
        return;
    }
    let mut open = true;
    let mut close = false;
    ui_kit::window(ctx, &format!("关于 {}", update::APP_NAME), 536.0)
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
            let detail_base = about_version_detail_text();
            let release_rev = option_env!("CELLAN_RELEASE_COMMIT");
            let popup_detail = match release_rev {
                Some(revision) => {
                    let short = &revision[..revision.len().min(12)];
                    format!("{detail_base} · 构建提交 {short}")
                }
                None => detail_base,
            };
            {
                let popup = ui.id().with("about_build_revision");
                let badge = ui.interact(vpill, popup.with("badge"), Sense::click());
                ui_kit::a11y_name(&badge, "显示构建信息", true, None);
                ui_kit::focus_ring(ui, &badge, vpill, 10.0);
                if badge.clicked() {
                    ui.memory_mut(|m| m.toggle_popup(popup));
                }
                if ui.memory(|m| m.is_popup_open(popup)) {
                    egui::popup_below_widget(
                        ui,
                        popup,
                        &badge,
                        egui::PopupCloseBehavior::CloseOnClickOutside,
                        |ui| {
                            ui.label(&popup_detail);
                        },
                    );
                } else {
                    badge.on_hover_text(&popup_detail);
                }
            }

            let subtitle = match release_rev {
                Some(revision) => {
                    let short = &revision[..revision.len().min(8)];
                    format!("构建提交 {short} · 原生高性能电子表格与局域网实时协作")
                }
                None => "原生高性能电子表格 · 局域网实时协作".to_string(),
            };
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
                "常用快捷键",
                12.0,
                pal.text,
            );
            ui.add_space(4.0);
            let pairs = [
                ("保存 / 另存为", "Ctrl+S / F12"),
                ("复制 / 粘贴", "Ctrl+C / Ctrl+V"),
                ("撤销 / 重做", "Ctrl+Z / Ctrl+Y"),
                ("加粗 / 斜体", "Ctrl+B / Ctrl+I"),
                ("单元格格式", "Ctrl+1"),
                ("查找与替换", "Ctrl+F"),
                ("功能区提示", "Alt"),
                ("视图缩放", "Ctrl+滚轮"),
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
            let col_gap = if cols == 2 { 28.0 } else { 0.0 };
            let col_w = (inner_w - col_gap * (cols - 1) as f32) / cols as f32;
            if cols == 2 {
                let mid_x = box_r.left() + pad_x + col_w + col_gap * 0.5;
                rp.line_segment(
                    [
                        egui::pos2(mid_x, box_r.top() + pad_y + 4.0),
                        egui::pos2(mid_x, box_r.bottom() - pad_y - 4.0),
                    ],
                    Stroke::new(1.0, pal.chrome_separator()),
                );
            }
            for (ri, row_pair) in pairs.chunks(cols).enumerate() {
                let row_top = box_r.top() + pad_y + ri as f32 * row_h;
                if ri > 0 {
                    rp.line_segment(
                        [
                            egui::pos2(box_r.left() + pad_x, row_top),
                            egui::pos2(box_r.right() - pad_x, row_top),
                        ],
                        Stroke::new(1.0, pal.chrome_separator()),
                    );
                }
                for (ci, (desc, key)) in row_pair.iter().enumerate() {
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
                    let kf = FontId::monospace(11.0);
                    let kw = (rp
                        .layout_no_wrap((*key).to_string(), kf.clone(), Color32::PLACEHOLDER)
                        .size()
                        .x
                        + 16.0)
                        .max(48.0);
                    let kb = Rect::from_min_size(
                        egui::pos2(cell.right() - kw, cell.center().y - 10.0),
                        Vec2::new(kw, 20.0),
                    );
                    rp.rect_filled(
                        kb.translate(Vec2::new(0.0, 1.0)),
                        4.0,
                        pal.card_border,
                    );
                    rp.rect(
                        kb,
                        4.0,
                        pal.card_bg,
                        Stroke::new(1.0_f32, pal.card_border),
                        egui::StrokeKind::Inside,
                    );
                    rp.text(
                        kb.center(),
                        egui::Align2::CENTER_CENTER,
                        *key,
                        kf,
                        pal.text,
                    );
                }
            }
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(
                    "内嵌字体遵循 SIL OFL 1.1；第三方开源组件许可详见随包 THIRD_PARTY_NOTICES.txt。",
                )
                .size(11.0)
                .color(pal.text_weak),
            );
            if ui.input(|i| i.key_pressed(egui::Key::Escape) || i.key_pressed(egui::Key::Enter)) {
                close = true;
            }
            if ui_kit::footer_close(ui, "关闭") {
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
    let mut open = true;
    let mut close = false;
    let mut open_about = false;
    ui_kit::window(ctx, &format!("{} 使用帮助与快捷键", update::APP_NAME), 580.0)
        .open(&mut open)
        .show(ctx, |ui| {
            let pal = theme::palette();
            let sections: &[(&str, &[(&str, &str)])] = &[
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
            ];
            egui::ScrollArea::vertical()
                .max_height(390.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let w = ui.available_width();
                    for (sec_idx, (title, items)) in sections.iter().enumerate() {
                        if sec_idx > 0 {
                            ui.add_space(10.0);
                        }
                        ui.label(
                            egui::RichText::new(*title)
                                .font(ui_kit::medium_in(ctx, 12.0))
                                .color(pal.accent),
                        );
                        ui.add_space(4.0);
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
                                    kf.clone(),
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
                            rp.rect(
                                kb,
                                4.0,
                                pal.card_bg,
                                Stroke::new(1.0_f32, pal.card_border),
                                egui::StrokeKind::Inside,
                            );
                            rp.text(kb.center(), Align2::CENTER_CENTER, *key, kf, pal.text);
                        }
                    }
                });
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                close = true;
            }
            ui_kit::footer_split(
                ui,
                |ui| {
                    if ui_kit::secondary_button(ui, "关于本软件").clicked() {
                        open_about = true;
                    }
                },
                |ui| {
                    if ui_kit::secondary_button(ui, "关闭").clicked() {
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
    fn draw_grid_pane(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, read_only: bool);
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
        let (cmp_wb, cmp_sheet, cmp_scroll) = (std::mem::take(&mut cmp.0), cmp.1, cmp.2);
        let saved_wb = std::mem::replace(c.wb, cmp_wb);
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
            saved_wb,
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
        saved_wb,
        saved_sheet,
        saved_scroll,
        saved_sel,
        saved_sel_end,
        mut cmp_cf_gen,
        mut cmp_cf_stats,
        mut cmp_cf_cache,
        mut cmp_cf_inputs,
    ) = swapped;

    host.draw_grid_pane(ui, ctx, true);

    let c = host.compare_ctx_mut();
    let used_scroll = *c.scroll;
    cmp.0 = std::mem::replace(c.wb, saved_wb);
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
    let title = {
        let c = host.compare_ctx_mut();
        if c.compare.compare.is_none() || !c.compare.compare_window {
            return;
        }
        format!(
            "比较 - {}",
            c.compare
                .compare
                .as_ref()
                .map(|cmp| cmp.0.title())
                .unwrap_or_default()
        )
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
                ui.label(egui::RichText::new("只读视图").small());
                if c.compare
                    .compare
                    .as_ref()
                    .map(|cmp| cmp.0.sheets.len() > 1)
                    .unwrap_or(false)
                {
                    let mut pick = c.compare.compare.as_ref().map(|cmp| cmp.1).unwrap_or(0);
                    let names: Vec<String> = c
                        .compare
                        .compare
                        .as_ref()
                        .map(|cmp| cmp.0.sheets.iter().map(|s| s.name.clone()).collect())
                        .unwrap_or_default();
                    let cur_name = names.get(pick).map(String::as_str).unwrap_or("");
                    ui_kit::combo_box_custom(ui, "cmp_sheet", cur_name, 160.0, |ui, close| {
                        for (i, n) in names.iter().enumerate() {
                            if ui_kit::combo_option_row(ui, n, pick == i, 140.0).clicked() {
                                pick = i;
                                *close = true;
                            }
                        }
                    });
                    if let Some(cmp) = c.compare.compare.as_mut() {
                        cmp.1 = pick;
                    }
                }
                let mut sync = c.compare.compare_sync;
                if ui.checkbox(&mut sync, "同步纵向滚动").changed() {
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
        let c = host.compare_ctx_mut();
        c.compare.compare_window = false;
        c.compare.compare = None;
        c.caches.normal_page_breaks.reset_compare_cache();
        *c.status = "已关闭比较窗口".into();
    }
}

/// 选一个文件放到右半边并排比较。
pub(crate) fn open_compare(
    compare: &mut DocCompareState,
    caches: &mut RenderCacheState,
    status: &mut String,
) {
    let picked = rfd::FileDialog::new()
        .add_filter("Excel 文件", &["xlsx", "xlsm", "xls"])
        .set_title("选择要并排比较的文件")
        .pick_file();
    let Some(path) = picked else { return };
    match sheetcore::xlsx::load(&path) {
        Ok(wb) => {
            let n = wb.sheets.len();
            compare.compare = Some((wb, 0, Vec2::ZERO));
            caches.normal_page_breaks.reset_compare_cache();
            *status = format!("并排比较：{}（{n} 张表，只读）", path.display());
        }
        Err(e) => *status = format!("打开失败：{e}"),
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
}
