//! Chart and pivot-table dialogs.

use crate::*;

impl SheetApp {
    /// 新建/编辑图表的对话框
    pub(crate) fn chart_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut ch) = self.dialogs.collab_chart_app.chart_edit.take() else { return };
        let mut open = true;
        let mut ok = false;
        let mut cancel = false;
        let pal = theme::palette();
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
        ui_kit::window(ctx, "插入图表", 420.0)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .open(&mut open)
            .show(ctx, |ui| {
                let col2_w = (ui.available_width() - 84.0).max(160.0);
                dlg_section(ui, "图表");
                egui::Grid::new("chart_grid").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                    ui.label("图表类型");
                    ui_kit::combo_box_custom(ui, "chart_kind", ch.kind.label(), col2_w, |ui, close| {
                        for k in CHART_KINDS {
                            if ui_kit::combo_option_row(ui, k.label(), ch.kind == k, 140.0).clicked() {
                                ch.kind = k;
                                *close = true;
                            }
                        }
                    });
                    ui.end_row();
                    ui.label("标题");
                    let title_resp = ui.add(
                        egui::TextEdit::singleline(&mut ch.title).desired_width(col2_w),
                    );
                    ui_kit::autofocus(ui, &title_resp);
                    ui.end_row();
                    ui.label("数据标签");
                    ui.allocate_ui_with_layout(
                        egui::vec2(col2_w, 0.0),
                        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
                        |ui| {
                            ui.set_max_width(col2_w);
                            ui.checkbox(&mut ch.show_labels, "值");
                            ui.checkbox(&mut ch.label_opts.show_cat, "类别");
                            ui.checkbox(&mut ch.label_opts.show_ser, "系列");
                            ui.checkbox(&mut ch.label_opts.show_pct, "百分比");
                            ui.checkbox(&mut ch.label_opts.show_legend_key, "图例项");
                            ui.checkbox(&mut ch.label_opts.leader_lines, "引导线");
                        },
                    );
                    ui.end_row();
                    ui.label("标签位置");
                    let dlbl_lbl = match ch.label_opts.position.as_str() {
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
                    };
                    ui_kit::combo_box_custom(ui, "dlbl_pos", dlbl_lbl, col2_w, |ui, close| {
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
                            if ui_kit::combo_option_row(ui, label, ch.label_opts.position == k, 140.0).clicked() {
                                ch.label_opts.position = k.to_string();
                                *close = true;
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("系列引用");
                    ui.allocate_ui(egui::vec2(col2_w, 0.0), |ui| {
                        ui.set_max_width(col2_w);
                        ui.collapsing("逐系列引用（高级）", |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("chart_series_refs_scroll")
                                .max_height(150.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    let ref_w = (ui.available_width() - 40.0).max(100.0);
                                    for (i, se) in ch.series.iter_mut().enumerate() {
                                        ui.label(
                                            egui::RichText::new(format!("系列{}", i + 1))
                                                .font(ui_kit::medium_in(ctx, 12.0)),
                                        );
                                        ui.horizontal(|ui| {
                                            ui.label("名称");
                                            ui.add(
                                                egui::TextEdit::singleline(&mut se.name_ref)
                                                    .desired_width(ref_w),
                                            );
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label("分类");
                                            ui.add(
                                                egui::TextEdit::singleline(&mut se.cat_ref)
                                                    .desired_width(ref_w),
                                            );
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label("数值");
                                            ui.add(
                                                egui::TextEdit::singleline(&mut se.val_ref)
                                                    .desired_width(ref_w),
                                            );
                                        });
                                    }
                                });
                        });
                    });
                    ui.end_row();

                    if ch.kind == sheetcore::charts::ChartKind::Radar {
                        ui.label("雷达样式");
                        let radar_lbl = match ch.radar_style.as_str() {
                            "standard" => "标准",
                            "filled" => "填充",
                            _ => "带数据标记",
                        };
                        ui_kit::combo_box_custom(ui, "radar_style", radar_lbl, col2_w, |ui, close| {
                            for (k, label) in [
                                ("standard", "标准"),
                                ("marker", "带数据标记"),
                                ("filled", "填充"),
                            ] {
                                if ui_kit::combo_option_row(ui, label, ch.radar_style == k, 140.0).clicked() {
                                    ch.radar_style = k.to_string();
                                    *close = true;
                                }
                            }
                        });
                        ui.end_row();
                    }

                    ui.label("图例");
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
                        "t" => "顶部",
                        "b" => "底部",
                        "l" => "左侧",
                        "r" => "右侧",
                        _ => "无",
                    };
                    ui_kit::combo_box_custom(ui, "legend_pos", cur_legend_lbl, col2_w, |ui, close| {
                        for (k, label) in [
                            ("", "无"),
                            ("r", "右侧"),
                            ("t", "顶部"),
                            ("b", "底部"),
                            ("l", "左侧"),
                        ] {
                            if ui_kit::combo_option_row(ui, label, cur_legend_key == k, 140.0).clicked() {
                                ch.legend = !k.is_empty();
                                ch.legend_pos = k.to_string();
                                *close = true;
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("X 轴标题");
                    ui.add(egui::TextEdit::singleline(&mut ch.axis_x).desired_width(col2_w));
                    ui.end_row();
                    ui.label("Y 轴标题");
                    ui.add(egui::TextEdit::singleline(&mut ch.axis_y).desired_width(col2_w));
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
                            let mut hi = ch.y_max.unwrap_or(100.0);
                            let spin_w = ((col2_w - 84.0) * 0.5).clamp(56.0, 86.0);
                            ui_kit::spin(ui, &mut lo, -1e9, 1e9, 1.0, spin_w);
                            ui.label("到");
                            ui_kit::spin(ui, &mut hi, -1e9, 1e9, 1.0, spin_w);
                            ch.y_min = Some(lo);
                            ch.y_max = Some(hi);
                        }
                    });
                    ui.end_row();
                    ui.label("数据区域");
                    ui.horizontal(|ui| {
                        let btn_w = 72.0;
                        let gap = ui.spacing().item_spacing.x;
                        let input_w = (col2_w - btn_w - gap).max(100.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.dialogs.collab_chart_app.chart_src)
                                .desired_width(input_w),
                        );
                        if ui.add_sized([btn_w, 24.0], egui::Button::new("重新读取")).clicked() {
                            self.dialogs.collab_chart_app.chart_reload_src = true;
                        }
                    });
                    ui.end_row();

                    ui.label("系列");
                    ui.label(format!("{} 个", ch.series.len()));
                    ui.end_row();
                });
                let y_range_invalid = match (ch.y_min, ch.y_max) {
                    (Some(lo), Some(hi)) => lo >= hi,
                    _ => false,
                };
                if y_range_invalid {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("Y 轴最小值必须小于最大值")
                            .size(11.0)
                            .color(pal.err_fg),
                    );
                }
                if !ch.series.is_empty() {
                    ui.separator();
                    dlg_section(ui, "系列颜色与样式");
                    egui::ScrollArea::vertical()
                        .id_salt("chart_series_color_scroll")
                        .max_height(150.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            let row_w = ui.available_width();
                            for (si, srs) in ch.series.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    let mut c = srs.color.unwrap_or([0x4F, 0x81, 0xBD]);
                                    if ui.color_edit_button_srgb(&mut c).changed() {
                                        srs.color = Some(c);
                                    }
                                    let combo_w = 96.0;
                                    let sec_w = 52.0;
                                    let name_w = (row_w - 36.0 - combo_w - sec_w - 24.0).max(60.0);
                                    ui.allocate_ui(egui::vec2(name_w, 22.0), |ui| {
                                        ui.set_max_width(name_w);
                                        let disp = if srs.name.is_empty() {
                                            format!("系列{}", si + 1)
                                        } else {
                                            srs.name.clone()
                                        };
                                        ui.add(egui::Label::new(disp.clone()).truncate())
                                            .on_hover_text(disp);
                                    });
                                    let cur = srs.kind.map(|k| k.label()).unwrap_or("跟随图表");
                                    ui_kit::combo_box_custom(
                                        ui,
                                        ("sekind", si),
                                        cur,
                                        combo_w,
                                        |ui, close| {
                                            if ui_kit::combo_option_row(ui, "跟随图表", srs.kind.is_none(), 110.0)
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
                                                if ui_kit::combo_option_row(ui, k.label(), srs.kind == Some(k), 110.0)
                                                    .clicked()
                                                {
                                                    srs.kind = Some(k);
                                                    *close = true;
                                                }
                                            }
                                        },
                                    );
                                    ui.checkbox(&mut srs.secondary, "次轴");
                                });
                            }
                        });
                }
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, "插入", !y_range_invalid, "取消");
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
        ui_kit::window(ctx, "图表管理", 460.0)
            .collapsible(false)
            .default_width(460.0)
            .open(&mut open)
            .show(ctx, |ui| {
                if charts.is_empty() {
                    ui.label(
                        egui::RichText::new("这张表还没有图表")
                            .size(12.0)
                            .color(pal.text_weak),
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("chart_mgr_scroll")
                        .max_height(280.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            let row_w = ui.available_width();
                            for (i, ch) in charts.iter().enumerate() {
                                let info = format!(
                                    "{}. {}（{} 系列，锚点 {}-{}）",
                                    i + 1,
                                    if ch.title.is_empty() { "图表" } else { &ch.title },
                                    ch.series.len(),
                                    cell_name(ch.anchor.0, ch.anchor.1),
                                    cell_name(ch.anchor.2, ch.anchor.3)
                                );
                                ui.horizontal(|ui| {
                                    let gap = ui.spacing().item_spacing.x;
                                    let del_w = 52.0;
                                    let kind_w = if matches!(ch.kind, sheetcore::charts::ChartKind::Unknown) {
                                        118.0
                                    } else {
                                        108.0
                                    };
                                    let label_w = (row_w - kind_w - del_w - gap * 2.0 - 4.0).max(100.0);
                                    ui.allocate_ui(egui::vec2(label_w, 26.0), |ui| {
                                        ui.set_max_width(label_w);
                                        ui.add(egui::Label::new(info.clone()).truncate())
                                            .on_hover_text(info);
                                    });
                                    if matches!(ch.kind, sheetcore::charts::ChartKind::Unknown) {
                                        ui.allocate_ui(egui::vec2(kind_w, 26.0), |ui| {
                                            ui.label(
                                                egui::RichText::new("仅保留原图")
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                            )
                                            .on_hover_text("此高级图种只保留原图，暂不支持更改类型");
                                        });
                                    } else {
                                        ui_kit::combo_box_custom(
                                            ui,
                                            ("ret", i),
                                            ch.kind.label(),
                                            kind_w,
                                            |ui, close| {
                                                for k in MGR_CHART_KINDS {
                                                    if ui_kit::combo_option_row(
                                                        ui,
                                                        k.label(),
                                                        ch.kind == k,
                                                        110.0,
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
                                    if ui
                                        .add_sized([del_w, 26.0], egui::Button::new("删除"))
                                        .clicked()
                                    {
                                        del = Some(i);
                                    }
                                });
                            }
                        });
                }
                if ui_kit::footer_close(ui, "关闭") {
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
