//! WPS「字段、项目和集」计算套件（Batch 3D）：
//! - 插入/修改/删除计算字段（支持 IF / IFERROR / ROUND / ABS / MAX / MIN 与嵌套计算字段公式）
//! - 插入/修改/删除计算项（按轴字段浏览项目并点击「插入项」）
//! - 求解次序（调整计算项求值优先级）
//! - 列出公式（生成新工作表列出全部计算字段与计算项，支持 Undo）

use super::{PivotTableModel, pivot_has_fields};
use crate::i18n::{is_en, pick};
use crate::{SheetApp, theme, ui_kit};
use eframe::egui::{self, Color32, Stroke};
use sheetcore::model::{Cell, Sheet, Value};
use sheetcore::pivot_engine::{
    is_valid_calc_formula_with_calcs, source_field_names,
};
use sheetcore::undo::PivotUndoEdit;

#[derive(Clone, Debug)]
pub(crate) struct PivotCalcFieldDialog {
    pub pivot_id: u64,
    pub name: String,
    pub formula: String,
    pub selected_field_idx: usize,
    pub error_msg: Option<String>,
    edited: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PivotCalcItemDialog {
    pub pivot_id: u64,
    pub axis_field_idx: usize,
    pub name: String,
    pub formula: String,
    pub selected_item_idx: usize,
    // Owned only for the life of this dialog, even if a very long field
    // cannot enter the bounded cross-dialog cache.
    displayed: Option<(
        super::DistinctItemsCacheKey,
        super::DistinctItemsRev,
        std::sync::Arc<[sheetcore::pivot_engine::DistinctFieldItem]>,
    )>,
    pub error_msg: Option<String>,
    edited: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PivotSolveOrderDialog {
    pub pivot_id: u64,
    /// 按当前求解次序排列的 `(item_name, expr)` 列表
    pub entries: Vec<(String, String)>,
    pub selected: usize,
}

impl SheetApp {
    pub(crate) fn open_pivot_calc_field_dialog(&mut self, pid: u64) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            return;
        };
        let next_n = self.wb.pivots[pidx].options.calc_fields.len() + 1;
        self.pivot_ui.calc_field_dialog = Some(PivotCalcFieldDialog {
            pivot_id: pid,
            name: if is_en() {
                format!("Field{next_n}")
            } else {
                format!("字段{next_n}")
            },
            formula: "= 0".into(),
            selected_field_idx: 0,
            error_msg: None,
            edited: false,
        });
    }

    pub(crate) fn open_pivot_calc_item_dialog(&mut self, pid: u64) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            return;
        };
        let next_n = self.wb.pivots[pidx].options.calc_items.len() + 1;
        self.pivot_ui.calc_item_dialog = Some(PivotCalcItemDialog {
            pivot_id: pid,
            axis_field_idx: 0,
            name: if is_en() {
                format!("Formula{next_n}")
            } else {
                format!("公式{next_n}")
            },
            formula: "= 0".into(),
            selected_item_idx: 0,
            displayed: None,
            error_msg: None,
            edited: false,
        });
    }

    pub(crate) fn open_pivot_solve_order_dialog(&mut self, pid: u64) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            return;
        };
        let p = &self.wb.pivots[pidx];
        let mut ordered: Vec<(usize, (String, String))> =
            p.options.calc_items.iter().cloned().enumerate().collect();
        if !p.options.solve_order.is_empty() {
            ordered.sort_by_key(|(di, (nm, _))| {
                let ord = p
                    .options
                    .solve_order
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(nm))
                    .map(|(_, o)| *o)
                    .unwrap_or(i32::MAX);
                (ord, *di)
            });
        }
        let entries = ordered.into_iter().map(|(_, e)| e).collect();
        self.pivot_ui.solve_order_dialog = Some(PivotSolveOrderDialog {
            pivot_id: pid,
            entries,
            selected: 0,
        });
    }

    /// WPS「列出公式」：新建工作表列出本透视表的全部计算字段和计算项（带格式与 Undo）
    pub(crate) fn pivot_list_formulas(&mut self) {
        if self.edit_blocked() {
            return;
        }
        if let Some(reason) = self.pivot_new_sheet_unavailable_reason() {
            self.status = reason.into();
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            self.status = pick("请先选中一个数据透视表", "Select a PivotTable first").into();
            return;
        };
        let model = self.wb.pivots[pidx].clone();
        if model.options.calc_fields.is_empty() && model.options.calc_items.is_empty() {
            self.status = pick(
                "当前数据透视表尚未定义任何计算字段或计算项",
                "No calculated fields or calculated items are defined in this PivotTable",
            )
            .into();
            return;
        }
        let en = is_en();
        let sh_name = self.next_unique_pivot_name(pick("透视公式", "PivotFormulas"));
        let pivots_before = self.wb.pivots.clone();
        let removed_before = self.wb.pivots_removed_parts.clone();
        let insert_idx = self.wb.sheets.len();
        let mut sheet = Sheet::new(&sh_name);

        let hdr_st = self.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            fill: Some([217, 229, 247]),
            color: [23, 54, 93],
            ..sheetcore::style::CellStyle::default_dark()
        });
        let sec_st = self.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..sheetcore::style::CellStyle::default_dark()
        });

        let mut r = 0u32;
        sheet.set(r, 0, Cell { value: Value::text(format!("数据透视表公式清单：{}", model.name)), formula: None });
        sheet.set_style(r, 0, sec_st);
        r += 2;

        // 计算字段区
        sheet.set(r, 0, Cell { value: Value::text("计算字段"), formula: None });
        sheet.set_style(r, 0, sec_st);
        r += 1;
        let cf_headers = if en {
            ["Solve Order", "Field", "Formula"]
        } else {
            ["求解次序", "字段", "公式"]
        };
        for (c, title) in cf_headers.into_iter().enumerate() {
            sheet.set(r, c as u32, Cell { value: Value::text(title), formula: None });
            sheet.set_style(r, c as u32, hdr_st);
        }
        r += 1;
        for (idx, (name, formula)) in model.options.calc_fields.iter().enumerate() {
            let f_txt = if formula.trim_start().starts_with('=') {
                formula.trim().to_string()
            } else {
                format!("={}", formula.trim())
            };
            sheet.set(r, 0, Cell { value: Value::Number((idx + 1) as f64), formula: None });
            sheet.set(r, 1, Cell { value: Value::text(name.as_str()), formula: None });
            sheet.set(r, 2, Cell { value: Value::text(f_txt), formula: None });
            r += 1;
        }
        r += 1;

        // 计算项区
        sheet.set(r, 0, Cell { value: Value::text("计算项"), formula: None });
        sheet.set_style(r, 0, sec_st);
        r += 1;
        let ci_headers = if en {
            ["Solve Order", "Item", "Formula"]
        } else {
            ["求解次序", "项目", "公式"]
        };
        for (c, title) in ci_headers.into_iter().enumerate() {
            sheet.set(r, c as u32, Cell { value: Value::text(title), formula: None });
            sheet.set_style(r, c as u32, hdr_st);
        }
        r += 1;
        let mut ordered_items: Vec<(usize, &(String, String))> =
            model.options.calc_items.iter().enumerate().collect();
        if !model.options.solve_order.is_empty() {
            ordered_items.sort_by_key(|(di, (nm, _))| {
                let ord = model
                    .options
                    .solve_order
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(nm))
                    .map(|(_, o)| *o)
                    .unwrap_or(i32::MAX);
                (ord, *di)
            });
        }
        for (idx, (_, (name, expr))) in ordered_items.into_iter().enumerate() {
            let f_txt = if expr.trim_start().starts_with('=') {
                expr.trim().to_string()
            } else {
                format!("={}", expr.trim())
            };
            sheet.set(r, 0, Cell { value: Value::Number((idx + 1) as f64), formula: None });
            sheet.set(r, 1, Cell { value: Value::text(name.as_str()), formula: None });
            sheet.set(r, 2, Cell { value: Value::text(f_txt), formula: None });
            r += 1;
        }

        sheet.cols.set(0, 84.0);
        sheet.cols.set(1, 160.0);
        sheet.cols.set(2, 320.0);

        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let sheet_undo = sheet.clone();
        sheetcore::sheet_ops::insert_sheet(&mut self.wb, insert_idx, sheet);
        self.load_sheet_view(insert_idx);
        self.commit_pivot_tx(
            "列出透视表公式".to_string(),
            focus,
            PivotUndoEdit {
                relocation: None,
                target_sheet: insert_idx,
                inserted_sheets: vec![(insert_idx, sheet_undo)],
                linked_charts: Vec::new(),
                deltas: Vec::new(),
                col_widths: Vec::new(),
                pivots_before,
                pivots_after: self.wb.pivots.clone(),
                removed_before,
                removed_after: self.wb.pivots_removed_parts.clone(),
            },
        );
        if self.pivot_edit_refused() {
            self.load_sheet_view(focus.0);
            return;
        }
        self.status = if en {
            format!("Listed PivotTable formulas on worksheet \"{sh_name}\"")
        } else {
            format!("已在工作表「{sh_name}」中列出数据透视表公式")
        };
    }

    pub(crate) fn draw_pivot_calc_field_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.pivot_ui.calc_field_dialog.take() else {
            return;
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == dlg.pivot_id) else {
            return;
        };
        let model = self.wb.pivots[pidx].clone();
        let src_names: Vec<String> = self
            .source_sheet_index_of(&model)
            .map(|si| source_field_names(self.wb.sheet(si), model.spec.source))
            .unwrap_or_default();
        let existing_calcs = model.options.calc_fields.clone();
        let mut all_insertable: Vec<String> = src_names.clone();
        for (cn, _) in &existing_calcs {
            if !all_insertable.iter().any(|s| s.eq_ignore_ascii_case(cn)) {
                all_insertable.push(cn.clone());
            }
        }
        dlg.selected_field_idx = dlg
            .selected_field_idx
            .min(all_insertable.len().saturating_sub(1));

        let pal = theme::palette();
        let en = is_en();
        let mut open = true;
        let mut close_now = false;
        let mut action_add_or_modify = false;
        let mut action_delete = false;

        let trimmed_name = dlg.name.trim().to_string();
        let existing_pos = existing_calcs
            .iter()
            .position(|(n, _)| n.eq_ignore_ascii_case(&trimmed_name));

        ui_kit::window(
            ctx,
            pick("插入计算字段", "Insert Calculated Field"),
            if en { 520.0_f32 } else { 470.0_f32 },
        )
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::dialog_section_title(
                        ui,
                        pick("公式定义", "Formula Definition"),
                    );
                    ui.add_space(4.0);
                    egui::Grid::new("pivot_calc_field_grid")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(pick("名称(N)：", "Name:"));
                            ui.horizontal(|ui| {
                                dlg.edited |= ui_kit::singleline_edit(ui, &mut dlg.name, |te| {
                                    te.desired_width(220.0)
                                }).changed();
                                if !existing_calcs.is_empty() {
                                    let mut picked: Option<(String, String)> = None;
                                    ui_kit::combo_box_custom(
                                        ui,
                                        "pcf_existing_pick",
                                        pick("已有字段", "Existing"),
                                        if en { 114.0_f32 } else { 108.0_f32 },
                                        |ui, close| {
                                            for (cn, cf) in &existing_calcs {
                                                let selected =
                                                    dlg.name.trim().eq_ignore_ascii_case(cn);
                                                if ui_kit::combo_option_row(ui, cn, selected, 110.0)
                                                    .clicked()
                                                {
                                                    picked = Some((cn.clone(), cf.clone()));
                                                    *close = true;
                                                }
                                            }
                                        },
                                    );
                                    if let Some((cn, cf)) = picked {
                                        dlg.name = cn;
                                        dlg.formula = if cf.trim_start().starts_with('=') {
                                            cf
                                        } else {
                                            format!("={cf}")
                                        };
                                        dlg.edited = false;
                                        dlg.error_msg = None;
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label(pick("公式(F)：", "Formula:"));
                            if ui_kit::singleline_input(
                                ui,
                                &mut dlg.formula,
                                if en { 350.0_f32 } else { 330.0_f32 },
                                pick(
                                    "如 =IF(销售额>1000, 销售额*0.1, 0) 或 =收入-成本",
                                    "e.g. =IF(Sales>1000, Sales*0.1, 0) or =Revenue-Cost",
                                ),
                            )
                            .changed()
                            {
                                dlg.edited = true;
                                dlg.error_msg = None;
                            }
                            ui.end_row();
                        });
                });

                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui_kit::dialog_section_title(ui, pick("字段(D)：", "Fields:"));
                        ui.label(
                            egui::RichText::new(pick(
                                "（双击字段或点右侧「插入字段」，支持 IF / ROUND / ABS 等公式）",
                                "(Double-click a field or click Insert Field; supports IF, ROUND, ABS, etc.)",
                            ))
                            .size(11.0)
                            .color(pal.text_weak),
                        );
                    });
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        let base_widgets = ui.visuals().widgets.clone();
                        ui_kit::scroll_list_frame(ui, "pcf_fields_list", 150.0, |ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            ui.set_min_width(if en { 320.0_f32 } else { 290.0_f32 });
                            for (i, fname) in all_insertable.iter().enumerate() {
                                let selected = dlg.selected_field_idx == i;
                                let resp = ui_kit::selectable_item(ui, selected, fname);
                                if resp.clicked() {
                                    dlg.selected_field_idx = i;
                                }
                                if resp.double_clicked() {
                                    dlg.selected_field_idx = i;
                                    append_formula_token(&mut dlg.formula, fname);
                                    dlg.edited = true;
                                    dlg.error_msg = None;
                                }
                            }
                        });
                        ui.vertical(|ui| {
                            if ui_kit::secondary_button(ui, pick("插入字段(I)", "Insert Field"))
                                .clicked()
                                && let Some(fname) = all_insertable.get(dlg.selected_field_idx)
                            {
                                append_formula_token(&mut dlg.formula, fname);
                                dlg.edited = true;
                                dlg.error_msg = None;
                            }
                            ui.add_space(6.0);
                            let add_lbl = if existing_pos.is_some() {
                                pick("修改(M)", "Modify")
                            } else {
                                pick("添加(A)", "Add")
                            };
                            if ui_kit::compact_primary_button(ui, add_lbl).clicked() {
                                action_add_or_modify = true;
                            }
                            ui.add_space(4.0);
                            if ui
                                .add_enabled_ui(existing_pos.is_some(), |ui| {
                                    ui_kit::compact_danger_button(ui, pick("删除(L)", "Delete"))
                                        .clicked()
                                })
                                .inner
                            {
                                action_delete = true;
                            }
                        });
                    });
                });

                if let Some(err) = &dlg.error_msg {
                    egui::Frame::NONE
                        .fill(pal.err_bg)
                        .stroke(egui::Stroke::new(1.0_f32, pal.err_border()))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                egui::RichText::new(err)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.err_fg),
                            );
                        });
                }

                let (ok_clicked, close_clicked) =
                    ui_kit::footer_ok_cancel(ui, pick("确定", "OK"), true, pick("关闭", "Close"));
                if ok_clicked {
                    // Add resets the form to a suggested name and "= 0".
                    // OK only submits a new edit, never that untouched template.
                    action_add_or_modify = dlg.edited;
                    close_now = true;
                }
                if close_clicked {
                    close_now = true;
                }
            });

        let existing_pos = existing_calcs.iter().position(|(n, _)| n.eq_ignore_ascii_case(dlg.name.trim()));
        if (action_delete || action_add_or_modify) && self.pivot_fields_edit_blocked(pidx) {
            close_now = false;
        } else if action_delete && let Some(pos) = existing_pos {
            self.capture_pivot_undo_before();
            let value_fields = self.wb.pivots[pidx].spec.values.len();
            let removed = self.wb.pivots[pidx].options.remove_calc_field(pos, value_fields).0;
            self.recompute_pivot_by_id(dlg.pivot_id, &format!("删除计算字段「{removed}」"), true);
            let next_n = self.wb.pivots[pidx].options.calc_fields.len() + 1;
            dlg.name = if en {
                format!("Field{next_n}")
            } else {
                format!("字段{next_n}")
            };
            dlg.formula = "= 0".into();
            dlg.edited = false;
            dlg.error_msg = None;
        } else if action_add_or_modify {
            let cname = dlg.name.trim().to_string();
            let raw_f = dlg.formula.trim().trim_start_matches('=').trim().to_string();
            if cname.is_empty() {
                dlg.error_msg = Some(
                    pick("计算字段名称不能为空", "Calculated field name cannot be empty").into(),
                );
                close_now = false;
            } else if raw_f.is_empty() {
                dlg.error_msg = Some(
                    pick("计算字段公式不能为空", "Calculated field formula cannot be empty").into(),
                );
                close_now = false;
            } else if src_names.iter().any(|s| s.eq_ignore_ascii_case(&cname)) {
                dlg.error_msg = Some(if en {
                    format!("Field name \"{cname}\" conflicts with an existing source column")
                } else {
                    format!("字段名「{cname}」与数据源现有列名重复")
                });
                close_now = false;
            } else {
                let prev_names: Vec<String> = self.wb.pivots[pidx]
                    .options
                    .calc_fields
                    .iter()
                    .take_while(|(n, _)| !n.eq_ignore_ascii_case(&cname))
                    .map(|(n, _)| n.clone())
                    .collect();
                if !is_valid_calc_formula_with_calcs(&raw_f, &src_names, &prev_names) {
                    dlg.error_msg = Some(
                        pick(
                            "公式语法无效或引用了不存在的字段",
                            "Invalid formula syntax or unknown field reference",
                        )
                        .into(),
                    );
                    close_now = false;
                } else {
                    self.capture_pivot_undo_before();
                    let list = &mut self.wb.pivots[pidx].options.calc_fields;
                    let label = if let Some(pos) = existing_pos {
                        list[pos] = (cname.clone(), raw_f);
                        format!("修改计算字段「{cname}」")
                    } else {
                        list.push((cname.clone(), raw_f));
                        format!("插入计算字段「{cname}」")
                    };
                    if !self.recompute_pivot_by_id_checked(dlg.pivot_id, &label, true) {
                        close_now = false;
                    } else if !close_now {
                        dlg.error_msg = None;
                        let next_n = self.wb.pivots[pidx].options.calc_fields.len() + 1;
                        dlg.name = if en {
                            format!("Field{next_n}")
                        } else {
                            format!("字段{next_n}")
                        };
                        dlg.formula = "= 0".into();
                        dlg.edited = false;
                    }
                }
            }
        }

        if !close_now && open {
            self.pivot_ui.calc_field_dialog = Some(dlg);
        }
    }

    pub(crate) fn draw_pivot_calc_item_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.pivot_ui.calc_item_dialog.take() else {
            return;
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == dlg.pivot_id) else {
            return;
        };
        let model = &self.wb.pivots[pidx];
        let si = self.source_sheet_index_of(model);
        let source = model.spec.source;
        let existing_items = model.options.calc_items.clone();
        let axis_fields: Vec<(String, u32, sheetcore::pivot::GroupBy)> = model
            .spec
            .rows
            .iter()
            .chain(&model.spec.cols)
            .map(|af| (self.field_header_name(model, af.col), af.col, af.group.clone()))
            .collect();
        dlg.axis_field_idx = dlg
            .axis_field_idx
            .min(axis_fields.len().saturating_sub(1));
        let loaded_axis = dlg.axis_field_idx;
        let field_items = match (si, axis_fields.get(loaded_axis)) {
            (Some(si), Some((_, col, grp))) => {
                let key = (self.doc_uid, self.wb.sheets[si].identity, source, *col, super::GroupByCacheKey::from_group(grp));
                let rev = self.distinct_items_rev_for_sheet(si);
                if let Some((saved, stamp, items)) = &dlg.displayed
                    && saved == &key && *stamp == rev
                {
                    items.clone()
                } else {
                    let items = self.distinct_items_for_source_arc(Some(si), source, *col, grp);
                    dlg.displayed = Some((key, rev, items.clone()));
                    items
                }
            }
            _ => {
                dlg.displayed = None;
                Default::default()
            }
        };
        dlg.selected_item_idx = dlg.selected_item_idx.min(field_items.len().saturating_sub(1));

        // Other fields only matter when inserting a token. Never stage a set of
        // every caption just to repaint the list.
        let mut insert = |dlg: &mut PivotCalcItemDialog, label: &str| {
            if loaded_axis != dlg.axis_field_idx {
                return;
            }
            let shared = axis_fields.iter().enumerate()
                .filter(|(i, _)| *i != loaded_axis)
                .find_map(|(_, (_, col, grp))| {
                    self.distinct_items_for_source_arc(si, source, *col, grp).iter()
                        .find(|item| item.label == label)
                        .map(|item| item.label.clone())
                })
                .into_iter()
                .collect();
            append_item_token(&mut dlg.formula, &axis_fields[loaded_axis].0, label, &shared);
            dlg.edited = true;
            dlg.error_msg = None;
        };

        let trimmed_name = dlg.name.trim().to_string();
        let existing_pos = existing_items
            .iter()
            .position(|(n, _)| n.eq_ignore_ascii_case(&trimmed_name));

        let pal = theme::palette();
        let en = is_en();
        let mut open = true;
        let mut close_now = false;
        let mut action_add_or_modify = false;
        let mut action_delete = false;

        let title = if en {
            axis_fields
                .get(dlg.axis_field_idx)
                .map(|(n, _, _)| format!("Insert Calculated Item in \"{n}\""))
                .unwrap_or_else(|| "Insert Calculated Item".into())
        } else {
            axis_fields
                .get(dlg.axis_field_idx)
                .map(|(n, _, _)| format!("在「{n}」中插入计算项"))
                .unwrap_or_else(|| "插入计算项".into())
        };

        ui_kit::window(ctx, &title, if en { 560.0_f32 } else { 520.0_f32 })
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::dialog_section_title(
                        ui,
                        pick("计算项定义", "Calculated Item Definition"),
                    );
                    ui.add_space(4.0);
                    egui::Grid::new("pivot_calc_item_grid")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(pick("名称(N)：", "Name:"));
                            ui.horizontal(|ui| {
                                dlg.edited |= ui_kit::singleline_edit(ui, &mut dlg.name, |te| {
                                    te.desired_width(240.0)
                                }).changed();
                                if !existing_items.is_empty() {
                                    let mut picked: Option<(String, String)> = None;
                                    ui_kit::combo_box_custom(
                                        ui,
                                        "pci_existing_pick",
                                        pick("已有项", "Existing"),
                                        if en { 114.0_f32 } else { 108.0_f32 },
                                        |ui, close| {
                                            for (cn, ce) in &existing_items {
                                                let selected =
                                                    dlg.name.trim().eq_ignore_ascii_case(cn);
                                                if ui_kit::combo_option_row(ui, cn, selected, 110.0)
                                                    .clicked()
                                                {
                                                    picked = Some((cn.clone(), ce.clone()));
                                                    *close = true;
                                                }
                                            }
                                        },
                                    );
                                    if let Some((cn, ce)) = picked {
                                        dlg.name = cn;
                                        dlg.formula = if ce.trim_start().starts_with('=') {
                                            ce
                                        } else {
                                            format!("={ce}")
                                        };
                                        dlg.edited = false;
                                        dlg.error_msg = None;
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label(pick("公式(F)：", "Formula:"));
                            if ui_kit::singleline_input(
                                ui,
                                &mut dlg.formula,
                                if en { 380.0_f32 } else { 360.0_f32 },
                                pick(
                                    "如 =华东 + 华北 或 =('一月'+'二月')/2",
                                    "e.g. =East + North or =('Jan'+'Feb')/2",
                                ),
                            )
                            .changed()
                            {
                                dlg.edited = true;
                                dlg.error_msg = None;
                            }
                            ui.end_row();
                        });
                });

                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui_kit::dialog_section_title(ui, pick("字段(D)：", "Fields:"));
                            ui.add_space(2.0);
                            let base_widgets = ui.visuals().widgets.clone();
                            ui_kit::scroll_list_frame(ui, "pci_fields_list", 145.0, |ui| {
                                ui.visuals_mut().widgets = base_widgets;
                                ui.set_min_width(if en { 160.0_f32 } else { 148.0_f32 });
                                if axis_fields.is_empty() {
                                    ui.label(
                                        egui::RichText::new(pick(
                                            "（请先添加行/列字段）",
                                            "(Add a Row or Column field first)",
                                        ))
                                        .color(pal.text_weak),
                                    );
                                }
                                for (i, (fname, _, _)) in axis_fields.iter().enumerate() {
                                    if ui_kit::selectable_item(ui, dlg.axis_field_idx == i, fname).clicked()
                                    {
                                        dlg.axis_field_idx = i;
                                        dlg.selected_item_idx = 0;
                                    }
                                }
                            });
                        });
                        ui.vertical(|ui| {
                            ui_kit::dialog_section_title(ui, pick("项目(T)：", "Items:"));
                            ui.add_space(2.0);
                            let base_widgets = ui.visuals().widgets.clone();
                            ui_kit::scroll_list_rows(ui, ("pci_items_list", loaded_axis), 145.0, field_items.len(), |ui, rows| {
                                ui.visuals_mut().widgets = base_widgets;
                                ui.set_min_width(if en { 186.0_f32 } else { 176.0_f32 });
                                for i in rows {
                                    let it_lbl = &field_items[i].label;
                                    #[cfg(test)]
                                    crate::m5p2b_s_work::add(1);
                                    let resp =
                                        ui_kit::selectable_item(ui, dlg.selected_item_idx == i, it_lbl)
                                            .on_hover_text(it_lbl);
                                    if resp.clicked() {
                                        dlg.selected_item_idx = i;
                                    }
                                    if resp.double_clicked() {
                                        dlg.selected_item_idx = i;
                                        insert(&mut dlg, it_lbl);
                                    }
                                }
                            });
                        });
                        ui.vertical(|ui| {
                            ui.add_space(20.0);
                            if ui_kit::secondary_button(ui, pick("插入项(I)", "Insert Item"))
                                .clicked()
                                && let Some(it) = field_items.get(dlg.selected_item_idx)
                            {
                                insert(&mut dlg, &it.label);
                            }
                            ui.add_space(6.0);
                            let add_lbl = if existing_pos.is_some() {
                                pick("修改(M)", "Modify")
                            } else {
                                pick("添加(A)", "Add")
                            };
                            if ui_kit::compact_primary_button(ui, add_lbl).clicked() {
                                action_add_or_modify = true;
                            }
                            ui.add_space(4.0);
                            if ui
                                .add_enabled_ui(existing_pos.is_some(), |ui| {
                                    ui_kit::compact_danger_button(ui, pick("删除(L)", "Delete"))
                                        .clicked()
                                })
                                .inner
                            {
                                action_delete = true;
                            }
                        });
                    });
                });

                if let Some(err) = &dlg.error_msg {
                    egui::Frame::NONE
                        .fill(pal.err_bg)
                        .stroke(egui::Stroke::new(1.0_f32, pal.err_border()))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                egui::RichText::new(err)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.err_fg),
                            );
                        });
                }

                let (ok_clicked, close_clicked) =
                    ui_kit::footer_ok_cancel(ui, pick("确定", "OK"), true, pick("关闭", "Close"));
                if ok_clicked {
                    action_add_or_modify = dlg.edited;
                    close_now = true;
                }
                if close_clicked {
                    close_now = true;
                }
            });

        let existing_pos = existing_items.iter().position(|(n, _)| n.eq_ignore_ascii_case(dlg.name.trim()));
        if (action_delete || action_add_or_modify) && self.pivot_fields_edit_blocked(pidx) {
            close_now = false;
        } else if action_delete && let Some(pos) = existing_pos {
            self.capture_pivot_undo_before();
            let removed = self.wb.pivots[pidx].options.calc_items.remove(pos).0;
            self.wb.pivots[pidx]
                .options
                .solve_order
                .retain(|(n, _)| !n.eq_ignore_ascii_case(&removed));
            self.recompute_pivot_by_id(dlg.pivot_id, &format!("删除计算项「{removed}」"), true);
            let next_n = self.wb.pivots[pidx].options.calc_items.len() + 1;
            dlg.name = if en {
                format!("Formula{next_n}")
            } else {
                format!("公式{next_n}")
            };
            dlg.formula = "= 0".into();
            dlg.edited = false;
            dlg.error_msg = None;
        } else if action_add_or_modify {
            let cname = dlg.name.trim().to_string();
            let raw_f = dlg.formula.trim().trim_start_matches('=').trim().to_string();
            if cname.is_empty() {
                dlg.error_msg = Some(
                    pick("计算项名称不能为空", "Calculated item name cannot be empty").into(),
                );
                close_now = false;
            } else if raw_f.is_empty() {
                dlg.error_msg = Some(
                    pick("计算项公式不能为空", "Calculated item formula cannot be empty").into(),
                );
                close_now = false;
            } else if let Some(problem) = self.calc_item_problem(pidx, existing_pos, &cname, &raw_f) {
                dlg.error_msg = Some(problem);
                close_now = false;
            } else {
                self.capture_pivot_undo_before();
                let list = &mut self.wb.pivots[pidx].options.calc_items;
                let label = if let Some(pos) = existing_pos {
                    list[pos] = (cname.clone(), raw_f);
                    format!("修改计算项「{cname}」")
                } else {
                    list.push((cname.clone(), raw_f));
                    format!("插入计算项「{cname}」")
                };
                if !self.recompute_pivot_by_id_checked(dlg.pivot_id, &label, true) {
                    close_now = false;
                } else if !close_now {
                    dlg.error_msg = None;
                    let next_n = self.wb.pivots[pidx].options.calc_items.len() + 1;
                    dlg.name = if en {
                        format!("Formula{next_n}")
                    } else {
                        format!("公式{next_n}")
                    };
                    dlg.formula = "= 0".into();
                    dlg.edited = false;
                }
            }
        }

        if !close_now && open {
            self.pivot_ui.calc_item_dialog = Some(dlg);
        }
    }

    /// What keeps the calculated item from showing up, in words for the dialog.
    fn calc_item_problem(&self, pidx: usize, replaced: Option<usize>, name: &str, formula: &str) -> Option<String> {
        use sheetcore::pivot_source::CalcItemProblem;
        let mut model = self.wb.pivots[pidx].clone_for_compute();
        let entry = (name.to_owned(), formula.to_owned());
        match replaced {
            Some(pos) => model.options.calc_items[pos] = entry,
            None => model.options.calc_items.push(entry),
        }
        let source = &self.wb.sheets[self.source_sheet_index_of(&model)?];
        let problem = sheetcore::formula::with_date_system(self.wb.date_system, || {
            sheetcore::pivot_source::calculated_item_problem(source, &self.wb.styles, &model, name)
        })?;
        Some(match problem {
            CalcItemProblem::Capacity(reason) => reason.to_string(),
            CalcItemProblem::Syntax => pick(
                "公式有误，请检查括号和运算符",
                "The formula is incomplete. Check its brackets and operators",
            ).into(),
            CalcItemProblem::UnknownItem(item) if is_en() => format!("No row or column field has an item named \"{item}\""),
            CalcItemProblem::UnknownItem(item) => format!("行、列字段中没有名为「{item}」的项目，请从右侧列表插入"),
            CalcItemProblem::NameTaken if is_en() => format!("The field already has an item named \"{name}\""),
            CalcItemProblem::NameTaken => format!("该字段已有名为「{name}」的项目，请换一个名称"),
            CalcItemProblem::SeveralFields => pick(
                "一个计算项只能引用同一个字段的项目",
                "A calculated item can only use items of one field",
            ).into(),
            CalcItemProblem::FieldNotUsable => pick(
                "该字段已分组，或在报表中重复使用，不能插入计算项",
                "This field is grouped or used more than once, so it cannot have calculated items",
            ).into(),
            CalcItemProblem::NeedsSum => pick(
                "该字段的计算项要求至少有一个值字段，且所有值字段的汇总方式都是「求和」",
                "Calculated items of this field need at least one value field, and every value summarized by Sum",
            ).into(),
        })
    }

    pub(crate) fn draw_pivot_solve_order_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.pivot_ui.solve_order_dialog.take() else {
            return;
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == dlg.pivot_id) else {
            return;
        };
        dlg.selected = dlg.selected.min(dlg.entries.len().saturating_sub(1));

        let en = is_en();
        let mut open = true;
        let mut close_now = false;
        let mut changed = false;

        let pal = theme::palette();
        ui_kit::window(
            ctx,
            pick("计算项求解次序", "Calculated Item Solve Order"),
            if en { 480.0_f32 } else { 440.0_f32 },
        )
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::dialog_section_title(
                        ui,
                        pick("求解次序", "Solve Order"),
                    );
                    ui.label(
                        egui::RichText::new(pick(
                            "从上到下依次计算，后项可引用前项结果：",
                            "Evaluated top to bottom; later items can reference earlier ones:",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let base_widgets = ui.visuals().widgets.clone();
                        ui_kit::scroll_list_frame(ui, "pso_list", 180.0, |ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            ui.set_min_width(if en { 300.0_f32 } else { 280.0_f32 });
                            if dlg.entries.is_empty() {
                                ui.label(
                                    egui::RichText::new(pick(
                                        "（当前没有计算项）",
                                        "(No calculated items)",
                                    ))
                                    .color(pal.text_weak),
                                );
                            }
                            for (i, (nm, expr)) in dlg.entries.iter().enumerate() {
                                let lbl = format!("{}. {} = {}", i + 1, nm, expr);
                                if ui_kit::selectable_item(ui, dlg.selected == i, lbl).clicked() {
                                    dlg.selected = i;
                                }
                            }
                        });
                        ui.vertical(|ui| {
                            if ui
                                .add_enabled_ui(
                                    dlg.selected > 0 && !dlg.entries.is_empty(),
                                    |ui| {
                                        ui_kit::compact_button(ui, pick("上移(U)", "Move Up"))
                                            .clicked()
                                    },
                                )
                                .inner
                            {
                                dlg.entries.swap(dlg.selected, dlg.selected - 1);
                                dlg.selected -= 1;
                                changed = true;
                            }
                            ui.add_space(4.0);
                            if ui
                                .add_enabled_ui(dlg.selected + 1 < dlg.entries.len(), |ui| {
                                    ui_kit::compact_button(ui, pick("下移(D)", "Move Down"))
                                        .clicked()
                                })
                                .inner
                            {
                                dlg.entries.swap(dlg.selected, dlg.selected + 1);
                                dlg.selected += 1;
                                changed = true;
                            }
                            ui.add_space(8.0);
                            if ui
                                .add_enabled_ui(!dlg.entries.is_empty(), |ui| {
                                    ui_kit::compact_danger_button(ui, pick("删除(L)", "Delete"))
                                        .clicked()
                                })
                                .inner
                            {
                                dlg.entries.remove(dlg.selected);
                                dlg.selected =
                                    dlg.selected.min(dlg.entries.len().saturating_sub(1));
                                changed = true;
                            }
                        });
                    });
                });
                if ui_kit::footer_close(ui, pick("关闭", "Close")) {
                    close_now = true;
                }
            });

        if changed && !self.edit_blocked() {
            self.capture_pivot_undo_before();
            let model = &mut self.wb.pivots[pidx];
            model.options.calc_items = dlg.entries.clone();
            model.options.solve_order = dlg
                .entries
                .iter()
                .enumerate()
                .map(|(i, (nm, _))| (nm.clone(), (i + 1) as i32))
                .collect();
            self.recompute_pivot_by_id(dlg.pivot_id, "调整计算项求解次序", true);
        }

        if !close_now && open {
            self.pivot_ui.solve_order_dialog = Some(dlg);
        }
    }
}

/// Adds an item to the formula, as `Field[Item]` when the name alone could mean another field.
fn append_item_token(formula: &mut String, field: &str, item: &str, shared: &std::collections::HashSet<String>) {
    let plain = |s: &str| !s.contains(['+', '-', '*', '/', '(', ')', '[', ']', '\'']);
    if shared.contains(item) && plain(field) && plain(item) {
        append_raw_token(formula, &format!("{field}[{item}]"));
    } else {
        append_formula_token(formula, item);
    }
}

fn append_formula_token(formula: &mut String, name: &str) {
    let token = sheetcore::pivot_engine::native_name(name);
    append_raw_token(formula, &token);
}

fn append_raw_token(formula: &mut String, token: &str) {
    let trimmed = formula.trim();
    if trimmed.is_empty() || trimmed == "= 0" || trimmed == "=0" || trimmed == "=" {
        *formula = format!("={token}");
    } else {
        if !formula.ends_with(['=', '+', '-', '*', '/', '(', ',', ' ']) {
            formula.push(' ');
        }
        formula.push_str(token);
    }
}

#[cfg(test)]
mod m4x17;

/// 仅供单测/辅助复用检查计算字段在模型中是否为空
#[allow(dead_code)]
pub(super) fn _keep_imports_used(m: &PivotTableModel) -> bool {
    pivot_has_fields(m) || (Color32::TRANSPARENT != Color32::BLACK && Stroke::NONE.width == 0.0)
}
