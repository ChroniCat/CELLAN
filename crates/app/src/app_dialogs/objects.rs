//! Chart and pivot-table dialogs.

use crate::*;

impl SheetApp {
    /// 新建/编辑图表的对话框
    pub(crate) fn chart_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut ch) = self.dialogs.collab_chart_app.chart_edit.take() else { return };
        let mut open = true;
        let mut ok = false;
        let mut cancel = false;
        ui_kit::window(ctx, "插入图表", 360.0)
            .collapsible(false)
            .resizable(false)
            .default_width(360.0)
            .open(&mut open)
            .show(ctx, |ui| {
                dlg_section(ui, "图表");
                egui::Grid::new("chart_grid").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                    ui.label("图表类型");
                    egui::ComboBox::from_id_salt("chart_kind")
                        .selected_text(ch.kind.label())
                        .show_ui(ui, |ui| {
                            for k in [
                                sheetcore::charts::ChartKind::Column,
                                sheetcore::charts::ChartKind::Bar,
                                sheetcore::charts::ChartKind::BarStacked,
                                sheetcore::charts::ChartKind::Line,
                                sheetcore::charts::ChartKind::Area,
                                sheetcore::charts::ChartKind::Pie,
                                sheetcore::charts::ChartKind::Doughnut,
                                sheetcore::charts::ChartKind::Scatter,
                                sheetcore::charts::ChartKind::Combo,
                            ] {
                                if ui.selectable_label(ch.kind == k, k.label()).clicked() {
                                    ch.kind = k;
                                }
                            }
                        });
                    ui.end_row();
                    ui.label("标题");
                    ui.text_edit_singleline(&mut ch.title);
                    ui.end_row();
                    ui.label("数据标签");
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut ch.show_labels, "值");
                        ui.checkbox(&mut ch.label_opts.show_cat, "类别");
                        ui.checkbox(&mut ch.label_opts.show_ser, "系列");
                        ui.checkbox(&mut ch.label_opts.show_pct, "百分比");
                        ui.checkbox(&mut ch.label_opts.show_legend_key, "图例项");
                        ui.checkbox(&mut ch.label_opts.leader_lines, "引导线");
                    });
                    ui.end_row();
                    ui.label("标签位置");
                    egui::ComboBox::from_id_salt("dlbl_pos")
                        .selected_text(match ch.label_opts.position.as_str() {
                            "ctr" => "居中",
                            "inBase" => "轴内侧",
                            "inEnd" => "数据标签内",
                            "outEnd" => "数据标签外",
                            "bestFit" => "最佳位置",
                            "l" => "靠左",
                            "r" => "靠右",
                            "t" => "靠上",
                            "b" => "靠下",
                            _ => "默认",
                        })
                        .show_ui(ui, |ui| {
                            for (k, label) in [
                                ("", "默认"),
                                ("ctr", "居中"),
                                ("inBase", "轴内侧"),
                                ("inEnd", "数据标签内"),
                                ("outEnd", "数据标签外"),
                                ("bestFit", "最佳位置"),
                                ("l", "靠左"),
                                ("r", "靠右"),
                                ("t", "靠上"),
                                ("b", "靠下"),
                            ] {
                                if ui.selectable_label(ch.label_opts.position == k, label).clicked() {
                                    ch.label_opts.position = k.to_string();
                                }
                            }
                        });
                    ui.end_row();

                    ui.label("系列引用");
                    ui.collapsing("逐系列引用（高级）", |ui| {
                        for (i, se) in ch.series.iter_mut().enumerate() {
                            ui.label(format!("系列{}", i + 1));
                            ui.horizontal(|ui| {
                                ui.label("名称");
                                ui.add(
                                    egui::TextEdit::singleline(&mut se.name_ref)
                                        .desired_width(210.0),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label("分类");
                                ui.add(
                                    egui::TextEdit::singleline(&mut se.cat_ref)
                                        .desired_width(210.0),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label("数值");
                                ui.add(
                                    egui::TextEdit::singleline(&mut se.val_ref)
                                        .desired_width(210.0),
                                );
                            });
                        }
                    });
                    ui.end_row();

                    if ch.kind == sheetcore::charts::ChartKind::Radar {
                        ui.label("雷达样式");
                        egui::ComboBox::from_id_salt("radar_style")
                            .selected_text(match ch.radar_style.as_str() {
                                "standard" => "标准",
                                "filled" => "填充",
                                _ => "带数据标记",
                            })
                            .show_ui(ui, |ui| {
                                for (k, label) in [
                                    ("standard", "标准"),
                                    ("marker", "带数据标记"),
                                    ("filled", "填充"),
                                ] {
                                    if ui
                                        .selectable_label(ch.radar_style == k, label)
                                        .clicked()
                                    {
                                        ch.radar_style = k.to_string();
                                    }
                                }
                            });
                        ui.end_row();
                    }

                    ui.label("图例");
                    egui::ComboBox::from_id_salt("legend_pos")
                        .selected_text(match ch.legend_pos.as_str() {
                            "t" => "顶部",
                            "b" => "底部",
                            "l" => "左侧",
                            "r" => "右侧",
                            _ => "无",
                        })
                        .show_ui(ui, |ui| {
                            for (k, label) in [("r", "右侧"), ("t", "顶部"), ("b", "底部"), ("l", "左侧")] {
                                if ui.selectable_label(ch.legend_pos == k, label).clicked() {
                                    ch.legend_pos = k.to_string();
                                    ch.legend = true;
                                }
                            }
                        });
                    ui.end_row();

                    ui.label("X 轴标题");
                    ui.text_edit_singleline(&mut ch.axis_x);
                    ui.end_row();
                    ui.label("Y 轴标题");
                    ui.text_edit_singleline(&mut ch.axis_y);
                    ui.end_row();
                    ui.label("Y 轴范围");
                    ui.horizontal(|ui| {
                        let mut auto = ch.y_min.is_none() && ch.y_max.is_none();
                        if ui.checkbox(&mut auto, "自动").changed() {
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
                            let mut hi = ch.y_max.unwrap_or(0.0);
                            ui_kit::spin(ui, &mut lo, -1e9, 1e9, 1.0, 64.0);
                            ui.label("到");
                            ui_kit::spin(ui, &mut hi, -1e9, 1e9, 1.0, 64.0);
                            ch.y_min = Some(lo);
                            ch.y_max = Some(hi);
                        }
                    });
                    ui.end_row();
                    ui.label("数据区域");
                    ui.horizontal(|ui| {
                        ui.text_edit_singleline(&mut self.dialogs.collab_chart_app.chart_src);
                        if ui.small_button("重新读取").clicked() {
                            self.dialogs.collab_chart_app.chart_reload_src = true;
                        }
                    });
                    ui.end_row();

                    ui.label("系列");
                    ui.label(format!("{} 个", ch.series.len()));
                    ui.end_row();
                });
                if !ch.series.is_empty() {
                    ui.separator();
                    ui.label("系列颜色");
                    for srs in ch.series.iter_mut() {
                        ui.horizontal(|ui| {
                            let mut c = srs.color.unwrap_or([0x4F, 0x81, 0xBD]);
                            if ui.color_edit_button_srgb(&mut c).changed() {
                                srs.color = Some(c);
                            }
                            ui.label(&srs.name);
                            let cur = srs.kind.map(|k| k.label()).unwrap_or("跟随图表");
                            egui::ComboBox::from_id_salt(format!("sekind{}", srs.name_ref))
                                .selected_text(cur)
                                .width(84.0)
                                .show_ui(ui, |ui| {
                                    if ui.selectable_label(srs.kind.is_none(), "跟随图表").clicked() {
                                        srs.kind = None;
                                    }
                                    for k in [
                                        sheetcore::charts::ChartKind::Column,
                                        sheetcore::charts::ChartKind::Bar,
                                        sheetcore::charts::ChartKind::Line,
                                        sheetcore::charts::ChartKind::Area,
                                    ] {
                                        if ui.selectable_label(srs.kind == Some(k), k.label()).clicked() {
                                            srs.kind = Some(k);
                                        }
                                    }
                                });
                            ui.checkbox(&mut srs.secondary, "次轴");
                        });
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::secondary_button(ui, "取消").clicked() {
                            cancel = true;
                        }
                        if ui_kit::primary_button(ui, "插入").clicked() {
                            ok = true;
                        }
                    });
                });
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
                ch = fresh;
                self.status = format!("已按 {} 重新读取数据", self.dialogs.collab_chart_app.chart_src);
            } else {
                self.status = "数据区域格式不对，写 A1:C10 这样".into();
            }
        }
        if ok {
            self.commit_chart(ch);
        } else if !cancel && open {
            self.dialogs.collab_chart_app.chart_edit = Some(ch);
        }
    }

    /// 图表管理：改类型、删除
    pub(crate) fn chart_manager(&mut self, ctx: &egui::Context) {
        if !self.dialogs.collab_chart_app.chart_mgr {
            return;
        }
        let mut open = true;
        let mut del: Option<usize> = None;
        let mut retype: Option<(usize, sheetcore::charts::ChartKind)> = None;
        let charts = self.wb.sheet(self.sheet_idx).charts.clone();
        ui_kit::window(ctx, "图表管理", 340.0)
            .collapsible(false)
            .default_width(340.0)
            .open(&mut open)
            .show(ctx, |ui| {
                if charts.is_empty() {
                    ui.label("这张表还没有图表");
                }
                for (i, ch) in charts.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "{}. {}（{} 系列，锚点 {}-{}）",
                            i + 1,
                            if ch.title.is_empty() { "图表" } else { &ch.title },
                            ch.series.len(),
                            cell_name(ch.anchor.0, ch.anchor.1),
                            cell_name(ch.anchor.2, ch.anchor.3)
                        ));
                        if matches!(ch.kind, sheetcore::charts::ChartKind::Unknown) {
                            ui.label("只保留原图，不能改类型");
                        } else {
                        egui::ComboBox::from_id_salt(format!("ret{i}"))
                            .selected_text(ch.kind.label())
                            .width(96.0)
                            .show_ui(ui, |ui| {
                                for k in [
                                    sheetcore::charts::ChartKind::Column,
                                    sheetcore::charts::ChartKind::Bar,
                                    sheetcore::charts::ChartKind::BarStacked,
                                    sheetcore::charts::ChartKind::Line,
                                    sheetcore::charts::ChartKind::Area,
                                    sheetcore::charts::ChartKind::Pie,
                                    sheetcore::charts::ChartKind::Doughnut,
                                    sheetcore::charts::ChartKind::Scatter,
                                    sheetcore::charts::ChartKind::Combo,
                                ] {
                                    if ui.selectable_label(ch.kind == k, k.label()).clicked() {
                                        retype = Some((i, k));
                                    }
                                }
                            });
                        }
                        if ui.button("删除").clicked() {
                            del = Some(i);
                        }
                    });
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
