//! WPS 网格锚定切片器、可视化周期条日程表、切片器设置与报表连接（Batch 3E）：
//! - 卡片坐标绑定工作表网格坐标系，随滚动/缩放联动，支持右下角拖拽调宽/高
//! - 标题栏「多选」切换、清除筛选、⚙ 设置（标题/列数/6 套主题色/报表连接）、删除
//! - 点击筛选写入非侵入式 `options.slicer_filters`，绝不强行向透视表插入可见页筛选行
//! - 可视化日历周期条日程表（年/季度/月/日粒度切换 + 周期瓦片单击/Shift 区间选 + 起止微调）
//! - 报表连接对话框：将单个切片器/日程表绑定到多张同源透视表并自动共享 PivotCache

use super::{
    GroupBy, PivotSlicerSpec, PivotTableModel, grid_filter, next_pivot_id,
};
use crate::{SheetApp, theme, ui_kit};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::model::Value;
use sheetcore::pivot::{member_caption, member_is_selected};
use sheetcore::undo::PivotUndoEdit;
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Debug)]
pub(crate) struct PivotSlicerSettingsDialog {
    pub pivot_id: u64,
    pub slicer_id: u64,
    pub title: String,
    pub columns: u8,
    pub style_preset: u8,
    pub timeline: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PivotReportConnectionsDialog {
    pub host_pivot_id: u64,
    pub slicer_id: u64,
    pub slicer_title: String,
    /// `(pivot_id, pivot_name, sheet_name, checked)`
    pub candidates: Vec<(u64, String, String, bool)>,
}

const SLICER_STYLE_NAMES: [(&str, &str); 6] = [
    ("钴蓝", "Cobalt"),
    ("翡翠绿", "Emerald"),
    ("暖阳橙", "Amber"),
    ("石墨灰", "Slate"),
    ("靛蓝", "Indigo"),
    ("青碧", "Teal"),
];

fn slicer_preset_colors(
    preset: u8,
    pal: theme::ThemePalette,
) -> (Color32, Color32, Color32, Color32) {
    // (accent, header_bg, active_fill, active_fg)
    if pal.theme == theme::AppTheme::HighContrast {
        return (pal.accent, pal.surface_subtle(), pal.accent_tint, pal.accent);
    }
    let dark = pal.theme.is_dark();
    let accent = match (preset, dark) {
        // 1: Emerald (CELLAN 翡翠绿)
        (1, false) => Color32::from_rgb(4, 120, 87),
        (1, true) => Color32::from_rgb(52, 211, 153),
        // 2: Warm Amber (暖阳橙)
        (2, false) => Color32::from_rgb(180, 83, 9),
        (2, true) => Color32::from_rgb(251, 191, 36),
        // 3: Graphite Slate (石墨灰)
        (3, false) => Color32::from_rgb(71, 85, 105),
        (3, true) => Color32::from_rgb(148, 163, 184),
        // 4: Indigo (CELLAN 靛蓝)
        (4, false) => Color32::from_rgb(79, 70, 229),
        (4, true) => Color32::from_rgb(129, 140, 248),
        // 5: Teal (CELLAN 青碧)
        (5, false) => Color32::from_rgb(15, 118, 110),
        (5, true) => Color32::from_rgb(45, 212, 191),
        // 0 / default: Cobalt (CELLAN 钴蓝)
        (_, false) => Color32::from_rgb(37, 99, 235),
        (_, true) => Color32::from_rgb(96, 165, 250),
    };
    let header_bg = pal
        .surface_subtle()
        .lerp_to_gamma(accent, if dark { 0.16 } else { 0.11 });
    let active_fill = pal
        .card_bg
        .lerp_to_gamma(accent, if dark { 0.24 } else { 0.15 });
    let active_fg = if dark { pal.text } else { accent };
    (accent, header_bg, active_fill, active_fg)
}

struct TimelineBucket {
    label: String,
    group_header: String,
    start_iso: String,
    end_iso: String,
    keys: Vec<String>,
}

fn build_timeline_buckets(
    dates: &[((i32, u32, u32), &String)],
    level: u8,
) -> Vec<TimelineBucket> {
    let en = crate::i18n::is_en();
    const EN_MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut map: BTreeMap<(i32, u32, u32), (String, String, String, String, Vec<String>)> =
        BTreeMap::new();
    for &((y, m, d), key) in dates {
        let yr_grp = if en { format!("{y} ") } else { format!("{y}年") };
        let (bk, label, grp, lo, hi) = match level {
            0 => (
                (y, 0, 0),
                if en { format!("{y}") } else { format!("{y}年") },
                String::new(),
                format!("{y:04}-01-01"),
                format!("{y:04}-12-31"),
            ),
            1 => {
                let q = (m - 1) / 3 + 1;
                let sm = (q - 1) * 3 + 1;
                let em = q * 3;
                let ed = match em {
                    3 | 12 => 31,
                    _ => 30,
                };
                (
                    (y, q, 0),
                    format!("Q{q}"),
                    yr_grp,
                    format!("{y:04}-{sm:02}-01"),
                    format!("{y:04}-{em:02}-{ed:02}"),
                )
            }
            3 => (
                (y, m, d),
                format!("{m}/{d}"),
                yr_grp,
                format!("{y:04}-{m:02}-{d:02}"),
                format!("{y:04}-{m:02}-{d:02}"),
            ),
            _ => {
                let ed = match m {
                    1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                    4 | 6 | 9 | 11 => 30,
                    2 => {
                        if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                            29
                        } else {
                            28
                        }
                    }
                    _ => 30,
                };
                let m_lbl = if en {
                    EN_MONTHS
                        .get((m.saturating_sub(1)) as usize)
                        .copied()
                        .unwrap_or("?")
                        .to_string()
                } else {
                    format!("{m}月")
                };
                (
                    (y, m, 0),
                    m_lbl,
                    yr_grp,
                    format!("{y:04}-{m:02}-01"),
                    format!("{y:04}-{m:02}-{ed:02}"),
                )
            }
        };
        map.entry(bk)
            .and_modify(|e| e.4.push(key.clone()))
            .or_insert_with(|| (label, grp, lo, hi, vec![key.clone()]));
    }
    map.into_values()
        .map(|(label, group_header, start_iso, end_iso, keys)| TimelineBucket {
            label,
            group_header,
            start_iso,
            end_iso,
            keys,
        })
        .collect()
}

pub(super) fn slicer_active_keep(model: &PivotTableModel, col: u32) -> Vec<String> {
    if let Some(f) = model.spec.filters.iter().find(|f| f.col == col) {
        f.keep.clone()
    } else {
        model
            .options
            .slicer_filters
            .get(&col)
            .cloned()
            .unwrap_or_default()
    }
}

pub(super) fn set_slicer_keep_non_intrusive(model: &mut PivotTableModel, col: u32, keep: Vec<String>) {
    if let Some(f) = model.spec.filters.iter_mut().find(|f| f.col == col) {
        f.keep = keep;
        model.options.slicer_filters.remove(&col);
    } else if keep.is_empty() {
        model.options.slicer_filters.remove(&col);
    } else {
        model.options.slicer_filters.insert(col, keep);
    }
}

impl SheetApp {
    pub(crate) fn open_pivot_report_connections_dialog(&mut self, host_pid: u64, slicer_id: u64) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == host_pid) else {
            return;
        };
        let host = &self.wb.pivots[pidx];
        let Some(sl) = host.options.slicers.iter().find(|s| s.id == slicer_id) else {
            return;
        };
        let cache = sl.cache_name.clone();
        let src_sheet = host.source_sheet.clone();
        let src_rect = host.spec.source;
        let sl_title = sl.title.clone();
        let mut candidates = Vec::new();
        for p in &self.wb.pivots {
            let same_source = p.source_sheet.eq_ignore_ascii_case(&src_sheet)
                && p.spec.source == src_rect;
            if !same_source {
                continue;
            }
            let connected = p.id == host_pid
                || (!cache.is_empty()
                    && p.options
                        .slicers
                        .iter()
                        .any(|s| s.cache_name == cache));
            let sh_name = self
                .wb
                .sheets
                .get(p.target_sheet)
                .map(|s| s.name.clone())
                .unwrap_or_default();
            candidates.push((p.id, p.name.clone(), sh_name, connected));
        }
        self.pivot_ui.report_connections_dialog = Some(PivotReportConnectionsDialog {
            host_pivot_id: host_pid,
            slicer_id,
            slicer_title: sl_title,
            candidates,
        });
    }

    pub(crate) fn apply_pivot_report_connections(
        &mut self,
        host_pid: u64,
        slicer_id: u64,
        connected_pids: &[u64],
    ) {
        if self.edit_blocked() {
            return;
        }
        let Some(hidx) = self.wb.pivots.iter().position(|p| p.id == host_pid) else {
            return;
        };
        let Some(sidx) = self.wb.pivots[hidx]
            .options
            .slicers
            .iter()
            .position(|s| s.id == slicer_id)
        else {
            return;
        };
        let pivots_before = self.wb.pivots.clone();
        let removed_before = self.wb.pivots_removed_parts.clone();

        // 确保宿主切片器拥有稳定共享 cache_name 与 shared imported_cache 标识
        let mut host_sl = self.wb.pivots[hidx].options.slicers[sidx].clone();
        if host_sl.native_name.is_empty() {
            let stem = if host_sl.timeline { "Timeline" } else { "Slicer" };
            host_sl.native_name = format!("{stem}_{}", host_sl.id);
        }
        if host_sl.cache_name.is_empty() {
            host_sl.cache_name = format!("{}_Cache", host_sl.native_name);
        }
        let shared_cache_name = host_sl.cache_name.clone();
        let shared_cache_key = self.wb.pivots[hidx]
            .imported_cache
            .clone()
            .unwrap_or_else(|| format!("cellan_shared_cache_{}", host_pid));
        self.wb.pivots[hidx].imported_cache = Some(shared_cache_key.clone());
        self.wb.pivots[hidx].options.slicers[sidx] = host_sl.clone();
        self.wb.pivots[hidx].modified = true;

        let active_keep = slicer_active_keep(&self.wb.pivots[hidx], host_sl.col);
        let host_target_sheet = self.wb.pivots[hidx].target_sheet;
        let host_sheet_id = self.wb.sheets.get(host_target_sheet).map(|s| s.identity);
        let mut to_recompute = Vec::new();

        for p in &mut self.wb.pivots {
            if p.id == host_pid {
                continue;
            }
            let want = connected_pids.contains(&p.id);
            let existing = p
                .options
                .slicers
                .iter()
                .position(|s| s.cache_name == shared_cache_name);
            if want {
                p.imported_cache = Some(shared_cache_key.clone());
                if existing.is_none() {
                    let mut linked = host_sl.clone();
                    linked.id = next_pivot_id();
                    if linked.display_sheet.is_none() {
                        linked.display_sheet = host_sheet_id;
                    }
                    p.options.slicers.push(linked);
                }
                set_slicer_keep_non_intrusive(p, host_sl.col, active_keep.clone());
                p.modified = true;
                to_recompute.push(p.id);
            } else if let Some(pos) = existing {
                p.options.slicers.remove(pos);
                p.options.slicer_filters.remove(&host_sl.col);
                p.modified = true;
                to_recompute.push(p.id);
            }
        }

        let target_sheet = self.wb.pivots[hidx].target_sheet;
        if to_recompute.is_empty() {
            if self.wb.pivots != pivots_before {
                self.commit_pivot_tx(
                    "更新切片器报表连接".to_string(),
                    (self.sheet_idx, self.sel.0, self.sel.1),
                    PivotUndoEdit {
                        relocation: None,
                        target_sheet,
                        inserted_sheets: Vec::new(),
                        linked_charts: Vec::new(),
                        deltas: Vec::new(),
                        col_widths: Vec::new(),
                        pivots_before,
                        pivots_after: self.wb.pivots.clone(),
                        removed_before,
                        removed_after: self.wb.pivots_removed_parts.clone(),
                    },
                );
            }
        } else {
            self.pivot_ui.pending_undo_pivots_before = Some(pivots_before);
            for pid in to_recompute {
                self.recompute_pivot_by_id(pid, "更新切片器报表连接", true);
            }
        }
        self.status = "已更新切片器报表连接".into();
    }

    pub(crate) fn draw_pivot_slicer_settings_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.pivot_ui.slicer_settings_dialog.take() else {
            return;
        };
        let mut open = true;
        let mut apply = false;
        let mut close_now = false;
        let mut open_connections = false;

        let win_title = if dlg.timeline {
            crate::i18n::pick("日程表设置", "Timeline Settings")
        } else {
            crate::i18n::pick("切片器设置", "Slicer Settings")
        };
        let pal = theme::palette();
        ui_kit::window(ctx, win_title, 412.0)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;

                // 卡片 1：常规属性（标题与列数）
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(
                        ui,
                        crate::i18n::pick("常规设置", "General"),
                    );
                    egui::Grid::new("pivot_slicer_cfg_grid")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(crate::i18n::pick("标题：", "Caption:"));
                            let title_resp = ui_kit::singleline_input(
                                ui,
                                &mut dlg.title,
                                236.0,
                                crate::i18n::pick("输入控件标题", "Enter caption"),
                            );
                            if ui_kit::text_edit_enter_submitted(ui, &title_resp) {
                                apply = true;
                            }
                            ui.end_row();

                            if !dlg.timeline {
                                ui.label(crate::i18n::pick("按钮列数：", "Columns:"));
                                let mut c = dlg.columns.max(1) as u32;
                                if ui.add(egui::DragValue::new(&mut c).range(1..=6)).changed() {
                                    dlg.columns = c as u8;
                                }
                                ui.end_row();
                            }
                        });
                });

                // 卡片 2：CELLAN 现代主题色板
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(
                        ui,
                        crate::i18n::pick("样式配色", "Color Style"),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                        for (i, (zh, en)) in SLICER_STYLE_NAMES.iter().enumerate() {
                            let (acc, _, _, _) = slicer_preset_colors(i as u8, pal);
                            let selected = dlg.style_preset == i as u8;
                            let sel_fg = if pal.theme == theme::AppTheme::HighContrast {
                                pal.on_accent()
                            } else if pal.theme.is_dark() {
                                Color32::from_rgb(14, 18, 24)
                            } else {
                                Color32::WHITE
                            };
                            let label = crate::i18n::pick(zh, en);
                            let font = if selected {
                                ui_kit::medium_in(ui.ctx(), 11.5)
                            } else {
                                FontId::proportional(11.5)
                            };
                            let text_w = ui
                                .painter()
                                .layout_no_wrap(label.to_string(), font.clone(), pal.text)
                                .size()
                                .x;
                            let chip_w = (text_w + 26.0).max(66.0);
                            let (chip_r, chip_resp) =
                                ui.allocate_exact_size(Vec2::new(chip_w, 25.0), Sense::click());
                            if chip_resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let fill = if selected {
                                acc
                            } else if chip_resp.hovered() {
                                pal.hover
                            } else {
                                pal.card_bg
                            };
                            let border = if selected {
                                acc
                            } else if chip_resp.hovered() {
                                acc
                            } else {
                                pal.card_border
                            };
                            ui.painter().rect(
                                chip_r,
                                5.0,
                                fill,
                                Stroke::new(if selected { 1.4_f32 } else { 1.0_f32 }, border),
                                egui::StrokeKind::Inside,
                            );
                            let dot_c = Pos2::new(chip_r.left() + 10.0, chip_r.center().y);
                            ui.painter().circle_filled(
                                dot_c,
                                4.0,
                                if selected { sel_fg } else { acc },
                            );
                            ui.painter().text(
                                Pos2::new(chip_r.left() + 19.0, chip_r.center().y),
                                Align2::LEFT_CENTER,
                                label,
                                font,
                                if selected { sel_fg } else { pal.text },
                            );
                            if chip_resp.clicked() {
                                dlg.style_preset = i as u8;
                            }
                        }
                    });
                });

                // 卡片 3：跨透视表报表连接
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(
                        ui,
                        crate::i18n::pick("报表连接", "Report Connections"),
                    );
                    ui.label(
                        egui::RichText::new(crate::i18n::pick(
                            "可将此控件联动绑定至多张同源数据透视表。",
                            "Link this control to filter multiple PivotTables sharing the same source.",
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    );
                    if ui_kit::secondary_button(
                        ui,
                        crate::i18n::pick(
                            "管理报表连接…",
                            "Manage Report Connections…",
                        ),
                    )
                    .clicked()
                    {
                        open_connections = true;
                    }
                });

                ui_kit::footer(ui, |ui| {
                    if ui_kit::secondary_button(ui, crate::i18n::pick("取消", "Cancel")).clicked() {
                        close_now = true;
                    }
                    if ui_kit::primary_button(ui, crate::i18n::pick("确定", "OK")).clicked() {
                        apply = true;
                    }
                });
            });

        if open_connections {
            self.open_pivot_report_connections_dialog(dlg.pivot_id, dlg.slicer_id);
            return;
        }
        if apply && !self.edit_blocked() {
            if let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == dlg.pivot_id)
                && let Some(sidx) = self.wb.pivots[pidx]
                    .options
                    .slicers
                    .iter()
                    .position(|s| s.id == dlg.slicer_id)
            {
                let pivots_before = self.wb.pivots.clone();
                let removed_before = self.wb.pivots_removed_parts.clone();
                let cache = self.wb.pivots[pidx].options.slicers[sidx].cache_name.clone();
                let target_sheet = self.wb.pivots[pidx].target_sheet;
                let title = dlg.title.trim().to_string();
                for p in &mut self.wb.pivots {
                    for s in &mut p.options.slicers {
                        let same = (p.id == dlg.pivot_id && s.id == dlg.slicer_id)
                            || (!cache.is_empty() && s.cache_name == cache);
                        if same {
                            if !title.is_empty() {
                                s.title = title.clone();
                            }
                            s.columns = dlg.columns.clamp(1, 6);
                            s.style_preset = dlg.style_preset.min(5);
                            p.modified = true;
                        }
                    }
                }
                if self.wb.pivots != pivots_before {
                    self.commit_pivot_tx(
                        "修改切片器设置".to_string(),
                        (self.sheet_idx, self.sel.0, self.sel.1),
                        PivotUndoEdit {
                            relocation: None,
                            target_sheet,
                            inserted_sheets: Vec::new(),
                            linked_charts: Vec::new(),
                            deltas: Vec::new(),
                            col_widths: Vec::new(),
                            pivots_before,
                            pivots_after: self.wb.pivots.clone(),
                            removed_before,
                            removed_after: self.wb.pivots_removed_parts.clone(),
                        },
                    );
                }
            }
            return;
        }
        if !close_now && open {
            self.pivot_ui.slicer_settings_dialog = Some(dlg);
        }
    }

    pub(crate) fn draw_pivot_report_connections_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.pivot_ui.report_connections_dialog.take() else {
            return;
        };
        let mut open = true;
        let mut apply = false;
        let mut close_now = false;

        let rc_title = if crate::i18n::is_en() {
            format!("Report Connections ({})", dlg.slicer_title)
        } else {
            format!("报表连接（{}）", dlg.slicer_title)
        };
        let pal = theme::palette();
        ui_kit::window(ctx, &rc_title, 440.0)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(
                        ui,
                        crate::i18n::pick("同源数据透视表", "Connected PivotTables"),
                    );
                    ui.label(
                        egui::RichText::new(crate::i18n::pick(
                            "勾选要由该切片器/日程表联动筛选的同源数据透视表：",
                            "Select PivotTables with the same data source to connect:",
                        ))
                        .size(11.5)
                        .color(pal.text_weak),
                    );
                    ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                        let list_w = ui.available_width().max(120.0);
                        ui.set_min_width(list_w);
                        ui.set_max_width(list_w);
                        let base_widgets = ui.visuals().widgets.clone();
                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("prc_pivots_list")
                            .max_height(180.0)
                            .min_scrolled_height(120.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.visuals_mut().widgets = base_widgets;
                                ui.spacing_mut().item_spacing.y = 2.0;
                                if dlg.candidates.is_empty() {
                                    ui.add_space(6.0);
                                    ui.label(
                                        egui::RichText::new(crate::i18n::pick(
                                            "暂无可连接的同源数据透视表",
                                            "No PivotTables with the same data source available",
                                        ))
                                        .size(11.5)
                                        .color(pal.text_weak),
                                    );
                                }
                                for (pid, pname, sh_name, checked) in &mut dlg.candidates {
                                    let is_host = *pid == dlg.host_pivot_id;
                                    let row_lbl = if crate::i18n::is_en() {
                                        format!(
                                            "{pname} (Sheet: {sh_name}){}",
                                            if is_host { " [Host]" } else { "" }
                                        )
                                    } else {
                                        format!(
                                            "{pname}（工作表：{sh_name}）{}",
                                            if is_host { " [宿主]" } else { "" }
                                        )
                                    };
                                    let row_w = ui.available_width().max(120.0);
                                    let resp = ui_kit::check_row(ui, &row_lbl, *checked, !is_host, row_w);
                                    if !is_host && resp.clicked() {
                                        *checked = !*checked;
                                    }
                                }
                            });
                    });
                });

                ui_kit::footer(ui, |ui| {
                    if ui_kit::secondary_button(ui, crate::i18n::pick("取消", "Cancel")).clicked() {
                        close_now = true;
                    }
                    if ui_kit::primary_button(ui, crate::i18n::pick("确定", "OK")).clicked() {
                        apply = true;
                    }
                });
            });

        if apply {
            let chosen: Vec<u64> = dlg
                .candidates
                .iter()
                .filter_map(|(pid, _, _, c)| (*c).then_some(*pid))
                .collect();
            self.apply_pivot_report_connections(dlg.host_pivot_id, dlg.slicer_id, &chosen);
            return;
        }
        if !close_now && open {
            self.pivot_ui.report_connections_dialog = Some(dlg);
        }
    }

    pub(crate) fn draw_modern_pivot_slicers(&mut self, ctx: &egui::Context) {
        let sheet_idx = self.sheet_idx;
        let pal = theme::palette();
        let blocked = self.is_edit_blocked()
            || self.chrome.dialog_modal
            || ui_kit::is_dialog_blocking(ctx);
        let mut to_refresh: Vec<(u64, u32, Vec<String>, Option<Option<(String, String)>>)> =
            Vec::new();
        let mut drawn = HashSet::new();
        let mut remove_slicer: Option<(u64, u64, String)> = None;
        let mut open_settings: Option<PivotSlicerSettingsDialog> = None;

        // 网格坐标锚点（无网格信息时如无头测试回退到 1:1 屏幕坐标）
        let grid_anchor = self.pivot_ui.last_grid_origin;
        let mut rendered_slicer_rows = 0usize;

        for pidx in 0..self.wb.pivots.len() {
            if self.wb.pivots[pidx].options.slicers.is_empty() {
                continue;
            }
            let pid = self.wb.pivots[pidx].id;
            let model_snap = Self::clone_pivot_light(&self.wb.pivots[pidx]);
            let slicers_snap = model_snap.options.slicers.clone();

            for (si, mut sl) in slicers_snap.into_iter().enumerate() {
                if !sl
                    .display_sheet
                    .map_or(model_snap.target_sheet == sheet_idx, |id| {
                        id == self.wb.sheet(sheet_idx).identity
                    })
                {
                    continue;
                }
                if !sl.cache_name.is_empty()
                    && !drawn.insert((sl.native_name.clone(), sl.cache_name.clone()))
                {
                    continue;
                }
                let (screen_pos, scale, visible) = if let Some((ox, oy, sc, vis)) = grid_anchor {
                    let sc = sc.max(0.25);
                    let sp = Pos2::new(ox + sl.pos[0] * sc, oy + sl.pos[1] * sc);
                    let card_rect = Rect::from_min_size(
                        sp,
                        Vec2::new(sl.width * sc, sl.height.max(100.0) * sc),
                    );
                    (sp, sc, card_rect.intersects(vis))
                } else {
                    (Pos2::new(sl.pos[0], sl.pos[1]), 1.0_f32, true)
                };
                if !visible {
                    continue;
                }

                let items = self.distinct_items_for_col_arc(&model_snap, sl.col, &GroupBy::None);
                let existing_keep = slicer_active_keep(&self.wb.pivots[pidx], sl.col);
                let is_filtered = !existing_keep.is_empty();
                let saved: HashSet<&str> = existing_keep.iter().map(String::as_str).collect();
                let (accent, hdr_bg, active_fill, active_fg) =
                    slicer_preset_colors(sl.style_preset, pal);

                let area_id = egui::Id::new(("modern_slicer", pid, sl.id));
                let mut new_keep: Option<(Vec<String>, Option<Option<(String, String)>>)> = None;
                let mut drag_started = false;
                let mut drag_stopped = false;
                let card_w = sl.width.max(140.0);
                let card_h = sl.height.max(if sl.timeline { 126.0 } else { 130.0 });

                let area_resp = egui::Area::new(area_id)
                    .order(egui::Order::Middle)
                    .fixed_pos(screen_pos)
                    .constrain(grid_anchor.is_none())
                    .show(ctx, |ui| {
                        if let Some((_, _, _, vis)) = grid_anchor {
                            ui.set_clip_rect(vis);
                        }
                        let card_border = if pal.theme == theme::AppTheme::HighContrast {
                            pal.card_border
                        } else {
                            accent.gamma_multiply(0.55)
                        };
                        egui::Frame::NONE
                            .fill(pal.card_bg)
                            .stroke(Stroke::new(1.0_f32, card_border))
                            .corner_radius(7.0)
                            .shadow(ui_kit::card_shadow(pal, 8, 2))
                            .inner_margin(egui::Margin::same(0))
                            .show(ui, |ui| {
                                ui.set_width(card_w);
                                // 拖拽标题条
                                let (trect, tresp) = ui.allocate_exact_size(
                                    Vec2::new(card_w, 28.0),
                                    Sense::click_and_drag(),
                                );
                                ui.painter().rect_filled(
                                    trect,
                                    egui::CornerRadius {
                                        nw: 7,
                                        ne: 7,
                                        sw: 0,
                                        se: 0,
                                    },
                                    hdr_bg,
                                );
                                // 右上角操作区：关闭 | 设置 | 清除(若有) | 多选(切片器)
                                let mut right_cursor = trect.right() - 4.0;
                                // 关闭按钮（矢量图标）
                                let x_rect = Rect::from_min_max(
                                    Pos2::new(right_cursor - 20.0, trect.top() + 4.0),
                                    Pos2::new(right_cursor, trect.bottom() - 4.0),
                                );
                                right_cursor = x_rect.left() - 2.0;
                                let x_resp = ui.interact(
                                    x_rect,
                                    area_id.with("x"),
                                    if blocked { Sense::hover() } else { Sense::click() },
                                );
                                if !blocked && x_resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(x_rect, 4.0, pal.hover);
                                }
                                if !blocked
                                    && x_resp
                                        .on_hover_text(crate::i18n::pick(
                                            "删除此控件",
                                            "Delete this control",
                                        ))
                                        .clicked()
                                {
                                    remove_slicer = Some((pid, sl.id, sl.cache_name.clone()));
                                }
                                crate::ui_icons::draw_mono(
                                    ui.painter(),
                                    x_rect.shrink(3.0),
                                    crate::ui_icons::Icon::Close,
                                    pal.text_weak,
                                );

                                // 设置按钮（矢量齿轮图标）
                                let cfg_rect = Rect::from_min_max(
                                    Pos2::new(right_cursor - 20.0, trect.top() + 4.0),
                                    Pos2::new(right_cursor, trect.bottom() - 4.0),
                                );
                                right_cursor = cfg_rect.left() - 2.0;
                                let cfg_resp = ui.interact(
                                    cfg_rect,
                                    area_id.with("cfg"),
                                    if blocked { Sense::hover() } else { Sense::click() },
                                );
                                if !blocked && cfg_resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(cfg_rect, 4.0, pal.hover);
                                }
                                if !blocked
                                    && cfg_resp
                                        .on_hover_text(crate::i18n::pick(
                                            "设置标题、列数、配色与报表连接…",
                                            "Caption, columns, style, and report connections…",
                                        ))
                                        .clicked()
                                {
                                    open_settings = Some(PivotSlicerSettingsDialog {
                                        pivot_id: pid,
                                        slicer_id: sl.id,
                                        title: sl.title.clone(),
                                        columns: sl.columns.max(1),
                                        style_preset: sl.style_preset,
                                        timeline: sl.timeline,
                                    });
                                }
                                crate::ui_icons::draw_mono(
                                    ui.painter(),
                                    cfg_rect.shrink(3.5),
                                    crate::ui_icons::Icon::PivotOptions,
                                    pal.text_weak,
                                );

                                // 清除筛选按钮
                                if is_filtered {
                                    let clr_w = if crate::i18n::is_en() { 36.0 } else { 30.0 };
                                    let clr_rect = Rect::from_min_max(
                                        Pos2::new(right_cursor - clr_w, trect.top() + 4.0),
                                        Pos2::new(right_cursor, trect.bottom() - 4.0),
                                    );
                                    right_cursor = clr_rect.left() - 2.0;
                                    let clr_resp = ui.interact(
                                        clr_rect,
                                        area_id.with("clr"),
                                        if blocked { Sense::hover() } else { Sense::click() },
                                    );
                                    if !blocked && clr_resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                        ui.painter().rect_filled(clr_rect, 4.0, pal.hover);
                                    }
                                    if !blocked
                                        && clr_resp
                                            .on_hover_text(crate::i18n::pick(
                                                "清除此筛选",
                                                "Clear Filter",
                                            ))
                                            .clicked()
                                    {
                                        new_keep = Some((Vec::new(), Some(None)));
                                    }
                                    ui.painter().text(
                                        clr_rect.center(),
                                        Align2::CENTER_CENTER,
                                        crate::i18n::pick("清除", "Clear"),
                                        ui_kit::medium_in(ui.ctx(), 11.0),
                                        accent,
                                    );
                                }

                                // 切片器标题栏「多选」切换按钮
                                if !sl.timeline {
                                    let ms_w = if crate::i18n::is_en() { 36.0 } else { 32.0 };
                                    let ms_rect = Rect::from_min_max(
                                        Pos2::new(right_cursor - ms_w, trect.top() + 4.0),
                                        Pos2::new(right_cursor, trect.bottom() - 4.0),
                                    );
                                    right_cursor = ms_rect.left() - 4.0;
                                    let ms_resp = ui.interact(
                                        ms_rect,
                                        area_id.with("multi"),
                                        if blocked { Sense::hover() } else { Sense::click() },
                                    );
                                    if sl.multi_select {
                                        ui.painter().rect_filled(ms_rect, 3.0, active_fill);
                                        ui.painter().rect_stroke(
                                            ms_rect,
                                            3.0,
                                            Stroke::new(1.0_f32, accent),
                                            egui::StrokeKind::Inside,
                                        );
                                    } else if !blocked && ms_resp.hovered() {
                                        ui.painter().rect_filled(ms_rect, 3.0, pal.hover);
                                    }
                                    if !blocked && ms_resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    if !blocked
                                        && ms_resp
                                            .on_hover_text(crate::i18n::pick(
                                                "切换多选模式（Alt+S）",
                                                "Toggle Multi-Select (Alt+S)",
                                            ))
                                            .clicked()
                                    {
                                        sl.multi_select = !sl.multi_select;
                                    }
                                    ui.painter().text(
                                        ms_rect.center(),
                                        Align2::CENTER_CENTER,
                                        crate::i18n::pick("多选", "Multi"),
                                        if sl.multi_select {
                                            ui_kit::medium_in(ui.ctx(), 11.0)
                                        } else {
                                            FontId::proportional(11.0)
                                        },
                                        if sl.multi_select {
                                            active_fg
                                        } else {
                                            pal.text_weak
                                        },
                                    );
                                }

                                let title_clip = Rect::from_min_max(
                                    Pos2::new(trect.left() + 8.0, trect.top()),
                                    Pos2::new(
                                        right_cursor.max(trect.left() + 24.0),
                                        trect.bottom(),
                                    ),
                                );
                                ui.painter().with_clip_rect(title_clip).text(
                                    Pos2::new(trect.left() + 10.0, trect.center().y),
                                    Align2::LEFT_CENTER,
                                    &sl.title,
                                    ui_kit::medium_in(ui.ctx(), 12.0),
                                    pal.text,
                                );
                                if tresp.drag_started() && !blocked {
                                    drag_started = true;
                                }
                                if tresp.dragged() && !blocked {
                                    let d = tresp.drag_delta() / scale;
                                    sl.pos[0] = (sl.pos[0] + d.x).max(0.0);
                                    sl.pos[1] = (sl.pos[1] + d.y).max(0.0);
                                }
                                if tresp.drag_stopped() && !blocked {
                                    drag_stopped = true;
                                }

                                // 内容体
                                let body_h = (card_h - 44.0).max(70.0);
                                egui::Frame::NONE
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        if sl.timeline {
                                            // ===== 可视化日历周期条日程表 =====
                                            let has_dates = items.iter().any(|it| {
                                                sheetcore::pivot::member_date(&it.key).is_some()
                                            });
                                            let mut dates: Vec<_> =
                                                sheetcore::formula::with_date_system(
                                                    self.wb.date_system,
                                                    || {
                                                        items
                                                            .iter()
                                                            .filter_map(|it| {
                                                                if has_dates
                                                                    && sheetcore::pivot::member_date(
                                                                        &it.key,
                                                                    )
                                                                    .is_none()
                                                                {
                                                                    return None;
                                                                }
                                                                let value = sheetcore::pivot::member_number(&it.key)
                                                                    .map(Value::Number)
                                                                    .unwrap_or_else(|| {
                                                                        Value::Text(
                                                                            member_caption(&it.key)
                                                                                .as_ref()
                                                                                .into(),
                                                                        )
                                                                    });
                                                                sheetcore::pivot::parse_date_ymd(&value)
                                                                    .map(|date| (date, &it.key))
                                                            })
                                                            .collect()
                                                    },
                                                );
                                            dates.sort_by_key(|(d, _)| *d);
                                            let cur_lvl = sl.timeline_level.min(3);
                                            ui.horizontal(|ui| {
                                                let buckets = build_timeline_buckets(&dates, cur_lvl);
                                                let sel_indices: Vec<usize> = buckets
                                                    .iter()
                                                    .enumerate()
                                                    .filter(|(_, b)| {
                                                        saved.is_empty()
                                                            || b.keys.iter().any(|k| {
                                                                member_is_selected(k, &saved)
                                                            })
                                                    })
                                                    .map(|(i, _)| i)
                                                    .collect();
                                                let range_text = if !is_filtered || buckets.is_empty() {
                                                    crate::i18n::pick("全部期间", "All Periods")
                                                        .to_string()
                                                } else if let (Some(&lo), Some(&hi)) =
                                                    (sel_indices.first(), sel_indices.last())
                                                {
                                                    let a = &buckets[lo];
                                                    let b = &buckets[hi];
                                                    if lo == hi {
                                                        format!("{}{}", a.group_header, a.label)
                                                    } else {
                                                        format!(
                                                            "{}{} – {}{}",
                                                            a.group_header,
                                                            a.label,
                                                            b.group_header,
                                                            b.label
                                                        )
                                                    }
                                                } else {
                                                    crate::i18n::pick("未选期间", "No Period")
                                                        .to_string()
                                                };
                                                ui.label(
                                                    egui::RichText::new(range_text)
                                                        .size(11.0)
                                                        .strong()
                                                        .color(accent),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        let mut lvl = cur_lvl;
                                                        ui.add_enabled_ui(!blocked, |ui| {
                                                            let lvl_opts = [
                                                                (0u8, crate::i18n::pick("年", "Year")),
                                                                (1, crate::i18n::pick("季度", "Quarter")),
                                                                (2, crate::i18n::pick("月", "Month")),
                                                                (3, crate::i18n::pick("日", "Day")),
                                                            ];
                                                            if ui_kit::combo_box(
                                                                ui,
                                                                area_id.with("tl_lvl"),
                                                                &mut lvl,
                                                                &lvl_opts,
                                                                if crate::i18n::is_en() {
                                                                    76.0
                                                                } else {
                                                                    68.0
                                                                },
                                                            ) {
                                                                sl.timeline_level = lvl;
                                                            }
                                                        });
                                                    },
                                                );
                                            });
                                            ui.add_space(4.0);
                                            let buckets = build_timeline_buckets(&dates, sl.timeline_level.min(3));
                                            if buckets.is_empty() {
                                                ui.label(
                                                    egui::RichText::new(crate::i18n::pick(
                                                        "（无有效日期）",
                                                        "(No valid dates)",
                                                    ))
                                                    .weak(),
                                                );
                                                return;
                                            }
                                            let sel_indices: Vec<usize> = buckets
                                                .iter()
                                                .enumerate()
                                                .filter(|(_, b)| {
                                                    saved.is_empty()
                                                        || b.keys.iter().any(|k| {
                                                            member_is_selected(k, &saved)
                                                        })
                                                })
                                                .map(|(i, _)| i)
                                                .collect();
                                            let cur_lo = sel_indices.first().copied().unwrap_or(0);
                                            let cur_hi = sel_indices
                                                .last()
                                                .copied()
                                                .unwrap_or(buckets.len() - 1);
                                            let shift = ui.input(|i| i.modifiers.shift);

                                            let apply_bucket_range =
                                                |lo: usize,
                                                 hi: usize,
                                                 buckets: &[TimelineBucket]|
                                                 -> (Vec<String>, Option<Option<(String, String)>>) {
                                                    let lo = lo.min(buckets.len() - 1);
                                                    let hi = hi.min(buckets.len() - 1).max(lo);
                                                    if lo == 0 && hi + 1 == buckets.len() {
                                                        (Vec::new(), Some(None))
                                                    } else {
                                                        let keys: Vec<String> = buckets[lo..=hi]
                                                            .iter()
                                                            .flat_map(|b| b.keys.iter().cloned())
                                                            .collect();
                                                        let rng = (
                                                            buckets[lo].start_iso.clone(),
                                                            buckets[hi].end_iso.clone(),
                                                        );
                                                        (keys, Some(Some(rng)))
                                                    }
                                                };

                                            // 横向可滚动周期瓦片条
                                            egui::ScrollArea::horizontal()
                                                .id_salt(area_id.with("tl_strip"))
                                                .auto_shrink([false, false])
                                                .max_height((body_h - 32.0).max(46.0))
                                                .show(ui, |ui| {
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 3.0;
                                                        let mut prev_grp = "";
                                                        for (bi, b) in buckets.iter().enumerate() {
                                                            let active = bi >= cur_lo && bi <= cur_hi;
                                                            ui.vertical(|ui| {
                                                                let grp_txt = if b.group_header != prev_grp {
                                                                    prev_grp = b.group_header.as_str();
                                                                    b.group_header.as_str()
                                                                } else {
                                                                    ""
                                                                };
                                                                ui.label(
                                                                    egui::RichText::new(if grp_txt.is_empty() { " " } else { grp_txt })
                                                                        .size(10.0)
                                                                        .color(pal.text_weak),
                                                                );
                                                                let tile_fill = if active {
                                                                    accent
                                                                } else {
                                                                    pal.surface_subtle()
                                                                };
                                                                let tile_fg = if active {
                                                                    if pal.theme
                                                                        == theme::AppTheme::HighContrast
                                                                    {
                                                                        pal.on_accent()
                                                                    } else if pal.theme.is_dark() {
                                                                        Color32::from_rgb(12, 18, 24)
                                                                    } else {
                                                                        Color32::WHITE
                                                                    }
                                                                } else {
                                                                    pal.text
                                                                };
                                                                let btn = egui::Button::new(
                                                                    egui::RichText::new(&b.label)
                                                                        .size(11.0)
                                                                        .color(tile_fg),
                                                                )
                                                                .fill(tile_fill)
                                                                .stroke(Stroke::new(
                                                                    1.0_f32,
                                                                    if active {
                                                                        accent
                                                                    } else {
                                                                        pal.card_border
                                                                    },
                                                                ))
                                                                .corner_radius(3.0);
                                                                let r = ui
                                                                    .add_enabled_ui(!blocked, |ui| {
                                                                        ui.add_sized([44.0, 26.0], btn)
                                                                    })
                                                                    .inner;
                                                                if r.on_hover_text(if crate::i18n::is_en() {
                                                                    format!(
                                                                        "{}{} (Click to select; Shift+Click to extend range)",
                                                                        b.group_header, b.label
                                                                    )
                                                                } else {
                                                                    format!(
                                                                        "{}{}（单击选中；Shift+单击扩展区间）",
                                                                        b.group_header, b.label
                                                                    )
                                                                })
                                                                .clicked()
                                                                {
                                                                    if shift && is_filtered {
                                                                        let nlo = cur_lo.min(bi);
                                                                        let nhi = cur_hi.max(bi);
                                                                        new_keep = Some(apply_bucket_range(
                                                                            nlo, nhi, &buckets,
                                                                        ));
                                                                    } else if is_filtered
                                                                        && cur_lo == bi
                                                                        && cur_hi == bi
                                                                    {
                                                                        new_keep = Some((
                                                                            Vec::new(),
                                                                            Some(None),
                                                                        ));
                                                                    } else {
                                                                        new_keep = Some(apply_bucket_range(
                                                                            bi, bi, &buckets,
                                                                        ));
                                                                    }
                                                                }
                                                            });
                                                        }
                                                    });
                                                });
                                            // 首尾范围微调栏（模拟起止手柄）
                                            if buckets.len() > 1 {
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                                    if ui
                                                        .add_enabled(
                                                            !blocked && cur_lo > 0,
                                                            egui::Button::new(
                                                                egui::RichText::new(crate::i18n::pick(
                                                                    "← 向左扩展",
                                                                    "← Expand Start",
                                                                ))
                                                                .size(11.0),
                                                            )
                                                            .small(),
                                                        )
                                                        .on_hover_text(crate::i18n::pick(
                                                            "起始期间向左扩展 1 格",
                                                            "Extend start period earlier by 1 unit",
                                                        ))
                                                        .clicked()
                                                    {
                                                        new_keep = Some(apply_bucket_range(
                                                            cur_lo - 1,
                                                            cur_hi,
                                                            &buckets,
                                                        ));
                                                    }
                                                    if ui
                                                        .add_enabled(
                                                            !blocked && cur_lo < cur_hi,
                                                            egui::Button::new(
                                                                egui::RichText::new(crate::i18n::pick(
                                                                    "收窄起点 →",
                                                                    "Trim Start →",
                                                                ))
                                                                .size(11.0),
                                                            )
                                                            .small(),
                                                        )
                                                        .on_hover_text(crate::i18n::pick(
                                                            "起始期间向右收窄 1 格",
                                                            "Trim start period later by 1 unit",
                                                        ))
                                                        .clicked()
                                                    {
                                                        new_keep = Some(apply_bucket_range(
                                                            cur_lo + 1,
                                                            cur_hi,
                                                            &buckets,
                                                        ));
                                                    }
                                                    if ui
                                                        .add_enabled(
                                                            !blocked && cur_hi > cur_lo,
                                                            egui::Button::new(
                                                                egui::RichText::new(crate::i18n::pick(
                                                                    "← 收窄终点",
                                                                    "← Trim End",
                                                                ))
                                                                .size(11.0),
                                                            )
                                                            .small(),
                                                        )
                                                        .on_hover_text(crate::i18n::pick(
                                                            "结束期间向左收窄 1 格",
                                                            "Trim end period earlier by 1 unit",
                                                        ))
                                                        .clicked()
                                                    {
                                                        new_keep = Some(apply_bucket_range(
                                                            cur_lo,
                                                            cur_hi - 1,
                                                            &buckets,
                                                        ));
                                                    }
                                                    if ui
                                                        .add_enabled(
                                                            !blocked && cur_hi + 1 < buckets.len(),
                                                            egui::Button::new(
                                                                egui::RichText::new(crate::i18n::pick(
                                                                    "向右扩展 →",
                                                                    "Expand End →",
                                                                ))
                                                                .size(11.0),
                                                            )
                                                            .small(),
                                                        )
                                                        .on_hover_text(crate::i18n::pick(
                                                            "结束期间向右扩展 1 格",
                                                            "Extend end period later by 1 unit",
                                                        ))
                                                        .clicked()
                                                    {
                                                        new_keep = Some(apply_bucket_range(
                                                            cur_lo,
                                                            cur_hi + 1,
                                                            &buckets,
                                                        ));
                                                    }
                                                });
                                            }
                                            return;
                                        }

                                        // ===== 多列按钮切片器网格（虚拟化仅布局可见行） =====
                                        let max_fit_cols =
                                            ((card_w - 16.0 + 5.0) / 53.0).floor().max(1.0) as usize;
                                        let cols_n = (sl.columns as usize)
                                            .clamp(1, 6)
                                            .min(max_fit_cols);
                                        let btn_w = ((card_w - 16.0 - (cols_n as f32 - 1.0) * 5.0)
                                            / cols_n as f32)
                                            .max(48.0);
                                        let multi = sl.multi_select
                                            || ui.input(|i| i.modifiers.command);
                                        let num_rows = items.len().div_ceil(cols_n);
                                        const SLICER_BTN_H: f32 = 24.0;
                                        ui.scope(|ui| {
                                            ui.spacing_mut().item_spacing.y = 4.0;
                                            egui::ScrollArea::vertical()
                                                .id_salt(area_id.with("sc"))
                                                .max_height(body_h)
                                                .auto_shrink([false, false])
                                                .show_rows(
                                                    ui,
                                                    SLICER_BTN_H,
                                                    num_rows,
                                                    |ui, row_range| {
                                                        rendered_slicer_rows += row_range.len();
                                                        for row_idx in row_range {
                                                            let start = row_idx * cols_n;
                                                            let end =
                                                                (start + cols_n).min(items.len());
                                                            let chunk = &items[start..end];
                                                            ui.push_id(row_idx, |ui| {
                                                                ui.horizontal(|ui| {
                                                                    ui.set_height(SLICER_BTN_H);
                                                                    ui.spacing_mut()
                                                                        .item_spacing
                                                                        .x = 5.0;
                                                                    for it in chunk {
                                                                        let active = saved.is_empty()
                                                                            || member_is_selected(
                                                                                &it.key, &saved,
                                                                            );
                                                                        let fill = if active {
                                                                            active_fill
                                                                        } else {
                                                                            pal.surface_subtle()
                                                                        };
                                                                        let stroke = if active {
                                                                            Stroke::new(
                                                                                1.0_f32, accent,
                                                                            )
                                                                        } else {
                                                                            Stroke::new(
                                                                                1.0_f32,
                                                                                pal.card_border,
                                                                            )
                                                                        };
                                                                        let fg = if active {
                                                                            active_fg
                                                                        } else {
                                                                            pal.text_weak
                                                                        };
                                                                        let btn = egui::Button::new(
                                                                            egui::RichText::new(
                                                                                &it.label,
                                                                            )
                                                                            .size(12.0)
                                                                            .color(fg),
                                                                        )
                                                                        .truncate()
                                                                        .fill(fill)
                                                                        .stroke(stroke)
                                                                        .corner_radius(4.0);
                                                                        let btn_resp = ui
                                                                            .add_enabled_ui(
                                                                                !blocked,
                                                                                |ui| {
                                                                                    ui.add_sized(
                                                                                        [
                                                                                            btn_w,
                                                                                            SLICER_BTN_H,
                                                                                        ],
                                                                                        btn,
                                                                                    )
                                                                                },
                                                                            )
                                                                            .inner;
                                                                        if btn_resp
                                                                            .on_hover_ui(|ui| {
                                                                                ui.label(if crate::i18n::is_en() {
                                                                                    format!(
                                                                                        "{} (Click to filter; enable Multi or hold Ctrl to multi-select)",
                                                                                        it.label
                                                                                    )
                                                                                } else {
                                                                                    format!(
                                                                                        "{}（单击筛选；开启「多选」或按住 Ctrl 可多选）",
                                                                                        it.label
                                                                                    )
                                                                                });
                                                                            })
                                                                            .clicked()
                                                                        {
                                                                            new_keep = Some((
                                                                                grid_filter::slicer_click_selection(
                                                                                    &items,
                                                                                    &saved,
                                                                                    &it.key,
                                                                                    multi,
                                                                                ),
                                                                                None,
                                                                            ));
                                                                        }
                                                                    }
                                                                });
                                                            });
                                                        }
                                                    },
                                                );
                                        });
                                    });
                            });
                    });

                // 右下角拖拽缩放手柄（同时调整 width / height）
                let card_rect = area_resp.response.rect;
                if card_rect.is_positive() && !blocked {
                    let grip = Rect::from_min_max(
                        Pos2::new(card_rect.right() - 12.0, card_rect.bottom() - 12.0),
                        card_rect.max,
                    );
                    let g_resp = ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Middle,
                        area_id.with("grip_paint"),
                    ));
                    g_resp.line_segment(
                        [
                            Pos2::new(grip.left() + 4.0, grip.bottom() - 2.0),
                            Pos2::new(grip.right() - 2.0, grip.top() + 4.0),
                        ],
                        Stroke::new(1.0_f32, pal.text_weak.gamma_multiply(0.6)),
                    );
                    let resize_resp = egui::Area::new(area_id.with("resize_handle"))
                        .order(egui::Order::Foreground)
                        .fixed_pos(grip.min)
                        .show(ctx, |ui| {
                            ui.allocate_exact_size(Vec2::splat(12.0), Sense::drag()).1
                        })
                        .inner;
                    if resize_resp.hovered() || resize_resp.dragged() {
                        ctx.set_cursor_icon(egui::CursorIcon::ResizeNwSe);
                    }
                    if resize_resp.drag_started() {
                        drag_started = true;
                    }
                    if resize_resp.dragged() {
                        let d = resize_resp.drag_delta();
                        sl.width = (sl.width + d.x).clamp(150.0, 640.0);
                        sl.height = (sl.height + d.y).clamp(110.0, 520.0);
                    }
                    if resize_resp.drag_stopped() {
                        drag_stopped = true;
                    }
                }

                let sl_col = sl.col;
                let cache_name = sl.cache_name.clone();
                if drag_started && self.pivot_ui.slicer_drag_before.is_none() {
                    self.pivot_ui.slicer_drag_before = Some(self.wb.pivots.clone());
                }
                if !blocked && self.wb.pivots[pidx].options.slicers[si] != sl {
                    self.wb.pivots[pidx].modified = true;
                    self.wb.dirty = true;
                    self.wb.pivots[pidx].options.slicers[si] = sl;
                }
                if drag_stopped
                    && let Some(pivots_before) = self.pivot_ui.slicer_drag_before.take()
                    && pivots_before != self.wb.pivots
                {
                    let target_sheet = self.wb.pivots[pidx].target_sheet;
                    self.commit_pivot_tx(
                        "调整透视表切片器位置或大小".to_string(),
                        (self.sheet_idx, self.sel.0, self.sel.1),
                        PivotUndoEdit {
                            relocation: None,
                            target_sheet,
                            inserted_sheets: Vec::new(),
                            linked_charts: Vec::new(),
                            deltas: Vec::new(),
                            col_widths: Vec::new(),
                            pivots_before,
                            pivots_after: self.wb.pivots.clone(),
                            removed_before: self.wb.pivots_removed_parts.clone(),
                            removed_after: self.wb.pivots_removed_parts.clone(),
                        },
                    );
                }
                if let Some((keep, tl_range_upd)) = new_keep
                    && !self.edit_blocked()
                    && self
                        .check_pivot_write(
                            self.wb.pivots[pidx].target_sheet,
                            self.wb.pivots[pidx].rect,
                        )
                        .is_ok()
                {
                    for model in &mut self.wb.pivots {
                        let col = if model.id == pid {
                            Some(sl_col)
                        } else if !cache_name.is_empty() {
                            model
                                .options
                                .slicers
                                .iter()
                                .find(|s| s.cache_name == cache_name)
                                .map(|s| s.col)
                        } else {
                            None
                        };
                        let Some(col) = col else { continue };
                        to_refresh.push((model.id, col, keep.clone(), tl_range_upd.clone()));
                    }
                }
            }
        }

        self.pivot_ui.last_slicer_rendered_rows = rendered_slicer_rows;

        if let Some(cfg) = open_settings {
            self.pivot_ui.slicer_settings_dialog = Some(cfg);
        }

        if let Some((pid, sid, cache_name)) = remove_slicer
            && !self.edit_blocked()
            && let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid)
        {
            let target_sheet = self.wb.pivots[pidx].target_sheet;
            if let Err(reason) = self.check_pivot_write(target_sheet, self.wb.pivots[pidx].rect) {
                self.status = reason;
                return;
            }
            let pivots_before = self.wb.pivots.clone();
            let removed_before = self.wb.pivots_removed_parts.clone();
            let mut cleared_cols = Vec::new();
            for model in &mut self.wb.pivots {
                let before_len = model.options.slicers.len();
                let mut rm_cols = Vec::new();
                model.options.slicers.retain(|s| {
                    let drop_it = if !cache_name.is_empty() {
                        s.cache_name == cache_name
                    } else {
                        model.id == pid && s.id == sid
                    };
                    if drop_it {
                        rm_cols.push(s.col);
                    }
                    !drop_it
                });
                if model.options.slicers.len() != before_len {
                    for c in rm_cols {
                        if !model.options.slicers.iter().any(|s| s.col == c)
                            && model.options.slicer_filters.remove(&c).is_some()
                        {
                            cleared_cols.push(model.id);
                        }
                    }
                    model.modified = true;
                }
            }
            self.pivot_ui.timeline_drag_draft.remove(&(pid, sid));
            if cleared_cols.is_empty() {
                self.commit_pivot_tx(
                    "删除透视表切片器".to_string(),
                    (self.sheet_idx, self.sel.0, self.sel.1),
                    PivotUndoEdit {
                        relocation: None,
                        target_sheet,
                        inserted_sheets: Vec::new(),
                        linked_charts: Vec::new(),
                        deltas: Vec::new(),
                        col_widths: Vec::new(),
                        pivots_before,
                        pivots_after: self.wb.pivots.clone(),
                        removed_before,
                        removed_after: self.wb.pivots_removed_parts.clone(),
                    },
                );
            } else {
                self.pivot_ui.pending_undo_pivots_before = Some(pivots_before);
                for cid in cleared_cols {
                    self.recompute_pivot_by_id(cid, "删除透视表切片器", true);
                }
            }
        }
        for (pid, col, keep, tl_range_upd) in to_refresh {
            if let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) {
                self.capture_pivot_undo_before();
                let model = &mut self.wb.pivots[pidx];
                set_slicer_keep_non_intrusive(model, col, keep);
                if let Some(rng_opt) = tl_range_upd {
                    for s in &mut model.options.slicers {
                        if s.timeline && s.col == col {
                            s.timeline_range = rng_opt.clone();
                        }
                    }
                }
                model.modified = true;
                self.recompute_pivot_by_id(pid, "切片器筛选透视表", true);
            }
        }
    }
}

#[allow(dead_code)]
pub(super) fn _keep_slicer_spec_import(_s: &PivotSlicerSpec) {}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::{Cell, Value};
    use sheetcore::pivot_multi::PivotSpec2;

    #[test]
    fn slicer_arc_cache_and_virtualized_button_rows() {
        let _env = crate::test_env::TestEnv::new("slicer-arc-cache-virt");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // 构造含 600 个唯一类目（2 列切片器共 300 行按钮）的数据源表
        let (src_name, src_id) = {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("类目".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            for r in 1..=600u32 {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Text(format!("ITEM_{r:04}").into()),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    1,
                    Cell {
                        value: Value::Number(r as f64),
                        formula: None,
                    },
                );
            }
            (sh.name.clone(), sh.identity)
        };
        let spec = PivotSpec2 {
            source: (0, 0, 600, 1),
            rows: Vec::new(),
            cols: Vec::new(),
            values: Vec::new(),
            filters: Vec::new(),
            layout: sheetcore::pivot_multi::PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "透视表1".into(),
            src_name,
            Some(src_id),
            0,
            (0, 4),
            spec,
        );
        model.options.slicers.push(PivotSlicerSpec {
            id: 101,
            col: 0,
            title: "类目".into(),
            pos: [20.0, 20.0],
            width: 240.0,
            height: 220.0,
            columns: 2,
            timeline: false,
            ..Default::default()
        });
        app.wb.pivots.push(model.clone());

        // 1. Arc 缓存命中必须共享同一底层分配（零 Vec 克隆），不同 GroupBy 互不冲突
        let a1 = app.distinct_items_for_col_arc(&model, 0, &GroupBy::None);
        let a2 = app.distinct_items_for_col_arc(&model, 0, &GroupBy::None);
        assert_eq!(a1.len(), 600);
        assert!(std::sync::Arc::ptr_eq(&a1, &a2), "缓存命中应返回 O(1) Arc::clone");

        let b1 = app.distinct_items_for_col_arc(&model, 1, &GroupBy::Bucket(50.0));
        let b2 = app.distinct_items_for_col_arc(&model, 1, &GroupBy::Bucket(50.0));
        let b3 = app.distinct_items_for_col_arc(&model, 1, &GroupBy::Bucket(100.0));
        assert!(std::sync::Arc::ptr_eq(&b1, &b2));
        assert!(!std::sync::Arc::ptr_eq(&b1, &b3));

        // 2. 连续两帧渲染 600 项多列切片器：必须仅布局可视窗口内的少量按钮行（远小于 300 行）
        for _ in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(1280.0, 800.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    app.draw_modern_pivot_slicers(ctx);
                },
            );
        }
        let rendered = app.pivot_ui.last_slicer_rendered_rows;
        assert!(
            rendered > 0 && rendered <= 25,
            "600 项(300 行)切片器必须虚拟化仅渲染可见行，实际渲染行数={rendered}"
        );

        // 3. 源数据单元格变更（cell_revision 递增）后缓存必须失效并刷新
        app.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Text("ITEM_UPDATED".into()),
                formula: None,
            },
        );
        let a3 = app.distinct_items_for_col_arc(&model, 0, &GroupBy::None);
        assert!(!std::sync::Arc::ptr_eq(&a1, &a3));
        assert!(a3.iter().any(|it| it.key == "ITEM_UPDATED"));
    }

    #[test]
    fn slicer_presets_harmony_shadow_and_ui_kit_dialogs_render_across_themes() {
        let _env = crate::test_env::TestEnv::new("slicer-presets-and-dialogs");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);

        // 1) Verify CELLAN modern preset accents (Cobalt / Emerald / Amber / Slate / Indigo / Teal)
        let light_pal = theme::palette_for(theme::AppTheme::Light);
        let dark_pal = theme::palette_for(theme::AppTheme::Dark);
        let hc_pal = theme::palette_for(theme::AppTheme::HighContrast);
        assert_eq!(slicer_preset_colors(0, light_pal).0, Color32::from_rgb(37, 99, 235));
        assert_eq!(slicer_preset_colors(1, light_pal).0, Color32::from_rgb(4, 120, 87));
        assert_eq!(slicer_preset_colors(4, light_pal).0, Color32::from_rgb(79, 70, 229));
        assert_eq!(slicer_preset_colors(5, light_pal).0, Color32::from_rgb(15, 118, 110));
        for p in 0..6u8 {
            let (la, _, _, _) = slicer_preset_colors(p, light_pal);
            let (da, _, _, _) = slicer_preset_colors(p, dark_pal);
            assert_ne!(la, da, "preset {p} must have distinct dark-mode luminance");
            let (ha, _, _, _) = slicer_preset_colors(p, hc_pal);
            assert_eq!(ha, hc_pal.accent, "HighContrast preset {p} must use palette accent");
        }
        assert_eq!(
            ui_kit::card_shadow(hc_pal, 8, 2),
            egui::epaint::Shadow::NONE,
            "HighContrast slicer card shadow must be Shadow::NONE"
        );

        // 2) Render slicer settings (both slicer & timeline) and report connections dialogs across all themes
        let raw = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        for th in theme::AppTheme::ALL {
            theme::apply_app_theme(&ctx, th);
            for timeline in [false, true] {
                app.pivot_ui.slicer_settings_dialog = Some(PivotSlicerSettingsDialog {
                    pivot_id: 1,
                    slicer_id: 10,
                    title: if timeline { "日期".into() } else { "地区".into() },
                    columns: 2,
                    style_preset: 4,
                    timeline,
                });
                let _ = ctx.run(raw(), |ctx| {
                    app.draw_pivot_slicer_settings_dialog(ctx);
                });
                assert!(app.pivot_ui.slicer_settings_dialog.is_some());
            }
            app.pivot_ui.slicer_settings_dialog = None;

            app.pivot_ui.report_connections_dialog = Some(PivotReportConnectionsDialog {
                host_pivot_id: 1,
                slicer_id: 10,
                slicer_title: "地区".into(),
                candidates: vec![
                    (1, "透视表1".into(), "Sheet1".into(), true),
                    (2, "透视表2".into(), "Sheet2".into(), false),
                ],
            });
            let _ = ctx.run(raw(), |ctx| {
                app.draw_pivot_report_connections_dialog(ctx);
            });
            assert!(app.pivot_ui.report_connections_dialog.is_some());
            app.pivot_ui.report_connections_dialog = None;
        }
        theme::apply_app_theme(&ctx, theme::AppTheme::Light);
    }
}
