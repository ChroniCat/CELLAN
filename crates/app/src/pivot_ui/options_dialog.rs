//! WPS 6 页签「数据透视表选项」对话框（Batch 3B）：
//! - 布局和格式（合并标签、压缩缩进、多列页筛选排布、错误值/空值显示、自动列宽、保留格式）
//! - 汇总和筛选（行列总计、多字段筛选、分类汇总含隐藏项、自定义序列排序、布局与小计位置）
//! - 显示（+/- 按钮、工具提示、字段标题、经典拖放布局、显示空行/空列、字段列表排序、样式增强）
//! - 打印（打印 +/- 按钮、重复打印行标签、自动设置打印标题行）
//! - 数据（随文件保存源数据、启用明细下钻、打开时刷新、自动刷新/自动扩展、保留项目数上限）
//! - 可选文字（标题与说明）

use super::{
    PivotOptionsDraft, ReportLayout, SubtotalPos, parse_pivot_source_text, pivot_source_name,
    prepare_pivot_source_change,
};
use crate::{SheetApp, theme, ui_kit};
use eframe::egui::{self, Color32, Stroke};

const OPTIONS_TABS: [&str; 6] = [
    "布局和格式",
    "汇总和筛选",
    "显示",
    "打印",
    "数据",
    "可选文字",
];

impl SheetApp {
    pub(crate) fn draw_pivot_options_dialog(&mut self, ctx: &egui::Context) {
        let Some(pid) = self.pivot_ui.options_pivot_id else {
            self.pivot_ui.options_draft = None;
            return;
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            self.pivot_ui.options_pivot_id = None;
            self.pivot_ui.options_draft = None;
            return;
        };
        if self
            .pivot_ui
            .options_draft
            .as_ref()
            .is_none_or(|d| d.pivot_id != pid)
        {
            let p = self.wb.pivots[pidx].clone();
            let src_si = self
                .source_sheet_index_of(&p)
                .unwrap_or_else(|| self.sheet_idx.min(self.wb.sheets.len().saturating_sub(1)));
            if self.pivot_ui.source_range_edit.trim().is_empty() {
                self.pivot_ui.source_range_edit = p.source_name.clone().unwrap_or_else(|| {
                    crate::range_label(
                        (p.spec.source.0, p.spec.source.1),
                        (p.spec.source.2, p.spec.source.3),
                    )
                });
            }
            self.pivot_ui.options_draft = Some(PivotOptionsDraft {
                pivot_id: pid,
                tab: 0,
                err_enabled: p.options.error_cell_text.is_some(),
                err_txt: p.options.error_cell_text.clone().unwrap_or_default(),
                source_sheet_idx: src_si,
                model: p,
                error_msg: None,
            });
        }
        let Some(mut draft) = self.pivot_ui.options_draft.take() else {
            return;
        };
        let sheet_names: Vec<String> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        draft.source_sheet_idx = draft
            .source_sheet_idx
            .min(sheet_names.len().saturating_sub(1));

        let mut open = true;
        let mut apply = false;
        let mut close_now = false;
        let mut jump_pick_source = false;
        let pal = theme::palette();

        ui_kit::window(ctx, "数据透视表选项", 560.0)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                // 顶部通用信息：透视表名称
                ui.horizontal(|ui| {
                    ui.label("数据透视表名称：");
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.model.name)
                            .desired_width(240.0),
                    );
                });
                ui.add_space(6.0);

                // 6 页签切换条（严格对齐 WPS 数据透视表选项）
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (idx, title) in OPTIONS_TABS.iter().enumerate() {
                        let active = draft.tab == idx;
                        let (fill, fg) = if active {
                            ui_kit::active_dialog_tab_colors(pal)
                        } else {
                            (pal.page_bg, pal.text)
                        };
                        let btn = egui::Button::new(
                            egui::RichText::new(*title).size(12.0).color(fg),
                        )
                        .fill(fill)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if active { pal.accent } else { pal.card_border },
                        ))
                        .corner_radius(4.0);
                        if ui.add(btn).clicked() {
                            draft.tab = idx;
                        }
                    }
                });
                ui.separator();
                ui.add_space(4.0);

                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(4, 2))
                    .show(ui, |ui| {
                        ui.set_min_height(280.0);
                        match draft.tab {
                            // 0. 布局和格式
                            0 => {
                                let opts = &mut draft.model.options;
                                ui.label(egui::RichText::new("布局").strong().size(12.0));
                                ui.add_space(2.0);
                                ui.checkbox(&mut opts.merge_labels, "合并且居中排列带标签的单元格");
                                ui.horizontal(|ui| {
                                    ui.label("以压缩形式显示行标签时，缩进：");
                                    let mut ind = opts.compact_indent as u32;
                                    if ui.add(egui::DragValue::new(&mut ind).range(0..=15)).changed() {
                                        opts.compact_indent = ind as u8;
                                    }
                                    ui.label("个字符");
                                });
                                ui.horizontal(|ui| {
                                    ui.label("“报表筛选”区域中的字段显示方式：");
                                    egui::ComboBox::from_id_salt("po_page_order")
                                        .selected_text(if opts.page_over_then_down {
                                            "先行后列"
                                        } else {
                                            "先列后行"
                                        })
                                        .width(110.0)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(&mut opts.page_over_then_down, false, "先列后行");
                                            ui.selectable_value(&mut opts.page_over_then_down, true, "先行后列");
                                        });
                                });
                                ui.horizontal(|ui| {
                                    ui.label(if opts.page_over_then_down {
                                        "每行的报表筛选字段数（0=不换行）："
                                    } else {
                                        "每列的报表筛选字段数（0=不换列）："
                                    });
                                    ui.add(egui::DragValue::new(&mut opts.page_wrap).range(0..=50));
                                });

                                ui.add_space(6.0);
                                ui.separator();
                                ui.label(egui::RichText::new("格式").strong().size(12.0));
                                ui.add_space(2.0);
                                egui::Grid::new("po_fmt_grid")
                                    .num_columns(2)
                                    .spacing([10.0, 6.0])
                                    .show(ui, |ui| {
                                        ui.checkbox(&mut draft.err_enabled, "对于错误值，显示：");
                                        ui.add_enabled(
                                            draft.err_enabled,
                                            egui::TextEdit::singleline(&mut draft.err_txt)
                                                .desired_width(140.0)
                                                .hint_text("如 - 或 N/A"),
                                        );
                                        ui.end_row();

                                        ui.label("对于空单元格，显示：");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut opts.empty_cell_text)
                                                .desired_width(140.0)
                                                .hint_text("留空或填 0 / -"),
                                        );
                                        ui.end_row();
                                    });
                                ui.add_space(4.0);
                                ui.checkbox(&mut opts.autofit_cols, "更新时自动调整列宽");
                                ui.checkbox(&mut opts.preserve_formatting, "更新时保留单元格格式");
                            }
                            // 1. 汇总和筛选
                            1 => {
                                let opts = &mut draft.model.options;
                                ui.label(egui::RichText::new("总计").strong().size(12.0));
                                ui.checkbox(&mut opts.row_grand_totals, "显示行总计");
                                ui.checkbox(&mut opts.col_grand_totals, "显示列总计");
                                ui.add_space(6.0);
                                ui.separator();
                                ui.label(egui::RichText::new("筛选").strong().size(12.0));
                                ui.checkbox(&mut opts.multiple_field_filters, "允许每个字段有多个筛选");
                                ui.checkbox(
                                    &mut opts.subtotal_hidden_items,
                                    "在分类汇总中包含隐藏项目",
                                );
                                ui.add_space(6.0);
                                ui.separator();
                                ui.label(egui::RichText::new("排序与布局默认").strong().size(12.0));
                                ui.checkbox(&mut opts.use_custom_lists, "排序时使用自定义序列（月份/星期/季度）");
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label("报表布局：");
                                    for l in [
                                        ReportLayout::Compact,
                                        ReportLayout::Outline,
                                        ReportLayout::Tabular,
                                    ] {
                                        ui.radio_value(&mut opts.report_layout, l, l.label());
                                    }
                                });
                                ui.horizontal(|ui| {
                                    ui.label("分类汇总位置：");
                                    for s in [SubtotalPos::Bottom, SubtotalPos::Top, SubtotalPos::Off] {
                                        ui.radio_value(&mut opts.subtotal_pos, s, s.label());
                                    }
                                });
                            }
                            // 2. 显示
                            2 => {
                                let opts = &mut draft.model.options;
                                ui.label(egui::RichText::new("显示元素").strong().size(12.0));
                                ui.checkbox(&mut opts.show_drill, "显示展开/折叠按钮 (+/-)");
                                ui.checkbox(&mut opts.show_tooltips, "显示上下文工具提示");
                                ui.checkbox(&mut opts.show_headers, "显示字段标题和筛选下拉列表");
                                if ui
                                    .checkbox(
                                        &mut opts.classic_layout,
                                        "经典数据透视表布局（允许在网格中拖放字段）",
                                    )
                                    .changed()
                                    && opts.classic_layout
                                {
                                    opts.report_layout = ReportLayout::Tabular;
                                }
                                ui.checkbox(&mut opts.show_empty_rows, "在行中显示无数据的项目");
                                ui.checkbox(&mut opts.show_empty_cols, "在列中显示无数据的项目");
                                ui.add_space(6.0);
                                ui.separator();
                                ui.label(egui::RichText::new("字段列表").strong().size(12.0));
                                ui.horizontal(|ui| {
                                    ui.radio_value(&mut opts.field_list_sort_az, false, "按数据源顺序排序");
                                    ui.radio_value(&mut opts.field_list_sort_az, true, "按 A 到 Z 排序");
                                });
                                ui.add_space(6.0);
                                ui.separator();
                                ui.label(egui::RichText::new("样式与视觉增强").strong().size(12.0));
                                ui.horizontal_wrapped(|ui| {
                                    ui.checkbox(&mut opts.show_row_headers, "行标题");
                                    ui.checkbox(&mut opts.show_col_headers, "列标题");
                                    ui.checkbox(&mut opts.banded_rows, "镶边行");
                                    ui.checkbox(&mut opts.banded_cols, "镶边列");
                                    if ui.checkbox(&mut opts.repeat_labels, "重复项目标签").changed() {
                                        let enabled = opts.repeat_labels;
                                        for f in opts.row_ext.iter_mut().chain(&mut opts.col_ext) {
                                            f.repeat_labels = enabled;
                                        }
                                    }
                                    ui.checkbox(&mut opts.show_data_bars, "格内数据条");
                                    ui.checkbox(&mut opts.highlight_outliers, "Top10%/负值高亮");
                                });
                            }
                            // 3. 打印
                            3 => {
                                let opts = &mut draft.model.options;
                                ui.label(egui::RichText::new("打印设置").strong().size(12.0));
                                ui.add_space(4.0);
                                ui.checkbox(
                                    &mut opts.print_drill,
                                    "在数据透视表上显示展开/折叠按钮时，将其打印出来",
                                );
                                ui.checkbox(
                                    &mut opts.item_print_titles,
                                    "在每个打印页上重复行标签",
                                );
                                ui.checkbox(
                                    &mut opts.field_print_titles,
                                    "设置打印标题（分页打印时自动重复透视表字段标题行）",
                                );
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new("提示：勾选「设置打印标题」后，若工作表未手工指定打印标题行，打印预览与导出 PDF 时将自动把本透视表字段标题行设为每页重复标题。")
                                        .size(11.0)
                                        .color(pal.text_weak),
                                );
                            }
                            // 4. 数据
                            4 => {
                                let opts = &mut draft.model.options;
                                ui.label(egui::RichText::new("数据透视表数据").strong().size(12.0));
                                ui.add_space(2.0);
                                ui.horizontal(|ui| {
                                    ui.label("数据源区域：");
                                    let cur_src_name = sheet_names
                                        .get(draft.source_sheet_idx)
                                        .cloned()
                                        .unwrap_or_else(|| draft.model.source_sheet.clone());
                                    egui::ComboBox::from_id_salt("pivot_opts_src_sheet")
                                        .selected_text(&cur_src_name)
                                        .width(108.0)
                                        .show_ui(ui, |ui| {
                                            for (si, name) in sheet_names.iter().enumerate() {
                                                if ui
                                                    .selectable_label(draft.source_sheet_idx == si, name)
                                                    .clicked()
                                                {
                                                    draft.source_sheet_idx = si;
                                                    draft.error_msg = None;
                                                }
                                            }
                                        });
                                    let resp = ui.add(
                                        egui::TextEdit::singleline(&mut self.pivot_ui.source_range_edit)
                                            .desired_width(150.0)
                                            .hint_text("如 A1:H19"),
                                    );
                                    if resp.changed() {
                                        draft.error_msg = None;
                                    }
                                    if ui
                                        .small_button("拾取…")
                                        .on_hover_text("在工作表中直接拖选新数据源区域")
                                        .clicked()
                                    {
                                        jump_pick_source = true;
                                    }
                                });
                                ui.add_space(6.0);
                                ui.checkbox(&mut opts.save_data, "将源数据与文件一起保存");
                                ui.checkbox(&mut opts.enable_drill, "启用“显示明细数据”（允许双击数据格下钻）");
                                ui.checkbox(&mut opts.refresh_on_load, "打开文件时刷新数据");
                                ui.checkbox(&mut opts.auto_refresh, "源数据变动时自动刷新透视表");
                                ui.checkbox(&mut opts.auto_expand_source, "自动扩展底部新增源数据行");
                                ui.add_space(6.0);
                                ui.separator();
                                ui.label(egui::RichText::new("保留从数据源删除的项目").strong().size(12.0));
                                ui.horizontal(|ui| {
                                    ui.label("每个字段保留的项目数：");
                                    let cur_lbl = match opts.missing_items_limit {
                                        None => "自动",
                                        Some(0) => "无",
                                        Some(_) => "最大",
                                    };
                                    egui::ComboBox::from_id_salt("po_missing_limit")
                                        .selected_text(cur_lbl)
                                        .width(100.0)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(&mut opts.missing_items_limit, None, "自动");
                                            ui.selectable_value(&mut opts.missing_items_limit, Some(0), "无");
                                            ui.selectable_value(
                                                &mut opts.missing_items_limit,
                                                Some(1_048_576),
                                                "最大",
                                            );
                                        });
                                });
                            }
                            // 5. 可选文字
                            _ => {
                                let opts = &mut draft.model.options;
                                ui.label(egui::RichText::new("可选文字（辅助功能描述）").strong().size(12.0));
                                ui.add_space(4.0);
                                ui.label("标题：");
                                ui.add(
                                    egui::TextEdit::singleline(&mut opts.alt_title)
                                        .desired_width(ui.available_width() - 8.0)
                                        .hint_text("输入数据透视表简要标题…"),
                                );
                                ui.add_space(6.0);
                                ui.label("说明：");
                                ui.add(
                                    egui::TextEdit::multiline(&mut opts.alt_desc)
                                        .desired_width(ui.available_width() - 8.0)
                                        .desired_rows(6)
                                        .hint_text("输入供屏幕阅读器或文档审计使用的详细说明…"),
                                );
                            }
                        }
                    });

                if let Some(err) = &draft.error_msg {
                    ui.add_space(6.0);
                    let w = ui.available_width();
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(
                            pal.err_fg.r(),
                            pal.err_fg.g(),
                            pal.err_fg.b(),
                            22,
                        ))
                        .stroke(Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(
                                pal.err_fg.r(),
                                pal.err_fg.g(),
                                pal.err_fg.b(),
                                110,
                            ),
                        ))
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::symmetric(8, 5))
                        .show(ui, |ui| {
                            ui.set_width((w - 18.0).max(200.0));
                            ui.label(egui::RichText::new(err).size(12.0).color(pal.err_fg));
                        });
                }

                ui.add_space(6.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::secondary_button(ui, "取消").clicked() {
                            close_now = true;
                        }
                        if ui_kit::primary_button(ui, "确定").clicked() {
                            apply = true;
                        }
                    });
                });
            });

        if jump_pick_source {
            draft.model.options.error_cell_text =
                draft.err_enabled.then_some(draft.err_txt.clone());
            let saved_draft = draft;
            self.open_pivot_change_source_dialog(pid);
            if let Some(dlg) = self.pivot_ui.change_source.as_mut() {
                dlg.source_sheet_idx = saved_draft.source_sheet_idx;
                dlg.source_text = self.pivot_ui.source_range_edit.clone();
                dlg.auto_expand = saved_draft.model.options.auto_expand_source;
                dlg.picking = true;
                dlg.pick_time = ctx.input(|i| i.time);
                dlg.return_to_options = Some(saved_draft);
            }
            return;
        }

        draft.model.options.error_cell_text = draft.err_enabled.then_some(draft.err_txt.clone());
        if apply {
            if self.edit_blocked() {
                self.pivot_ui.options_pivot_id = None;
                self.pivot_ui.options_draft = None;
                return;
            }
            let trimmed_name = draft.model.name.trim().to_string();
            if trimmed_name.is_empty() {
                draft.error_msg = Some("透视表名称不能为空".into());
                self.pivot_ui.options_draft = Some(draft);
                return;
            }
            if self
                .wb
                .pivots
                .iter()
                .any(|p| p.id != pid && p.name.eq_ignore_ascii_case(&trimmed_name))
                || self
                    .wb
                    .external_pivots
                    .iter()
                    .any(|p| p.name.eq_ignore_ascii_case(&trimmed_name))
            {
                draft.error_msg = Some(format!("当前工作簿已存在名为「{trimmed_name}」的透视表"));
                self.pivot_ui.options_draft = Some(draft);
                return;
            }
            let mut next_model = draft.model.clone();
            next_model.name = trimmed_name;
            let old_src_si = self.source_sheet_index_of(&self.wb.pivots[pidx]);
            let old_src_rect = self.wb.pivots[pidx].spec.source;
            match parse_pivot_source_text(
                &self.wb,
                draft.source_sheet_idx,
                &self.pivot_ui.source_range_edit,
            ) {
                Ok((new_src_si, new_src_rect)) => {
                    let source_name = pivot_source_name(&self.pivot_ui.source_range_edit);
                    let source_changed = old_src_si != Some(new_src_si)
                        || old_src_rect != new_src_rect
                        || next_model.source_name != source_name;
                    let desired_expand = next_model.options.auto_expand_source;
                    let prep_res = if source_changed {
                        prepare_pivot_source_change(
                            &self.wb,
                            &mut next_model,
                            new_src_si,
                            new_src_rect,
                            desired_expand,
                        )
                        .map(|_| ())
                    } else {
                        Ok(())
                    };
                    match prep_res {
                        Ok(()) => {
                            next_model.source_name = source_name;
                            self.capture_pivot_undo_before();
                            self.wb.pivots[pidx] = next_model;
                            self.pivot_ui.profiles_cache = None;
                            self.pivot_ui.distinct_items_cache.clear();
                            if self.recompute_pivot_by_id_checked(pid, "修改透视表选项", true) {
                                self.pivot_ui.options_pivot_id = None;
                                self.pivot_ui.options_draft = None;
                            } else {
                                draft.error_msg = Some(self.status.clone());
                                self.pivot_ui.options_draft = Some(draft);
                            }
                        }
                        Err(reason) => {
                            self.status = reason.clone();
                            draft.error_msg = Some(reason);
                            self.pivot_ui.options_draft = Some(draft);
                        }
                    }
                }
                Err(reason) => {
                    self.status = reason.clone();
                    draft.error_msg = Some(reason);
                    self.pivot_ui.options_draft = Some(draft);
                }
            }
        } else if close_now || !open {
            self.pivot_ui.options_pivot_id = None;
            self.pivot_ui.options_draft = None;
        } else {
            self.pivot_ui.options_draft = Some(draft);
        }
    }
}
