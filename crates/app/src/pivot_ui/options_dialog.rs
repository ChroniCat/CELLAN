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
use crate::i18n::{is_en, pick};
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

const OPTIONS_TABS_EN: [&str; 6] = [
    "Layout & Format",
    "Totals & Filters",
    "Display",
    "Printing",
    "Data",
    "Alt Text",
];

fn report_layout_label(layout: ReportLayout) -> &'static str {
    if !is_en() {
        return layout.label();
    }
    match layout {
        ReportLayout::Compact => "Compact Form",
        ReportLayout::Outline => "Outline Form",
        ReportLayout::Tabular => "Tabular Form",
    }
}

fn subtotal_pos_label(pos: SubtotalPos) -> &'static str {
    if !is_en() {
        return pos.label();
    }
    match pos {
        SubtotalPos::Bottom => "At Bottom of Group",
        SubtotalPos::Top => "At Top of Group",
        SubtotalPos::Off => "Do Not Show",
    }
}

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
        let en = is_en();

        ui_kit::window(
            ctx,
            pick("数据透视表选项", "PivotTable Options"),
            if en { 680.0_f32 } else { 560.0_f32 },
        )
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                // 顶部通用信息：透视表名称卡
                ui_kit::dialog_card_frame(pal)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(pick("数据透视表名称：", "PivotTable Name:"))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            let _ = ui_kit::singleline_edit(ui, &mut draft.model.name, |te| {
                                te.desired_width(240.0)
                            });
                        });
                    });
                ui.add_space(6.0);

                // 6 页签切换条（统一走 ui_kit::dialog_tabs）
                let mut tab_u8 = draft.tab as u8;
                ui_kit::dialog_tabs(
                    ui,
                    &mut tab_u8,
                    if en { &OPTIONS_TABS_EN } else { &OPTIONS_TABS },
                );
                draft.tab = tab_u8 as usize;

                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(2, 2))
                    .show(ui, |ui| {
                        ui.set_min_height(288.0);
                        ui.spacing_mut().item_spacing.y = 8.0;
                        match draft.tab {
                            // 0. 布局和格式
                            0 => {
                                let opts = &mut draft.model.options;
                                ui_kit::dialog_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 5.0;
                                        ui_kit::dialog_section_title(ui, pick("布局", "Layout"));
                                        ui.checkbox(
                                            &mut opts.merge_labels,
                                            pick("合并且居中排列带标签的单元格", "Merge and center cells with labels"),
                                        );
                                        ui.horizontal(|ui| {
                                            ui.label(pick(
                                                "以压缩形式显示行标签时，缩进：",
                                                "When in compact form, indent row labels:",
                                            ));
                                            let mut ind = opts.compact_indent as f64;
                                            if ui_kit::spin(ui, &mut ind, 0.0, 15.0, 1.0, 62.0) {
                                                opts.compact_indent = ind.round().clamp(0.0, 15.0) as u8;
                                            }
                                            ui.label(pick("个字符", "character(s)"));
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label(pick(
                                                "“报表筛选”区域中的字段显示方式：",
                                                "Display fields in report filter area:",
                                            ));
                                            ui_kit::combo_box(
                                                ui,
                                                "po_page_order",
                                                &mut opts.page_over_then_down,
                                                &[
                                                    (false, pick("先列后行", "Down, Then Over")),
                                                    (true, pick("先行后列", "Over, Then Down")),
                                                ],
                                                if en { 148.0_f32 } else { 116.0_f32 },
                                            );
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label(if opts.page_over_then_down {
                                                pick(
                                                    "每行的报表筛选字段数（0=不换行）：",
                                                    "Report filter fields per row (0 = no wrap):",
                                                )
                                            } else {
                                                pick(
                                                    "每列的报表筛选字段数（0=不换列）：",
                                                    "Report filter fields per column (0 = no wrap):",
                                                )
                                            });
                                            let mut pw = opts.page_wrap as f64;
                                            if ui_kit::spin(ui, &mut pw, 0.0, 50.0, 1.0, 62.0) {
                                                opts.page_wrap = pw.round().clamp(0.0, 50.0) as u32;
                                            }
                                        });
                                    });

                                ui_kit::dialog_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 5.0;
                                        ui_kit::dialog_section_title(ui, pick("格式", "Format"));
                                        egui::Grid::new("po_fmt_grid")
                                            .num_columns(2)
                                            .spacing([10.0, 6.0])
                                            .show(ui, |ui| {
                                                ui.checkbox(
                                                    &mut draft.err_enabled,
                                                    pick("对于错误值，显示：", "For error values show:"),
                                                );
                                                ui.add_enabled_ui(draft.err_enabled, |ui| {
                                                    let _ = ui_kit::singleline_edit(ui, &mut draft.err_txt, |te| {
                                                        te.desired_width(148.0)
                                                            .hint_text(pick("如 - 或 N/A", "e.g. - or N/A"))
                                                    });
                                                });
                                                ui.end_row();

                                                ui.label(pick("对于空单元格，显示：", "For empty cells show:"));
                                                let _ = ui_kit::singleline_edit(ui, &mut opts.empty_cell_text, |te| {
                                                    te.desired_width(148.0)
                                                        .hint_text(pick("留空或填 0 / -", "Blank, 0, or -"))
                                                });
                                                ui.end_row();
                                            });
                                        ui.horizontal_wrapped(|ui| {
                                            ui.checkbox(
                                                &mut opts.autofit_cols,
                                                pick("更新时自动调整列宽", "Autofit column widths on update"),
                                            );
                                            ui.add_space(8.0);
                                            ui.checkbox(
                                                &mut opts.preserve_formatting,
                                                pick("更新时保留单元格格式", "Preserve cell formatting on update"),
                                            );
                                        });
                                    });
                            }
                            // 1. 汇总和筛选
                            1 => {
                                let opts = &mut draft.model.options;
                                ui_kit::dialog_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 4.0;
                                        ui_kit::dialog_section_title(ui, pick("总计与筛选", "Grand Totals & Filters"));
                                        ui.checkbox(
                                            &mut opts.row_grand_totals,
                                            pick("显示行总计", "Show grand totals for rows"),
                                        );
                                        ui.checkbox(
                                            &mut opts.col_grand_totals,
                                            pick("显示列总计", "Show grand totals for columns"),
                                        );
                                        ui.checkbox(
                                            &mut opts.multiple_field_filters,
                                            pick("允许每个字段有多个筛选", "Allow multiple filters per field"),
                                        );
                                        ui.checkbox(
                                            &mut opts.subtotal_hidden_items,
                                            pick("在分类汇总中包含隐藏项目", "Include filtered items in totals"),
                                        );
                                    });
                                ui_kit::dialog_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 6.0;
                                        ui_kit::dialog_section_title(
                                            ui,
                                            pick("排序与布局默认", "Sorting & Layout Defaults"),
                                        );
                                        ui.checkbox(
                                            &mut opts.use_custom_lists,
                                            pick(
                                                "排序时使用自定义序列（月份/星期/季度）",
                                                "Use Custom Lists when sorting (months/days/quarters)",
                                            ),
                                        );
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                egui::RichText::new(pick("报表布局：", "Report Layout:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            if let Some(l) = ui_kit::dialog_segmented_pills(
                                                ui,
                                                Some(opts.report_layout),
                                                &[
                                                    (ReportLayout::Compact, report_layout_label(ReportLayout::Compact)),
                                                    (ReportLayout::Outline, report_layout_label(ReportLayout::Outline)),
                                                    (ReportLayout::Tabular, report_layout_label(ReportLayout::Tabular)),
                                                ],
                                            ) {
                                                opts.report_layout = l;
                                            }
                                        });
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                egui::RichText::new(pick("分类汇总位置：", "Subtotals:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            if let Some(s) = ui_kit::dialog_segmented_pills(
                                                ui,
                                                Some(opts.subtotal_pos),
                                                &[
                                                    (SubtotalPos::Bottom, subtotal_pos_label(SubtotalPos::Bottom)),
                                                    (SubtotalPos::Top, subtotal_pos_label(SubtotalPos::Top)),
                                                    (SubtotalPos::Off, subtotal_pos_label(SubtotalPos::Off)),
                                                ],
                                            ) {
                                                opts.subtotal_pos = s;
                                            }
                                        });
                                    });
                            }
                            // 2. 显示
                            2 => {
                                let opts = &mut draft.model.options;
                                ui_kit::dialog_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 4.0;
                                        ui_kit::dialog_section_title(ui, pick("显示元素", "Display"));
                                        ui.checkbox(
                                            &mut opts.show_drill,
                                            pick("显示展开/折叠按钮 (+/-)", "Show expand/collapse buttons (+/-)"),
                                        );
                                        ui.checkbox(
                                            &mut opts.show_tooltips,
                                            pick("显示上下文工具提示", "Show contextual tooltips"),
                                        );
                                        ui.checkbox(
                                            &mut opts.show_headers,
                                            pick(
                                                "显示字段标题和筛选下拉列表",
                                                "Display field captions and filter drop downs",
                                            ),
                                        );
                                        if ui
                                            .checkbox(
                                                &mut opts.classic_layout,
                                                pick(
                                                    "经典数据透视表布局（允许在网格中拖放字段）",
                                                    "Classic PivotTable layout (enables dragging of fields in the grid)",
                                                ),
                                            )
                                            .changed()
                                            && opts.classic_layout
                                        {
                                            opts.report_layout = ReportLayout::Tabular;
                                        }
                                        ui.horizontal_wrapped(|ui| {
                                            ui.checkbox(
                                                &mut opts.show_empty_rows,
                                                pick("在行中显示无数据的项目", "Show items with no data on rows"),
                                            );
                                            ui.checkbox(
                                                &mut opts.show_empty_cols,
                                                pick("在列中显示无数据的项目", "Show items with no data on columns"),
                                            );
                                        });
                                    });

                                ui_kit::dialog_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 6.0;
                                        ui_kit::dialog_section_title(
                                            ui,
                                            pick("字段列表与样式增强", "Field List & Visual Enhancements"),
                                        );
                                        if let Some(az) = ui_kit::dialog_segmented_pills(
                                            ui,
                                            Some(opts.field_list_sort_az),
                                            &[
                                                (false, pick("按数据源顺序排序", "Sort in data source order")),
                                                (true, pick("按 A 到 Z 排序", "Sort A to Z")),
                                            ],
                                        ) {
                                            opts.field_list_sort_az = az;
                                        }
                                        ui.horizontal_wrapped(|ui| {
                                            ui.checkbox(&mut opts.show_row_headers, pick("行标题", "Row Headers"));
                                            ui.checkbox(&mut opts.show_col_headers, pick("列标题", "Column Headers"));
                                            ui.checkbox(&mut opts.banded_rows, pick("镶边行", "Banded Rows"));
                                            ui.checkbox(&mut opts.banded_cols, pick("镶边列", "Banded Columns"));
                                            if ui
                                                .checkbox(&mut opts.repeat_labels, pick("重复项目标签", "Repeat Item Labels"))
                                                .changed()
                                            {
                                                let enabled = opts.repeat_labels;
                                                for f in opts.row_ext.iter_mut().chain(&mut opts.col_ext) {
                                                    f.repeat_labels = enabled;
                                                }
                                            }
                                            ui.checkbox(&mut opts.show_data_bars, pick("格内数据条", "In-Cell Data Bars"));
                                            ui.checkbox(
                                                &mut opts.highlight_outliers,
                                                pick("Top10%/负值高亮", "Top 10% / Negative Highlight"),
                                            );
                                        });
                                    });
                            }
                            // 3. 打印
                            3 => {
                                let opts = &mut draft.model.options;
                                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 5.0;
                                    ui_kit::dialog_section_title(ui, pick("打印设置", "Print"));
                                    ui.checkbox(
                                        &mut opts.print_drill,
                                        pick(
                                            "在数据透视表上显示展开/折叠按钮时，将其打印出来",
                                            "Print expand/collapse buttons when displayed on PivotTable",
                                        ),
                                    );
                                    ui.checkbox(
                                        &mut opts.item_print_titles,
                                        pick("在每个打印页上重复行标签", "Repeat row labels on each printed page"),
                                    );
                                    ui.checkbox(
                                        &mut opts.field_print_titles,
                                        pick(
                                            "设置打印标题（分页打印时自动重复透视表字段标题行）",
                                            "Set print titles (repeat PivotTable header rows on each printed page)",
                                        ),
                                    );
                                });
                                ui_kit::state_banner(
                                    ui,
                                    ui_kit::StateKind::Info,
                                    pick("自动重复打印标题说明", "Automatic Print Titles"),
                                    pick(
                                        "勾选「设置打印标题」后，若工作表未手工指定打印标题行，打印预览与导出 PDF 时将自动把本透视表字段标题行设为每页重复标题。",
                                        "When checked, if no worksheet print title rows are manually specified, Print Preview and PDF export automatically repeat this PivotTable's header rows on every page.",
                                    ),
                                );
                            }
                            // 4. 数据
                            4 => {
                                let opts = &mut draft.model.options;
                                ui_kit::dialog_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 5.0;
                                        ui_kit::dialog_section_title(ui, pick("数据透视表数据", "PivotTable Data"));
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(pick("数据源区域：", "Data Source:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            let cur_src_name = sheet_names
                                                .get(draft.source_sheet_idx)
                                                .cloned()
                                                .unwrap_or_else(|| draft.model.source_sheet.clone());
                                            let mut picked_si: Option<usize> = None;
                                            ui_kit::combo_box_custom(
                                                ui,
                                                "pivot_opts_src_sheet",
                                                &cur_src_name,
                                                116.0,
                                                |ui, close| {
                                                    for (si, name) in sheet_names.iter().enumerate() {
                                                        if ui_kit::combo_option_row(
                                                            ui,
                                                            name,
                                                            draft.source_sheet_idx == si,
                                                            104.0,
                                                        )
                                                        .clicked()
                                                        {
                                                            picked_si = Some(si);
                                                            *close = true;
                                                        }
                                                    }
                                                },
                                            );
                                            if let Some(si) = picked_si {
                                                draft.source_sheet_idx = si;
                                                draft.error_msg = None;
                                            }
                                            let resp = ui_kit::singleline_edit(
                                                ui,
                                                &mut self.pivot_ui.source_range_edit,
                                                |te| {
                                                    te.desired_width(150.0)
                                                        .hint_text(pick("如 A1:H19", "e.g. A1:H19"))
                                                },
                                            );
                                            if resp.changed() {
                                                draft.error_msg = None;
                                            }
                                            if ui_kit::compact_button(ui, pick("拾取…", "Select…"))
                                                .on_hover_text(pick(
                                                    "在工作表中直接拖选新数据源区域",
                                                    "Drag to select a new data source range on the worksheet",
                                                ))
                                                .clicked()
                                            {
                                                jump_pick_source = true;
                                            }
                                        });
                                        ui.checkbox(
                                            &mut opts.save_data,
                                            pick("将源数据与文件一起保存", "Save source data with file"),
                                        );
                                        ui.checkbox(
                                            &mut opts.enable_drill,
                                            pick(
                                                "启用“显示明细数据”（允许双击数据格下钻）",
                                                "Enable show details (double-click data cells to drill down)",
                                            ),
                                        );
                                        ui.checkbox(
                                            &mut opts.refresh_on_load,
                                            pick("打开文件时刷新数据", "Refresh data when opening the file"),
                                        );
                                        ui.checkbox(
                                            &mut opts.auto_refresh,
                                            pick("源数据变动时自动刷新透视表", "Auto-refresh when source data changes"),
                                        );
                                        ui.checkbox(
                                            &mut opts.auto_expand_source,
                                            pick("自动扩展底部新增源数据行", "Auto-expand new source rows at bottom"),
                                        );
                                    });

                                ui_kit::dialog_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 5.0;
                                        ui_kit::dialog_section_title(
                                            ui,
                                            pick(
                                                "保留从数据源删除的项目",
                                                "Retain items deleted from the data source",
                                            ),
                                        );
                                        ui.horizontal(|ui| {
                                            ui.label(pick(
                                                "每个字段保留的项目数：",
                                                "Number of items to retain per field:",
                                            ));
                                            let mut lim_kind: u8 = match opts.missing_items_limit {
                                                None => 0,
                                                Some(0) => 1,
                                                Some(_) => 2,
                                            };
                                            if ui_kit::combo_box(
                                                ui,
                                                "po_missing_limit",
                                                &mut lim_kind,
                                                &[
                                                    (0, pick("自动", "Automatic")),
                                                    (1, pick("无", "None")),
                                                    (2, pick("最大", "Max")),
                                                ],
                                                if en { 116.0_f32 } else { 104.0_f32 },
                                            ) {
                                                opts.missing_items_limit = match lim_kind {
                                                    0 => None,
                                                    1 => Some(0),
                                                    _ => Some(1_048_576),
                                                };
                                            }
                                        });
                                    });
                            }
                            // 5. 可选文字
                            _ => {
                                let opts = &mut draft.model.options;
                                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    ui_kit::dialog_section_title(
                                        ui,
                                        pick(
                                            "可选文字（辅助功能描述）",
                                            "Alternative Text (Accessibility)",
                                        ),
                                    );
                                    ui.label(
                                        egui::RichText::new(pick("标题：", "Title:"))
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.text_weak),
                                    );
                                    let field_w = ui.available_width();
                                    let _ = ui_kit::singleline_edit(ui, &mut opts.alt_title, |te| {
                                        te.desired_width(field_w).hint_text(pick(
                                            "输入数据透视表简要标题…",
                                            "Enter a brief title for the PivotTable…",
                                        ))
                                    });
                                    ui.label(
                                        egui::RichText::new(pick("说明：", "Description:"))
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.text_weak),
                                    );
                                    let desc_w = ui.available_width();
                                    let _ = ui_kit::multiline_edit(ui, &mut opts.alt_desc, |te| {
                                        te.desired_width(desc_w)
                                            .desired_rows(6)
                                            .hint_text(pick(
                                                "输入供屏幕阅读器或文档审计使用的详细说明…",
                                                "Enter a detailed description for screen readers or auditing…",
                                            ))
                                    });
                                });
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

                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, pick("确定", "OK"), true, pick("取消", "Cancel"));
                if ok_clicked {
                    apply = true;
                }
                if cancel_clicked {
                    close_now = true;
                }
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
                draft.error_msg = Some(
                    pick("透视表名称不能为空", "PivotTable name cannot be empty").into(),
                );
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
                draft.error_msg = Some(if en {
                    format!("A PivotTable named \"{trimmed_name}\" already exists in this workbook")
                } else {
                    format!("当前工作簿已存在名为「{trimmed_name}」的透视表")
                });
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
