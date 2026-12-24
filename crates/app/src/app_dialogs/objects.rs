//! Chart and pivot-table dialogs.

use crate::i18n::{is_en, pick};
use crate::*;

impl SheetApp {
    /// 新建/编辑图表的对话框
    pub(crate) fn chart_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut ch) = self.dialogs.collab_chart_app.chart_edit.take() else { return };
        let mut open = true;
        let mut ok = false;
        let mut cancel = false;
        let pal = theme::palette();
        let en = is_en();
        const CHART_KINDS: [sheetcore::charts::ChartKind; 10] = [
            sheetcore::charts::ChartKind::Column,
            sheetcore::charts::ChartKind::Bar,
            sheetcore::charts::ChartKind::BarStacked,
            sheetcore::charts::ChartKind::Line,
            sheetcore::charts::ChartKind::Area,
            sheetcore::charts::ChartKind::Pie,
            sheetcore::charts::ChartKind::Doughnut,
            sheetcore::charts::ChartKind::Scatter,
            sheetcore::charts::ChartKind::Radar,
            sheetcore::charts::ChartKind::Combo,
        ];
        let win_w = if en { 504.0_f32 } else { 456.0_f32 };
        ui_kit::window(ctx, pick("插入图表", "Insert Chart"), win_w)
            .collapsible(false)
            .resizable(false)
            .default_width(win_w)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let opt_w = if en { 160.0_f32 } else { 140.0_f32 };
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    let col2_w = (ui.available_width() - if en { 112.0_f32 } else { 84.0_f32 }).max(160.0);
                    ui_kit::dialog_section_title(ui, pick("图表", "Chart"));
                    egui::Grid::new("chart_grid").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                        ui.label(pick("图表类型", "Chart Type"));
                        ui_kit::combo_box_custom(
                            ui,
                            "chart_kind",
                            crate::chart_ui::chart_kind_label(ch.kind),
                            col2_w,
                            |ui, close| {
                                for k in CHART_KINDS {
                                    if ui_kit::combo_option_row(
                                        ui,
                                        crate::chart_ui::chart_kind_label(k),
                                        ch.kind == k,
                                        opt_w,
                                    )
                                    .clicked()
                                    {
                                        ch.kind = k;
                                        *close = true;
                                    }
                                }
                            },
                        );
                        ui.end_row();
                        ui.label(pick("标题", "Title"));
                        let title_resp = ui_kit::singleline_edit(ui, &mut ch.title, |te| {
                            te.desired_width(col2_w)
                        });
                        ui_kit::autofocus(ui, &title_resp);
                        ui.end_row();
                        ui.label(pick("数据标签", "Data Labels"));
                        ui.allocate_ui_with_layout(
                            egui::vec2(col2_w, 0.0),
                            egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
                            |ui| {
                                ui.set_max_width(col2_w);
                                ui.checkbox(&mut ch.show_labels, pick("值", "Value"));
                                ui.checkbox(&mut ch.label_opts.show_cat, pick("类别", "Category"));
                                ui.checkbox(&mut ch.label_opts.show_ser, pick("系列", "Series"));
                                ui.checkbox(&mut ch.label_opts.show_pct, pick("百分比", "Percentage"));
                                ui.checkbox(&mut ch.label_opts.show_legend_key, pick("图例项", "Legend Key"));
                                ui.checkbox(&mut ch.label_opts.leader_lines, pick("引导线", "Leader Lines"));
                            },
                        );
                        ui.end_row();
                        ui.label(pick("标签位置", "Label Position"));
                        let dlbl_lbl = match ch.label_opts.position.as_str() {
                            "ctr" => pick("居中", "Center"),
                            "inBase" => pick("轴内侧", "Inside Base"),
                            "inEnd" => pick("数据标签内", "Inside End"),
                            "outEnd" => pick("数据标签外", "Outside End"),
                            "bestFit" => pick("最佳位置", "Best Fit"),
                            "l" => pick("靠左", "Left"),
                            "r" => pick("靠右", "Right"),
                            "t" => pick("靠上", "Top"),
                            "b" => pick("靠下", "Bottom"),
                            _ => pick("默认", "Default"),
                        };
                        ui_kit::combo_box_custom(ui, "dlbl_pos", dlbl_lbl, col2_w, |ui, close| {
                            for (k, label) in [
                                ("", pick("默认", "Default")),
                                ("ctr", pick("居中", "Center")),
                                ("inBase", pick("轴内侧", "Inside Base")),
                                ("inEnd", pick("数据标签内", "Inside End")),
                                ("outEnd", pick("数据标签外", "Outside End")),
                                ("bestFit", pick("最佳位置", "Best Fit")),
                                ("l", pick("靠左", "Left")),
                                ("r", pick("靠右", "Right")),
                                ("t", pick("靠上", "Top")),
                                ("b", pick("靠下", "Bottom")),
                            ] {
                                if ui_kit::combo_option_row(ui, label, ch.label_opts.position == k, opt_w).clicked() {
                                    ch.label_opts.position = k.to_string();
                                    *close = true;
                                }
                            }
                        });
                        ui.end_row();

                        ui.label(pick("系列引用", "Series Refs"));
                        ui.allocate_ui(egui::vec2(col2_w, 0.0), |ui| {
                            ui.set_max_width(col2_w);
                            let disc_id = egui::Id::new("chart_series_refs_disclosure");
                            let mut disc_open = ui.ctx().data(|d| d.get_temp::<bool>(disc_id).unwrap_or(false));
                            ui_kit::disclosure_header(
                                ui,
                                &mut disc_open,
                                pick("逐系列引用（高级）", "Per-Series References (Advanced)"),
                            );
                            ui.ctx().data_mut(|d| d.insert_temp(disc_id, disc_open));
                            if disc_open {
                                let base_widgets = ui.visuals().widgets.clone();
                                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui_kit::style_list_scrollbar(ui);
                                    egui::ScrollArea::vertical()
                                        .id_salt("chart_series_refs_scroll")
                                        .max_height(150.0)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            ui.visuals_mut().widgets = base_widgets;
                                            let ref_w = (ui.available_width() - if en { 48.0_f32 } else { 40.0_f32 }).max(100.0);
                                            for (i, se) in ch.series.iter_mut().enumerate() {
                                                ui.label(
                                                    egui::RichText::new(if en {
                                                        format!("Series {}", i + 1)
                                                    } else {
                                                        format!("系列{}", i + 1)
                                                    })
                                                    .font(ui_kit::medium_in(ctx, 12.0)),
                                                );
                                                ui.horizontal(|ui| {
                                                    ui.label(pick("名称", "Name"));
                                                    let _ = ui_kit::singleline_edit(ui, &mut se.name_ref, |te| {
                                                        te.desired_width(ref_w)
                                                    });
                                                });
                                                ui.horizontal(|ui| {
                                                    ui.label(pick("分类", "Cat"));
                                                    let _ = ui_kit::singleline_edit(ui, &mut se.cat_ref, |te| {
                                                        te.desired_width(ref_w)
                                                    });
                                                });
                                                ui.horizontal(|ui| {
                                                    ui.label(pick("数值", "Val"));
                                                    let _ = ui_kit::singleline_edit(ui, &mut se.val_ref, |te| {
                                                        te.desired_width(ref_w)
                                                    });
                                                });
                                            }
                                        });
                                });
                            }
                        });
                        ui.end_row();

                        if ch.kind == sheetcore::charts::ChartKind::Radar {
                            ui.label(pick("雷达样式", "Radar Style"));
                            let radar_lbl = match ch.radar_style.as_str() {
                                "standard" => pick("标准", "Standard"),
                                "filled" => pick("填充", "Filled"),
                                _ => pick("带数据标记", "With Markers"),
                            };
                            ui_kit::combo_box_custom(ui, "radar_style", radar_lbl, col2_w, |ui, close| {
                                for (k, label) in [
                                    ("standard", pick("标准", "Standard")),
                                    ("marker", pick("带数据标记", "With Markers")),
                                    ("filled", pick("填充", "Filled")),
                                ] {
                                    if ui_kit::combo_option_row(ui, label, ch.radar_style == k, opt_w).clicked() {
                                        ch.radar_style = k.to_string();
                                        *close = true;
                                    }
                                }
                            });
                            ui.end_row();
                        }

                        ui.label(pick("图例", "Legend"));
                        let cur_legend_key: &'static str = if ch.legend {
                            match ch.legend_pos.as_str() {
                                "t" => "t",
                                "b" => "b",
                                "l" => "l",
                                _ => "r",
                            }
                        } else {
                            ""
                        };
                        let cur_legend_lbl = match cur_legend_key {
                            "t" => pick("顶部", "Top"),
                            "b" => pick("底部", "Bottom"),
                            "l" => pick("左侧", "Left"),
                            "r" => pick("右侧", "Right"),
                            _ => pick("无", "None"),
                        };
                        ui_kit::combo_box_custom(ui, "legend_pos", cur_legend_lbl, col2_w, |ui, close| {
                            for (k, label) in [
                                ("", pick("无", "None")),
                                ("r", pick("右侧", "Right")),
                                ("t", pick("顶部", "Top")),
                                ("b", pick("底部", "Bottom")),
                                ("l", pick("左侧", "Left")),
                            ] {
                                if ui_kit::combo_option_row(ui, label, cur_legend_key == k, opt_w).clicked() {
                                    ch.legend = !k.is_empty();
                                    ch.legend_pos = k.to_string();
                                    *close = true;
                                }
                            }
                        });
                        ui.end_row();

                        ui.label(pick("X 轴标题", "X Axis Title"));
                        let _ = ui_kit::singleline_edit(ui, &mut ch.axis_x, |te| {
                            te.desired_width(col2_w)
                        });
                        ui.end_row();
                        ui.label(pick("Y 轴标题", "Y Axis Title"));
                        let _ = ui_kit::singleline_edit(ui, &mut ch.axis_y, |te| {
                            te.desired_width(col2_w)
                        });
                        ui.end_row();
                        ui.label(pick("Y 轴范围", "Y Axis Range"));
                        ui.horizontal(|ui| {
                            let mut auto = ch.y_min.is_none() && ch.y_max.is_none();
                            if ui.checkbox(&mut auto, pick("自动", "Auto")).changed() {
                                if auto {
                                    ch.y_min = None;
                                    ch.y_max = None;
                                } else {
                                    ch.y_min = Some(0.0);
                                    ch.y_max = Some(100.0);
                                }
                            }
                            if !auto {
                                let mut lo = ch.y_min.unwrap_or(0.0);
                                let mut hi = ch.y_max.unwrap_or(100.0);
                                let spin_w = ((col2_w - 84.0) * 0.5).clamp(56.0, 86.0);
                                ui_kit::spin(ui, &mut lo, -1e9, 1e9, 1.0, spin_w);
                                ui.label(pick("到", "to"));
                                ui_kit::spin(ui, &mut hi, -1e9, 1e9, 1.0, spin_w);
                                ch.y_min = Some(lo);
                                ch.y_max = Some(hi);
                            }
                        });
                        ui.end_row();
                        ui.label(pick("数据区域", "Data Range"));
                        ui.horizontal(|ui| {
                            let btn_w = if en { 72.0_f32 } else { 78.0_f32 };
                            let gap = ui.spacing().item_spacing.x;
                            let input_w = (col2_w - btn_w - gap).max(100.0);
                            let _ = ui_kit::singleline_edit(
                                ui,
                                &mut self.dialogs.collab_chart_app.chart_src,
                                |te| te.desired_width(input_w),
                            );
                            if ui_kit::compact_button(ui, pick("重新读取", "Reload")).clicked() {
                                self.dialogs.collab_chart_app.chart_reload_src = true;
                            }
                        });
                        ui.end_row();

                        ui.label(pick("系列", "Series"));
                        ui.label(
                            egui::RichText::new(if en {
                                format!("{}", ch.series.len())
                            } else {
                                format!("{} 个", ch.series.len())
                            })
                            .color(pal.text_weak),
                        );
                        ui.end_row();
                    });
                });
                let y_range_invalid = match (ch.y_min, ch.y_max) {
                    (Some(lo), Some(hi)) => lo >= hi,
                    _ => false,
                };
                if y_range_invalid {
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Error,
                        pick(
                            "Y 轴最小值必须小于最大值",
                            "Y-axis minimum must be less than maximum",
                        ),
                        "",
                    );
                }
                if !ch.series.is_empty() {
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui_kit::dialog_section_title(ui, pick("系列颜色与样式", "Series Colors & Styles"));
                        let base_widgets = ui.visuals().widgets.clone();
                        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui_kit::style_list_scrollbar(ui);
                            egui::ScrollArea::vertical()
                                .id_salt("chart_series_color_scroll")
                                .max_height(150.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.visuals_mut().widgets = base_widgets;
                                    let row_w = ui.available_width();
                                    for (si, srs) in ch.series.iter_mut().enumerate() {
                                        ui.horizontal(|ui| {
                                            let mut c = srs.color.unwrap_or([0x4F, 0x81, 0xBD]);
                                            if ui_kit::color_swatch_picker(
                                                ui,
                                                ("chart_dlg_series_color", si),
                                                &mut c,
                                                pick("系列颜色", "Series Color"),
                                            ) {
                                                srs.color = Some(c);
                                            }
                                            let allow_combo_axis = crate::chart_ctx_menu::cartesian_kind(ch.kind);
                                            let combo_w = if allow_combo_axis {
                                                if en { 114.0_f32 } else { 96.0_f32 }
                                            } else {
                                                0.0
                                            };
                                            let sec_w = if allow_combo_axis {
                                                if en { 84.0_f32 } else { 52.0_f32 }
                                            } else {
                                                0.0
                                            };
                                            let name_w = (row_w - 36.0 - combo_w - sec_w - 24.0).max(60.0);
                                            ui.allocate_ui(egui::vec2(name_w, 22.0), |ui| {
                                                ui.set_max_width(name_w);
                                                let disp = if srs.name.is_empty() {
                                                    if en {
                                                        format!("Series {}", si + 1)
                                                    } else {
                                                        format!("系列{}", si + 1)
                                                    }
                                                } else {
                                                    srs.name.clone()
                                                };
                                                ui.add(egui::Label::new(disp.clone()).truncate())
                                                    .on_hover_text(disp);
                                            });
                                            if allow_combo_axis {
                                                let cur = srs
                                                    .kind
                                                    .map(crate::chart_ui::chart_kind_label)
                                                    .unwrap_or_else(|| pick("跟随图表", "Chart Default"));
                                                ui_kit::combo_box_custom(
                                                    ui,
                                                    ("sekind", si),
                                                    cur,
                                                    combo_w,
                                                    |ui, close| {
                                                        let row_opt_w = if en { 120.0_f32 } else { 110.0_f32 };
                                                        if ui_kit::combo_option_row(
                                                            ui,
                                                            pick("跟随图表", "Chart Default"),
                                                            srs.kind.is_none(),
                                                            row_opt_w,
                                                        )
                                                        .clicked()
                                                        {
                                                            srs.kind = None;
                                                            *close = true;
                                                        }
                                                        for k in [
                                                            sheetcore::charts::ChartKind::Column,
                                                            sheetcore::charts::ChartKind::Bar,
                                                            sheetcore::charts::ChartKind::Line,
                                                            sheetcore::charts::ChartKind::Area,
                                                        ] {
                                                            if ui_kit::combo_option_row(
                                                                ui,
                                                                crate::chart_ui::chart_kind_label(k),
                                                                srs.kind == Some(k),
                                                                row_opt_w,
                                                            )
                                                            .clicked()
                                                            {
                                                                srs.kind = Some(k);
                                                                *close = true;
                                                            }
                                                        }
                                                    },
                                                );
                                                ui.checkbox(&mut srs.secondary, pick("次轴", "Secondary"));
                                            }
                                        });
                                    }
                                });
                        });
                    });
                }
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    pick("插入", "Insert"),
                    !y_range_invalid,
                    pick("取消", "Cancel"),
                );
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    cancel = true;
                }
            });
        if self.dialogs.collab_chart_app.chart_reload_src {
            self.dialogs.collab_chart_app.chart_reload_src = false;
            if let Some(rect) = sheetcore::table::parse_a1(&self.dialogs.collab_chart_app.chart_src) {
                let name = self.wb.sheet(self.sheet_idx).name.clone();
                let mut fresh = sheetcore::chart_write::chart_from_selection(
                    self.wb.sheet(self.sheet_idx),
                    &name,
                    rect,
                    &ch.title,
                    ch.kind,
                );
                fresh.anchor = ch.anchor;
                fresh.placement = ch.placement;
                fresh.lock_aspect = ch.lock_aspect;
                fresh.legend = ch.legend;
                fresh.legend_pos = ch.legend_pos.clone();
                fresh.show_labels = ch.show_labels;
                fresh.label_opts = ch.label_opts.clone();
                fresh.axis_x = ch.axis_x.clone();
                fresh.axis_y = ch.axis_y.clone();
                fresh.y_min = ch.y_min;
                fresh.y_max = ch.y_max;
                fresh.part = ch.part.clone();
                fresh.drawing = ch.drawing.clone();
                fresh.series.iter_mut().enumerate().for_each(|(i, s2)| {
                    s2.color = ch.series.get(i).and_then(|x| x.color);
                });
                ch = Box::new(fresh);
                self.status = if en {
                    format!("Reloaded chart data from {}", self.dialogs.collab_chart_app.chart_src)
                } else {
                    format!("已按 {} 重新读取数据", self.dialogs.collab_chart_app.chart_src)
                };
            } else {
                self.status = pick(
                    "数据区域格式无效（示例：A1:C10）",
                    "Invalid range format. Use a format like A1:C10.",
                )
                .into();
            }
        }
        if ok {
            self.commit_chart(*ch);
        } else if !cancel && open {
            self.dialogs.collab_chart_app.chart_edit = Some(ch);
        }
    }

    /// 图表管理：改类型、删除
    pub(crate) fn chart_manager(&mut self, ctx: &egui::Context) {
        if !self.dialogs.collab_chart_app.chart_mgr {
            return;
        }
        let en = is_en();
        let mut open = true;
        let mut del: Option<usize> = None;
        let mut retype: Option<(usize, sheetcore::charts::ChartKind)> = None;
        let charts = self.wb.sheet(self.sheet_idx).charts.clone();
        let pal = theme::palette();
        const MGR_CHART_KINDS: [sheetcore::charts::ChartKind; 10] = [
            sheetcore::charts::ChartKind::Column,
            sheetcore::charts::ChartKind::Bar,
            sheetcore::charts::ChartKind::BarStacked,
            sheetcore::charts::ChartKind::Line,
            sheetcore::charts::ChartKind::Area,
            sheetcore::charts::ChartKind::Pie,
            sheetcore::charts::ChartKind::Doughnut,
            sheetcore::charts::ChartKind::Scatter,
            sheetcore::charts::ChartKind::Radar,
            sheetcore::charts::ChartKind::Combo,
        ];
        let mgr_w = if en { 544.0_f32 } else { 484.0_f32 };
        ui_kit::window(ctx, pick("图表管理", "Chart Manager"), mgr_w)
            .collapsible(false)
            .default_width(mgr_w)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                if charts.is_empty() {
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            egui::RichText::new(pick("当前工作表暂无图表", "No charts on this worksheet"))
                                .size(12.0)
                                .color(pal.text_weak),
                        );
                    });
                } else {
                    ui_kit::dialog_section_title(
                        ui,
                        pick("当前工作表图表", "Charts on This Worksheet"),
                    );
                    let base_widgets = ui.visuals().widgets.clone();
                    ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("chart_mgr_scroll")
                            .max_height(280.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.visuals_mut().widgets = base_widgets;
                                ui.spacing_mut().item_spacing.y = 4.0;
                                let row_w = ui.available_width();
                                for (i, ch) in charts.iter().enumerate() {
                                    let info = if en {
                                        format!(
                                            "{}. {} ({} series, anchor {}-{})",
                                            i + 1,
                                            if ch.title.is_empty() { "Chart" } else { &ch.title },
                                            ch.series.len(),
                                            cell_name(ch.anchor.0, ch.anchor.1),
                                            cell_name(ch.anchor.2, ch.anchor.3)
                                        )
                                    } else {
                                        format!(
                                            "{}. {}（{} 系列，锚点 {}-{}）",
                                            i + 1,
                                            if ch.title.is_empty() { "图表" } else { &ch.title },
                                            ch.series.len(),
                                            cell_name(ch.anchor.0, ch.anchor.1),
                                            cell_name(ch.anchor.2, ch.anchor.3)
                                        )
                                    };
                                    ui.horizontal(|ui| {
                                        let gap = ui.spacing().item_spacing.x;
                                        let del_w = if en { 64.0_f32 } else { 56.0_f32 };
                                        let kind_w = if matches!(ch.kind, sheetcore::charts::ChartKind::Unknown) {
                                            if en { 126.0_f32 } else { 118.0_f32 }
                                        } else if en {
                                            142.0_f32
                                        } else {
                                            108.0_f32
                                        };
                                        let label_w = (row_w - kind_w - del_w - gap * 2.0 - 4.0).max(100.0);
                                        ui.allocate_ui(egui::vec2(label_w, 24.0), |ui| {
                                            ui.set_max_width(label_w);
                                            ui.add(egui::Label::new(info.clone()).truncate())
                                                .on_hover_text(info);
                                        });
                                        if matches!(ch.kind, sheetcore::charts::ChartKind::Unknown) {
                                            ui.allocate_ui(egui::vec2(kind_w, 24.0), |ui| {
                                                ui.label(
                                                    egui::RichText::new(pick("仅保留原图", "Preserved Only"))
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                )
                                                .on_hover_text(pick(
                                                    "此高级图种只保留原图，暂不支持更改类型",
                                                    "This advanced chart type is preserved read-only and cannot change type.",
                                                ));
                                            });
                                        } else {
                                            ui_kit::combo_box_custom(
                                                ui,
                                                ("ret", i),
                                                crate::chart_ui::chart_kind_label(ch.kind),
                                                kind_w,
                                                |ui, close| {
                                                    let opt_w = if en { 134.0_f32 } else { 110.0_f32 };
                                                    for k in MGR_CHART_KINDS {
                                                        if ui_kit::combo_option_row(
                                                            ui,
                                                            crate::chart_ui::chart_kind_label(k),
                                                            ch.kind == k,
                                                            opt_w,
                                                        )
                                                        .clicked()
                                                        {
                                                            retype = Some((i, k));
                                                            *close = true;
                                                        }
                                                    }
                                                },
                                            );
                                        }
                                        if ui_kit::compact_danger_button(ui, pick("删除", "Delete"))
                                            .clicked()
                                        {
                                            del = Some(i);
                                        }
                                    });
                                }
                            });
                    });
                }
                if ui_kit::footer_close(ui, pick("关闭", "Close")) {
                    open = false;
                }
            });
        if let Some((i, k)) = retype {
            if let Some(ch) = charts.get(i) {
                let mut nc = ch.clone();
                nc.kind = k;
                self.commit_chart(nc);
            }
        }
        if let Some(i) = del {
            self.delete_chart_at(i);
            if self.wb.dirty {
                self.save(false);
            }
        }
        if !open {
            self.dialogs.collab_chart_app.chart_mgr = false;
        }
    }
}
