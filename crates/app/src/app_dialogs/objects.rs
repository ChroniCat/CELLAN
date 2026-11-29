//! Chart and pivot-table dialogs.

use crate::*;

impl SheetApp {
    /// 新建/编辑图表的对话框
    pub(crate) fn chart_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut ch) = self.chart_edit.take() else { return };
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
                        ui.text_edit_singleline(&mut self.chart_src);
                        if ui.small_button("重新读取").clicked() {
                            self.chart_reload_src = true;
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
        if self.chart_reload_src {
            self.chart_reload_src = false;
            if let Some(rect) = sheetcore::table::parse_a1(&self.chart_src) {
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
                self.status = format!("已按 {} 重新读取数据", self.chart_src);
            } else {
                self.status = "数据区域格式不对，写 A1:C10 这样".into();
            }
        }
        if ok {
            self.commit_chart(ch);
        } else if !cancel && open {
            self.chart_edit = Some(ch);
        }
    }

    /// 图表管理：改类型、删除
    pub(crate) fn chart_manager(&mut self, ctx: &egui::Context) {
        if !self.chart_mgr {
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
                if let Some(path) = self.wb.path.clone() {
                    match sheetcore::chart_write::replace_chart(&path, &ch.part, &nc) {
                        Ok(()) => {
                            self.wb.chart_edits.push(ch.part.clone());
                            self.reload_charts();
                            self.status = format!("已改成{}", k.label());
                        }
                        Err(e) => self.status = format!("改类型失败：{e}"),
                    }
                }
            }
        }
        if let Some(i) = del {
            if let Some(ch) = charts.get(i) {
                if let Some(path) = self.wb.path.clone() {
                    match sheetcore::chart_write::delete_chart(&path, &ch.drawing, &ch.part) {
                        Ok(()) => {
                            self.reload_charts();
                            self.status = "已删除图表".into();
                        }
                        Err(e) => self.status = format!("删除失败：{e}"),
                    }
                }
            }
        }
        if !open {
            self.chart_mgr = false;
        }
    }

    /// 数据透视表对话框
    pub(crate) fn pivot_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut spec) = self.pivot_edit.take() else { return };
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;
        // 源区域表头
        let (sr1, sc1, _, sc2) = spec.source;
        let fields: Vec<(u32, String)> = (sc1..=sc2)
            .map(|c| {
                (
                    c,
                    self.wb
                        .sheet(self.sheet_idx)
                        .get(sr1, c)
                        .map(|x| x.value.display())
                        .unwrap_or_else(|| cell_name(0, c)),
                )
            })
            .collect();
        let fname = |c: u32| {
            fields
                .iter()
                .find(|(cc, _)| *cc == c)
                .map(|(_, n)| n.clone())
                .unwrap_or_default()
        };
        let mut excl_text = spec.exclude.join(",");
        ui_kit::window(ctx, "数据透视表", 360.0)
            .collapsible(false)
            .resizable(false)
            .default_width(360.0)
            .open(&mut open)
            .show(ctx, |ui| {
                dlg_section(ui, "布局");
                egui::Grid::new("pivot_grid").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                    ui.label("源区域");
                    ui.label(format!(
                        "{}-{}（{} 行）",
                        cell_name(spec.source.0, spec.source.1),
                        cell_name(spec.source.2, spec.source.3),
                        spec.source.2 - spec.source.0
                    ));
                    ui.end_row();

                    ui.label("行字段");
                    egui::ComboBox::from_id_salt("pivot_row")
                        .selected_text(fname(spec.row_field))
                        .show_ui(ui, |ui| {
                            for (c, n) in fields.iter() {
                                if ui.selectable_label(spec.row_field == *c, n).clicked() {
                                    spec.row_field = *c;
                                }
                            }
                        });
                    ui.end_row();

                    ui.label("列字段");
                    egui::ComboBox::from_id_salt("pivot_col")
                        .selected_text(match spec.col_field {
                            Some(c) => fname(c),
                            None => "（无）".into(),
                        })
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(spec.col_field.is_none(), "（无）").clicked() {
                                spec.col_field = None;
                            }
                            for (c, n) in fields.iter() {
                                if ui.selectable_label(spec.col_field == Some(*c), n).clicked() {
                                    spec.col_field = Some(*c);
                                }
                            }
                        });
                    ui.end_row();

                    ui.label("值字段");
                    egui::ComboBox::from_id_salt("pivot_val")
                        .selected_text(fname(spec.value_field))
                        .show_ui(ui, |ui| {
                            for (c, n) in fields.iter() {
                                if ui.selectable_label(spec.value_field == *c, n).clicked() {
                                    spec.value_field = *c;
                                }
                            }
                        });
                    ui.end_row();

                    ui.label("汇总方式");
                    egui::ComboBox::from_id_salt("pivot_agg")
                        .selected_text(spec.agg.label())
                        .show_ui(ui, |ui| {
                            for a in [
                                sheetcore::pivot::Agg::Sum,
                                sheetcore::pivot::Agg::Count,
                                sheetcore::pivot::Agg::Avg,
                                sheetcore::pivot::Agg::Max,
                                sheetcore::pivot::Agg::Min,
                            ] {
                                if ui.selectable_label(spec.agg == a, a.label()).clicked() {
                                    spec.agg = a;
                                }
                            }
                        });
                    ui.end_row();

                    ui.label("分组");
                    egui::ComboBox::from_id_salt("pivot_group")
                        .selected_text(spec.group.label())
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(spec.group == sheetcore::pivot::GroupBy::None, "不分组").clicked() {
                                spec.group = sheetcore::pivot::GroupBy::None;
                            }
                            if ui.selectable_label(spec.group == sheetcore::pivot::GroupBy::Year, "按年").clicked() {
                                spec.group = sheetcore::pivot::GroupBy::Year;
                            }
                            if ui.selectable_label(spec.group == sheetcore::pivot::GroupBy::Month, "按月").clicked() {
                                spec.group = sheetcore::pivot::GroupBy::Month;
                            }
                            let is_bucket = matches!(spec.group, sheetcore::pivot::GroupBy::Bucket(_));
                            if ui.selectable_label(is_bucket, "按数值区间").clicked() && !is_bucket {
                                spec.group = sheetcore::pivot::GroupBy::Bucket(100.0);
                            }
                        });
                    ui.end_row();

                    if let sheetcore::pivot::GroupBy::Bucket(w) = &mut spec.group {
                        ui.label("区间宽度");
                        let mut wv = *w;
                        if ui_kit::spin(ui, &mut wv, 0.1, 1e9, 1.0, 72.0) {
                            *w = wv;
                        }
                        ui.end_row();
                    }

                    ui.label("排除值");
                    ui.add(
                        egui::TextEdit::singleline(&mut excl_text)
                            .hint_text("逗号分隔，如 华北,2024-01")
                            .desired_width(180.0),
                    );
                    ui.end_row();

                    ui.checkbox(&mut self.pivot_real, "生成可刷新的透视表");
                    ui.end_row();
                    ui.label("");
                    ui.label(
                        egui::RichText::new("关掉则只粘贴数值；打开后 Excel 里能拖字段")
                            .weak()
                            .size(10.0),
                    );
                    ui.end_row();

                    ui.label("输出到");
                    let (r, c) = self.sel;
                    ui.label(format!("{}（当前选中格）", cell_name(r, c)));
                    ui.end_row();
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::secondary_button(ui, "取消").clicked() {
                            cancel = true;
                        }
                        if ui_kit::secondary_button(ui, "多字段…").clicked() {
                            let sp2 = sheetcore::pivot_multi::PivotSpec2::from_legacy(&spec);
                            self.pivot2_edit = Some((sp2, self.sel));
                            cancel = true;
                        }
                        if ui_kit::primary_button(ui, "生成").clicked() {
                            apply = true;
                        }
                    });
                });
            });
        if apply {
            spec.exclude = excl_text
                .split([',', '，'])
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect();
            self.generate_pivot(&spec);
        } else if !cancel && open {
            self.pivot_edit = Some(spec);
        }
    }

    /// 多字段透视（C12.3）：行/列/值/筛选列表编辑，生成值化网格并可刷新。
    pub(crate) fn pivot2_dialog(&mut self, ctx: &egui::Context) {
        let Some((mut spec, at)) = self.pivot2_edit.take() else { return };
        let mut open = true;
        let mut apply = false;
        let mut refresh = false;
        let mut cancel = false;
        let (sr1, sc1, _, sc2) = spec.source;
        let fields: Vec<(u32, String)> = (sc1..=sc2)
            .map(|c| {
                (
                    c,
                    self.wb
                        .sheet(self.sheet_idx)
                        .get(sr1, c)
                        .map(|x| x.value.display())
                        .unwrap_or_else(|| cell_name(0, c)),
                )
            })
            .collect();
        let fname = |c: u32| {
            fields
                .iter()
                .find(|(cc, _)| *cc == c)
                .map(|(_, n)| n.clone())
                .unwrap_or_default()
        };
        ui_kit::window(ctx, "多字段透视表（值）", 460.0)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "源区域 {}–{}；生成的是数值结果，刷新按当前数据重算",
                        cell_name(spec.source.0, spec.source.1),
                        cell_name(spec.source.2, spec.source.3)
                    ))
                    .weak()
                    .size(11.0),
                );
                ui.separator();

                ui.horizontal(|ui| {
                    ui.label("行字段");
                    let n = spec.rows.len();
                    for i in 0..n {
                        egui::ComboBox::from_id_salt(format!("p2row{i}"))
                            .selected_text(fname(spec.rows[i].col))
                            .width(82.0)
                            .show_ui(ui, |ui| {
                                for (c, name) in fields.iter() {
                                    if ui.selectable_label(spec.rows[i].col == *c, name).clicked() {
                                        spec.rows[i].col = *c;
                                    }
                                }
                            });
                        if ui.small_button("↑").clicked() {
                            sheetcore::pivot_multi::move_axis(
                                &mut spec,
                                sheetcore::pivot_multi::Axis::Rows,
                                i,
                                -1,
                            );
                        }
                        if ui.small_button("↓").clicked() {
                            sheetcore::pivot_multi::move_axis(
                                &mut spec,
                                sheetcore::pivot_multi::Axis::Rows,
                                i,
                                1,
                            );
                        }
                        if ui.small_button("×").clicked() {
                            spec.rows.remove(i);
                            break;
                        }
                    }
                    ui.menu_button("+ 行", |ui| {
                        for (c, name) in fields.iter() {
                            if ui.button(name).clicked() {
                                spec.rows.push(sheetcore::pivot_multi::AxisField::plain(*c));
                                ui.close_menu();
                            }
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.label("列字段");
                    let n = spec.cols.len();
                    for i in 0..n {
                        egui::ComboBox::from_id_salt(format!("p2col{i}"))
                            .selected_text(fname(spec.cols[i].col))
                            .width(82.0)
                            .show_ui(ui, |ui| {
                                for (c, name) in fields.iter() {
                                    if ui.selectable_label(spec.cols[i].col == *c, name).clicked() {
                                        spec.cols[i].col = *c;
                                    }
                                }
                            });
                        if ui.small_button("↑").clicked() {
                            sheetcore::pivot_multi::move_axis(
                                &mut spec,
                                sheetcore::pivot_multi::Axis::Cols,
                                i,
                                -1,
                            );
                        }
                        if ui.small_button("↓").clicked() {
                            sheetcore::pivot_multi::move_axis(
                                &mut spec,
                                sheetcore::pivot_multi::Axis::Cols,
                                i,
                                1,
                            );
                        }
                        if ui.small_button("×").clicked() {
                            spec.cols.remove(i);
                            break;
                        }
                    }
                    ui.menu_button("+ 列", |ui| {
                        for (c, name) in fields.iter() {
                            if ui.button(name).clicked() {
                                spec.cols.push(sheetcore::pivot_multi::AxisField::plain(*c));
                                ui.close_menu();
                            }
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.label("值字段");
                    let n = spec.values.len();
                    for i in 0..n {
                        egui::ComboBox::from_id_salt(format!("p2val{i}"))
                            .selected_text(fname(spec.values[i].col))
                            .width(82.0)
                            .show_ui(ui, |ui| {
                                for (c, name) in fields.iter() {
                                    if ui.selectable_label(spec.values[i].col == *c, name).clicked() {
                                        spec.values[i].col = *c;
                                    }
                                }
                            });
                        egui::ComboBox::from_id_salt(format!("p2agg{i}"))
                            .selected_text(spec.values[i].agg.label())
                            .width(64.0)
                            .show_ui(ui, |ui| {
                                for a in [
                                    sheetcore::pivot::Agg::Sum,
                                    sheetcore::pivot::Agg::Count,
                                    sheetcore::pivot::Agg::Avg,
                                    sheetcore::pivot::Agg::Max,
                                    sheetcore::pivot::Agg::Min,
                                ] {
                                    if ui.selectable_label(spec.values[i].agg == a, a.label()).clicked() {
                                        spec.values[i].agg = a;
                                    }
                                }
                            });
                        egui::ComboBox::from_id_salt(format!("p2sa{i}"))
                            .selected_text(spec.values[i].show_as.label())
                            .width(96.0)
                            .show_ui(ui, |ui| {
                                for sa in [
                                    sheetcore::pivot_multi::ShowAs::Normal,
                                    sheetcore::pivot_multi::ShowAs::PercentOfRow,
                                    sheetcore::pivot_multi::ShowAs::PercentOfColumn,
                                    sheetcore::pivot_multi::ShowAs::PercentOfTotal,
                                    sheetcore::pivot_multi::ShowAs::DifferencePrev,
                                    sheetcore::pivot_multi::ShowAs::PercentDifferencePrev,
                                    sheetcore::pivot_multi::ShowAs::Index,
                                ] {
                                    if ui
                                        .selectable_label(spec.values[i].show_as == sa, sa.label())
                                        .clicked()
                                    {
                                        spec.values[i].show_as = sa;
                                    }
                                }
                            });
                        // 自定义基准：Excel 的「基准字段 / 基准项」
                        if matches!(
                            spec.values[i].show_as,
                            sheetcore::pivot_multi::ShowAs::DifferencePrev
                                | sheetcore::pivot_multi::ShowAs::PercentDifferencePrev
                        ) {
                            let axis_cols: Vec<u32> = spec
                                .rows
                                .iter()
                                .map(|f| f.col)
                                .chain(spec.cols.iter().map(|f| f.col))
                                .collect();
                            let cur = spec.values[i].base.clone();
                            let label = cur
                                .as_ref()
                                .map(|(c, it)| format!("{}={}", fname(*c), it))
                                .unwrap_or_else(|| "上一项".to_string());
                            egui::ComboBox::from_id_salt(format!("p2base{i}"))
                                .selected_text(label)
                                .width(120.0)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_label(cur.is_none(), "上一项（默认）")
                                        .clicked()
                                    {
                                        spec.values[i].base = None;
                                    }
                                    for c in axis_cols.iter().copied() {
                                        let first = self
                                            .wb
                                            .sheet(self.sheet_idx)
                                            .get(spec.source.0 + 1, c)
                                            .map(|x| x.value.display())
                                            .unwrap_or_default();
                                        if ui
                                            .selectable_label(
                                                matches!(&cur, Some((bc, _)) if *bc == c),
                                                format!("以 {} 的「{}」为基准", fname(c), first),
                                            )
                                            .clicked()
                                        {
                                            spec.values[i].base = Some((c, first));
                                        }
                                    }
                                });
                            if let Some((bc, item)) = spec.values[i].base.clone() {
                                let items: std::sync::Arc<Vec<String>> = {
                                    let sh = self.wb.sheet(self.sheet_idx);
                                    let key = (
                                        self.doc_uid,
                                        sh.identity,
                                        sh.cell_version().clone(),
                                        spec.source,
                                        bc,
                                    );
                                    if let Some(hit) = self
                                        .normal_page_breaks
                                        .pivot2_base_items
                                        .as_ref()
                                        .filter(|c| c.key == key)
                                    {
                                        hit.items.clone()
                                    } else {
                                        let mut seen: std::collections::HashSet<String> =
                                            std::collections::HashSet::new();
                                        let mut collected: Vec<String> = Vec::new();
                                        let r_lo = spec.source.0.saturating_add(1);
                                        if r_lo <= spec.source.2 {
                                            for (_, cell) in sh.iter_rect((r_lo, bc, spec.source.2, bc)) {
                                                let t = cell.value.display();
                                                if !t.is_empty() && seen.insert(t.clone()) {
                                                    collected.push(t);
                                                }
                                            }
                                        }
                                        let arc = std::sync::Arc::new(collected);
                                        self.normal_page_breaks.pivot2_base_items =
                                            Some(grid_render_cache::Pivot2BaseItemsCache {
                                                key,
                                                items: arc.clone(),
                                            });
                                        arc
                                    }
                                };
                                egui::ComboBox::from_id_salt(format!("p2baseitem{i}"))
                                    .selected_text(item.clone())
                                    .width(96.0)
                                    .show_ui(ui, |ui| {
                                        egui::ScrollArea::vertical().max_height(260.0).show_rows(
                                            ui,
                                            18.0,
                                            items.len(),
                                            |ui, row_range| {
                                                for idx in row_range {
                                                    let it = &items[idx];
                                                    if ui.selectable_label(&item == it, it).clicked()
                                                    {
                                                        spec.values[i].base = Some((bc, it.clone()));
                                                    }
                                                }
                                            },
                                        );
                                    });
                            }
                        }
                        if ui.small_button("×").clicked() {
                            spec.values.remove(i);
                            break;
                        }
                    }
                    ui.menu_button("+ 值", |ui| {
                        for (c, name) in fields.iter() {
                            if ui.button(name).clicked() {
                                spec.values.push(sheetcore::pivot_multi::ValueField {
                                    col: *c,
                                    agg: sheetcore::pivot::Agg::Sum,
                                    label: None,
                                    show_as: sheetcore::pivot_multi::ShowAs::Normal,
                                    base: None,
                                });
                                ui.close_menu();
                            }
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.label("筛选");
                    let n = spec.filters.len();
                    for i in 0..n {
                        egui::ComboBox::from_id_salt(format!("p2flt{i}"))
                            .selected_text(fname(spec.filters[i].col))
                            .width(82.0)
                            .show_ui(ui, |ui| {
                                for (c, name) in fields.iter() {
                                    if ui.selectable_label(spec.filters[i].col == *c, name).clicked() {
                                        spec.filters[i].col = *c;
                                    }
                                }
                            });
                        let mut keep = spec.filters[i].keep.join(",");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut keep)
                                    .hint_text("保留值，逗号分隔；空=全部")
                                    .desired_width(150.0),
                            )
                            .changed()
                        {
                            spec.filters[i].keep = keep
                                .split([',', '，'])
                                .map(|x| x.trim().to_string())
                                .filter(|x| !x.is_empty())
                                .collect();
                        }
                        if ui.small_button("×").clicked() {
                            spec.filters.remove(i);
                            break;
                        }
                    }
                    ui.menu_button("+ 筛选", |ui| {
                        for (c, name) in fields.iter() {
                            if ui.button(name).clicked() {
                                spec.filters.push(sheetcore::pivot_multi::FilterField {
                                    col: *c,
                                    keep: Vec::new(),
                                });
                                ui.close_menu();
                            }
                        }
                    });
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.checkbox(&mut spec.layout.tabular, "表格形式（每层标签都显示）");
                    ui.label("排序依据");
                    egui::ComboBox::from_id_salt("p2sort")
                        .selected_text(match spec.layout.sort {
                            sheetcore::pivot_multi::AxisSort::Pinyin => "拼音",
                            sheetcore::pivot_multi::AxisSort::Source => "数据源顺序",
                        })
                        .width(96.0)
                        .show_ui(ui, |ui| {
                            for (v, label, hint) in [
                                (
                                    sheetcore::pivot_multi::AxisSort::Pinyin,
                                    "拼音",
                                    "Excel 新建数据透视表的默认排序",
                                ),
                                (
                                    sheetcore::pivot_multi::AxisSort::Source,
                                    "数据源顺序",
                                    "与 Excel 打开既有文件时 rowItems 的顺序一致",
                                ),
                            ] {
                                if ui
                                    .selectable_label(spec.layout.sort == v, label)
                                    .on_hover_text(hint)
                                    .clicked()
                                {
                                    spec.layout.sort = v;
                                }
                            }
                        });
                    ui.horizontal(|ui| {
                        ui.label("计算字段");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.pivot2_calc_field)
                                .desired_width(220.0)
                                .hint_text("名称=公式（如 总价=金额*2）"),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("计算项");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.pivot2_calc_item)
                                .desired_width(220.0)
                                .hint_text("名称=项1+项2（如 合计=华东+华北）"),
                        );
                    });
                    ui.checkbox(&mut spec.layout.subtotals, "小计");
                    ui.checkbox(&mut spec.layout.grand_totals, "总计");
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::secondary_button(ui, "取消").clicked() {
                            cancel = true;
                        }
                        if ui_kit::primary_button(ui, "生成").clicked() {
                            apply = true;
                        }
                        let can_refresh = self.pivot2_last.is_some();
                        if ui
                            .add_enabled(can_refresh, egui::Button::new("刷新"))
                            .clicked()
                        {
                            refresh = true;
                            apply = true;
                        }
                    });
                });
            });
        if apply {
            if spec.rows.is_empty() && spec.values.is_empty() {
                self.status = "多字段透视至少要有一个行字段或值字段".into();
                self.pivot2_edit = Some((spec, at));
                return;
            }
            let (pos, clear) = if refresh {
                match self.pivot2_last.clone() {
                    Some((si, _, rect)) if si == self.sheet_idx => ((rect.0, rect.1), Some(rect)),
                    _ => (at, None),
                }
            } else {
                (at, None)
            };
            self.apply_pivot2(&spec, pos, clear, refresh);
        } else if !cancel && open {
            self.pivot2_edit = Some((spec, at));
        }
    }
}
