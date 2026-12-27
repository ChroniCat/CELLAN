//! CELLAN 本地备份中心纯 egui 视图渲染模块。
//!
//! 遵循纯 `(&BackupCenterView, &mut BackupCenterUiState) -> Vec<BackupCenterAction>` 模式：
//! - 所有交互、输入框、滚动区均经 `ui_kit` 封装并完整适配浅色/护眼/深色/高对比度主题；
//! - 不直接持有或修改任何工作簿、撤销栈、协同网络或宿主应用状态。

use eframe::egui::{self, Align2, Color32, FontId, Rect, Response, RichText, Sense, Stroke, Vec2};

use crate::theme::{self, ThemePalette};
use crate::tokens;
use crate::ui_icons::{self, Icon};
use crate::ui_kit;

use super::types::{
    BackupCenterAction, BackupCenterTab, BackupCenterUiState, BackupCenterView, BackupDocFilter,
    BackupDocItem, BackupSettingsView, BackupSnapshotItem, CrashDraftItem, PreviewGridData,
    SnapshotTriggerKind, VaultUsageView, format_bytes,
};

/// 渲染「本地备份中心」模态窗口，并返回本帧产生的所有用户动作指令。
pub fn show_backup_center(
    ctx: &egui::Context,
    view: &BackupCenterView,
    ui_state: &mut BackupCenterUiState,
) -> Vec<BackupCenterAction> {
    if !view.open {
        return Vec::new();
    }

    let mut actions = Vec::new();
    let mut open = true;
    let screen = ctx.screen_rect();
    let dlg_w = ui_kit::dialog_width(900.0, screen);
    let dlg_h = (screen.height() - 96.0).clamp(400.0, 620.0);

    ui_kit::window(ctx, "本地备份中心", dlg_w)
        .id_salt("cellan_backup_center_dialog")
        .default_size([dlg_w, dlg_h])
        .min_width(640.0)
        .open(&mut open)
        .resizable(true)
        .show(ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing = Vec2::new(tokens::space::L, tokens::space::L);

            // 1. 顶部摘要工具栏（空间/去重徽章 + 刷新 + 关闭）
            render_top_header(ui, pal, view, &mut open, &mut actions);

            // 2. 状态反馈条（错误或成功提示）
            if let Some((msg, is_error)) = &view.status_message {
                if !msg.is_empty() {
                    render_callout_banner(ui, pal, msg, *is_error, false);
                }
            }

            // 3. 顶部四标签页导航
            let crash_label = if view.crash_drafts.is_empty() {
                BackupCenterTab::CrashRecovery.title().to_owned()
            } else {
                format!(
                    "{} ({})",
                    BackupCenterTab::CrashRecovery.title(),
                    view.crash_drafts.len()
                )
            };
            let tab_labels = [
                BackupCenterTab::CurrentDoc.title(),
                BackupCenterTab::AllBackups.title(),
                crash_label.as_str(),
                BackupCenterTab::Settings.title(),
            ];
            let mut tab_idx = ui_state.active_tab.as_index();
            ui_kit::dialog_tabs(ui, &mut tab_idx, &tab_labels);
            let next_tab = BackupCenterTab::from_index(tab_idx);
            if next_tab != ui_state.active_tab {
                ui_state.active_tab = next_tab;
                ui_state.clear_on_tab_switch();
                actions.push(BackupCenterAction::SelectTab(next_tab));
            }

            // 4. 分页主体内容（按窗口实际可见剩余高度动态伸缩，兼容拖拽缩放）
            let max_body_h = (screen.height() - 120.0).max(260.0);
            let body_h = (ui.clip_rect().bottom() - ui.cursor().top() - 4.0)
                .clamp(220.0, max_body_h);
            match ui_state.active_tab {
                BackupCenterTab::CurrentDoc => {
                    render_current_doc_tab(ui, pal, view, ui_state, body_h, &mut actions);
                }
                BackupCenterTab::AllBackups => {
                    render_all_backups_tab(ui, pal, view, ui_state, body_h, &mut actions);
                }
                BackupCenterTab::CrashRecovery => {
                    render_crash_recovery_tab(ui, pal, view, ui_state, body_h, &mut actions);
                }
                BackupCenterTab::Settings => {
                    render_settings_tab(ui, pal, view, ui_state, body_h, &mut actions);
                }
            }
        });

    if !open {
        ui_state.reset_transient();
        actions.push(BackupCenterAction::Close);
    }

    actions
}

// ============================================================================
// 顶部栏与公共微件
// ============================================================================

fn render_top_header(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    view: &BackupCenterView,
    open: &mut bool,
    actions: &mut Vec<BackupCenterAction>,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = tokens::space::L;

        // 紧凑存储与去重节省胶囊
        let usage = &view.usage;
        let summary_text = if usage.snapshot_count == 0 {
            "本地增量备份就绪 · 暂无快照".to_owned()
        } else {
            let saved_pct = usage.dedup_saved_percent().round() as u32;
            let quota_str = if usage.quota_bytes > 0 {
                format!(" / {}", format_bytes(usage.quota_bytes))
            } else {
                String::new()
            };
            format!(
                "已用 {}{} · {} 份快照 · 去重节省 {}%",
                format_bytes(usage.total_stored_bytes),
                quota_str,
                usage.snapshot_count,
                saved_pct
            )
        };
        let (pill_bg, pill_border, pill_fg) = if usage.pinned_exceeds_quota {
            (pal.warn_bg, pal.warn_border(), pal.warn_fg)
        } else {
            (pal.info_bg, pal.info_border(), pal.brand_ink())
        };
        paint_badge(ui, &summary_text, pill_bg, pill_border, pill_fg)
            .on_hover_text(if usage.backup_dir_display.is_empty() {
                "本地增量备份库存储统计".to_owned()
            } else {
                format!(
                    "逻辑总大小：{}，实际占用：{}，去重节省：{}\n存储目录：{}",
                    format_bytes(usage.total_logical_bytes),
                    format_bytes(usage.total_stored_bytes),
                    format_bytes(usage.dedup_saved_bytes),
                    usage.backup_dir_display
                )
            });

        if usage.pinned_exceeds_quota {
            paint_badge(ui, "收藏超配额", pal.warn_bg, pal.warn_border(), pal.warn_fg)
                .on_hover_text("已收藏保护的快照总占用已超过当前配额上限，请前往「备份设置」调整");
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = tokens::space::M;
            if ui_kit::compact_button(ui, "关闭")
                .on_hover_text("关闭本地备份中心（Esc）")
                .clicked()
            {
                *open = false;
            }
            ui.add_enabled_ui(!view.backup_in_progress, |ui| {
                if ui_kit::compact_button(ui, "刷新")
                    .on_hover_text("重新扫描本地备份目录与异常恢复草稿")
                    .clicked()
                {
                    actions.push(BackupCenterAction::Refresh);
                }
            });
        });
    });
}

fn render_callout_banner(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    text: &str,
    is_error: bool,
    is_warn: bool,
) {
    let (bg, border, fg) = if is_error {
        (pal.err_bg, pal.err_border(), pal.err_fg)
    } else if is_warn {
        (pal.warn_bg, pal.warn_border(), pal.warn_fg)
    } else {
        (pal.info_bg, pal.info_border(), pal.brand_ink())
    };
    egui::Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(tokens::stroke::HAIR, border))
        .corner_radius(tokens::surface::PILL_R)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(120.0));
            ui.add(egui::Label::new(RichText::new(text).size(tokens::text::BODY).color(fg)).wrap());
        });
}

fn paint_badge(
    ui: &mut egui::Ui,
    label: &str,
    bg: Color32,
    border: Color32,
    fg: Color32,
) -> Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(tokens::text::SMALL),
        fg,
    );
    let size = Vec2::new(galley.size().x + 12.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    paint_badge_galley(ui.painter(), rect, galley, bg, border, fg);
    resp
}

fn paint_badge_static(
    ui: &mut egui::Ui,
    label: &str,
    bg: Color32,
    border: Color32,
    fg: Color32,
) {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(tokens::text::SMALL),
        fg,
    );
    let size = Vec2::new(galley.size().x + 12.0, 20.0);
    let (_, rect) = ui.allocate_space(size);
    paint_badge_galley(ui.painter(), rect, galley, bg, border, fg);
}

fn paint_badge_galley(
    painter: &egui::Painter,
    rect: Rect,
    galley: std::sync::Arc<egui::Galley>,
    bg: Color32,
    border: Color32,
    fg: Color32,
) {
    painter.rect(
        rect,
        tokens::radius::LG,
        bg,
        Stroke::new(tokens::stroke::HAIR, border),
        egui::StrokeKind::Inside,
    );
    let pos = Align2::CENTER_CENTER
        .anchor_size(rect.center(), galley.size())
        .min;
    painter.galley(pos, galley, fg);
}

fn trigger_badge_colors(trigger: SnapshotTriggerKind, pal: ThemePalette) -> (Color32, Color32, Color32) {
    match trigger {
        SnapshotTriggerKind::Manual => (pal.accent_tint, pal.accent_border(), pal.brand_ink()),
        SnapshotTriggerKind::PreRestore => (pal.warn_bg, pal.warn_border(), pal.warn_fg),
        SnapshotTriggerKind::AutoRecover => (pal.warn_bg, pal.warn_border(), pal.warn_fg),
        SnapshotTriggerKind::PreSave | SnapshotTriggerKind::PostSave => {
            (pal.info_bg, pal.info_border(), pal.info_fg)
        }
        SnapshotTriggerKind::TimedIncremental => (pal.surface_subtle(), pal.card_border, pal.text_weak),
        SnapshotTriggerKind::LegacyVersion => (pal.page_bg, pal.card_border, pal.text_weak),
    }
}

// ============================================================================
// 标签页 1：当前文档
// ============================================================================

fn render_current_doc_tab(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    view: &BackupCenterView,
    ui_state: &mut BackupCenterUiState,
    body_h: f32,
    actions: &mut Vec<BackupCenterAction>,
) {
    if !view.has_active_doc {
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(200.0));
            ui.vertical_centered(|ui| {
                ui.add_space(28.0);
                let (icon_r, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                ui.painter().rect(
                    icon_r,
                    10.0,
                    pal.info_bg,
                    Stroke::new(tokens::stroke::HAIR, pal.info_border()),
                    egui::StrokeKind::Inside,
                );
                ui_icons::draw_mono(ui.painter(), icon_r.shrink(10.0), Icon::Sheet, pal.brand_ink());
                ui.add_space(8.0);
                ui.label(
                    RichText::new("当前尚未打开工作簿")
                        .font(ui_kit::medium_in(ui.ctx(), tokens::text::H2))
                        .color(pal.text),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "打开或新建文档后，可在此随时创建手动备份并浏览历史快照；您也可以先浏览本机全部备份或处理异常恢复草稿。",
                        )
                        .size(tokens::text::BODY)
                        .color(pal.text_weak),
                    )
                    .wrap(),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui_kit::compact_primary_button(ui, "查看全部备份").clicked() {
                        ui_state.active_tab = BackupCenterTab::AllBackups;
                        ui_state.clear_on_tab_switch();
                        actions.push(BackupCenterAction::SelectTab(BackupCenterTab::AllBackups));
                    }
                    if !view.crash_drafts.is_empty()
                        && ui_kit::compact_button(
                            ui,
                            &format!("查看异常恢复 ({})", view.crash_drafts.len()),
                        )
                        .clicked()
                    {
                        ui_state.active_tab = BackupCenterTab::CrashRecovery;
                        ui_state.clear_on_tab_switch();
                        actions.push(BackupCenterAction::SelectTab(
                            BackupCenterTab::CrashRecovery,
                        ));
                    }
                });
                ui.add_space(28.0);
            });
        });
        return;
    }

    // 顶部手动备份快捷栏
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width((ui.available_width() - 2.0).max(200.0));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = tokens::space::L;
            let (ir, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
            ui.painter().rect(
                ir,
                5.0,
                pal.accent_tint,
                Stroke::new(tokens::stroke::HAIR, pal.accent_border()),
                egui::StrokeKind::Inside,
            );
            ui_icons::draw_mono(ui.painter(), ir.shrink(4.0), Icon::Sheet, pal.accent);

            let title = if view.active_doc_title.is_empty() {
                "未命名工作簿"
            } else {
                view.active_doc_title.as_str()
            };
            ui.add(
                egui::Label::new(
                    RichText::new(title)
                        .font(ui_kit::medium_in(ui.ctx(), tokens::text::TITLE))
                        .color(pal.text),
                )
                .truncate(),
            );

            if view.active_doc_is_collab {
                paint_badge(ui, "协同编辑中", pal.warn_bg, pal.warn_border(), pal.warn_fg)
                    .on_hover_text("协同会话期间可随时备份或打开副本，但不可直接覆盖当前文档");
            }
            if view.active_doc_busy {
                paint_badge(ui, "文档忙碌", pal.warn_bg, pal.warn_border(), pal.warn_fg)
                    .on_hover_text("当前文档正在保存、加载或刷新透视表");
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("共 {} 个历史快照", view.current_doc_snapshots.len()))
                        .size(tokens::text::SMALL)
                        .color(pal.text_weak),
                );
            });
        });

        ui.add_space(tokens::space::XS);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = tokens::space::L;
            let can_backup = !view.backup_in_progress && !view.active_doc_busy;
            let btn_reserve = if view.backup_in_progress { 132.0 } else { 104.0 };
            let note_w = (ui.available_width() - btn_reserve - tokens::space::L).clamp(160.0, 620.0);

            let note_resp = ui_kit::singleline_edit(ui, &mut ui_state.manual_note, |te| {
                te.desired_width(note_w)
                    .hint_text("可选：输入手动备份备注（例如“月度结账前留档”）")
            });
            let submitted = can_backup && ui_kit::text_edit_enter_submitted(ui, &note_resp);

            let clicked = if view.backup_in_progress {
                ui.add_enabled_ui(false, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui_kit::compact_button(ui, "正在备份…");
                    });
                });
                false
            } else {
                ui.add_enabled_ui(can_backup, |ui| ui_kit::primary_button(ui, "立即备份").clicked())
                    .inner
            };

            if submitted || clicked {
                let note = std::mem::take(&mut ui_state.manual_note).trim().to_owned();
                actions.push(BackupCenterAction::ManualBackup { note });
            }
        });
    });

    // 主体左右分栏：历史时间线 + 快照详情与预览
    let split_h = (ui.clip_rect().bottom() - ui.cursor().top() - 4.0)
        .clamp(180.0, body_h);
    render_snapshot_master_detail(
        ui,
        pal,
        "current_doc",
        &view.current_doc_snapshots,
        view,
        ui_state,
        split_h,
        true,
        actions,
    );
}

// ============================================================================
// 标签页 2：全部备份
// ============================================================================

fn render_all_backups_tab(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    view: &BackupCenterView,
    ui_state: &mut BackupCenterUiState,
    body_h: f32,
    actions: &mut Vec<BackupCenterAction>,
) {
    // 搜索与筛选条
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width((ui.available_width() - 2.0).max(200.0));
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(tokens::space::M, tokens::space::XS);
            let search_w = (ui.available_width() * 0.36).clamp(180.0, 290.0);
            let search_resp = ui_kit::singleline_edit(ui, &mut ui_state.search_query, |te| {
                te.desired_width(search_w)
                    .hint_text("搜索文档名称或原始路径…")
            });
            if search_resp.changed() {
                ui_state.recent_search_doc = None;
                ui_state.clear_confirmations();
            }
            if !ui_state.search_query.is_empty() && ui_kit::compact_button(ui, "清除").clicked() {
                ui_state.recent_search_doc = None;
                ui_state.search_query.clear();
                ui_state.clear_confirmations();
            }

            ui.add_space(tokens::space::XS);
            for filter in BackupDocFilter::ALL {
                let active = ui_state.doc_filter == filter;
                if ui_kit::dialog_chip(ui, active, filter.label(), false, 24.0, "").clicked()
                    && !active
                {
                    ui_state.doc_filter = filter;
                    ui_state.clear_confirmations();
                }
            }
        });
    });

    // 过滤文档列表
    let needle = ui_state.search_query.trim().to_ascii_lowercase();
    let filtered_docs: Vec<&BackupDocItem> = view
        .docs
        .iter()
        .filter(|doc| match ui_state.doc_filter {
            BackupDocFilter::All => true,
            BackupDocFilter::Pinned => doc.pinned_count > 0,
            BackupDocFilter::Untitled => doc.is_untitled,
            BackupDocFilter::MissingOriginal => !doc.is_untitled && !doc.path_exists,
        })
        .filter(|doc| {
            if needle.is_empty() {
                return true;
            }
            if let Some(id) = &ui_state.recent_search_doc {
                return doc.doc_id == *id;
            }
            doc.title.to_ascii_lowercase().contains(&needle)
                || doc
                    .original_path
                    .as_deref()
                    .is_some_and(|p| p.to_ascii_lowercase().contains(&needle))
        })
        .collect();

    // 自动选中首个可见文档（仅在尚未选中或当前选中项不存在时触发一次 SelectDoc）
    let selection_valid = ui_state
        .selected_doc_id
        .as_deref()
        .is_some_and(|id| filtered_docs.iter().any(|d| d.doc_id == id));
    if !selection_valid {
        if let Some(first) = filtered_docs.first() {
            let new_id = first.doc_id.clone();
            if ui_state.selected_doc_id.as_deref() != Some(new_id.as_str()) {
                ui_state.selected_doc_id = Some(new_id.clone());
                ui_state.selected_snap_key = None;
                ui_state.clear_confirmations();
                actions.push(BackupCenterAction::SelectDoc(new_id));
            }
        }
    }

    let split_h = (ui.clip_rect().bottom() - ui.cursor().top() - 4.0)
        .clamp(200.0, body_h);
    let total_w = ui.available_width().max(400.0);
    let left_w = (total_w * 0.30).clamp(220.0, 268.0);
    let right_w = (total_w - left_w - tokens::space::L).max(260.0);

    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = tokens::space::L;

        // 左侧文档列表
        ui.allocate_ui_with_layout(
            Vec2::new(left_w, split_h),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(left_w);
                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width((left_w - 10.0).max(160.0));
                    let inner_h = (split_h - 10.0).max(160.0);
                    egui::ScrollArea::vertical()
                        .id_salt("backup_all_docs_scroll")
                        .max_height(inner_h)
                        .min_scrolled_height(inner_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width().max(150.0));
                            if filtered_docs.is_empty() {
                                ui.add_space(24.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        RichText::new(if view.docs.is_empty() {
                                            "暂无本地备份文档"
                                        } else {
                                            "没有匹配的备份文档"
                                        })
                                        .size(tokens::text::BODY)
                                        .color(pal.text_weak),
                                    );
                                });
                            } else {
                                for doc in &filtered_docs {
                                    let selected = ui_state.selected_doc_id.as_deref()
                                        == Some(doc.doc_id.as_str());
                                    if render_doc_list_item(ui, pal, doc, selected).clicked()
                                        && !selected
                                    {
                                        ui_state.selected_doc_id = Some(doc.doc_id.clone());
                                        ui_state.selected_snap_key = None;
                                        ui_state.preview_password.clear();
                                        ui_state.clear_confirmations();
                                        actions.push(BackupCenterAction::SelectDoc(
                                            doc.doc_id.clone(),
                                        ));
                                    }
                                }
                            }
                        });
                });
            },
        );

        // 右侧所选文档快照与预览区
        ui.allocate_ui_with_layout(
            Vec2::new(right_w, split_h),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(right_w);
                let selected_doc = ui_state
                    .selected_doc_id
                    .as_deref()
                    .and_then(|id| filtered_docs.iter().copied().find(|d| d.doc_id == id));
                if let Some(doc) = selected_doc {
                    render_selected_doc_header(ui, pal, doc);
                    let is_active_doc =
                        view.active_doc_id.as_deref() == Some(doc.doc_id.as_str());
                    let detail_h = (split_h - 54.0).max(160.0);
                    render_snapshot_master_detail(
                        ui,
                        pal,
                        "all_backups",
                        if view.selected_doc_snapshots.first().is_some_and(|s| s.doc_id != doc.doc_id) {
                            &[]
                        } else {
                            &view.selected_doc_snapshots
                        },
                        view,
                        ui_state,
                        detail_h,
                        is_active_doc,
                        actions,
                    );
                } else {
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width((right_w - 2.0).max(160.0));
                        ui.set_min_height((split_h - 4.0).max(160.0));
                        ui.vertical_centered(|ui| {
                            ui.add_space(56.0);
                            let msg = if view.docs.is_empty() {
                                "暂无本地备份文档"
                            } else if filtered_docs.is_empty() {
                                "当前搜索或筛选条件下没有匹配的备份文档"
                            } else {
                                "在左侧选择文档以查看其历史快照与预览"
                            };
                            ui.label(
                                RichText::new(msg)
                                    .size(tokens::text::BODY)
                                    .color(pal.text_weak),
                            );
                            if !view.docs.is_empty()
                                && filtered_docs.is_empty()
                                && ui_kit::compact_button(ui, "重置筛选").clicked()
                            {
                                ui_state.recent_search_doc = None;
                                ui_state.search_query.clear();
                                ui_state.doc_filter = BackupDocFilter::All;
                                ui_state.clear_confirmations();
                            }
                        });
                    });
                }
            },
        );
    });
}

fn render_doc_list_item(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    doc: &BackupDocItem,
    selected: bool,
) -> Response {
    let row_w = ui.available_width().max(140.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, 64.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui_kit::paint_dialog_row_bg(ui, rect, &resp, selected, pal);
    ui_kit::focus_ring(ui, &resp, rect, 5.0);

    let inner = rect.shrink2(Vec2::new(10.0, 6.0));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(inner.intersect(ui.clip_rect()));
    child.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);

    child.allocate_ui_with_layout(
        Vec2::new(inner.width(), 20.0),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if doc.is_active {
                paint_badge_static(ui, "当前", pal.accent_tint, pal.accent_border(), pal.brand_ink());
            } else if doc.is_untitled {
                paint_badge_static(ui, "未命名", pal.surface_subtle(), pal.card_border, pal.text_weak);
            } else if !doc.path_exists {
                paint_badge_static(ui, "原文件缺失", pal.warn_bg, pal.warn_border(), pal.warn_fg);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let title_col = if selected && !pal.theme.is_dark() {
                    pal.accent_hover
                } else {
                    pal.text
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(&doc.title)
                            .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                            .color(title_col),
                    )
                    .truncate()
                    .selectable(false),
                );
            });
        },
    );

    let path_line = if doc.is_untitled {
        "未保存至磁盘的工作簿".to_owned()
    } else {
        doc.original_path
            .clone()
            .unwrap_or_else(|| "未知路径".to_owned())
    };
    child.add(
        egui::Label::new(
            RichText::new(&path_line)
                .size(tokens::text::SMALL)
                .color(pal.text_weak),
        )
        .truncate()
        .selectable(false),
    );

    let pin_part = if doc.pinned_count > 0 {
        format!(" · 已收藏 {}", doc.pinned_count)
    } else {
        String::new()
    };
    let meta = format!(
        "{} · {} 版{} · 占 {}",
        doc.latest_time_label,
        doc.snapshot_count,
        pin_part,
        format_bytes(doc.total_added_bytes)
    );
    child.add(
        egui::Label::new(
            RichText::new(meta)
                .size(tokens::text::SMALL)
                .color(pal.text_muted),
        )
        .truncate()
        .selectable(false),
    );

    ui_kit::a11y_name(&resp, &doc.title, true, Some(selected));
    let tip = format!(
        "{}\n路径：{}\n最新版本大小：{}，累计增量占用：{}",
        doc.title,
        path_line,
        format_bytes(doc.latest_logical_bytes),
        format_bytes(doc.total_added_bytes)
    );
    resp.on_hover_text(tip)
}

fn render_selected_doc_header(ui: &mut egui::Ui, pal: ThemePalette, doc: &BackupDocItem) {
    egui::Frame::NONE
        .fill(pal.surface_subtle())
        .stroke(Stroke::new(tokens::stroke::HAIR, pal.card_border))
        .corner_radius(tokens::surface::PILL_R)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(160.0));
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&doc.title)
                            .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                            .color(pal.text),
                    )
                    .truncate(),
                );
                if !doc.is_untitled && !doc.path_exists {
                    paint_badge(
                        ui,
                        "原文件已移动或删除",
                        pal.warn_bg,
                        pal.warn_border(),
                        pal.warn_fg,
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{} 版", doc.snapshot_count))
                            .size(tokens::text::SMALL)
                            .color(pal.text_weak),
                    );
                });
            });
            if let Some(path) = &doc.original_path {
                ui.add(
                    egui::Label::new(
                        RichText::new(path)
                            .size(tokens::text::SMALL)
                            .color(pal.text_weak),
                    )
                    .truncate(),
                )
                .on_hover_text(path);
            }
        });
}

// ============================================================================
// 共享组件：快照时间线 + 详情操作 + 6×5 内联预览
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn render_snapshot_master_detail(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    scope_id: &str,
    snapshots: &[BackupSnapshotItem],
    view: &BackupCenterView,
    ui_state: &mut BackupCenterUiState,
    avail_h: f32,
    can_restore_target: bool,
    actions: &mut Vec<BackupCenterAction>,
) {
    if snapshots.is_empty() {
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(180.0));
            ui.set_min_height((avail_h - 4.0).max(150.0));
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                let (ir, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
                ui.painter().rect(
                    ir,
                    10.0,
                    pal.info_bg,
                    Stroke::new(tokens::stroke::HAIR, pal.info_border()),
                    egui::StrokeKind::Inside,
                );
                ui_icons::draw_mono(ui.painter(), ir.shrink(9.0), Icon::Revision, pal.brand_ink());
                ui.add_space(6.0);
                ui.label(
                    RichText::new("暂无历史快照")
                        .font(ui_kit::medium_in(ui.ctx(), tokens::text::TITLE))
                        .color(pal.text),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "点击「立即备份」可随时留下检查点；开启定时增量备份或保存自动留档后，新版本会自动出现在这里。",
                        )
                        .size(tokens::text::BODY)
                        .color(pal.text_weak),
                    )
                    .wrap(),
                );
            });
        });
        return;
    }

    // 若当前无选中快照或选中快照不在此列表中，自动选中最新一条并触发一次预览
    let matched = ui_state
        .selected_snap_key
        .as_ref()
        .and_then(|(d, s)| snapshots.iter().find(|it| it.doc_id == *d && it.snap_id == *s));
    let selected_snap = if let Some(found) = matched {
        found
    } else {
        let first = &snapshots[0];
        let key = (first.doc_id.clone(), first.snap_id.clone());
        let already_previewed = view
            .preview
            .as_ref()
            .is_some_and(|p| p.doc_id == key.0 && p.snap_id == key.1);
        ui_state.selected_snap_key = Some(key.clone());
        ui_state.preview_password.clear();
        ui_state.clear_confirmations();
        if !first.corrupted && !already_previewed {
            actions.push(BackupCenterAction::RequestPreview {
                doc_id: key.0,
                snap_id: key.1,
                password: None,
            });
        }
        first
    };

    let total_w = ui.available_width().max(320.0);
    let side_by_side = total_w >= 510.0;

    if side_by_side {
        let list_w = (total_w * 0.40).clamp(215.0, 315.0);
        let detail_w = (total_w - list_w - tokens::space::L).max(260.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = tokens::space::L;
            ui.allocate_ui_with_layout(
                Vec2::new(list_w, avail_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(list_w);
                    render_timeline_list(
                        ui,
                        pal,
                        scope_id,
                        snapshots,
                        selected_snap,
                        avail_h,
                        ui_state,
                        actions,
                    );
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(detail_w, avail_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(detail_w);
                    render_snapshot_detail_pane(
                        ui,
                        pal,
                        scope_id,
                        selected_snap,
                        view,
                        ui_state,
                        avail_h,
                        can_restore_target,
                        actions,
                    );
                },
            );
        });
    } else {
        let top_h = (avail_h * 0.42).max(120.0);
        let bot_h = (avail_h - top_h - tokens::space::L).max(150.0);
        render_timeline_list(
            ui,
            pal,
            scope_id,
            snapshots,
            selected_snap,
            top_h,
            ui_state,
            actions,
        );
        render_snapshot_detail_pane(
            ui,
            pal,
            scope_id,
            selected_snap,
            view,
            ui_state,
            bot_h,
            can_restore_target,
            actions,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_timeline_list(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    scope_id: &str,
    snapshots: &[BackupSnapshotItem],
    selected_snap: &BackupSnapshotItem,
    height: f32,
    ui_state: &mut BackupCenterUiState,
    actions: &mut Vec<BackupCenterAction>,
) {
    let w = ui.available_width().max(180.0);
    ui_kit::dialog_list_frame(pal).show(ui, |ui| {
        ui.set_width((w - 10.0).max(160.0));
        let inner_h = (height - 10.0).max(110.0);
        egui::ScrollArea::vertical()
            .id_salt(("backup_timeline_scroll", scope_id))
            .max_height(inner_h)
            .min_scrolled_height(inner_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(150.0));
                ui.spacing_mut().item_spacing.y = tokens::space::XS;
                for (idx, snap) in snapshots.iter().enumerate() {
                    let is_selected = snap.doc_id == selected_snap.doc_id
                        && snap.snap_id == selected_snap.snap_id;
                    if render_snapshot_timeline_item(ui, pal, snap, idx == 0, is_selected).clicked()
                        && !is_selected
                    {
                        ui_state.selected_snap_key =
                            Some((snap.doc_id.clone(), snap.snap_id.clone()));
                        ui_state.preview_password.clear();
                        ui_state.clear_confirmations();
                        if !snap.corrupted {
                            actions.push(BackupCenterAction::RequestPreview {
                                doc_id: snap.doc_id.clone(),
                                snap_id: snap.snap_id.clone(),
                                password: None,
                            });
                        }
                    }
                }
            });
    });
}

fn render_snapshot_timeline_item(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    snap: &BackupSnapshotItem,
    is_latest: bool,
    selected: bool,
) -> Response {
    let row_w = ui.available_width().max(150.0);
    let row_h = if snap.note.is_empty() { 58.0 } else { 76.0 };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, row_h), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui_kit::paint_dialog_row_bg(ui, rect, &resp, selected, pal);
    ui_kit::focus_ring(ui, &resp, rect, 5.0);

    let inner = rect.shrink2(Vec2::new(10.0, 6.0));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(inner.intersect(ui.clip_rect()));
    child.spacing_mut().item_spacing = Vec2::new(4.0, 3.0);

    // 第 1 行：先为右侧收藏图标与「最新」徽章预留空间，避免窄栏下被时间戳截断裁切
    child.allocate_ui_with_layout(
        Vec2::new(inner.width(), 20.0),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if snap.pinned {
                let (_, pr) = ui.allocate_space(Vec2::splat(16.0));
                ui_icons::draw_mono(ui.painter(), pr.shrink(1.0), Icon::Pin, pal.accent);
            }
            if is_latest {
                paint_badge_static(ui, "最新", pal.accent_tint, pal.accent_border(), pal.accent);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let (tb_bg, tb_bd, tb_fg) = trigger_badge_colors(snap.trigger, pal);
                paint_badge_static(ui, snap.trigger.label(), tb_bg, tb_bd, tb_fg);
                ui.add(
                    egui::Label::new(
                        RichText::new(&snap.time_label)
                            .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                            .color(pal.text),
                    )
                    .truncate()
                    .selectable(false),
                );
            });
        },
    );

    // 第 2 行（可选）：备注
    if !snap.note.is_empty() {
        child.add(
            egui::Label::new(
                RichText::new(&snap.note)
                    .size(tokens::text::SMALL)
                    .color(pal.text_weak),
            )
            .truncate()
            .selectable(false),
        );
    }

    // 第 3 行：逻辑大小 + 增量芯片 + 加密/签名/异常标记
    child.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        ui.add(
            egui::Label::new(
                RichText::new(format_bytes(snap.logical_bytes))
                    .size(tokens::text::SMALL)
                    .color(pal.text_weak),
            )
            .selectable(false),
        );
        let delta_label = if snap.is_legacy_clv {
            "旧版副本".to_owned()
        } else if snap.added_bytes == 0 {
            "+0 B".to_owned()
        } else {
            format!("+{}", format_bytes(snap.added_bytes))
        };
        paint_badge_static(
            ui,
            &delta_label,
            pal.surface_subtle(),
            pal.card_border,
            pal.text_weak,
        );

        if snap.is_encrypted {
            let (_, lr) = ui.allocate_space(Vec2::splat(14.0));
            ui_kit::draw_padlock(ui.painter(), lr, pal.warn_fg);
        }
        if snap.is_signed {
            paint_badge_static(ui, "已签名", pal.info_bg, pal.info_border(), pal.info_fg);
        }
        if snap.is_unsigned_draft {
            paint_badge_static(ui, "未签名草稿", pal.warn_bg, pal.warn_border(), pal.warn_fg);
        }
        if snap.load_incomplete {
            paint_badge_static(ui, "部分加载", pal.warn_bg, pal.warn_border(), pal.warn_fg);
        }
        if snap.corrupted {
            paint_badge_static(ui, "已损坏", pal.err_bg, pal.err_border(), pal.err_fg);
        }
    });

    ui_kit::a11y_name(
        &resp,
        &format!("{} {}", snap.trigger.label(), snap.time_label),
        true,
        Some(selected),
    );
    if snap.note.is_empty() {
        resp
    } else {
        resp.on_hover_text(format!("备注：{}", snap.note))
    }
}

#[allow(clippy::too_many_arguments)]
fn render_snapshot_detail_pane(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    scope_id: &str,
    snap: &BackupSnapshotItem,
    view: &BackupCenterView,
    ui_state: &mut BackupCenterUiState,
    avail_h: f32,
    can_restore_target: bool,
    actions: &mut Vec<BackupCenterAction>,
) {
    let pane_w = ui.available_width().max(240.0);
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width((pane_w - 26.0).max(200.0));
        let inner_h = (avail_h - 22.0).max(140.0);

        egui::ScrollArea::vertical()
            .id_salt(("backup_detail_pane_scroll", scope_id))
            .max_height(inner_h)
            .min_scrolled_height(inner_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(180.0));
                ui.spacing_mut().item_spacing.y = tokens::space::L;

                // 头部摘要
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    let (tb_bg, tb_bd, tb_fg) = trigger_badge_colors(snap.trigger, pal);
                    paint_badge(ui, snap.trigger.label(), tb_bg, tb_bd, tb_fg);
                    ui.label(
                        RichText::new(&snap.time_label)
                            .font(ui_kit::medium_in(ui.ctx(), tokens::text::TITLE))
                            .color(pal.text),
                    );
                    if snap.pinned {
                        paint_badge(ui, "已收藏保护", pal.accent_tint, pal.accent_border(), pal.brand_ink());
                    }
                    if snap.is_encrypted {
                        paint_badge(ui, "加密工作簿", pal.warn_bg, pal.warn_border(), pal.warn_fg);
                    }
                    if snap.is_signed {
                        paint_badge(ui, "含数字签名", pal.info_bg, pal.info_border(), pal.info_fg);
                    }
                    if snap.is_unsigned_draft {
                        paint_badge(ui, "未签名草稿", pal.warn_bg, pal.warn_border(), pal.warn_fg);
                    }
                    if snap.load_incomplete {
                        paint_badge(ui, "部分加载", pal.warn_bg, pal.warn_border(), pal.warn_fg);
                    }
                });

                // 体积与工作表元信息
                let delta_desc = if snap.is_legacy_clv {
                    "旧版只读历史副本".to_owned()
                } else {
                    format!("本次增量 +{}", format_bytes(snap.added_bytes))
                };
                let sheet_desc = if snap.sheet_count > 0 {
                    format!(" · {} 张工作表", snap.sheet_count)
                } else {
                    String::new()
                };
                ui.label(
                    RichText::new(format!(
                        "{}（{}）· 逻辑大小 {} · {}{}",
                        snap.title,
                        snap.ext,
                        format_bytes(snap.logical_bytes),
                        delta_desc,
                        sheet_desc
                    ))
                    .size(tokens::text::SMALL)
                    .color(pal.text_weak),
                );

                if !snap.note.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("备注：{}", snap.note))
                                .size(tokens::text::BODY)
                                .color(pal.text),
                        )
                        .wrap(),
                    );
                }

                if snap.corrupted {
                    render_callout_banner(
                        ui,
                        pal,
                        "该快照校验异常或部分增量块缺失，无法恢复或预览。建议前往「备份设置」执行「校验并重建索引」，或选用其他快照。",
                        true,
                        false,
                    );
                } else if snap.is_legacy_clv {
                    render_callout_banner(
                        ui,
                        pal,
                        "此条目来自升级前的本地版本历史（只读桥接），支持预览、新标签打开副本与另存为。",
                        false,
                        false,
                    );
                }

                // 操作按钮栏
                let snap_key = (snap.doc_id.clone(), snap.snap_id.clone());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(tokens::space::M, tokens::space::M);

                    // 1. 新标签打开副本
                    let open_copy_resp = ui
                        .add_enabled_ui(!snap.corrupted, |ui| {
                            ui_kit::compact_primary_button(ui, "新标签打开副本")
                        })
                        .inner
                        .on_hover_text("以未保存副本形式在新标签页打开此快照，不影响当前原文件")
                        .on_disabled_hover_text("快照已损坏，无法打开");
                    if open_copy_resp.clicked() && !snap.corrupted {
                        ui_state.clear_confirmations();
                        actions.push(BackupCenterAction::OpenAsNewTab {
                            doc_id: snap.doc_id.clone(),
                            snap_id: snap.snap_id.clone(),
                            is_legacy_clv: snap.is_legacy_clv,
                            legacy_path: snap.legacy_path.clone(),
                        });
                    }

                    // 2. 恢复到当前文档（需二次确认，协同/忙碌/签名/未解锁修改密码/明文降级/非当前文档/旧版/损坏时禁用并给出原因）
                    let restore_block_reason: Option<&'static str> = if snap.corrupted {
                        Some("快照已损坏，无法恢复")
                    } else if snap.is_legacy_clv {
                        Some("旧版只读副本请使用「新标签打开副本」或「另存为…」")
                    } else if !can_restore_target
                        || !view.has_active_doc
                        || view.active_doc_id.as_deref() != Some(snap.doc_id.as_str())
                    {
                        Some("仅支持恢复当前打开文档的快照；其他文档请使用「新标签打开副本」")
                    } else if view.active_doc_is_collab {
                        Some("当前处于实时协同编辑会话中，禁止直接覆盖当前文档；请先断开协作或使用「新标签打开副本」")
                    } else if view.active_doc_busy {
                        Some("当前文档正在保存或执行后台任务，请稍候再试")
                    } else if view.active_doc_is_signed {
                        Some("当前文档包含数字签名，禁止通过历史快照直接覆盖原文件；请改用「新标签打开副本」")
                    } else if view.active_doc_requires_modify_password {
                        Some("当前文档受修改密码保护且尚未通过修改密码验证，禁止直接覆盖恢复；请先验证修改密码或改用「新标签打开副本」")
                    } else if view.active_doc_lacks_local_open_password {
                        Some("原协作工作簿设有打开密码且本机不持有原密码，禁止直接覆盖当前文档；请改用「新标签打开副本」")
                    } else if view.active_doc_is_encrypted
                        && !snap.is_encrypted
                        && view.active_doc_path_ext.as_deref().is_some_and(|ext| {
                            !snap.ext.is_empty() && snap.ext.eq_ignore_ascii_case(ext)
                        })
                    {
                        Some("当前文档已加密，而所选历史快照为未加密明文，禁止直接覆盖原文件；请改用「新标签打开副本」")
                    } else {
                        None
                    };
                    if restore_block_reason.is_some() {
                        ui_state.confirm_restore_snap = None;
                    }
                    let restore_resp = ui
                        .add_enabled_ui(restore_block_reason.is_none(), |ui| {
                            ui_kit::compact_button(ui, "恢复到当前文档")
                        })
                        .inner;
                    let restore_tip = restore_block_reason.unwrap_or(
                        "将当前文档回退到此快照（恢复前会自动创建「恢复前保护」快照）",
                    );
                    if restore_resp
                        .on_hover_text(restore_tip)
                        .on_disabled_hover_text(restore_tip)
                        .clicked()
                        && restore_block_reason.is_none()
                    {
                        ui_state.clear_confirmations();
                        ui_state.confirm_restore_snap = Some(snap_key.clone());
                    }

                    // 3. 另存为…
                    let export_resp = ui
                        .add_enabled_ui(!snap.corrupted, |ui| ui_kit::compact_button(ui, "另存为…"))
                        .inner
                        .on_hover_text("将该快照导出为独立的本地工作簿文件")
                        .on_disabled_hover_text("快照已损坏，无法导出");
                    if export_resp.clicked() && !snap.corrupted {
                        ui_state.clear_confirmations();
                        actions.push(BackupCenterAction::ExportSnapshot {
                            doc_id: snap.doc_id.clone(),
                            snap_id: snap.snap_id.clone(),
                            is_legacy_clv: snap.is_legacy_clv,
                            legacy_path: snap.legacy_path.clone(),
                        });
                    }

                    // 4. 收藏保护 / 取消收藏
                    let pin_label = if snap.pinned { "取消收藏" } else { "收藏保护" };
                    let pin_tip = if snap.is_legacy_clv {
                        "旧版只读历史副本不支持收藏保护"
                    } else if snap.pinned {
                        "取消收藏后，该快照将重新参与过期与空间配额自动清理"
                    } else {
                        "收藏保护后，该快照不会被自动清理或误删"
                    };
                    if ui
                        .add_enabled_ui(!snap.is_legacy_clv, |ui| {
                            ui_kit::compact_button(ui, pin_label)
                        })
                        .inner
                        .on_hover_text(pin_tip)
                        .on_disabled_hover_text(pin_tip)
                        .clicked()
                        && !snap.is_legacy_clv
                    {
                        ui_state.clear_confirmations();
                        actions.push(BackupCenterAction::SetPinned {
                            doc_id: snap.doc_id.clone(),
                            snap_id: snap.snap_id.clone(),
                            pinned: !snap.pinned,
                        });
                    }

                    // 5. 删除（已收藏或旧版时禁用）
                    let delete_block: Option<&'static str> = if snap.is_legacy_clv {
                        Some("旧版只读历史副本不支持在此删除")
                    } else if snap.pinned {
                        Some("该快照已开启「收藏保护」，请先点击「取消收藏」后再删除")
                    } else {
                        None
                    };
                    let del_tip = delete_block.unwrap_or("永久删除此快照");
                    let del_resp = ui
                        .add_enabled_ui(delete_block.is_none(), |ui| {
                            ui_kit::compact_danger_button(ui, "删除")
                        })
                        .inner;
                    if del_resp
                        .on_hover_text(del_tip)
                        .on_disabled_hover_text(del_tip)
                        .clicked()
                        && delete_block.is_none()
                    {
                        ui_state.clear_confirmations();
                        ui_state.confirm_delete_snap = Some(snap_key.clone());
                    }
                });

                // 恢复二次确认内联条
                if ui_state.confirm_restore_snap.as_ref() == Some(&snap_key) {
                    egui::Frame::NONE
                        .fill(pal.warn_bg)
                        .stroke(Stroke::new(tokens::stroke::HAIR, pal.warn_border()))
                        .corner_radius(tokens::surface::PILL_R)
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width((ui.available_width() - 2.0).max(160.0));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "确认将此历史快照恢复到当前文档？系统会先自动为当前文档创建一份「恢复前保护」快照，确保当前修改可随时回退。",
                                    )
                                    .size(tokens::text::BODY)
                                    .color(pal.warn_fg),
                                )
                                .wrap(),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                if ui_kit::compact_primary_button(ui, "确认恢复").clicked() {
                                    ui_state.confirm_restore_snap = None;
                                    actions.push(BackupCenterAction::RestoreToCurrentDoc {
                                        doc_id: snap.doc_id.clone(),
                                        snap_id: snap.snap_id.clone(),
                                    });
                                }
                                if ui_kit::compact_button(ui, "取消").clicked() {
                                    ui_state.confirm_restore_snap = None;
                                }
                            });
                        });
                }

                // 删除二次确认内联条
                if ui_state.confirm_delete_snap.as_ref() == Some(&snap_key) {
                    egui::Frame::NONE
                        .fill(pal.err_bg)
                        .stroke(Stroke::new(tokens::stroke::HAIR, pal.err_border()))
                        .corner_radius(tokens::surface::PILL_R)
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width((ui.available_width() - 2.0).max(160.0));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "确认永久删除该历史快照？此操作不可撤销，系统将自动回收不再被引用的数据块。",
                                    )
                                    .size(tokens::text::BODY)
                                    .color(pal.err_fg),
                                )
                                .wrap(),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                if ui_kit::compact_danger_button(ui, "确认删除").clicked() {
                                    ui_state.confirm_delete_snap = None;
                                    actions.push(BackupCenterAction::DeleteSnapshot {
                                        doc_id: snap.doc_id.clone(),
                                        snap_id: snap.snap_id.clone(),
                                    });
                                }
                                if ui_kit::compact_button(ui, "取消").clicked() {
                                    ui_state.confirm_delete_snap = None;
                                }
                            });
                        });
                }

                ui.separator();

                // 6×5 内联工作表预览区
                if !snap.corrupted {
                    render_preview_section(ui, pal, scope_id, snap, view.preview.as_ref(), ui_state, actions);
                }
            });
    });
}

fn render_preview_section(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    scope_id: &str,
    snap: &BackupSnapshotItem,
    preview: Option<&PreviewGridData>,
    ui_state: &mut BackupCenterUiState,
    actions: &mut Vec<BackupCenterAction>,
) {
    let matched_preview =
        preview.filter(|p| p.doc_id == snap.doc_id && p.snap_id == snap.snap_id);

    ui.horizontal(|ui| {
        ui_kit::dialog_section_title(ui, "内容预览（前 6 行 × 5 列）");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if matched_preview.is_none_or(|p| !p.loading)
                && ui_kit::compact_button(ui, "刷新预览").clicked()
            {
                actions.push(BackupCenterAction::RequestPreview {
                    doc_id: snap.doc_id.clone(),
                    snap_id: snap.snap_id.clone(),
                    password: None,
                });
            }
        });
    });

    let Some(pv) = matched_preview else {
        if !snap.sheet_names.is_empty() {
            ui.label(
                RichText::new(format!("包含工作表：{}", snap.sheet_names.join("、")))
                    .size(tokens::text::SMALL)
                    .color(pal.text_weak),
            );
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("尚未加载该快照的表格预览。")
                    .size(tokens::text::BODY)
                    .color(pal.text_weak),
            );
            if ui_kit::compact_button(ui, "加载预览").clicked() {
                actions.push(BackupCenterAction::RequestPreview {
                    doc_id: snap.doc_id.clone(),
                    snap_id: snap.snap_id.clone(),
                    password: None,
                });
            }
        });
        return;
    };

    if pv.loading {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(
                RichText::new("正在解密并生成工作表预览…")
                    .size(tokens::text::BODY)
                    .color(pal.text_weak),
            );
        });
        return;
    }

    if pv.needs_password {
        egui::Frame::NONE
            .fill(pal.warn_bg)
            .stroke(Stroke::new(tokens::stroke::HAIR, pal.warn_border()))
            .corner_radius(tokens::surface::PILL_R)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 2.0).max(160.0));
                ui.label(
                    RichText::new("该快照受密码保护，请输入工作簿打开密码以预览内容")
                        .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                        .color(pal.warn_fg),
                );
                if let Some(err) = &pv.error {
                    if !err.is_empty() {
                        ui.label(RichText::new(err).size(tokens::text::SMALL).color(pal.err_fg));
                    }
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let pw_w = (ui.available_width() - 92.0).max(120.0);
                    let pw_resp = ui
                        .allocate_ui(Vec2::new(pw_w, 34.0), |ui| {
                            ui_kit::password_input(
                                ui,
                                ("backup_preview_pw", scope_id, &snap.snap_id),
                                &mut ui_state.preview_password,
                                "输入打开密码",
                            )
                        })
                        .inner;
                    let enter = ui_kit::text_edit_enter_submitted(ui, &pw_resp);
                    if enter || ui_kit::compact_primary_button(ui, "解密预览").clicked() {
                        let pw = std::mem::take(&mut ui_state.preview_password);
                        actions.push(BackupCenterAction::RequestPreview {
                            doc_id: snap.doc_id.clone(),
                            snap_id: snap.snap_id.clone(),
                            password: Some(pw),
                        });
                    }
                });
            });
        return;
    }

    if let Some(err) = &pv.error {
        render_callout_banner(ui, pal, err, true, false);
        return;
    }

    // 工作表标签摘要
    if !pv.sheet_names.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
            for name in pv.sheet_names.iter().take(8) {
                let is_active = *name == pv.active_sheet;
                let (bg, bd, fg) = if is_active {
                    (pal.accent_tint, pal.accent_border(), pal.brand_ink())
                } else {
                    (pal.page_bg, pal.card_border, pal.text_weak)
                };
                paint_badge(ui, name, bg, bd, fg);
            }
            if pv.sheet_names.len() > 8 {
                ui.label(
                    RichText::new(format!("等 {} 张表", pv.sheet_names.len()))
                        .size(tokens::text::SMALL)
                        .color(pal.text_muted),
                );
            }
        });
    }

    if pv.rows.is_empty() {
        ui.label(
            RichText::new("该工作表当前为空，无可见单元格数据。")
                .size(tokens::text::BODY)
                .color(pal.text_weak),
        );
        return;
    }

    // 迷你表格渲染（6×5）
    let col_count = pv
        .headers
        .len()
        .max(pv.rows.iter().map(Vec::len).max().unwrap_or(0))
        .clamp(1, 5);
    let table_w = ui.available_width().max(220.0);
    let col_w = ((table_w - 34.0) / col_count as f32).clamp(62.0, 140.0);

    egui::Frame::NONE
        .fill(pal.grid_bg)
        .stroke(Stroke::new(tokens::stroke::HAIR, pal.card_border))
        .corner_radius(tokens::radius::LG)
        .inner_margin(egui::Margin::same(1))
        .show(ui, |ui| {
            egui::ScrollArea::both()
                .id_salt(("backup_preview_grid_scroll", scope_id, &snap.doc_id, &snap.snap_id))
                .max_height(176.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    // 表头行
                    ui.horizontal(|ui| {
                        paint_preview_cell(ui, pal, "", 28.0, 22.0, true, false);
                        for ci in 0..col_count {
                            let hdr = pv.headers.get(ci).map(String::as_str).unwrap_or_else(|| {
                                match ci {
                                    0 => "A",
                                    1 => "B",
                                    2 => "C",
                                    3 => "D",
                                    _ => "E",
                                }
                            });
                            paint_preview_cell(ui, pal, hdr, col_w, 22.0, true, false);
                        }
                    });
                    // 数据行（最多 6 行，使用快照真实起始行号）
                    let base_row = pv.start_row.max(1);
                    for (ri, row) in pv.rows.iter().take(6).enumerate() {
                        let zebra = ri % 2 == 1;
                        ui.horizontal(|ui| {
                            let row_num = base_row.saturating_add(ri as u32).to_string();
                            paint_preview_cell(ui, pal, &row_num, 28.0, 22.0, true, false);
                            for ci in 0..col_count {
                                let cell_txt = row.get(ci).map(String::as_str).unwrap_or("");
                                paint_preview_cell(ui, pal, cell_txt, col_w, 22.0, false, zebra);
                            }
                        });
                    }
                });
        });
}

fn paint_preview_cell(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    text: &str,
    width: f32,
    height: f32,
    is_header: bool,
    zebra: bool,
) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let bg = if is_header {
        pal.header_bg
    } else if zebra {
        pal.surface_subtle()
    } else {
        pal.grid_bg
    };
    let fg = if is_header {
        pal.header_text
    } else {
        pal.default_cell_text
    };
    ui.painter().rect(
        rect,
        0.0,
        bg,
        Stroke::new(0.5_f32, pal.grid_line),
        egui::StrokeKind::Inside,
    );
    if !text.is_empty() {
        let font = if is_header {
            ui_kit::medium_in(ui.ctx(), tokens::text::SMALL)
        } else {
            FontId::proportional(tokens::text::SMALL)
        };
        let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, fg);
        job.wrap = egui::text::TextWrapping::truncate_at_width((width - 8.0).max(8.0));
        let galley = ui.painter().layout_job(job);
        let elided = galley.elided;
        let anchor = if is_header {
            Align2::CENTER_CENTER
        } else {
            Align2::LEFT_CENTER
        };
        let pos = if is_header {
            anchor.anchor_size(rect.center(), galley.size()).min
        } else {
            anchor
                .anchor_size(egui::pos2(rect.left() + 5.0, rect.center().y), galley.size())
                .min
        };
        ui.painter()
            .with_clip_rect(rect.shrink(1.0))
            .galley(pos, galley, fg);
        if elided {
            resp.on_hover_text(text);
        }
    }
}

// ============================================================================
// 标签页 3：异常恢复
// ============================================================================

fn render_crash_recovery_tab(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    view: &BackupCenterView,
    ui_state: &mut BackupCenterUiState,
    body_h: f32,
    actions: &mut Vec<BackupCenterAction>,
) {
    if view.crash_drafts.is_empty() {
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(200.0));
            ui.vertical_centered(|ui| {
                ui.add_space(36.0);
                let (ir, _) = ui.allocate_exact_size(Vec2::splat(46.0), Sense::hover());
                ui.painter().rect(
                    ir,
                    12.0,
                    pal.info_bg,
                    Stroke::new(tokens::stroke::HAIR, pal.info_border()),
                    egui::StrokeKind::Inside,
                );
                ui_icons::draw_mono(ui.painter(), ir.shrink(10.0), Icon::Revision, pal.brand_ink());
                ui.add_space(8.0);
                ui.label(
                    RichText::new("当前没有待处理的异常恢复草稿")
                        .font(ui_kit::medium_in(ui.ctx(), tokens::text::H2))
                        .color(pal.text),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "CELLAN 会按设定间隔自动保护未保存的编辑内容。当程序意外关闭、断电或重启时，未保存的工作簿会自动出现在此处供您恢复。",
                        )
                        .size(tokens::text::BODY)
                        .color(pal.text_weak),
                    )
                    .wrap(),
                );
                ui.add_space(8.0);
                let status_line = if view.settings.autorecover_enabled {
                    format!(
                        "崩溃自动恢复保护：已开启（每 {} 秒保护一次）",
                        view.settings.autorecover_secs
                    )
                } else {
                    "崩溃自动恢复保护：当前已关闭（建议在「备份设置」中开启）".to_owned()
                };
                paint_badge(
                    ui,
                    &status_line,
                    if view.settings.autorecover_enabled {
                        pal.accent_tint
                    } else {
                        pal.warn_bg
                    },
                    if view.settings.autorecover_enabled {
                        pal.accent_border()
                    } else {
                        pal.warn_border()
                    },
                    if view.settings.autorecover_enabled {
                        pal.brand_ink()
                    } else {
                        pal.warn_fg
                    },
                );
                ui.add_space(8.0);
                if ui_kit::compact_button(ui, "调整异常恢复设置").clicked() {
                    ui_state.active_tab = BackupCenterTab::Settings;
                    ui_state.clear_on_tab_switch();
                    actions.push(BackupCenterAction::SelectTab(BackupCenterTab::Settings));
                }
                ui.add_space(32.0);
            });
        });
        return;
    }

    // 顶部提示与「清空全部草稿」操作栏（窄宽下自动折行，避免文字与按钮重叠裁切）
    egui::Frame::NONE
        .fill(pal.warn_bg)
        .stroke(Stroke::new(tokens::stroke::HAIR, pal.warn_border()))
        .corner_radius(tokens::surface::PILL_R)
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            let banner_w = (ui.available_width() - 2.0).max(200.0);
            ui.set_width(banner_w);
            let banner_text = format!(
                "检测到 {} 份异常退出前未保存的文档草稿，恢复后将以新标签页打开，不会覆盖原文件。",
                view.crash_drafts.len()
            );
            let btn_reserve = if ui_state.confirm_clear_all_crash {
                172.0
            } else {
                116.0
            };
            if banner_w >= btn_reserve + 220.0 {
                ui.horizontal(|ui| {
                    let text_w = (banner_w - btn_reserve - tokens::space::L).max(160.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(text_w, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&banner_text)
                                        .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                                        .color(pal.warn_fg),
                                )
                                .wrap(),
                            );
                        },
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        render_clear_all_crash_controls(ui, ui_state, actions);
                    });
                });
            } else {
                ui.add(
                    egui::Label::new(
                        RichText::new(&banner_text)
                            .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                            .color(pal.warn_fg),
                    )
                    .wrap(),
                );
                ui.add_space(tokens::space::XS);
                ui.horizontal_wrapped(|ui| {
                    render_clear_all_crash_controls(ui, ui_state, actions);
                });
            }
        });

    let list_h = (ui.clip_rect().bottom() - ui.cursor().top() - 4.0)
        .clamp(180.0, body_h);
    egui::ScrollArea::vertical()
        .id_salt("backup_crash_drafts_scroll")
        .max_height(list_h)
        .min_scrolled_height(list_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(240.0));
            ui.spacing_mut().item_spacing.y = tokens::space::L;
            for draft in &view.crash_drafts {
                render_crash_draft_card(ui, pal, draft, ui_state, actions);
            }
        });
}

fn render_crash_draft_card(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    draft: &CrashDraftItem,
    ui_state: &mut BackupCenterUiState,
    actions: &mut Vec<BackupCenterAction>,
) {
    let asking_pw =
        ui_state.crash_password_token.as_deref() == Some(draft.token.as_str());
    let confirming_del =
        ui_state.confirm_delete_crash.as_deref() == Some(draft.token.as_str());

    egui::Frame::NONE
        .fill(pal.card_bg)
        .stroke(Stroke::new(
            tokens::stroke::HAIR,
            if asking_pw {
                pal.accent
            } else {
                pal.card_border
            },
        ))
        .corner_radius(tokens::surface::CARD_R)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(200.0));
            ui.spacing_mut().item_spacing.y = tokens::space::M;

            // 标题与元信息（先为右侧时间/体积预留空间，避免窄宽下长文件名挤出右侧信息）
            let header_w = ui.available_width().max(180.0);
            ui.allocate_ui_with_layout(
                Vec2::new(header_w, 24.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = tokens::space::M;
                    ui.label(
                        RichText::new(format!(
                            "{} · 保存于 {}",
                            format_bytes(draft.size_bytes),
                            draft.saved_time_label
                        ))
                        .size(tokens::text::SMALL)
                        .color(pal.text_weak),
                    );
                    if draft.is_encrypted {
                        paint_badge(ui, "已加密", pal.warn_bg, pal.warn_border(), pal.warn_fg);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = tokens::space::M;
                        let (ir, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
                        ui.painter().rect(
                            ir,
                            5.0,
                            pal.warn_bg,
                            Stroke::new(tokens::stroke::HAIR, pal.warn_border()),
                            egui::StrokeKind::Inside,
                        );
                        ui_icons::draw_mono(ui.painter(), ir.shrink(4.0), Icon::Sheet, pal.warn_fg);
                        ui.add(
                            egui::Label::new(
                                RichText::new(&draft.title)
                                    .font(ui_kit::medium_in(ui.ctx(), tokens::text::TITLE))
                                    .color(pal.text),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&draft.title);
                    });
                },
            );

            let orig = draft
                .original_path
                .as_deref()
                .unwrap_or("未命名文档（尚未保存到磁盘）");
            ui.add(
                egui::Label::new(
                    RichText::new(format!("原位置：{orig}"))
                        .size(tokens::text::SMALL)
                        .color(pal.text_weak),
                )
                .truncate(),
            )
            .on_hover_text(orig);

            // 内联加密草稿密码输入
            if asking_pw {
                egui::Frame::NONE
                    .fill(pal.surface_subtle())
                    .stroke(Stroke::new(tokens::stroke::HAIR, pal.accent_border()))
                    .corner_radius(tokens::surface::PILL_R)
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width((ui.available_width() - 2.0).max(160.0));
                        ui.horizontal(|ui| {
                            let pw_w = (ui.available_width() - 160.0).max(140.0);
                            let pw_resp = ui
                                .allocate_ui(Vec2::new(pw_w, 34.0), |ui| {
                                    ui_kit::password_input(
                                        ui,
                                        ("backup_crash_pw", &draft.token),
                                        &mut ui_state.crash_password,
                                        "输入文档打开密码以解密恢复",
                                    )
                                })
                                .inner;
                            let enter = ui_kit::text_edit_enter_submitted(ui, &pw_resp);
                            if enter || ui_kit::compact_primary_button(ui, "确认恢复").clicked() {
                                let pw = std::mem::take(&mut ui_state.crash_password);
                                ui_state.crash_password_token = None;
                                actions.push(BackupCenterAction::RecoverCrashDraft {
                                    token: draft.token.clone(),
                                    password: Some(pw),
                                });
                            }
                            if ui_kit::compact_button(ui, "取消").clicked() {
                                ui_state.crash_password.clear();
                                ui_state.crash_password_token = None;
                            }
                        });
                    });
            }

            // 操作按钮栏
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(tokens::space::M, tokens::space::XS);
                if ui_kit::compact_primary_button(ui, "恢复为新标签").clicked() {
                    ui_state.clear_confirmations();
                    if draft.is_encrypted {
                        if asking_pw && !ui_state.crash_password.is_empty() {
                            let pw = std::mem::take(&mut ui_state.crash_password);
                            ui_state.crash_password_token = None;
                            actions.push(BackupCenterAction::RecoverCrashDraft {
                                token: draft.token.clone(),
                                password: Some(pw),
                            });
                        } else {
                            ui_state.crash_password.clear();
                            ui_state.crash_password_token = Some(draft.token.clone());
                        }
                    } else {
                        actions.push(BackupCenterAction::RecoverCrashDraft {
                            token: draft.token.clone(),
                            password: None,
                        });
                    }
                }
                if ui_kit::compact_button(ui, "另存为副本").clicked() {
                    ui_state.clear_confirmations();
                    actions.push(BackupCenterAction::ExportCrashDraft {
                        token: draft.token.clone(),
                    });
                }
                if ui_kit::compact_danger_button(ui, "删除草稿").clicked() {
                    ui_state.clear_confirmations();
                    ui_state.confirm_delete_crash = Some(draft.token.clone());
                }
            });

            // 单条删除二次确认（窄宽下自动折行，不与按钮重叠）
            if confirming_del {
                egui::Frame::NONE
                    .fill(pal.err_bg)
                    .stroke(Stroke::new(tokens::stroke::HAIR, pal.err_border()))
                    .corner_radius(tokens::surface::PILL_R)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        let bar_w = (ui.available_width() - 2.0).max(160.0);
                        ui.set_width(bar_w);
                        let msg = "确认永久删除这份未保存草稿？删除后无法找回。";
                        if bar_w >= 340.0 {
                            ui.horizontal(|ui| {
                                let text_w = (bar_w - 148.0).max(140.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(text_w, 0.0),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(msg)
                                                    .size(tokens::text::BODY)
                                                    .color(pal.err_fg),
                                            )
                                            .wrap(),
                                        );
                                    },
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui_kit::compact_button(ui, "取消").clicked() {
                                            ui_state.confirm_delete_crash = None;
                                        }
                                        if ui_kit::compact_danger_button(ui, "确认删除").clicked() {
                                            ui_state.confirm_delete_crash = None;
                                            actions.push(BackupCenterAction::DeleteCrashDraft {
                                                token: draft.token.clone(),
                                            });
                                        }
                                    },
                                );
                            });
                        } else {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(msg)
                                        .size(tokens::text::BODY)
                                        .color(pal.err_fg),
                                )
                                .wrap(),
                            );
                            ui.add_space(tokens::space::XS);
                            ui.horizontal_wrapped(|ui| {
                                if ui_kit::compact_danger_button(ui, "确认删除").clicked() {
                                    ui_state.confirm_delete_crash = None;
                                    actions.push(BackupCenterAction::DeleteCrashDraft {
                                        token: draft.token.clone(),
                                    });
                                }
                                if ui_kit::compact_button(ui, "取消").clicked() {
                                    ui_state.confirm_delete_crash = None;
                                }
                            });
                        }
                    });
            }
        });
}

fn render_clear_all_crash_controls(
    ui: &mut egui::Ui,
    ui_state: &mut BackupCenterUiState,
    actions: &mut Vec<BackupCenterAction>,
) {
    if ui_state.confirm_clear_all_crash {
        if ui_kit::compact_button(ui, "取消").clicked() {
            ui_state.confirm_clear_all_crash = false;
        }
        if ui_kit::compact_danger_button(ui, "确认清空全部").clicked() {
            ui_state.confirm_clear_all_crash = false;
            ui_state.confirm_delete_crash = None;
            actions.push(BackupCenterAction::ClearAllCrashDrafts);
        }
    } else if ui_kit::compact_danger_button(ui, "清空全部草稿").clicked() {
        ui_state.clear_confirmations();
        ui_state.confirm_clear_all_crash = true;
    }
}

// ============================================================================
// 标签页 4：备份设置
// ============================================================================

fn render_settings_tab(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    view: &BackupCenterView,
    ui_state: &mut BackupCenterUiState,
    body_h: f32,
    actions: &mut Vec<BackupCenterAction>,
) {
    let mut next: BackupSettingsView = view.settings;

    egui::ScrollArea::vertical()
        .id_salt("backup_settings_scroll")
        .max_height(body_h)
        .min_scrolled_height(body_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(240.0));
            ui.spacing_mut().item_spacing.y = tokens::space::XL;

            // 卡片 1：定时增量备份与崩溃自动恢复
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width((ui.available_width() - 2.0).max(200.0));
                ui.spacing_mut().item_spacing.y = tokens::space::L;
                ui_kit::dialog_section_title(ui, "自动备份与异常恢复保护");

                ui.checkbox(&mut next.enabled, "启用定时本地增量备份");
                ui.label(
                    RichText::new(
                        "按内容块去重留存增量快照，支持已保存文档与未命名文档；文档无变化时不产生磁盘写入。",
                    )
                    .size(tokens::text::SMALL)
                    .color(pal.text_weak),
                );

                ui.add_enabled_ui(next.enabled, |ui| {
                    render_setting_row(ui, pal, "定时备份间隔", |ui| {
                        let choices: &[(u64, &str)] = &[
                            (60, "1 分钟"),
                            (180, "3 分钟"),
                            (300, "5 分钟"),
                            (600, "10 分钟"),
                            (900, "15 分钟"),
                            (1800, "30 分钟"),
                        ];
                        if let Some(val) = ui_kit::dialog_segmented_pills(
                            ui,
                            Some(next.interval_secs),
                            choices,
                        ) {
                            next.interval_secs = val;
                        }
                    });
                });

                ui.checkbox(&mut next.on_save, "每次保存文档时自动留存一份历史快照");

                ui.separator();

                ui.checkbox(&mut next.autorecover_enabled, "启用异常退出自动恢复保护");
                ui.add_enabled_ui(next.autorecover_enabled, |ui| {
                    render_setting_row(ui, pal, "异常恢复草稿间隔", |ui| {
                        let choices: &[(u64, &str)] = &[
                            (30, "30 秒"),
                            (60, "1 分钟"),
                            (180, "3 分钟"),
                            (300, "5 分钟"),
                            (600, "10 分钟"),
                        ];
                        if let Some(val) = ui_kit::dialog_segmented_pills(
                            ui,
                            Some(next.autorecover_secs),
                            choices,
                        ) {
                            next.autorecover_secs = val;
                        }
                    });
                });
            });

            // 卡片 2：保留策略与空间配额
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width((ui.available_width() - 2.0).max(200.0));
                ui.spacing_mut().item_spacing.y = tokens::space::L;
                ui_kit::dialog_section_title(ui, "保留策略与空间配额");

                render_setting_row(ui, pal, "单文档最多版本数", |ui| {
                    let choices: &[(usize, &str)] = &[
                        (10, "10 版"),
                        (20, "20 版"),
                        (50, "50 版"),
                        (100, "100 版"),
                        (200, "200 版"),
                    ];
                    if let Some(val) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(next.max_versions_per_doc),
                        choices,
                    ) {
                        next.max_versions_per_doc = val;
                    }
                });

                render_setting_row(ui, pal, "快照保留天数", |ui| {
                    let choices: &[(u32, &str)] = &[
                        (7, "7 天"),
                        (15, "15 天"),
                        (30, "30 天"),
                        (90, "90 天"),
                        (0, "永久"),
                    ];
                    if let Some(val) =
                        ui_kit::dialog_segmented_pills(ui, Some(next.retain_days), choices)
                    {
                        next.retain_days = val;
                    }
                });

                render_setting_row(ui, pal, "备份库总空间上限", |ui| {
                    let choices: &[(u32, &str)] = &[
                        (256, "256 MB"),
                        (512, "512 MB"),
                        (1024, "1 GB"),
                        (2048, "2 GB"),
                        (5120, "5 GB"),
                    ];
                    if let Some(val) =
                        ui_kit::dialog_segmented_pills(ui, Some(next.max_mb), choices)
                    {
                        next.max_mb = val;
                    }
                });

                ui.label(
                    RichText::new("已「收藏保护」的快照免于版本数量、保留天数和总空间配额的自动清理。")
                        .size(tokens::text::SMALL)
                        .color(pal.text_weak),
                );
            });

            // 卡片 3：存储统计、去重效率条与维护操作
            render_storage_stats_card(ui, pal, &view.usage, ui_state, actions);
        });

    if next != view.settings {
        actions.push(BackupCenterAction::UpdateSettings(next));
    }
}

fn render_setting_row(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    label: &str,
    add_control: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(tokens::space::L, tokens::space::XS);
        ui.allocate_ui_with_layout(
            Vec2::new(132.0, 24.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(
                    RichText::new(label)
                        .size(tokens::text::BODY)
                        .color(pal.text_weak),
                );
            },
        );
        add_control(ui);
    });
}

fn render_storage_stats_card(
    ui: &mut egui::Ui,
    pal: ThemePalette,
    usage: &VaultUsageView,
    ui_state: &mut BackupCenterUiState,
    actions: &mut Vec<BackupCenterAction>,
) {
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width((ui.available_width() - 2.0).max(200.0));
        ui.spacing_mut().item_spacing.y = tokens::space::L;
        ui_kit::dialog_section_title(ui, "存储空间与去重效率");

        // 指标概览
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(tokens::space::L, tokens::space::M);
            render_stat_tile(ui, pal, "备份文档数", &format!("{} 份", usage.doc_count));
            render_stat_tile(
                ui,
                pal,
                "历史快照数",
                &format!("{} 版（收藏 {}）", usage.snapshot_count, usage.pinned_count),
            );
            render_stat_tile(
                ui,
                pal,
                "逻辑总大小",
                &format_bytes(usage.total_logical_bytes),
            );
            render_stat_tile(
                ui,
                pal,
                "实际磁盘占用",
                &format_bytes(usage.total_stored_bytes),
            );
        });

        // 空间配额进度条 + 去重节省说明
        let ratio = usage.quota_usage_ratio();
        let saved_pct = usage.dedup_saved_percent();
        let bar_w = ui.available_width().max(180.0);
        let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 10.0), Sense::hover());
        ui.painter().rect(
            bar_rect,
            5.0,
            pal.page_bg,
            Stroke::new(tokens::stroke::HAIR, pal.card_border),
            egui::StrokeKind::Inside,
        );
        if ratio > 0.002 {
            let fill_col = if usage.pinned_exceeds_quota || ratio >= 0.90 {
                pal.warn_fg
            } else {
                pal.accent
            };
            let fill_w = (bar_rect.width() * ratio).max(6.0).min(bar_rect.width());
            let fill_rect =
                Rect::from_min_size(bar_rect.min, Vec2::new(fill_w, bar_rect.height()));
            ui.painter().rect_filled(fill_rect, 5.0, fill_col);
        }

        ui.horizontal_wrapped(|ui| {
            let quota_label = if usage.quota_bytes > 0 {
                format!(
                    "配额占用：{} / {}（{:.0}%）",
                    format_bytes(usage.total_stored_bytes),
                    format_bytes(usage.quota_bytes),
                    ratio * 100.0
                )
            } else {
                format!("实际占用：{}", format_bytes(usage.total_stored_bytes))
            };
            ui.label(
                RichText::new(quota_label)
                    .size(tokens::text::SMALL)
                    .color(pal.text_weak),
            );
            ui.label(
                RichText::new("·")
                    .size(tokens::text::SMALL)
                    .color(pal.text_muted),
            );
            ui.label(
                RichText::new(format!(
                    "增量去重已节省 {}（{:.1}%）",
                    format_bytes(usage.dedup_saved_bytes),
                    saved_pct
                ))
                .font(ui_kit::medium_in(ui.ctx(), tokens::text::SMALL))
                .color(pal.brand_ink()),
            );
        });

        if usage.pinned_exceeds_quota {
            render_callout_banner(
                ui,
                pal,
                "已收藏保护的快照总占用已超出当前配额上限。常规过期快照已全部清理，如需进一步释放空间，请取消部分收藏或调大备份库总空间上限。",
                false,
                true,
            );
        }

        if !usage.backup_dir_display.is_empty() {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("存储路径：")
                        .size(tokens::text::SMALL)
                        .color(pal.text_weak),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(&usage.backup_dir_display)
                            .monospace()
                            .size(tokens::text::SMALL)
                            .color(pal.text),
                    )
                    .truncate(),
                )
                .on_hover_text(&usage.backup_dir_display);
            });
        }

        // 维护按钮行
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(tokens::space::M, tokens::space::M);
            if ui_kit::compact_button(ui, "立即清理过期快照")
                .on_hover_text("按当前保留策略清理过期/超额快照并回收未引用数据块（保留已收藏快照）")
                .clicked()
            {
                ui_state.clear_confirmations();
                ui_state.confirm_cleanup_expired = true;
            }
            if ui_kit::compact_button(ui, "校验并重建索引")
                .on_hover_text("重新扫描所有快照元数据、校验完整性并重建本地目录索引")
                .clicked()
            {
                ui_state.clear_confirmations();
                actions.push(BackupCenterAction::VerifyAndRebuildCatalog);
            }
            if ui_kit::compact_button(ui, "打开本地备份文件夹")
                .on_hover_text("在资源管理器中打开 CELLAN 本地备份存储目录")
                .clicked()
            {
                actions.push(BackupCenterAction::OpenBackupFolder);
            }
        });

        // 清理过期快照二次确认条
        if ui_state.confirm_cleanup_expired {
            egui::Frame::NONE
                .fill(pal.warn_bg)
                .stroke(Stroke::new(tokens::stroke::HAIR, pal.warn_border()))
                .corner_radius(tokens::surface::PILL_R)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width((ui.available_width() - 2.0).max(160.0));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(
                                "确认按当前保留策略清理过期及超额快照？已收藏保护的快照不会被删除。",
                            )
                            .size(tokens::text::BODY)
                            .color(pal.warn_fg),
                        );
                        if ui_kit::compact_primary_button(ui, "确认清理").clicked() {
                            ui_state.confirm_cleanup_expired = false;
                            actions.push(BackupCenterAction::CleanupExpired);
                        }
                        if ui_kit::compact_button(ui, "取消").clicked() {
                            ui_state.confirm_cleanup_expired = false;
                        }
                    });
                });
        }
    });
}

fn render_stat_tile(ui: &mut egui::Ui, pal: ThemePalette, title: &str, value: &str) {
    egui::Frame::NONE
        .fill(pal.card_bg)
        .stroke(Stroke::new(tokens::stroke::HAIR, pal.card_border))
        .corner_radius(tokens::surface::PILL_R)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(136.0);
            ui.label(
                RichText::new(title)
                    .size(tokens::text::SMALL)
                    .color(pal.text_weak),
            );
            ui.label(
                RichText::new(value)
                    .font(ui_kit::medium_in(ui.ctx(), tokens::text::TITLE))
                    .color(pal.text),
            );
        });
}
