//! Workbook data dialogs and their draft state.

use crate::*;
use crate::selection_edit::SelectionEdit;
use crate::sheet_edit_target::SheetEditTarget;
use crate::ui_kit::PickField;

fn dlg_field(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui_kit::field_with_label_width(ui, label, if crate::i18n::is_en() { 112.0 } else { 64.0 }, add);
}

fn append_consolidation_source(sources: &mut String, entry: &str) {
    if !sources.trim().is_empty() && !sources.ends_with('\n') {
        sources.push('\n');
    }
    sources.push_str(entry);
}

fn selection_edit_title(edit: SelectionEdit) -> &'static str {
    if !crate::i18n::is_en() {
        return edit.label();
    }
    match edit {
        SelectionEdit::Uppercase => "Convert to Uppercase",
        SelectionEdit::Lowercase => "Convert to Lowercase",
        SelectionEdit::Multiply(_) => "Batch Multiply",
        SelectionEdit::Divide(_) => "Batch Divide",
        SelectionEdit::NumberFormat { .. } => "Number Format",
    }
}

fn sub_fn_label(f: sheetcore::subtotal::SubFn) -> &'static str {
    if !crate::i18n::is_en() {
        return f.label();
    }
    match f {
        sheetcore::subtotal::SubFn::Sum => "Sum",
        sheetcore::subtotal::SubFn::Average => "Average",
        sheetcore::subtotal::SubFn::Count => "Count",
        sheetcore::subtotal::SubFn::Max => "Max",
        sheetcore::subtotal::SubFn::Min => "Min",
    }
}

fn cons_fn_label(f: sheetcore::consolidate::ConsFn) -> &'static str {
    if !crate::i18n::is_en() {
        return f.label();
    }
    match f {
        sheetcore::consolidate::ConsFn::Sum => "Sum",
        sheetcore::consolidate::ConsFn::Count => "Count",
        sheetcore::consolidate::ConsFn::Average => "Average",
        sheetcore::consolidate::ConsFn::Max => "Max",
        sheetcore::consolidate::ConsFn::Min => "Min",
    }
}

pub(crate) fn cmp_op_label(op: sheetcore::sort_filter::CmpOp) -> &'static str {
    if !crate::i18n::is_en() {
        return op.label();
    }
    use sheetcore::sort_filter::CmpOp;
    match op {
        CmpOp::Eq => "Equals",
        CmpOp::Ne => "Does Not Equal",
        CmpOp::Gt => "Greater Than",
        CmpOp::Ge => "Greater Than or Equal To",
        CmpOp::Lt => "Less Than",
        CmpOp::Le => "Less Than or Equal To",
        CmpOp::Between => "Between",
        CmpOp::Contains => "Contains",
        CmpOp::NotContains => "Does Not Contain",
        CmpOp::Begins => "Begins With",
        CmpOp::Ends => "Ends With",
    }
}

pub(crate) fn dyn_filter_label(df: sheetcore::sort_filter::DynamicFilter) -> &'static str {
    if !crate::i18n::is_en() {
        return df.label();
    }
    use sheetcore::sort_filter::DynamicFilter;
    match df {
        DynamicFilter::AboveAverage => "Above Average",
        DynamicFilter::BelowAverage => "Below Average",
        DynamicFilter::Today => "Today",
        DynamicFilter::Yesterday => "Yesterday",
        DynamicFilter::Tomorrow => "Tomorrow",
        DynamicFilter::ThisWeek => "This Week",
        DynamicFilter::LastWeek => "Last Week",
        DynamicFilter::NextWeek => "Next Week",
        DynamicFilter::ThisMonth => "This Month",
        DynamicFilter::LastMonth => "Last Month",
        DynamicFilter::NextMonth => "Next Month",
        DynamicFilter::ThisYear => "This Year",
        DynamicFilter::LastYear => "Last Year",
        DynamicFilter::NextYear => "Next Year",
    }
}

fn en_month_name(month: u32) -> &'static str {
    match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "",
    }
}

#[derive(Clone)]
struct SelectionEditDialog {
    edit: SelectionEdit,
    target: SheetEditTarget,
    rects: std::sync::Arc<[(u32, u32, u32, u32)]>,
    input: String,
    thousands: bool,
    focus_input: bool,
    error: String,
}

impl SelectionEditDialog {
    fn id() -> egui::Id {
        egui::Id::new("selection_edit_dialog")
    }

    fn parse(&self) -> Result<SelectionEdit, &'static str> {
        let tr = crate::i18n::pick;
        let input = self.input.trim();
        match self.edit {
            SelectionEdit::Multiply(_) => input
                .parse()
                .map(SelectionEdit::Multiply)
                .map_err(|_| tr("请输入乘数", "Please enter a multiplier")),
            SelectionEdit::Divide(_) => input
                .parse()
                .map(SelectionEdit::Divide)
                .map_err(|_| tr("请输入除数", "Please enter a divisor")),
            SelectionEdit::NumberFormat { .. } => Ok(SelectionEdit::NumberFormat {
                decimals: input.parse().map_err(|_| {
                    tr(
                        "小数位数应为 0 到 15 之间的整数",
                        "Decimal places must be an integer from 0 to 15",
                    )
                })?,
                thousands: self.thousands,
            }),
            edit => Ok(edit),
        }
    }
}

type ListRect = (u32, u32, u32, u32);

/// Advanced Filter looks through longer lists on a worker.
pub(crate) const ADV_FILTER_ASYNC_ROWS: u32 = 16_384;

/// Dropping it, for example by closing the dialog, stops the search.
pub(crate) struct AdvFilterJob {
    gate: crate::bg_gate::CoordGate,
    before: sheetcore::Sheet,
    list: ListRect,
    crit: Option<ListRect>,
    unique_only: bool,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    rx: std::sync::mpsc::Receiver<Result<sheetcore::sort_filter::AdvancedFilterMatches, String>>,
}

impl Drop for AdvFilterJob {
    fn drop(&mut self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl SheetApp {
    pub(crate) fn start_selection_edit(&mut self, ctx: &egui::Context, edit: SelectionEdit) {
        if !self.finish_pending_edit() {
            return;
        }
        let (input, thousands) = match edit {
            SelectionEdit::Uppercase | SelectionEdit::Lowercase => {
                self.apply_selection_edit(edit);
                return;
            }
            SelectionEdit::Multiply(n) | SelectionEdit::Divide(n) => (n.to_string(), false),
            SelectionEdit::NumberFormat { decimals, thousands } => (decimals.to_string(), thousands),
        };
        let draft = SelectionEditDialog {
            edit,
            target: SheetEditTarget::current(self, self.sel),
            rects: self.sel_rects().into(),
            input,
            thousands,
            focus_input: true,
            error: String::new(),
        };
        ctx.data_mut(|data| data.insert_temp(SelectionEditDialog::id(), draft));
        self.chrome.dialog_modal = true;
        ctx.request_repaint();
    }

    /// Recheck the complete selection on both display and submit. The original
    /// target can be invalidated by a tab switch, a structural edit or a rejoin.
    fn selection_edit_draft(&mut self, ctx: &egui::Context) -> Option<SelectionEditDialog> {
        let id = SelectionEditDialog::id();
        let draft = ctx.data(|data| data.get_temp::<SelectionEditDialog>(id))?;
        if draft.target.sheet != self.sheet_idx || !draft.target.valid(self)
            || draft.target.at != self.sel || self.sel_rects().as_slice() != draft.rects.as_ref()
            || self.editing.is_some() || self.editor.dv_alert.is_some()
        {
            ctx.data_mut(|data| data.remove::<SelectionEditDialog>(id));
            self.status = crate::i18n::pick(
                "工作表或选区已变更，请重新选择操作",
                "Worksheet or selection changed; please choose the command again",
            )
            .into();
            return None;
        }
        Some(draft)
    }

    pub(crate) fn submit_selection_edit_dialog(
        &mut self,
        ctx: &egui::Context,
        input: &str,
        thousands: bool,
    ) -> bool {
        let Some(mut draft) = self.selection_edit_draft(ctx) else { return false; };
        draft.input = input.to_owned();
        draft.thousands = thousands;
        match draft.parse() {
            Ok(edit) if self.apply_selection_edit(edit) => {
                ctx.data_mut(|data| data.remove::<SelectionEditDialog>(SelectionEditDialog::id()));
                return true;
            }
            Ok(_) => draft.error.clone_from(&self.status),
            Err(msg) => {
                self.status = msg.into();
                draft.error = msg.into();
            }
        }
        draft.focus_input = true;
        ctx.data_mut(|data| data.insert_temp(SelectionEditDialog::id(), draft));
        ctx.request_repaint();
        false
    }

    pub(crate) fn selection_edit_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.selection_edit_draft(ctx) else { return; };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let (field, hint) = match draft.edit {
            SelectionEdit::Multiply(_) => (tr("乘数", "Multiplier"), tr("例如 1.05", "e.g. 1.05")),
            SelectionEdit::Divide(_) => (tr("除数", "Divisor"), tr("例如 10000", "e.g. 10000")),
            SelectionEdit::NumberFormat { .. } => {
                (tr("小数位数", "Decimal Places"), tr("0 到 15", "0 to 15"))
            }
            _ => return,
        };
        let is_format = matches!(draft.edit, SelectionEdit::NumberFormat { .. });
        let mut open = true;
        let mut submitted = false;
        let focused = ctx.memory(|m| m.focused());
        let mut enter = false;
        let win_w = if en { 424.0_f32 } else { 384.0_f32 };
        ui_kit::window(ctx, selection_edit_title(draft.edit), win_w).open(&mut open).show(ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            let target = match draft.rects.as_ref() {
                &[(r, c, rr, cc)] if (r, c) == (rr, cc) => cell_name(r, c),
                &[(r, c, rr, cc)] => range_label((r, c), (rr, cc)),
                ranges => {
                    if en {
                        format!("{} selections", ranges.len())
                    } else {
                        format!("{} 个选区", ranges.len())
                    }
                }
            };
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui_kit::dialog_section_title(
                    ui,
                    &if en {
                        format!("Apply to {target}")
                    } else {
                        format!("应用到 {target}")
                    },
                );
                dlg_field(ui, field, |ui| {
                    let response = ui_kit::text_input(ui, &mut draft.input, hint);
                    // Keep Tab → Enter on Cancel or the checkbox local to that control.
                    enter = focused == Some(response.id)
                        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                    if draft.focus_input {
                        response.request_focus();
                        if let Some(mut state) = egui::TextEdit::load_state(ctx, response.id) {
                            state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                egui::text::CCursor::new(0),
                                egui::text::CCursor::new(draft.input.chars().count()),
                            )));
                            egui::TextEdit::store_state(ctx, response.id, state);
                        }
                        draft.focus_input = false;
                    }
                    if response.changed() { draft.error.clear(); }
                });
                if is_format {
                    ui.checkbox(&mut draft.thousands, tr("使用千分位分隔符", "Use 1000 Separator (,)"));
                    ui.label(
                        egui::RichText::new(tr(
                            "可设置 0 到 15 位小数，仅改变显示方式。",
                            "Set 0 to 15 decimal places; changes display format only.",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                } else {
                    ui.label(
                        egui::RichText::new(tr(
                            "仅处理直接输入的数值，跳过公式、文本和筛选隐藏行。",
                            "Applies only to numeric constants; skips formulas, text, and filtered rows.",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                }
            });
            if !draft.error.is_empty() {
                ui_kit::state_banner(ui, ui_kit::StateKind::Error, &draft.error, "");
            }
            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                    open = false;
                }
                if (ui_kit::primary_button(ui, tr("确定", "OK")).clicked() || enter) && open
                    && !ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    submitted = true;
                    open = !self.submit_selection_edit_dialog(ctx, &draft.input, draft.thousands);
                }
            });
        });
        if !open {
            ctx.data_mut(|data| data.remove::<SelectionEditDialog>(SelectionEditDialog::id()));
        } else if !submitted {
            ctx.data_mut(|data| data.insert_temp(SelectionEditDialog::id(), draft));
        }
    }

    /// UI-17.2：打开去重对话框（单格自动扩选当前区域 + 选列 + 实时预览）。
    pub(crate) fn open_dedup_dialog(&mut self) {
        let raw = self.sel_rect();
        let expanded = if raw.0 == raw.2 && raw.1 == raw.3 {
            let reg = sheetcore::sort_filter::current_region(
                self.wb.sheet(self.sheet_idx),
                raw.0,
                raw.1,
            );
            if (reg.2 > reg.0 || reg.3 > reg.1)
                && !self.rect_sel_blocked((reg.0, reg.1), (reg.2, reg.3))
            {
                self.sel = (reg.0, reg.1);
                self.sel_end = (reg.2, reg.3);
                reg
            } else {
                raw
            }
        } else {
            raw
        };
        let rect = sheetcore::data_tools::record_move_bounds(self.wb.sheet(self.sheet_idx), expanded)
            .unwrap_or((expanded.0, expanded.1, expanded.0, expanded.3));
        let header = sheetcore::sort_filter::has_header(
            self.wb.sheet(self.sheet_idx),
            rect.0,
            rect.1,
            rect.2,
            rect.3,
        );
        let cols = vec![true; (rect.3 - rect.1 + 1) as usize];
        self.dialogs.data.dedup_dlg = Some(DedupDlg {
            owner: (self.doc_uid, self.wb.sheet(self.sheet_idx).identity),
            preview: None,
            rect,
            header,
            cols,
            cached_dup: None,
        });
    }

    pub(crate) fn dedup_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.dialogs.data.dedup_dlg.take() else { return };
        let (_, c1, _, c2) = dlg.rect;
        let chosen: Vec<u32> = (c1..=c2)
            .filter(|c| dlg.cols.get((c - c1) as usize).copied().unwrap_or(true))
            .collect();
        let sheet = self.wb.sheet(self.sheet_idx);
        if dlg.owner != (self.doc_uid, sheet.identity) { return; }
        if let Some(preview) = &dlg.preview {
            match preview.try_recv() {
                Ok(result) => { dlg.cached_dup = Some(result); dlg.preview = None; }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => dlg.preview = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let config = (
            dlg.header, dlg.cols.clone(), self.doc_gen, sheet.cell_revision(),
            sheet.hidden_rows.revision(), sheet.hidden_rows_user.revision(),
        );
        let mut dup = dlg.cached_dup.as_ref().filter(|(key, _)| key == &config).map(|(_, count)| *count);
        if dup.is_none() && !chosen.is_empty() && dlg.preview.is_none() {
            let rect = dlg.rect;
            let header = dlg.header;
            let area = u64::from(rect.2 - rect.0 + 1) * u64::from(rect.3 - rect.1 + 1);
            if area > 100_000 {
                let snapshot = sheet.reorder_snapshot();
                let index = self.sheet_idx;
                let book = sheetcore::data_tools::RowPictures::possible(&self.wb, index).then(|| self.wb.clone());
                let columns = chosen.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                let repaint = ctx.clone();
                crate::bg_gate::spawn_named("cellan-app-dialogs-data", move || {
                    let pictures = book
                        .map(|book| sheetcore::data_tools::RowPictures::read(&book, index, rect, &columns))
                        .unwrap_or_default();
                    let count = sheetcore::data_tools::count_duplicates_with_pictures(
                        &snapshot, rect, &columns, header, &pictures,
                    );
                    let _ = tx.send((config, count));
                    repaint.request_repaint();
                });
                dlg.preview = Some(rx);
            } else {
                let pictures = sheetcore::data_tools::RowPictures::read(&self.wb, self.sheet_idx, rect, &chosen);
                let count = sheetcore::data_tools::count_duplicates_with_pictures(
                    sheet, rect, &chosen, header, &pictures,
                );
                dlg.cached_dup = Some((config, count));
                dup = Some(count);
            }
        }
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let mut open = true;
        let mut run = false;
        ui_kit::window(
            ctx,
            tr("删除重复", "Remove Duplicates"),
            if en { 420.0_f32 } else { 384.0_f32 },
        )
            .collapsible(false)
            .resizable(false)
            .scrollable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::body_above_footer(ui, |ui| {
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.checkbox(&mut dlg.header, tr("数据包含标题", "My data has headers"));
                    });
                    ui_kit::dialog_section_title(
                        ui,
                        tr("用于判断重复的列：", "Columns to check for duplicates:"),
                    );
                    let row_height = ui.spacing().interact_size.y;
                    let columns = dlg.cols.len();
                    let base_widgets = ui.visuals().widgets.clone();
                    ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("dedup_cols_scroll")
                            .max_height(240.0)
                            .auto_shrink([false, false])
                            .show_rows(
                                ui,
                                row_height,
                                columns.div_ceil(2),
                                |ui, visible| {
                                    ui.visuals_mut().widgets = base_widgets.clone();
                                    for row in visible {
                                        ui.horizontal(|ui| {
                                            let width = (ui.available_width() - ui.spacing().item_spacing.x).max(0.0) * 0.5;
                                            for i in row * 2..(row * 2 + 2).min(columns) {
                                                let col = c1 + i as u32;
                                                let name = self.wb.display_cell(self.sheet_idx, dlg.rect.0, col);
                                                let label = if dlg.header && !name.is_empty() {
                                                    if en {
                                                        format!("Column {} ({})", col_label(col), name)
                                                    } else {
                                                        format!("{} 列（{}）", col_label(col), name)
                                                    }
                                                } else if en {
                                                    format!("Column {}", col_label(col))
                                                } else {
                                                    format!("{} 列", col_label(col))
                                                };
                                                ui.allocate_ui(egui::vec2(width, row_height), |ui| {
                                                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                                    ui.checkbox(&mut dlg.cols[i], label.replace(['\r', '\n'], " "))
                                                        .on_hover_text(label);
                                                });
                                            }
                                        });
                                    }
                                },
                            );
                    });
                    let (preview_txt, preview_col) = if chosen.is_empty() {
                        (
                            tr("至少要选一列", "Select at least one column").to_string(),
                            pal.warn_fg,
                        )
                    } else {
                        match dup {
                            Some(0) => (
                                tr("没有重复行", "No duplicate rows found").to_string(),
                                pal.accent,
                            ),
                            Some(count) => (
                                if en {
                                    format!("Preview: {count} duplicate row(s) will be removed")
                                } else {
                                    format!("预览：将删除 {count} 行重复")
                                },
                                pal.text,
                            ),
                            None => (
                                tr("正在计算重复行数…", "Counting duplicate rows…").to_string(),
                                pal.text_weak,
                            ),
                        }
                    };
                    ui_kit::dialog_card_frame(pal)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                egui::RichText::new(preview_txt)
                                    .size(ui_kit::T_SMALL)
                                    .color(preview_col),
                            );
                            if !sheet.rich_vm.is_empty() || !self.wb.cell_images.is_empty() {
                                ui.small(tr(
                                    "嵌入图片还会比较图片内容，同名的不同图片会保留。",
                                    "Embedded pictures are also compared by content. Different pictures with the same name are kept.",
                                ));
                            }
                        });
                });
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("执行", "OK"),
                    !chosen.is_empty(),
                    tr("取消", "Cancel"),
                );
                if ok_clicked {
                    run = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });
        if run {
            let chosen_now: Vec<u32> = (c1..=c2)
                .filter(|c| dlg.cols.get((c - c1) as usize).copied().unwrap_or(true))
                .collect();
            self.apply_dedup(dlg.rect, dlg.header, &chosen_now);
        } else if open {
            self.dialogs.data.dedup_dlg = Some(dlg);
        }
    }

    /// 预测工作表对话框
    pub(crate) fn forecast_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.data.fc_dlg.clone() else { return };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let mut open = true;
        let mut ok = false;
        ui_kit::window(
            ctx,
            tr("ETS 预测工作表", "Create Forecast Worksheet"),
            if en { 528.0_f32 } else { 472.0_f32 },
        )
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("预测参数", "Forecast Settings"));
                    dlg_field(ui, tr("数据区域", "Data Range"), |ui| {
                        let r = ui_kit::pick_input(
                            ui, &mut d.range, ui.available_width(),
                            tr(
                                "A1:B13（时间列+数值列）或 A1:A13",
                                "A1:B13 (Timeline + Values) or A1:A13",
                            ),
                            PickField::Forecast,
                        );
                        ui_kit::autofocus(ui, &r);
                    });
                    dlg_field(ui, tr("预测期数", "Forecast Periods"), |ui| {
                        let mut v = d.periods as f64;
                        if ui_kit::spin(ui, &mut v, 1.0, 120.0, 1.0, 70.0) {
                            d.periods = v as u32;
                        }
                    });
                    dlg_field(ui, tr("季节周期", "Seasonality"), |ui| {
                        let mut sv = d.season_len as f64;
                        if ui_kit::spin(ui, &mut sv, 0.0, 52.0, 1.0, 70.0) {
                            d.season_len = sv as usize;
                        }
                        ui.label(
                            egui::RichText::new(tr(
                                "0 = 自动检测周期（如 4 季度 / 12 月）",
                                "0 = Auto-detect (e.g. 4 quarters / 12 months)",
                            ))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                        );
                    });
                    dlg_field(ui, tr("置信区间", "Confidence Interval"), |ui| {
                        let mut cv = d.confidence as f64;
                        if ui_kit::spin(ui, &mut cv, 50.0, 99.0, 1.0, 70.0) {
                            d.confidence = cv as u8;
                        }
                        ui.label(egui::RichText::new("%").color(pal.text_weak));
                    });
                });
                if !d.msg.is_empty() {
                    ui_kit::state_banner(ui, ui_kit::StateKind::Error, &d.msg, "");
                }
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("创建", "Create"),
                    true,
                    tr("取消", "Cancel"),
                );
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });
        if ok {
            match self.forecast_run_opts(&d.range, d.periods.max(1), d.season_len, d.confidence) {
                Ok(_) => self.dialogs.data.fc_dlg = None,
                Err(e) => {
                    d.msg = e;
                    self.dialogs.data.fc_dlg = Some(d);
                }
            }
        } else {
            self.dialogs.data.fc_dlg = if open { Some(d) } else { None };
        }
    }

    /// 分类汇总对话框
    pub(crate) fn subtotal_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.data.st_dlg.clone() else { return };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let mut open = true;
        let mut ok = false;
        let mut remove_all = false;
        ui_kit::window(
            ctx,
            tr("分类汇总", "Subtotal"),
            if en { 528.0_f32 } else { 472.0_f32 },
        )
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("汇总范围与字段", "Range & Fields"));
                    dlg_field(ui, tr("区域", "Range"), |ui| {
                        let r = ui_kit::pick_input(
                            ui, &mut d.range, ui.available_width(),
                            tr("A1:C20（含表头）", "A1:C20 (with headers)"),
                            PickField::SubtotalRange,
                        );
                        ui_kit::autofocus(ui, &r);
                    });
                    dlg_field(ui, tr("分组列", "Group Column"), |ui| {
                        let _ = ui_kit::pick_input(ui, &mut d.key_col, 132.0, "A", PickField::SubtotalGroup);
                    });
                    dlg_field(ui, tr("汇总方式", "Use Function"), |ui| {
                        ui_kit::combo_box_custom(ui, "sub_fn", sub_fn_label(d.funcs), 132.0, |ui, close| {
                            for f in [
                                sheetcore::subtotal::SubFn::Sum,
                                sheetcore::subtotal::SubFn::Average,
                                sheetcore::subtotal::SubFn::Count,
                                sheetcore::subtotal::SubFn::Max,
                                sheetcore::subtotal::SubFn::Min,
                            ] {
                                if ui_kit::combo_option_row(ui, sub_fn_label(f), d.funcs == f, 120.0).clicked() {
                                    d.funcs = f;
                                    *close = true;
                                }
                            }
                        });
                    });
                    dlg_field(ui, tr("汇总列", "Subtotal Columns"), |ui| {
                        let _ = ui_kit::pick_input(
                            ui, &mut d.value_cols, ui.available_width(), "B,C", PickField::SubtotalColumns,
                        );
                    });
                });
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("选项", "Options"));
                    ui.checkbox(
                        &mut d.replace_existing,
                        tr(
                            "替换当前分类汇总（取消勾选以支持多级嵌套汇总）",
                            "Replace current subtotals (uncheck for nested subtotals)",
                        ),
                    );
                    ui.checkbox(
                        &mut d.page_break_between_groups,
                        tr(
                            "每组数据分页（自动在组间插入打印分页符）",
                            "Page break between groups",
                        ),
                    );
                    ui.label(
                        egui::RichText::new(tr(
                            "请先按分组列排序，使相同项连续排列。",
                            "Sort by the group column first so matching values are adjacent.",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                });
                if !d.msg.is_empty() {
                    ui_kit::state_banner(ui, ui_kit::StateKind::Error, &d.msg, "");
                }
                ui_kit::footer_split(
                    ui,
                    |ui| {
                        if ui_kit::secondary_button(ui, tr("全部删除", "Remove All"))
                            .on_hover_text(tr(
                                "移除区域内所有分类汇总行及分级大纲",
                                "Remove all subtotal rows and outline levels in this range",
                            ))
                            .clicked()
                        {
                            remove_all = true;
                        }
                    },
                    |ui| {
                        if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                            open = false;
                        }
                        if ui_kit::primary_button(ui, tr("确定", "OK")).clicked() {
                            ok = true;
                        }
                    },
                );
            });
        if remove_all {
            match self.subtotal_remove(&d.range) {
                Ok(_) => self.dialogs.data.st_dlg = None,
                Err(e) => {
                    d.msg = e;
                    self.dialogs.data.st_dlg = Some(d);
                }
            }
        } else if ok {
            let opts = sheetcore::subtotal::SubtotalOpts {
                replace_existing: d.replace_existing,
                page_break_between_groups: d.page_break_between_groups,
                summary_below: true,
            };
            match self.subtotal_run_opts(&d.range, &d.key_col, &d.value_cols, d.funcs, opts) {
                Ok(_) => self.dialogs.data.st_dlg = None,
                Err(e) => {
                    d.msg = e;
                    self.dialogs.data.st_dlg = Some(d);
                }
            }
        } else {
            self.dialogs.data.st_dlg = if open { Some(d) } else { None };
        }
    }

    /// 智能填充对话框
    pub(crate) fn flashfill_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.data.ff_dlg.clone() else { return };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let mut open = true;
        let mut ok = false;
        if !d.target.valid(self) || d.target.sheet != self.sheet_idx || d.selection != self.sel_rects() {
            self.dialogs.data.ff_dlg = None;
            self.status = "工作表或选区已变化，已取消智能填充".into();
            return;
        }
        ui_kit::window(
            ctx,
            tr("智能填充", "Flash Fill"),
            if en { 536.0_f32 } else { 460.0_f32 },
        )
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("填充区域与列", "Range & Columns"));
                    dlg_field(ui, tr("区域", "Range"), |ui| {
                        let r = ui_kit::pick_input(
                            ui, &mut d.range, ui.available_width(), "A1:C20", PickField::FlashRange,
                        );
                        ok |= ui_kit::text_edit_enter_submitted(ui, &r);
                        ui_kit::autofocus(ui, &r);
                    });
                    for (label, text, hint, field) in [
                        (tr("源列", "Source Col"), &mut d.src_col, "", PickField::FlashSource),
                        (tr("目标列", "Target Col"), &mut d.dst_col, "", PickField::FlashTarget),
                        (tr("辅助列", "Aux Col"), &mut d.aux_col, tr("可空", "Optional"), PickField::FlashHelper),
                    ] {
                        dlg_field(ui, label, |ui| {
                            let r = ui_kit::pick_input(ui, text, ui.available_width(), hint, field);
                            ok |= ui_kit::text_edit_enter_submitted(ui, &r);
                        });
                    }
                });
                if !d.msg.is_empty() {
                    ui_kit::state_banner(ui, ui_kit::StateKind::Error, &d.msg, "");
                }
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("填充", "Fill"),
                    true,
                    tr("取消", "Cancel"),
                );
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });
        if ok {
            match self.start_manual_flash_fill(&d.range, &d.src_col, &d.dst_col, &d.aux_col, true) {
                Ok(_) => {
                    self.dialogs.data.ff_dlg = None;
                    ctx.request_repaint();
                }
                Err(e) => {
                    d.msg = e;
                    self.dialogs.data.ff_dlg = Some(d);
                }
            }
        } else {
            self.dialogs.data.ff_dlg = if open { Some(d) } else { None };
        }
    }

    /// 在后台线程探测外部工作簿的首表名与 `used_bounds()`，避免 UI 线程同步 `xlsx::load` 卡死界面。
    pub(crate) fn spawn_consolidate_ext_probe(
        path: PathBuf,
        en: bool,
        asker: crate::file_password::Asker,
        wake: egui::Context,
    ) -> std::sync::mpsc::Receiver<Result<String, String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        crate::bg_gate::spawn_named("cellan-app-dialogs-data", move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            let ask = |path: &std::path::Path, wrong| asker.ask(path, wrong);
            let outcome = match sheetcore::other_book::load_workbook(&path, &ask) {
                Ok((ext_wb, _)) => {
                    let sh_name = ext_wb
                        .sheets
                        .first()
                        .map(|s| s.name.as_str())
                        .unwrap_or("Sheet1");
                    let rng = ext_wb
                        .sheets
                        .first()
                        .and_then(|s| s.used_bounds())
                        .map(|(r1, c1, r2, c2)| {
                            format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
                        })
                        .unwrap_or_else(|| "A1:B10".to_string());
                    Ok(sheetcore::consolidate::format_external_ref(&path, sh_name, &rng))
                }
                Err(e) => Err(if en {
                    format!("Unable to read external workbook: {e}")
                } else {
                    format!("无法读取外部工作簿：{e}")
                }),
            };
            let _ = tx.send(outcome);
            wake.request_repaint();
        });
        rx
    }

    /// 合并计算对话框
    pub(crate) fn consolidate_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.data.cs_dlg.take() else { return };
        if let Some((_, rx)) = &d.ext_load {
            match rx.try_recv() {
                Ok(Ok(entry)) => {
                    append_consolidation_source(&mut d.sources, &entry);
                    d.msg.clear();
                    d.ext_load = None;
                }
                Ok(Err(e)) => {
                    d.msg = e;
                    d.ext_load = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    d.ext_load = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let ext_loading = d.ext_load.as_ref().map(|(name, _)| name.clone());
        let bg_running = self.doc.calc.bg_consolidate_rx.is_some();
        let busy = ext_loading.is_some() || bg_running;
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let mut open = true;
        let mut ok = false;
        let mut picked_ext: Option<PathBuf> = None;
        ui_kit::window(
            ctx,
            tr("合并计算", "Consolidate"),
            if en { 540.0_f32 } else { 484.0_f32 },
        )
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("汇总设置", "Consolidation Settings"));
                    dlg_field(ui, tr("函数", "Function"), |ui| {
                        ui_kit::combo_box_custom(ui, "cons_fn", cons_fn_label(d.funcs), 132.0, |ui, close| {
                            for f in [
                                sheetcore::consolidate::ConsFn::Sum,
                                sheetcore::consolidate::ConsFn::Count,
                                sheetcore::consolidate::ConsFn::Average,
                                sheetcore::consolidate::ConsFn::Max,
                                sheetcore::consolidate::ConsFn::Min,
                            ] {
                                if ui_kit::combo_option_row(ui, cons_fn_label(f), d.funcs == f, 120.0).clicked() {
                                    d.funcs = f;
                                    *close = true;
                                }
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(tr(
                                "引用位置（每行一个）",
                                "References (one per line)",
                            ))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let btn = ui
                                .add_enabled_ui(!busy, |ui| {
                                    ui_kit::compact_button(
                                        ui,
                                        tr("添加外部工作簿…", "Add External Workbook…"),
                                    )
                                })
                                .inner;
                            if btn.clicked() {
                                picked_ext = crate::native_dialog::FileDialog::new()
                                    .add_filter(
                                        tr("Excel 工作簿", "Excel Workbooks"),
                                        &["xlsx", "xlsm", "xls", "xlsb"],
                                    )
                                    .pick_file();
                            }
                            let picked = ui.add_enabled_ui(!busy, |ui| {
                                ui_kit::pick_button(ui, PickField::Consolidate)
                            });
                            if let Some(entry) = picked.inner {
                                append_consolidation_source(&mut d.sources, &entry);
                                d.msg.clear();
                            }
                        });
                    });
                    let src_resp = ui_kit::multiline_edit(ui, &mut d.sources, |te| {
                        te.desired_rows(4)
                            .desired_width(f32::INFINITY)
                            .hint_text(tr(
                                "一月!A1:B10\n'C:\\path\\[外部.xlsx]Sheet1'!A1:B10",
                                "Jan!A1:B10\n'C:\\path\\[External.xlsx]Sheet1'!A1:B10",
                            ))
                    });
                    ui_kit::autofocus(ui, &src_resp);
                });
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("标签与输出位置", "Labels & Output"));
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut d.row_labels, tr("首行（列标签）", "Top row (column labels)"));
                        ui.checkbox(&mut d.col_labels, tr("最左列（行标签）", "Left column (row labels)"));
                    });
                    ui.label(
                        egui::RichText::new(if en {
                            format!("Output will be written starting at {}", cell_name(self.sel.0, self.sel.1))
                        } else {
                            format!("输出起始单元格：{}", cell_name(self.sel.0, self.sel.1))
                        })
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                });
                if let Some(name) = &ext_loading {
                    let msg = if en {
                        format!("Reading external workbook \"{name}\" in background…")
                    } else {
                        format!("正在后台读取外部工作簿「{name}」…")
                    };
                    ui_kit::state_banner(ui, ui_kit::StateKind::Info, &msg, "");
                } else if bg_running {
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Info,
                        tr(
                            "正在后台加载外部工作簿并执行合并计算…",
                            "Loading external workbooks and consolidating in background…",
                        ),
                        "",
                    );
                } else if !d.msg.is_empty() {
                    ui_kit::state_banner(ui, ui_kit::StateKind::Error, &d.msg, "");
                }
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("确定", "OK"),
                    !busy,
                    tr("取消", "Cancel"),
                );
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });
        if let Some(path) = picked_ext {
            let label = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let asker = self.dialogs.security.file_passwords.asker(
                self.doc_uid,
                crate::file_password::Reader::Consolidate,
                Some(ctx.clone()),
            );
            let rx = Self::spawn_consolidate_ext_probe(path, en, asker, ctx.clone());
            d.ext_load = Some((label, rx));
            d.msg.clear();
        }
        if ok && !busy {
            let src = d.sources.clone();
            match self.consolidate_run_with_ctx(Some(ctx), &src, d.funcs, d.row_labels, d.col_labels) {
                Ok(crate::ConsRunOutcome::Completed(_)) => self.dialogs.data.cs_dlg = None,
                Ok(crate::ConsRunOutcome::RunningBg) => {
                    d.msg.clear();
                    self.dialogs.data.cs_dlg = Some(d);
                }
                Err(e) => {
                    d.msg = e;
                    self.dialogs.data.cs_dlg = Some(d);
                }
            }
        } else if open {
            self.dialogs.data.cs_dlg = Some(d);
        } else {
            if self.doc.calc.bg_consolidate_rx.take().is_some() {
                self.status = tr("已取消合并计算", "Consolidation canceled").into();
            }
            self.dialogs.data.cs_dlg = None;
        }
    }

    /// 打开高级筛选对话框
    pub(crate) fn open_adv_filter_dialog(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let (r1, c1, r2, c2) = self.sel_rect();
        let list = if r1 == r2 && c1 == c2 {
            let sh = self.wb.sheet(self.sheet_idx);
            let reg = sh.tables.iter()
                .find(|t| crate::grid::rect_contains_cell(t.range, (r1, c1)))
                .and_then(|t| t.filter_range())
                .unwrap_or_else(|| sheetcore::sort_filter::current_region(sh, r1, c1));
            format!("{}:{}", cell_name(reg.0, reg.1), cell_name(reg.2, reg.3))
        } else {
            format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
        };
        self.dialogs.data.adv_filter_dlg = Some(AdvFilterDlg {
            list_range: list,
            criteria_range: String::new(),
            copy_to: String::new(),
            in_place: true,
            unique_only: false,
            msg: String::new(),
        });
    }

    /// 高级筛选对话框（支持条件区域 AND/OR/通配符、原地筛选或复制到其他位置、选择不重复记录）
    pub(crate) fn adv_filter_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.data.adv_filter_dlg.clone() else {
            self.dialogs.data.adv_filter_job = None;
            return;
        };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let searching = self.dialogs.data.adv_filter_job.is_some();
        let mut open = true;
        let mut ok = false;
        ui_kit::window(
            ctx,
            tr("高级筛选", "Advanced Filter"),
            if en { 540.0_f32 } else { 484.0_f32 },
        )
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("方式", "Action"));
                    // The search runs with the options it was started with.
                    if searching { ui.disable(); }
                    ui.horizontal(|ui| {
                        ui.radio_value(
                            &mut d.in_place,
                            true,
                            tr("在原有区域显示筛选结果", "Filter the list, in-place"),
                        );
                        ui.radio_value(
                            &mut d.in_place,
                            false,
                            tr("将筛选结果复制到其他位置", "Copy to another location"),
                        );
                    });
                });
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("区域设置", "Ranges"));
                    if searching { ui.disable(); }
                    dlg_field(ui, tr("列表区域", "List Range"), |ui| {
                        let r = ui_kit::pick_input(
                            ui, &mut d.list_range, ui.available_width(),
                            tr("如 A1:D20（含表头）", "e.g. A1:D20 (with headers)"),
                            PickField::AdvancedList,
                        );
                        ui_kit::autofocus(ui, &r);
                    });
                    dlg_field(ui, tr("条件区域", "Criteria Range"), |ui| {
                        let _ = ui_kit::pick_input(
                            ui, &mut d.criteria_range, ui.available_width(),
                            tr("如 F1:G3，仅去重时可留空", "e.g. F1:G3, blank for unique records only"),
                            PickField::AdvancedCriteria,
                        );
                    });
                    if !d.in_place {
                        dlg_field(ui, tr("复制到", "Copy To"), |ui| {
                            let _ = ui_kit::pick_input(
                                ui, &mut d.copy_to, ui.available_width(),
                                tr("目标起点，如 I1", "Top-left cell, e.g. I1"),
                                PickField::AdvancedCopy,
                            );
                        });
                    }
                    ui.checkbox(&mut d.unique_only, tr("选择不重复的记录", "Unique records only"));
                    ui.label(
                        egui::RichText::new(tr(
                            "条件区域支持 >、>=、<、<=、<>、= 以及 * / ? 通配符；同行条件为「且」，多行条件为「或」。",
                            "Criteria support >, >=, <, <=, <>, =, and * / ? wildcards. Same-row conditions are AND; separate rows are OR.",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                });
                if !d.msg.is_empty() {
                    ui_kit::state_banner(ui, ui_kit::StateKind::Error, &d.msg, "");
                }
                if searching {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tr("正在筛选…", "Filtering…"));
                    });
                }
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("确定", "OK"),
                    !searching,
                    tr("取消", "Cancel"),
                );
                if ok_clicked && !searching {
                    ok = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });
        if !open {
            // Closing the dialog also stops the search.
            self.dialogs.data.adv_filter_job = None;
            self.dialogs.data.adv_filter_dlg = None;
            return;
        }
        let result = if ok {
            d.msg.clear();
            self.run_adv_filter_dlg(&d)
        } else {
            self.poll_adv_filter_job(&d)
        };
        match result {
            Some(Ok(msg)) => {
                self.status = msg;
                self.dialogs.data.adv_filter_dlg = None;
            }
            Some(Err(e)) => {
                d.msg = e;
                self.dialogs.data.adv_filter_dlg = Some(d);
            }
            None => self.dialogs.data.adv_filter_dlg = Some(d),
        }
        if self.dialogs.data.adv_filter_job.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
    }

    /// Carry out the dialog at once, or let a worker look through a long list first. `None`
    /// means the outcome comes from [`Self::poll_adv_filter_job`].
    pub(crate) fn run_adv_filter_dlg(&mut self, d: &AdvFilterDlg) -> Option<Result<String, String>> {
        if !self.finish_edit_for_selection_command() {
            return Some(Err(crate::i18n::pick("请先完成单元格输入", "Finish the cell edit first.").into()));
        }
        let sheet = self.sheet_idx;
        let blank = d.criteria_range.trim().is_empty();
        let crit = Self::parse_rect(&d.criteria_range);
        let heavy_criteria = crit.is_some_and(|(top, left, bottom, right)| {
            bottom.saturating_sub(top).saturating_mul(right.saturating_sub(left) + 1)
                > ADV_FILTER_ASYNC_ROWS
        });
        let rects = Self::parse_rect(&d.list_range).filter(|&(r1, _, r2, _)| {
            let last = self.wb.sheet(sheet).used_bounds().map_or(0, |b| b.2);
            heavy_criteria || r2.min(last).saturating_sub(r1) > ADV_FILTER_ASYNC_ROWS
        });
        let Some(list) = rects.filter(|_| blank || crit.is_some()) else {
            return Some(self.apply_adv_filter_dlg(d));
        };
        self.start_adv_filter_job(sheet, list, crit.filter(|_| !blank), d.unique_only);
        None
    }

    fn start_adv_filter_job(&mut self, sheet: usize, list: ListRect, crit: Option<ListRect>, unique_only: bool) {
        let Some(gate) = crate::bg_gate::CoordGate::sheet(self.doc_uid, &self.wb, sheet) else { return };
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let before = self.wb.sheet(sheet).reorder_snapshot();
        let (source, stop) = (before.reorder_snapshot(), cancelled.clone());
        crate::bg_gate::spawn_named("cellan-advanced-filter", move || {
            let found = sheetcore::sort_filter::find_advanced_filter_matches(&source, list, crit, unique_only, &stop);
            if let Some(found) = found.transpose() {
                let _ = tx.send(found);
            }
        });
        self.dialogs.data.adv_filter_job =
            Some(AdvFilterJob { gate, before, list, crit, unique_only, cancelled, rx });
    }

    /// Apply the matches once they are there, provided the list has not changed since.
    pub(crate) fn poll_adv_filter_job(&mut self, d: &AdvFilterDlg) -> Option<Result<String, String>> {
        let found = match self.dialogs.data.adv_filter_job.as_ref()?.rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err(crate::i18n::pick("筛选未完成，请重试", "The filter did not finish. Try again").to_owned())
            }
            Ok(found) => found,
        };
        let job = self.dialogs.data.adv_filter_job.take()?;
        if job.gate.matches_sheet(self.doc_uid, &self.wb) != Some(self.sheet_idx) {
            return Some(Err(crate::i18n::pick(
                "工作表已切换或结构已变更，请重新筛选",
                "The sheet was switched or its layout changed. Please filter again",
            ).into()));
        }
        let live = self.wb.sheet(self.sheet_idx);
        if live.cell_version() != job.before.cell_version() || live.merges != job.before.merges {
            self.start_adv_filter_job(self.sheet_idx, job.list, job.crit, job.unique_only);
            return None;
        }
        Some(found.and_then(|matches| self.apply_adv_filter(d, Some(matches))))
    }

    pub(crate) fn apply_adv_filter_dlg(&mut self, d: &AdvFilterDlg) -> Result<String, String> {
        self.apply_adv_filter(d, None)
    }

    /// `found` holds the matches when a worker has already looked them up on this same sheet.
    fn apply_adv_filter(
        &mut self,
        d: &AdvFilterDlg,
        found: Option<sheetcore::sort_filter::AdvancedFilterMatches>,
    ) -> Result<String, String> {
        if (found.is_some() && self.editing.is_some()) || !self.finish_edit_for_selection_command() {
            return Err(crate::i18n::pick("请先完成单元格输入", "Finish the cell edit first.").into());
        }
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let list_rect = Self::parse_rect(&d.list_range).ok_or_else(|| {
            if en {
                format!("Invalid list range \"{}\"", d.list_range)
            } else {
                format!("列表区域「{}」格式无效", d.list_range)
            }
        })?;
        let crit_rect = if d.criteria_range.trim().is_empty() {
            None
        } else {
            Some(Self::parse_rect(&d.criteria_range).ok_or_else(|| {
                if en {
                    format!("Invalid criteria range \"{}\"", d.criteria_range)
                } else {
                    format!("条件区域「{}」格式无效", d.criteria_range)
                }
            })?)
        };
        let copy_to = if d.in_place {
            None
        } else {
            Some(Self::parse_addr(d.copy_to.trim()).ok_or_else(|| {
                if en {
                    format!("Invalid Copy To cell \"{}\", e.g. I1", d.copy_to)
                } else {
                    format!("目标位置「{}」无效（示例：I1）", d.copy_to)
                }
            })?)
        };
        let si = self.sheet_idx;
        if let Some((dr, dc)) = copy_to {
            let label = tr("高级筛选", "Advanced Filter");
            // Evaluate matches read-only FIRST so preflight & undo cover ONLY the actual
            // `(matched_rows.len() + 1) × w` output rect instead of the full input range.
            let plan = match found {
                Some(found) => sheetcore::sort_filter::plan_advanced_filter_copy_of(found, list_rect, (dr, dc)),
                None => sheetcore::sort_filter::plan_advanced_filter_copy(
                    self.wb.sheet(si),
                    list_rect,
                    crit_rect,
                    (dr, dc),
                    d.unique_only,
                ),
            }?;
            let (cr1, cc1, cr2, cc2) = plan.output_rect;
            let out_area = u64::from(cr2 - cr1 + 1) * u64::from(cc2 - cc1 + 1);
            let in_room = self.net.is_some() || self.doc.collab.room_lost;
            if in_room && out_area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
                return Err(tr(
                    "高级筛选输出结果过大（协作模式单次最多支持 50 万个单元格）",
                    "Advanced Filter output is too large (max 500,000 cells in collaboration)",
                )
                .into());
            }
            const MAX_OFFLINE_ADV_FILTER_COPY_CELLS: u64 = 2_000_000;
            if out_area > MAX_OFFLINE_ADV_FILTER_COPY_CELLS {
                return Err(tr(
                    "高级筛选输出结果过大（单次最多复制 200 万个单元格），请增加筛选条件缩小结果",
                    "Advanced Filter output exceeds 2,000,000 cells; narrow the criteria first",
                )
                .into());
            }
            if self.rect_overlaps_any_pivot(si, plan.output_rect) {
                self.status = format!("不能修改数据透视表结果，不能{label}");
                return Err(self.status.clone());
            }
            if !self
                .wb
                .sheet(si)
                .merges
                .overlapping_rect(cr1, cc1, cr2, cc2)
                .is_empty()
            {
                self.status = tr(
                    "高级筛选复制目标区域包含合并单元格，请选择其他目标位置",
                    "Advanced Filter destination overlaps merged cells; choose another location",
                )
                .into();
                return Err(self.status.clone());
            }
            if self.wb.sheet(si).hidden_rows.intersects_range(cr1, cr2) {
                self.status = tr(
                    "高级筛选复制目标区域包含筛选隐藏行，请先清除筛选或选择其他目标位置",
                    "Advanced Filter destination overlaps filter-hidden rows; clear filter or choose another location",
                )
                .into();
                return Err(self.status.clone());
            }
            let (intent, any_style_change, clears_rich) =
                sheetcore::sort_filter::build_advanced_filter_copy_intent(
                    self.wb.sheet(si),
                    si,
                    &plan,
                );
            let mut req = crate::tx_exec::AccessRequirements::for_sheet(si)
                .with_content_rect(plan.output_rect);
            if any_style_change {
                req = req.with_format_rect(plan.output_rect);
            }
            if clears_rich {
                req = req.with_format_cells();
            }
            let tx_label = tr(
                "高级筛选（复制到新位置）",
                "Advanced Filter (Copy to Location)",
            );
            match self.execute_sheet_paste_edit(intent, &req, tx_label, (si, dr, dc)) {
                Ok(
                    crate::tx_exec::ValuesBatchOutcome::Committed(_)
                    | crate::tx_exec::ValuesBatchOutcome::NoOp,
                ) => Ok(if en {
                    format!(
                        "Advanced Filter: matched {} / {} records, copied to {}",
                        plan.matched_rows.len(),
                        plan.total,
                        cell_name(dr, dc)
                    )
                } else {
                    format!(
                        "高级筛选完成：匹配 {} / {} 条记录，已复制到 {}",
                        plan.matched_rows.len(),
                        plan.total,
                        cell_name(dr, dc)
                    )
                }),
                Ok(crate::tx_exec::ValuesBatchOutcome::QueuedInRoom) => Ok(if en {
                    format!(
                        "Advanced Filter: matched {} / {} records, submitted copy to {}",
                        plan.matched_rows.len(),
                        plan.total,
                        cell_name(dr, dc)
                    )
                } else {
                    format!(
                        "高级筛选完成：匹配 {} / {} 条记录，已提交复制到 {}",
                        plan.matched_rows.len(),
                        plan.total,
                        cell_name(dr, dc)
                    )
                }),
                Err(
                    sheetcore::tx::TxError::WriteBlocked | sheetcore::tx::TxError::CollabRejected,
                ) => Err(self.status.clone()),
                Err(e) => Err(e.message().to_owned()),
            }
        } else {
            if self.prot_denied(
                sheetcore::protection::ProtOp::AutoFilter,
                tr("使用自动筛选", "Use AutoFilter"),
            ) {
                return Err(self.status.clone());
            }
            if self.sheet_filter_sync_unavailable() {
                return Err(self.status.clone());
            }
            let anchor = crate::structural_ops::capture_filter_viewport_anchor(self, Some(list_rect));
            let before_filter = self.wb.sheet(si).ordinary_filter().cloned();
            let before_hidden = self.wb.sheet(si).hidden_rows.clone();
            let before_filter_dirty = self.wb.sheet(si).filter_dirty;
            let before_adv = self.wb.sheet(si).in_place_advanced_filter;
            let (rep, vis_changed) = match &found {
                Some(found) => self.wb.apply_advanced_filter_matches(si, list_rect, found),
                None => self.wb.run_in_place_advanced_filter(si, list_rect, crit_rect, d.unique_only),
            }?;
            if !crate::structural_ops::record_sheet_filter_undo_with_adv(
                self,
                tr("高级筛选", "Advanced Filter"),
                before_filter,
                before_hidden,
                before_filter_dirty,
                true,
                before_adv,
            ) {
                return Err(self.status.clone());
            }
            if vis_changed || !self.wb.sheet(si).hidden_rows.is_empty() {
                crate::structural_ops::position_viewport_after_filter_apply(self, anchor, list_rect);
            }
            Ok(if en {
                format!(
                    "Advanced Filter: found {} / {} records",
                    rep.matched, rep.total
                )
            } else {
                format!(
                    "高级筛选完成：已筛选，找到 {} / {} 条记录",
                    rep.matched, rep.total
                )
            })
        }
    }

    pub(crate) fn sort_filter_range(&mut self, range: (u32, u32, u32, u32), col: u32, asc: bool) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let (r1, c1, r2, c2) = range;
        let sh = self.wb.sheet(self.sheet_idx);
        // 对表格排序时，紧邻的其他表格不属于排序区域。普通区域也不能扩展到表格中。
        let is_table = sh.tables.iter().any(|t| t.filter_range() == Some(range));
        if !is_table
            && let Some(expanded_rect) = self.sort_expand_candidate(range, (r1, col))
            && !sh.tables.iter().any(|t| {
                let (a, b, c, d) = t.range;
                a <= expanded_rect.2 && c >= expanded_rect.0 && b <= expanded_rect.3 && d >= expanded_rect.1
            })
        {
            self.dialogs.data.sort_warn_dlg = Some(crate::SortWarnDlg {
                owner: (self.doc_uid, sh.identity),
                current_rect: range,
                expanded_rect,
                action: crate::SortWarnAction::FilterDrop { header_row: r1, col, asc },
                expand: true,
            });
        } else if r2 > r1 {
            self.sort_region_data_only((r1 + 1, c1, r2, c2), col, asc);
        }
    }

    /// 表头筛选下拉（照 Excel 那个面板做：排序 / 清除 / 文本筛选 / 搜索框 / 值列表 / 确定取消）
    pub(crate) fn filter_dialog(&mut self, ctx: &egui::Context) {
        let Some(st) = self.dialogs.data.filter_popup.take() else {
            return;
        };
        self.filter_dialog_inner(ctx, st);
        // 筛选面板关闭时立刻释放搜索框/弹窗控件焦点与文本输入态，
        // 避免下一帧 Ctrl+Shift+方向键被悬空焦点吞掉或被 egui 方向键导航反弹到上方功能区控件。
        if self.dialogs.data.filter_popup.is_none() {
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
            ctx.memory_mut(|m| m.stop_text_input());
            self.editor.idle_ime_composing = false;
        }
    }

    fn filter_dialog_inner(&mut self, ctx: &egui::Context, mut st: crate::FilterPopup) {
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let bounds = ctx.screen_rect().shrink(4.0);
        let pal = theme::palette();
        let max_w = (bounds.width() - 2.0).max(1.0);
        let min_w = (if en { 280.0_f32 } else { 240.0 }).min(max_w);
        let default_w = if en { 300.0_f32 } else { 280.0_f32 };
        let raw_w = if st.list.popup_width > 0.0 {
            st.list.popup_width
        } else {
            default_w
        };
        let width = raw_w.clamp(min_w, max_w.min(640.0).max(min_w));
        let sub_width = (if en { 204.0_f32 } else { 156.0_f32 }).min(bounds.width());
        let parent_right = (st.anchor.x.max(bounds.left()) + width + 2.0).min(bounds.right());
        let opens_right = parent_right + 2.0 + sub_width <= bounds.right();
        let col = st.col;
        let range = st.source.3;
        if !st.refresh_source_in_workbook(&self.wb, self.sheet_idx, self.doc_gen) {
            return;
        }
        let effective_range = st.effective_range;
        let sh = self.wb.sheet(self.sheet_idx);
        let Some(filter) = sh.filter_for_range(range) else { return };
        let h = self.wb.display_cell(self.sheet_idx, range.0, col);
        let col_name = if h.is_empty() { cell_name(range.0, col) } else { h };
        let has_crit = filter.criteria.contains_key(&col);
        let has_allows = filter.allows.contains_key(&col);
        let has_date_grp = filter.date_groups.contains_key(&col);
        let cur_colors = filter.col_colors(col);
        let has_color_flt = !cur_colors.is_empty();
        let has_top_flt = filter.top_filters.contains_key(&col);
        let has_dyn_flt = filter.dynamic_filters.contains_key(&col);
        // 先刷新数据源，再接收同一批次的日期层级和颜色，避免使用过期的筛选条件。
        if let Some(rx) = st.meta_loading.take() {
            match rx.try_recv() {
                Ok(meta) => {
                    st.set_filter_meta(filter, meta);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    st.meta_loading = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
        }
        if st.meta.is_none() && st.loading.is_none() && st.meta_loading.is_none() {
            let mut effective_filter = filter.clone();
            effective_filter.range = effective_range;
            let other_hidden = sheetcore::sort_filter::other_active_filter_hidden_in_workbook(
                &self.wb,
                self.sheet_idx,
                &effective_filter,
                col,
            );
            let effective_hidden = sheetcore::sort_filter::merge_hidden_with_user_hidden(
                other_hidden,
                &sh.hidden_rows_user,
                effective_range.0.saturating_add(1),
                effective_range.2,
            );
            let meta =
                sheetcore::sort_filter::collect_column_dates_and_colors_with_hidden_in_workbook(
                    &self.wb,
                    self.sheet_idx,
                    effective_range,
                    col,
                    effective_hidden.as_ref(),
                );
            st.set_filter_meta(filter, meta);
        }
        if let Some(rx) = &st.loading {
            match rx.try_recv() {
                Ok(mut list) => {
                    list.preserve_ui_state(&st.list);
                    st.list = list;
                    st.loading = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.status = tr(
                        "筛选值读取失败，请重新打开筛选",
                        "Failed to load filter values; please reopen the filter",
                    )
                    .into();
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    let panel = egui::Area::new(egui::Id::new("filter_dd"))
                        .fixed_pos(st.anchor).constrain_to(bounds).order(egui::Order::Foreground).show(ctx, |ui| {
                            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                                ui.set_width((width - 12.0).max(1.0));
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(tr("正在读取筛选值…", "Loading filter values…"));
                                });
                            });
                        });
                    if !ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !panel.response.clicked_elsewhere() {
                        if st.crit_dlg.is_none() && st.top_dlg.is_none() {
                            st.focus_search = true;
                        }
                        self.dialogs.data.filter_popup = Some(st);
                        ctx.request_repaint_after(std::time::Duration::from_millis(16));
                    } else if panel.response.clicked_elsewhere() {
                        let pass = ctx.cumulative_pass_nr();
                        ctx.data_mut(|d| {
                            d.insert_temp(
                                egui::Id::new(crate::grid::FILTER_POPUP_DISMISSED_CLICK_KEY),
                                (pass, range, col),
                            );
                        });
                    }
                    return;
                }
            }
        }
        let numeric = st.list.numeric;

        let mut apply = false;
        let mut cancel = false;
        let mut is_resizing = false;
        let mut sort_req: Option<bool> = None;
        let mut clear_req = false;
        let mut crit_req: Option<Option<sheetcore::sort_filter::Criterion>> = None;
        let mut color_req: Option<Vec<sheetcore::sort_filter::ColorFilter>> = None;
        let mut top_req: Option<sheetcore::sort_filter::TopFilter> = None;
        let mut dyn_req: Option<sheetcore::sort_filter::DynamicFilter> = None;
        let mut open_crit: Option<sheetcore::sort_filter::CmpOp> = None;
        let mut open_top = false;
        let mut only_item_idx: Option<usize> = None;
        let mut date_only_req: Option<(std::collections::HashSet<(i32, u32, u32)>, bool)> = None;
        let has_dates = st.meta.as_ref().is_some_and(|m| !m.dates.is_empty());
        let date_has_blanks = st.meta.as_ref().is_some_and(|m| m.has_blanks);
        let has_colors = has_color_flt
            || st.meta.as_ref().is_some_and(|m| {
                m.fill_colors.len() > 1
                    || m.font_colors.len() > 1
                    || m.fill_colors.iter().any(|c| c.is_some())
                    || m.font_colors.iter().any(|&c| c != [0, 0, 0])
            });

        let menu_row = |ui: &mut egui::Ui, label: &str, enabled: bool, icon: Option<Icon>, arrow: Option<egui::Direction>, active: bool| {
            let sense = if enabled { egui::Sense::click() } else { egui::Sense::hover() };
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 25.0), sense);
            let fg = if enabled { pal.text } else { pal.text_muted };
            if enabled && (resp.hovered() || active || resp.is_pointer_button_down_on()) {
                let bg = if resp.is_pointer_button_down_on() { pal.pressed } else { pal.hover };
                ui.painter().rect_filled(rect.shrink2(egui::vec2(3.0, 1.0)), 4.0, bg);
            }
            let start = if let Some(icon) = icon {
                let ic = Rect::from_center_size(egui::pos2(rect.left() + 16.0, rect.center().y), egui::vec2(15.0, 15.0));
                ui_icons::draw_mono(ui.painter(), ic, icon, if enabled { pal.text_weak } else { fg });
                rect.left() + 31.0
            } else {
                rect.left() + 10.0
            };
            let right = rect.right() - if arrow.is_some() { 24.0 } else { 8.0 };
            let text: egui::WidgetText = egui::RichText::new(label).size(12.0).color(fg).into();
            let galley = text.into_galley(ui, Some(egui::TextWrapMode::Truncate), (right - start).max(1.0), egui::TextStyle::Button);
            let clipped = galley.elided;
            ui.painter().galley(egui::pos2(start, rect.center().y - galley.size().y / 2.0), galley, fg);
            if let Some(direction) = arrow {
                let c = egui::pos2(rect.right() - 13.0, rect.center().y);
                if direction == egui::Direction::TopDown {
                    ui_kit::caret(ui, c, pal.text_weak);
                } else if direction == egui::Direction::RightToLeft {
                    ui.painter().add(egui::Shape::line(vec![
                        c + Vec2::new(1.5, -2.5), c + Vec2::new(-1.5, 0.0), c + Vec2::new(1.5, 2.5),
                    ], Stroke::new(1.0_f32, pal.text_weak)));
                } else {
                    ui_kit::caret_right(ui, c, pal.text_weak);
                }
            }
            ui_kit::a11y_name(&resp, label, enabled, None);
            let _ = ui.ctx().accesskit_node_builder(resp.id, |node| {
                node.set_role(egui::accesskit::Role::MenuItem);
                if arrow.is_some() { node.set_expanded(active); }
            });
            ui_kit::focus_ring(ui, &resp, rect.shrink(2.0), 4.0);
            if resp.gained_focus() { resp.scroll_to_me(None); }
            if clipped { resp.on_hover_text(label) } else { resp }
        };
        let area = egui::Area::new(egui::Id::new("filter_dd"))
            .fixed_pos(st.anchor)
            .constrain_to(bounds)
            .order(egui::Order::Foreground);
        let resp = area.show(ctx, |ui| {
            ui_kit::popup_frame(ui.style())
                .inner_margin(egui::Margin::ZERO)
                .show(ui, |ui| {
                    ui.set_width(width);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let filter_controls_widgets = ui.visuals().widgets.clone();
                    ui.scope(|ui| {
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical().id_salt("filter_controls")
                        .min_scrolled_height(0.0).max_height((bounds.height() - 50.0).max(1.0))
                        .auto_shrink([false, true]).show(ui, |ui| {
                    ui.visuals_mut().widgets = filter_controls_widgets;
                    let sep_row = |ui: &mut egui::Ui| {
                        let (r, _) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), 7.0),
                            egui::Sense::hover(),
                        );
                        ui.painter().rect_filled(
                            egui::Rect::from_center_size(
                                r.center(),
                                egui::vec2(r.width() - 8.0, 1.0),
                            ),
                            0.0,
                            pal.card_border,
                        );
                    };
                    let sort_asc_lbl = if en {
                        if has_dates && st.date_mode {
                            "Sort Oldest to Newest"
                        } else if numeric {
                            "Sort Smallest to Largest"
                        } else {
                            "Sort A to Z"
                        }
                    } else {
                        "升序"
                    };
                    let sort_desc_lbl = if en {
                        if has_dates && st.date_mode {
                            "Sort Newest to Oldest"
                        } else if numeric {
                            "Sort Largest to Smallest"
                        } else {
                            "Sort Z to A"
                        }
                    } else {
                        "降序"
                    };
                    if menu_row(ui, sort_asc_lbl, true, Some(Icon::SortAsc), None, false).clicked() {
                        sort_req = Some(true);
                    }
                    if menu_row(ui, sort_desc_lbl, true, Some(Icon::SortDesc), None, false).clicked() {
                        sort_req = Some(false);
                    }
                    sep_row(ui);
                    let clear_col_lbl = if en {
                        format!("Clear Filter From \"{col_name}\"")
                    } else {
                        format!("从“{col_name}”中清除筛选器")
                    };
                    if menu_row(
                        ui,
                        &clear_col_lbl,
                        has_crit || has_allows || has_date_grp || has_color_flt || has_top_flt || has_dyn_flt,
                        Some(Icon::Eraser), None, false,
                    ).clicked() {
                        clear_req = true;
                    }
                    // 按颜色筛选（支持多色叠加 OR 筛选；单点即生效，再次点击同一色块取消）
                    if has_colors {
                        let color_label = if cur_colors.is_empty() {
                            tr("按颜色筛选", "Filter by Color").to_string()
                        } else if en {
                            format!("Filter by Color ({} selected)", cur_colors.len())
                        } else {
                            format!("按颜色筛选 (已选 {} 种)", cur_colors.len())
                        };
                        if menu_row(
                            ui,
                            &color_label, true, Some(Icon::Fill),
                            Some(if st.color_open { egui::Direction::TopDown } else { egui::Direction::LeftToRight }), st.color_open,
                        ).clicked() {
                            st.color_open = !st.color_open;
                        }
                        if st.color_open {
                            if let Some(meta) = st.meta.as_ref() {
                                let paint_check = |painter: &egui::Painter, sw: egui::Rect, bg_rgb: [u8; 3]| {
                                    let luma = 0.299 * f32::from(bg_rgb[0])
                                        + 0.587 * f32::from(bg_rgb[1])
                                        + 0.114 * f32::from(bg_rgb[2]);
                                    let fg = if luma < 140.0 {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_rgb(20, 20, 20)
                                    };
                                    let st_ck = Stroke::new(1.8_f32, fg);
                                    let p1 = egui::pos2(sw.left() + 5.0, sw.center().y + 0.5);
                                    let p2 = egui::pos2(sw.left() + 8.5, sw.bottom() - 4.5);
                                    let p3 = egui::pos2(sw.right() - 4.5, sw.top() + 4.5);
                                    painter.line_segment([p1, p2], st_ck);
                                    painter.line_segment([p2, p3], st_ck);
                                };
                                let toggle_color = |cf: sheetcore::sort_filter::ColorFilter| -> Vec<sheetcore::sort_filter::ColorFilter> {
                                    let mut next = cur_colors.clone();
                                    if let Some(pos) = next.iter().position(|x| *x == cf) {
                                        next.remove(pos);
                                    } else {
                                        next.push(cf);
                                    }
                                    next
                                };
                                ui.horizontal_wrapped(|ui| {
                                    ui.add_space(10.0);
                                    let show_fills = meta.fill_colors.len() > 1
                                        || meta.fill_colors.iter().any(|c| c.is_some())
                                        || cur_colors.iter().any(|c| {
                                            matches!(c, sheetcore::sort_filter::ColorFilter::Fill(_))
                                        });
                                    if show_fills {
                                        let mut fill_items: Vec<(Option<[u8; 3]>, u32)> = meta
                                            .fill_colors
                                            .iter()
                                            .enumerate()
                                            .map(|(idx, &fill)| {
                                                (
                                                    fill,
                                                    meta.fill_color_counts
                                                        .get(idx)
                                                        .copied()
                                                        .unwrap_or(0),
                                                )
                                            })
                                            .collect();
                                        for cf in &cur_colors {
                                            if let sheetcore::sort_filter::ColorFilter::Fill(fill) = *cf
                                                && !fill_items.iter().any(|(f, _)| *f == fill)
                                            {
                                                fill_items.push((fill, 0));
                                            }
                                        }
                                        for (fill, cnt) in fill_items {
                                            let cf = sheetcore::sort_filter::ColorFilter::Fill(fill);
                                            let active = cur_colors.contains(&cf);
                                            let (sw, sw_resp) = ui.allocate_exact_size(
                                                egui::vec2(22.0, 20.0),
                                                egui::Sense::click(),
                                            );
                                            let bg = fill
                                                .map(|[r, g, b]| Color32::from_rgb(r, g, b))
                                                .unwrap_or(pal.grid_bg);
                                            let bg_rgb = [bg.r(), bg.g(), bg.b()];
                                            ui.painter().rect_filled(sw, 3.0, bg);
                                            if fill.is_none() {
                                                ui.painter().line_segment(
                                                    [sw.left_bottom(), sw.right_top()],
                                                    Stroke::new(1.0_f32, pal.err_fg),
                                                );
                                            }
                                            if active {
                                                paint_check(ui.painter(), sw, bg_rgb);
                                            }
                                            ui.painter().rect_stroke(
                                                sw,
                                                3.0,
                                                Stroke::new(
                                                    if active { 2.0_f32 } else { 1.0_f32 },
                                                    if active { pal.accent } else { pal.text_muted },
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                            let cnt_suffix = (cnt > 0)
                                                .then(|| {
                                                    if en {
                                                        format!(" ({})", ui_kit::format_count(u64::from(cnt)))
                                                    } else {
                                                        format!("（共 {} 个）", ui_kit::format_count(u64::from(cnt)))
                                                    }
                                                })
                                                .unwrap_or_default();
                                            let tip = if en {
                                                match (fill, active) {
                                                    (Some([r, g, b]), true) => format!("Remove fill color #{r:02X}{g:02X}{b:02X}{cnt_suffix} (multi-select)"),
                                                    (Some([r, g, b]), false) => format!("Filter by fill color #{r:02X}{g:02X}{b:02X}{cnt_suffix} (multi-select)"),
                                                    (None, true) => format!("Remove No Fill filter{cnt_suffix} (multi-select)"),
                                                    (None, false) => format!("Filter by No Fill{cnt_suffix} (multi-select)"),
                                                }
                                            } else {
                                                match (fill, active) {
                                                    (Some([r, g, b]), true) => format!("取消填充色 #{r:02X}{g:02X}{b:02X}{cnt_suffix}（支持多选）"),
                                                    (Some([r, g, b]), false) => format!("按填充色 #{r:02X}{g:02X}{b:02X} 筛选{cnt_suffix}（可叠加多选）"),
                                                    (None, true) => format!("取消无填充筛选{cnt_suffix}（支持多选）"),
                                                    (None, false) => format!("按无填充筛选{cnt_suffix}（可叠加多选）"),
                                                }
                                            };
                                            ui_kit::a11y_name(&sw_resp, &tip, true, Some(active));
                                            if sw_resp.on_hover_text(tip).clicked() {
                                                color_req = Some(toggle_color(cf));
                                            }
                                        }
                                    }
                                    let show_fonts = meta.font_colors.len() > 1
                                        || meta.font_colors.iter().any(|&c| c != [0, 0, 0])
                                        || cur_colors.iter().any(|c| {
                                            matches!(c, sheetcore::sort_filter::ColorFilter::Font(_))
                                        });
                                    if show_fonts {
                                        let mut font_items: Vec<([u8; 3], u32)> = meta
                                            .font_colors
                                            .iter()
                                            .enumerate()
                                            .map(|(idx, &fc)| {
                                                (
                                                    fc,
                                                    meta.font_color_counts
                                                        .get(idx)
                                                        .copied()
                                                        .unwrap_or(0),
                                                )
                                            })
                                            .collect();
                                        for cf in &cur_colors {
                                            if let sheetcore::sort_filter::ColorFilter::Font(fc) = *cf
                                                && !font_items.iter().any(|(c, _)| *c == fc)
                                            {
                                                font_items.push((fc, 0));
                                            }
                                        }
                                        for (fc, cnt) in font_items {
                                            let cf = sheetcore::sort_filter::ColorFilter::Font(fc);
                                            let active = cur_colors.contains(&cf);
                                            let (sw, sw_resp) = ui.allocate_exact_size(
                                                egui::vec2(22.0, 20.0),
                                                egui::Sense::click(),
                                            );
                                            let fc_luma = 0.299 * f32::from(fc[0])
                                                + 0.587 * f32::from(fc[1])
                                                + 0.114 * f32::from(fc[2]);
                                            let swatch_bg = if fc_luma > 185.0 {
                                                if pal.theme.is_dark() { pal.page_bg } else { pal.text }
                                            } else if pal.theme.is_dark() && fc_luma < 75.0 {
                                                pal.text
                                            } else {
                                                pal.card_bg
                                            };
                                            ui.painter().rect_filled(sw, 3.0, swatch_bg);
                                            ui.painter().text(
                                                sw.center(),
                                                Align2::CENTER_CENTER,
                                                "A",
                                                FontId::proportional(11.0),
                                                Color32::from_rgb(fc[0], fc[1], fc[2]),
                                            );
                                            if active {
                                                let badge = egui::Rect::from_min_max(
                                                    egui::pos2(sw.right() - 8.0, sw.top() + 1.0),
                                                    egui::pos2(sw.right() - 1.0, sw.top() + 8.0),
                                                );
                                                ui.painter().rect_filled(badge, 2.0, pal.accent);
                                                let st_ck = Stroke::new(1.2_f32, pal.on_accent());
                                                ui.painter().line_segment(
                                                    [
                                                        egui::pos2(badge.left() + 1.5, badge.center().y),
                                                        egui::pos2(badge.center().x, badge.bottom() - 1.5),
                                                    ],
                                                    st_ck,
                                                );
                                                ui.painter().line_segment(
                                                    [
                                                        egui::pos2(badge.center().x, badge.bottom() - 1.5),
                                                        egui::pos2(badge.right() - 1.2, badge.top() + 1.8),
                                                    ],
                                                    st_ck,
                                                );
                                            }
                                            ui.painter().rect_stroke(
                                                sw,
                                                3.0,
                                                Stroke::new(
                                                    if active { 2.0_f32 } else { 1.0_f32 },
                                                    if active { pal.accent } else { pal.text_muted },
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                            let cnt_suffix = (cnt > 0)
                                                .then(|| {
                                                    if en {
                                                        format!(" ({})", ui_kit::format_count(u64::from(cnt)))
                                                    } else {
                                                        format!("（共 {} 个）", ui_kit::format_count(u64::from(cnt)))
                                                    }
                                                })
                                                .unwrap_or_default();
                                            let tip = if en {
                                                if active {
                                                    format!("Remove font color #{:02X}{:02X}{:02X}{cnt_suffix} (multi-select)", fc[0], fc[1], fc[2])
                                                } else {
                                                    format!("Filter by font color #{:02X}{:02X}{:02X}{cnt_suffix} (multi-select)", fc[0], fc[1], fc[2])
                                                }
                                            } else if active {
                                                format!("取消字体色 #{:02X}{:02X}{:02X}{cnt_suffix}（支持多选）", fc[0], fc[1], fc[2])
                                            } else {
                                                format!("按字体色 #{:02X}{:02X}{:02X} 筛选{cnt_suffix}（可叠加多选）", fc[0], fc[1], fc[2])
                                            };
                                            ui_kit::a11y_name(&sw_resp, &tip, true, Some(active));
                                            if sw_resp.on_hover_text(tip).clicked() {
                                                color_req = Some(toggle_color(cf));
                                            }
                                        }
                                    }
                                    if !cur_colors.is_empty()
                                        && ui_kit::compact_button(ui, tr("清除", "Clear")).clicked()
                                    {
                                        color_req = Some(Vec::new());
                                    }
                                });
                                ui.add_space(4.0);
                            }
                        }
                    }
                    // 文本筛选 / 数字筛选：点开是二级面板
                    let condition_label = if has_dates && st.date_mode {
                        tr("日期筛选", "Date Filters")
                    } else if numeric {
                        tr("数字筛选", "Number Filters")
                    } else {
                        tr("文本筛选", "Text Filters")
                    };
                    let condition = menu_row(ui, condition_label, true, Some(Icon::Filter),
                        Some(if opens_right { egui::Direction::LeftToRight } else { egui::Direction::RightToLeft }), st.ops_open);
                    st.ops_anchor = condition.rect.right_top();
                    if condition.clicked() {
                        st.ops_open = !st.ops_open;
                    }
                    sep_row(ui);

                    // 日期列支持在「按日期层级(年/月/日)」与「按原始值」之间一键切换
                    if has_dates {
                        ui.horizontal(|ui| {
                            ui.add_space(6.0);
                            ui.visuals_mut().selection.bg_fill = pal.accent_tint;
                            ui.visuals_mut().selection.stroke.color = pal.text;
                            for (mode, label) in [
                                (true, tr("按年/月日期", "By Date Hierarchy")),
                                (false, tr("按原始值", "By Raw Values")),
                            ] {
                                let selected = mode == st.date_mode;
                                let button = ui_kit::selectable_item(ui, selected, egui::RichText::new(label)
                                    .color(if selected { pal.text } else { pal.text_weak }));
                                ui_kit::a11y_role(&button, label, egui::accesskit::Role::RadioButton, Some(selected));
                                ui_kit::focus_ring(ui, &button, button.rect, 4.0);
                                if button.clicked() { st.date_mode = mode; }
                            }
                        });
                    }

                    // 搜索框（Excel：细边框、灰色占位「搜索」，回车直接应用）
                    ui.add_space(6.0);
                    let w = ui.available_width() - 12.0;
                    ui.horizontal(|ui| {
                        ui.add_space(6.0);
                        let field = ui.allocate_ui_with_layout(egui::vec2(w, 34.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui_kit::text_input(ui, &mut st.search, tr("搜索", "Search"))
                        });
                        let te = field.inner;
                        let search_a11y = tr("搜索筛选值", "Search filter values");
                        let _ = te.ctx.accesskit_node_builder(te.id, |node| node.set_label(search_a11y));
                        if (te.lost_focus() || te.has_focus())
                            && st.crit_dlg.is_none()
                            && st.top_dlg.is_none()
                            && ui.ctx().input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
                        {
                            apply = true;
                        }
                        if std::env::var("SC_FILTER_Q").is_ok() {
                            eprintln!("[fdd] search={:?} te=({:.0},{:.0},{:.0},{:.0}) clip={:?}",
                                st.search, te.rect.min.x, te.rect.min.y, te.rect.width(),
                                te.rect.height(), ui.clip_rect());
                        }
                        if std::env::var("SC_FILTER_Q").is_ok() && !st.search.is_empty() {
                            // 无界面验收时不要抢焦点，免得截图里没有光标
                            st.focus_search = false;
                        } else if st.focus_search {
                            te.request_focus();
                            st.focus_search = false;
                        }
                    });
                    ui.add_space(6.0);

                    // 值列表（带边框，Excel 里是一个列表框，支持拖拽右下/下边调整高度）
                    let default_list_h = (bounds.height() - 265.0).clamp(64.0, 180.0);
                    let max_list_h = (bounds.height() - 180.0).clamp(64.0, 480.0);
                    let list_h = st
                        .list
                        .popup_list_height
                        .unwrap_or(default_list_h)
                        .clamp(64.0, max_list_h);
                    let mut list_rect = None;
                    ui.horizontal(|ui| {
                        ui.add_space(6.0);
                        let (r, _) =
                            ui.allocate_exact_size(egui::vec2(w, list_h), egui::Sense::hover());
                        list_rect = Some(r);
                    });
                    if let Some(r) = list_rect {
                        ui.painter().rect_stroke(
                            r,
                            0.0,
                            egui::Stroke::new(1.0_f32, pal.card_border),
                            egui::StrokeKind::Inside,
                        );
                        let mut child = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(r.shrink(1.0))
                                .layout(egui::Layout::top_down(egui::Align::LEFT)),
                        );
                        child.set_clip_rect(r.shrink(1.0).intersect(ui.clip_rect()));
                        if st.date_mode && has_dates {
                            let query_owned: String;
                            let query: &str = {
                                let trimmed = st.search.trim();
                                if trimmed.is_empty() {
                                    ""
                                } else if trimmed.is_ascii()
                                    && !trimmed.bytes().any(|b| b.is_ascii_uppercase())
                                {
                                    trimmed
                                } else {
                                    query_owned = trimmed.to_lowercase();
                                    &query_owned
                                }
                            };
                            let searching = !query.is_empty();
                            if !searching {
                                if !st.list.date_search_query.is_empty() {
                                    st.list.date_search_query.clear();
                                    st.list.date_search_unchecked.clear();
                                    st.list.date_search_blank_unchecked = false;
                                    st.list.add_search_to_selection = false;
                                    st.list.date_tree.mark_selection_changed();
                                }
                            } else if st.list.date_search_query != query {
                                st.list.date_search_query.clear();
                                st.list.date_search_query.push_str(query);
                                st.list.date_search_unchecked.clear();
                                st.list.date_search_blank_unchecked = false;
                                st.list.date_tree.mark_selection_changed();
                            }

                            if let Some(meta) = st.meta.as_ref() {
                                st.list.date_tree.sync(
                                    meta,
                                    query,
                                    date_has_blanks,
                                    &self.dialogs.data.filter_expanded_years,
                                    &self.dialogs.data.filter_expanded_months,
                                    &st.date_selected,
                                    st.list.date_include_blanks,
                                    &st.list.date_search_unchecked,
                                    st.list.date_search_blank_unchecked,
                                );
                            }

                            enum DateTreeUiAction {
                                Header(filter_choices::ChoiceAction, bool),
                                ToggleYearExpand(i32),
                                YearToggle(usize, bool),
                                YearOnly(usize),
                                ToggleMonthExpand(i32, u32),
                                MonthToggle(usize, usize, bool),
                                MonthOnly(usize, usize),
                                DayToggle((i32, u32, u32), bool),
                                DayOnly((i32, u32, u32)),
                                BlankToggle(bool),
                                BlankOnly,
                            }
                            let mut pending_action: Option<DateTreeUiAction> = None;
                            let only_action = ui_kit::ChecklistHoverAction {
                                label: tr("仅筛选此项", "Only"),
                                tooltip: tr(
                                    "仅筛选此项并立即应用",
                                    "Filter only this item immediately",
                                ),
                            };

                            let cache = &st.list.date_tree;
                            let blank_checked = if searching {
                                !st.list.date_search_blank_unchecked
                            } else {
                                st.list.date_include_blanks
                            };
                            let slots = cache.visible_days.len() + usize::from(cache.blank_visible);
                            let checked = cache.vis_checked_days + usize::from(cache.blank_visible && blank_checked);
                            let all_checked = slots > 0 && checked == slots;
                            let header_label = if searching {
                                tr("(全选搜索结果)", "(Select All Search Results)")
                            } else {
                                tr("(全选日期)", "(Select All Dates)")
                            };
                            if let Some(action) = filter_choices::choice_header(
                                &mut child, header_label, cache.vis_count_label.as_deref(),
                                all_checked, checked > 0 && !all_checked,
                            ) {
                                pending_action = Some(DateTreeUiAction::Header(action, all_checked));
                            }
                            ui_kit::style_list_scrollbar(&mut child);
                            let flat_len = st.list.date_tree.flat_rows.len();
                            egui::ScrollArea::vertical()
                                .id_salt("filter_date_tree")
                                .max_height(child.available_height())
                                .auto_shrink([false, false])
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                                )
                                .show_rows(&mut child, 20.0, flat_len, |ui, row_range| {
                                    let cache = &st.list.date_tree;
                                    for row_i in row_range {
                                        match cache.flat_rows[row_i] {
                                            filter_choices::AutoFilterDateRow::Year { yi } => {
                                                let ynode = &cache.years[yi];
                                                let year = ynode.year;
                                                let y_len = ynode.day_end - ynode.day_start;
                                                let y_sel = cache.year_sel[yi];
                                                let y_on = y_len > 0 && y_sel == y_len;
                                                let y_mixed = y_sel > 0 && !y_on;
                                                let expanded = searching
                                                    || self.dialogs.data.filter_expanded_years.contains(&year);
                                                let y_str = if en {
                                                    year.to_string()
                                                } else {
                                                    format!("{year}年")
                                                };
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 2.0;
                                                    let (tri_r, tri_resp) = ui.allocate_exact_size(
                                                        egui::vec2(18.0, 20.0),
                                                        egui::Sense::click(),
                                                    );
                                                    if tri_resp.hovered() {
                                                        ui.painter().rect_filled(tri_r, 3.0, pal.hover);
                                                    }
                                                    if expanded {
                                                        ui_kit::caret(ui, tri_r.center(), pal.text_weak);
                                                    } else {
                                                        ui_kit::caret_right(ui, tri_r.center(), pal.text_weak);
                                                    }
                                                    ui_kit::focus_ring(ui, &tri_resp, tri_r, 3.0);
                                                    ui_kit::a11y_name(
                                                        &tri_resp,
                                                        if expanded {
                                                            crate::i18n::pick("折叠年份", "Collapse year")
                                                        } else {
                                                            crate::i18n::pick("展开年份", "Expand year")
                                                        },
                                                        !searching,
                                                        Some(expanded),
                                                    );
                                                    if tri_resp.clicked() && !searching {
                                                        pending_action =
                                                            Some(DateTreeUiAction::ToggleYearExpand(year));
                                                    }
                                                    let row_res = ui_kit::checklist_row_with_hover_action(
                                                        ui,
                                                        ("flt_yr", year),
                                                        &y_str,
                                                        ynode.count_label.as_deref(),
                                                        y_on,
                                                        y_mixed,
                                                        20.0,
                                                        Some(only_action),
                                                    );
                                                    if row_res.action_clicked {
                                                        pending_action =
                                                            Some(DateTreeUiAction::YearOnly(yi));
                                                    } else if row_res.toggled {
                                                        pending_action =
                                                            Some(DateTreeUiAction::YearToggle(yi, !y_on));
                                                    }
                                                });
                                            }
                                            filter_choices::AutoFilterDateRow::Month { yi, mi } => {
                                                let ynode = &cache.years[yi];
                                                let mnode = &ynode.months[mi];
                                                let year = ynode.year;
                                                let month = mnode.month;
                                                let m_len = mnode.day_end - mnode.day_start;
                                                let m_sel = cache.month_sel[yi][mi];
                                                let m_on = m_len > 0 && m_sel == m_len;
                                                let m_mixed = m_sel > 0 && !m_on;
                                                let m_exp = searching
                                                    || self
                                                        .dialogs
                                                        .data
                                                        .filter_expanded_months
                                                        .contains(&(year, month));
                                                ui.horizontal(|ui| {
                                                    ui.add_space(16.0);
                                                    ui.spacing_mut().item_spacing.x = 2.0;
                                                    let (tri_r, tri_resp) = ui.allocate_exact_size(
                                                        egui::vec2(18.0, 20.0),
                                                        egui::Sense::click(),
                                                    );
                                                    if tri_resp.hovered() {
                                                        ui.painter().rect_filled(tri_r, 3.0, pal.hover);
                                                    }
                                                    if m_exp {
                                                        ui_kit::caret(ui, tri_r.center(), pal.text_weak);
                                                    } else {
                                                        ui_kit::caret_right(ui, tri_r.center(), pal.text_weak);
                                                    }
                                                    ui_kit::focus_ring(ui, &tri_resp, tri_r, 3.0);
                                                    ui_kit::a11y_name(
                                                        &tri_resp,
                                                        if m_exp {
                                                            crate::i18n::pick("折叠月份", "Collapse month")
                                                        } else {
                                                            crate::i18n::pick("展开月份", "Expand month")
                                                        },
                                                        !searching,
                                                        Some(m_exp),
                                                    );
                                                    if tri_resp.clicked() && !searching {
                                                        pending_action = Some(
                                                            DateTreeUiAction::ToggleMonthExpand(year, month),
                                                        );
                                                    }
                                                    let m_lbl = if en {
                                                        let name = en_month_name(month);
                                                        if name.is_empty() {
                                                            month.to_string()
                                                        } else {
                                                            name.to_string()
                                                        }
                                                    } else {
                                                        format!("{month}月")
                                                    };
                                                    let row_res = ui_kit::checklist_row_with_hover_action(
                                                        ui,
                                                        ("flt_mo", year, month),
                                                        &m_lbl,
                                                        mnode.count_label.as_deref(),
                                                        m_on,
                                                        m_mixed,
                                                        20.0,
                                                        Some(only_action),
                                                    );
                                                    if row_res.action_clicked {
                                                        pending_action =
                                                            Some(DateTreeUiAction::MonthOnly(yi, mi));
                                                    } else if row_res.toggled {
                                                        pending_action = Some(
                                                            DateTreeUiAction::MonthToggle(yi, mi, !m_on),
                                                        );
                                                    }
                                                });
                                            }
                                            filter_choices::AutoFilterDateRow::Day { day_idx, .. } => {
                                                let (key, d_rows) = cache.visible_days[day_idx];
                                                let day = key.2;
                                                let d_on = if searching {
                                                    !st.list.date_search_unchecked.contains(&key)
                                                } else {
                                                    st.date_selected.contains(&key)
                                                };
                                                let d_cnt = (d_rows > 0)
                                                    .then(|| ui_kit::format_count(u64::from(d_rows)));
                                                ui.horizontal(|ui| {
                                                    ui.add_space(36.0);
                                                    let d_lbl = if en {
                                                        day.to_string()
                                                    } else {
                                                        format!("{day}日")
                                                    };
                                                    let row_res = ui_kit::checklist_row_with_hover_action(
                                                        ui,
                                                        ("flt_day", key),
                                                        &d_lbl,
                                                        d_cnt.as_deref(),
                                                        d_on,
                                                        false,
                                                        20.0,
                                                        Some(only_action),
                                                    );
                                                    if row_res.action_clicked {
                                                        pending_action =
                                                            Some(DateTreeUiAction::DayOnly(key));
                                                    } else if row_res.toggled {
                                                        pending_action =
                                                            Some(DateTreeUiAction::DayToggle(key, !d_on));
                                                    }
                                                });
                                            }
                                            filter_choices::AutoFilterDateRow::Blanks => {
                                                let b_on = if searching {
                                                    !st.list.date_search_blank_unchecked
                                                } else {
                                                    st.list.date_include_blanks
                                                };
                                                let row_res = ui_kit::checklist_row_with_hover_action(
                                                    ui,
                                                    "flt_blank",
                                                    tr("(空白)", "(Blanks)"),
                                                    cache.blank_count_label.as_deref(),
                                                    b_on,
                                                    false,
                                                    20.0,
                                                    Some(only_action),
                                                );
                                                if row_res.action_clicked {
                                                    pending_action =
                                                        Some(DateTreeUiAction::BlankOnly);
                                                } else if row_res.toggled {
                                                    pending_action =
                                                        Some(DateTreeUiAction::BlankToggle(b_on));
                                                }
                                            }
                                            filter_choices::AutoFilterDateRow::NoMatches => {
                                                ui.horizontal(|ui| {
                                                    ui.add_space(8.0);
                                                    ui.label(
                                                        egui::RichText::new(tr("无匹配项", "No matches"))
                                                            .size(12.0)
                                                            .weak(),
                                                    );
                                                });
                                            }
                                        }
                                    }
                                });

                            if let Some(action) = pending_action {
                                match action {
                                    DateTreeUiAction::Header(action, all_checked) => {
                                        st.selection_touched = true;
                                        st.list.apply_date_header_action(
                                            action, searching, all_checked, &mut st.date_selected,
                                        );
                                    }
                                    DateTreeUiAction::ToggleYearExpand(year) => {
                                        if !self.dialogs.data.filter_expanded_years.remove(&year) {
                                            self.dialogs.data.filter_expanded_years.insert(year);
                                        }
                                        st.list.date_tree.mark_expand_changed();
                                    }
                                    DateTreeUiAction::YearToggle(yi, target) => {
                                        st.selection_touched = true;
                                        let ynode = &st.list.date_tree.years[yi];
                                        for &(k, _) in &st.list.date_tree.visible_days[ynode.day_start..ynode.day_end] {
                                            if searching {
                                                if target {
                                                    st.list.date_search_unchecked.remove(&k);
                                                } else {
                                                    st.list.date_search_unchecked.insert(k);
                                                }
                                            } else if target {
                                                st.date_selected.insert(k);
                                            } else {
                                                st.date_selected.remove(&k);
                                            }
                                        }
                                        st.list.date_tree.mark_selection_changed();
                                    }
                                    DateTreeUiAction::YearOnly(yi) => {
                                        st.selection_touched = true;
                                        let ynode = &st.list.date_tree.years[yi];
                                        let kept: std::collections::HashSet<(i32, u32, u32)> = st
                                            .list
                                            .date_tree
                                            .visible_days[ynode.day_start..ynode.day_end]
                                            .iter()
                                            .map(|&(k, _)| k)
                                            .collect();
                                        date_only_req = Some((kept, false));
                                        apply = true;
                                    }
                                    DateTreeUiAction::ToggleMonthExpand(year, month) => {
                                        if !self
                                            .dialogs
                                            .data
                                            .filter_expanded_months
                                            .remove(&(year, month))
                                        {
                                            self.dialogs
                                                .data
                                                .filter_expanded_months
                                                .insert((year, month));
                                        }
                                        st.list.date_tree.mark_expand_changed();
                                    }
                                    DateTreeUiAction::MonthToggle(yi, mi, target) => {
                                        st.selection_touched = true;
                                        let mnode = &st.list.date_tree.years[yi].months[mi];
                                        for &(k, _) in &st.list.date_tree.visible_days[mnode.day_start..mnode.day_end] {
                                            if searching {
                                                if target {
                                                    st.list.date_search_unchecked.remove(&k);
                                                } else {
                                                    st.list.date_search_unchecked.insert(k);
                                                }
                                            } else if target {
                                                st.date_selected.insert(k);
                                            } else {
                                                st.date_selected.remove(&k);
                                            }
                                        }
                                        st.list.date_tree.mark_selection_changed();
                                    }
                                    DateTreeUiAction::MonthOnly(yi, mi) => {
                                        st.selection_touched = true;
                                        let mnode = &st.list.date_tree.years[yi].months[mi];
                                        let kept: std::collections::HashSet<(i32, u32, u32)> = st
                                            .list
                                            .date_tree
                                            .visible_days[mnode.day_start..mnode.day_end]
                                            .iter()
                                            .map(|&(k, _)| k)
                                            .collect();
                                        date_only_req = Some((kept, false));
                                        apply = true;
                                    }
                                    DateTreeUiAction::DayToggle(key, target) => {
                                        st.selection_touched = true;
                                        if searching {
                                            if target {
                                                st.list.date_search_unchecked.remove(&key);
                                            } else {
                                                st.list.date_search_unchecked.insert(key);
                                            }
                                        } else if target {
                                            st.date_selected.insert(key);
                                        } else {
                                            st.date_selected.remove(&key);
                                        }
                                        st.list.date_tree.mark_selection_changed();
                                    }
                                    DateTreeUiAction::DayOnly(key) => {
                                        st.selection_touched = true;
                                        date_only_req =
                                            Some((std::collections::HashSet::from([key]), false));
                                        apply = true;
                                    }
                                    DateTreeUiAction::BlankToggle(b_on) => {
                                        st.selection_touched = true;
                                        if searching {
                                            st.list.date_search_blank_unchecked = b_on;
                                        } else {
                                            st.list.date_include_blanks = !b_on;
                                        }
                                        st.list.date_tree.mark_selection_changed();
                                    }
                                    DateTreeUiAction::BlankOnly => {
                                        st.selection_touched = true;
                                        date_only_req =
                                            Some((std::collections::HashSet::new(), true));
                                        apply = true;
                                    }
                                }
                                if date_only_req.is_none()
                                    && let Some(meta) = st.meta.as_ref()
                                {
                                    st.list.date_tree.sync(
                                        meta,
                                        query,
                                        date_has_blanks,
                                        &self.dialogs.data.filter_expanded_years,
                                        &self.dialogs.data.filter_expanded_months,
                                        &st.date_selected,
                                        st.list.date_include_blanks,
                                        &st.list.date_search_unchecked,
                                        st.list.date_search_blank_unchecked,
                                    );
                                }
                            }
                        } else if let Some(idx) = st.list.draw(
                            &mut child,
                            list_h - 2.0,
                            &st.search,
                            &mut st.changed_choices,
                            &mut st.selection_touched,
                        ) {
                            only_item_idx = Some(idx);
                            apply = true;
                        }
                    }
                    if !st.search.trim().is_empty() {
                        ui.horizontal(|ui| {
                            ui.add_space(6.0);
                            ui.checkbox(
                                &mut st.list.add_search_to_selection,
                                tr("将当前所选内容添加到筛选器", "Add current selection to filter"),
                            );
                        });
                    }
                    });
                    });
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        let (summary_text, summary_tip) = if st.date_mode && has_dates {
                            let cache = &st.list.date_tree;
                            let total_r = cache.total_date_rows;
                            let total_days = cache.total_days;
                            if !st.search.trim().is_empty() {
                                let matched_slots = cache.visible_days.len()
                                    + usize::from(cache.blank_visible);
                                let sel_vis_slots = cache.vis_checked_days
                                    + usize::from(
                                        cache.blank_visible && !st.list.date_search_blank_unchecked,
                                    );
                                let sel_vis_r = cache.vis_checked_rows;
                                let txt = if en {
                                    format!(
                                        "{} match · {} rows",
                                        ui_kit::format_count(matched_slots as u64),
                                        ui_kit::format_count(sel_vis_r),
                                    )
                                } else {
                                    format!(
                                        "匹配 {} 项 · {} 行",
                                        ui_kit::format_count(matched_slots as u64),
                                        ui_kit::format_count(sel_vis_r),
                                    )
                                };
                                let tip = if en {
                                    format!(
                                        "{} matched, {} selected (~{} / {} rows)",
                                        ui_kit::format_count(matched_slots as u64),
                                        ui_kit::format_count(sel_vis_slots as u64),
                                        ui_kit::format_count(sel_vis_r),
                                        ui_kit::format_count(total_r),
                                    )
                                } else {
                                    format!(
                                        "搜索匹配 {} 项，已选 {} 项（约 {} / {} 行）",
                                        ui_kit::format_count(matched_slots as u64),
                                        ui_kit::format_count(sel_vis_slots as u64),
                                        ui_kit::format_count(sel_vis_r),
                                        ui_kit::format_count(total_r),
                                    )
                                };
                                (txt, tip)
                            } else {
                                let sel_r = cache.all_selected_rows;
                                let txt = if sel_r == total_r {
                                    if en {
                                        format!("{} rows", ui_kit::format_count(total_r))
                                    } else {
                                        format!("共 {} 行", ui_kit::format_count(total_r))
                                    }
                                } else if en {
                                    format!(
                                        "{}/{} rows",
                                        ui_kit::format_count(sel_r),
                                        ui_kit::format_count(total_r)
                                    )
                                } else {
                                    format!(
                                        "已选 {}/{}",
                                        ui_kit::format_count(sel_r),
                                        ui_kit::format_count(total_r)
                                    )
                                };
                                let tip = if en {
                                    format!(
                                        "{}/{} dates selected, {}/{} rows",
                                        ui_kit::format_count(st.date_selected.len() as u64),
                                        ui_kit::format_count(total_days as u64),
                                        ui_kit::format_count(sel_r),
                                        ui_kit::format_count(total_r),
                                    )
                                } else {
                                    format!(
                                        "已选 {}/{} 个日期，本列共 {}/{} 行",
                                        ui_kit::format_count(st.date_selected.len() as u64),
                                        ui_kit::format_count(total_days as u64),
                                        ui_kit::format_count(sel_r),
                                        ui_kit::format_count(total_r),
                                    )
                                };
                                (txt, tip)
                            }
                        } else if st.list.is_search_active() {
                            let total_r = st.list.total_rows;
                            let matched = st.list.shown_len();
                            let sel_in = st.list.search_checked_count();
                            let eff_items = st.list.preview_apply_count();
                            let eff_r = st.list.preview_apply_rows();
                            let txt = if st.list.add_search_to_selection {
                                if en {
                                    format!(
                                        "{} total · {} rows",
                                        ui_kit::format_count(eff_items as u64),
                                        ui_kit::format_count(eff_r),
                                    )
                                } else {
                                    format!(
                                        "合计 {} 项 · {} 行",
                                        ui_kit::format_count(eff_items as u64),
                                        ui_kit::format_count(eff_r),
                                    )
                                }
                            } else if en {
                                format!(
                                    "{} match · {} rows",
                                    ui_kit::format_count(matched as u64),
                                    ui_kit::format_count(eff_r),
                                )
                            } else {
                                format!(
                                    "匹配 {} 项 · {} 行",
                                    ui_kit::format_count(matched as u64),
                                    ui_kit::format_count(eff_r),
                                )
                            };
                            let tip = if en {
                                format!(
                                    "{} matched, {} selected; keeps {} distinct item(s), {}/{} rows",
                                    ui_kit::format_count(matched as u64),
                                    ui_kit::format_count(sel_in as u64),
                                    ui_kit::format_count(eff_items as u64),
                                    ui_kit::format_count(eff_r),
                                    ui_kit::format_count(total_r),
                                )
                            } else {
                                format!(
                                    "搜索匹配 {} 项，已选 {} 项；确定后保留 {} 个唯一项，共 {}/{} 行",
                                    ui_kit::format_count(matched as u64),
                                    ui_kit::format_count(sel_in as u64),
                                    ui_kit::format_count(eff_items as u64),
                                    ui_kit::format_count(eff_r),
                                    ui_kit::format_count(total_r),
                                )
                            };
                            (txt, tip)
                        } else {
                            let total_r = st.list.total_rows;
                            let sel_r = st.list.checked_rows_total;
                            let distinct = st.list.items.len();
                            let sel_distinct = st.list.checked_total;
                            let txt = if sel_r == total_r {
                                if en {
                                    format!("{} rows", ui_kit::format_count(total_r))
                                } else {
                                    format!("共 {} 行", ui_kit::format_count(total_r))
                                }
                            } else if en {
                                format!(
                                    "{}/{} rows",
                                    ui_kit::format_count(sel_r),
                                    ui_kit::format_count(total_r)
                                )
                            } else {
                                format!(
                                    "已选 {}/{}",
                                    ui_kit::format_count(sel_r),
                                    ui_kit::format_count(total_r)
                                )
                            };
                            let tip = if en {
                                format!(
                                    "{}/{} distinct items selected, {}/{} rows",
                                    ui_kit::format_count(sel_distinct as u64),
                                    ui_kit::format_count(distinct as u64),
                                    ui_kit::format_count(sel_r),
                                    ui_kit::format_count(total_r),
                                )
                            } else {
                                format!(
                                    "已选 {}/{} 个唯一项，本列共 {}/{} 行",
                                    ui_kit::format_count(sel_distinct as u64),
                                    ui_kit::format_count(distinct as u64),
                                    ui_kit::format_count(sel_r),
                                    ui_kit::format_count(total_r),
                                )
                            };
                            (txt, tip)
                        };
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(6.0);
                            if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() { cancel = true; }
                            if ui_kit::primary_button(ui, tr("确定", "OK")).clicked() { apply = true; }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(summary_text)
                                            .size(11.0)
                                            .color(pal.text_weak),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(summary_tip);
                            });
                        });
                    });
                    ui.add_space(4.0);
                    // 支持拖拽右侧 / 底部 / 右下角调整筛选弹窗宽高（长条目不截断）
                    let popup_rect = ui.min_rect();
                    let right_grip = egui::Rect::from_min_max(
                        egui::pos2(popup_rect.right() - 5.0, popup_rect.top() + 8.0),
                        egui::pos2(popup_rect.right() + 1.0, popup_rect.bottom() - 12.0),
                    );
                    let bottom_grip = egui::Rect::from_min_max(
                        egui::pos2(popup_rect.left() + 8.0, popup_rect.bottom() - 5.0),
                        egui::pos2(popup_rect.right() - 12.0, popup_rect.bottom() + 1.0),
                    );
                    let corner_grip = egui::Rect::from_min_max(
                        egui::pos2(popup_rect.right() - 12.0, popup_rect.bottom() - 12.0),
                        popup_rect.max,
                    );
                    let r_resp = ui.interact(right_grip, ui.id().with("flt_resize_r"), egui::Sense::drag());
                    if r_resp.hovered() || r_resp.dragged() {
                        ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    }
                    if r_resp.dragged() {
                        is_resizing = true;
                        st.list.popup_width = (width + r_resp.drag_delta().x)
                            .clamp(min_w, max_w.min(640.0).max(min_w));
                    } else if r_resp.drag_stopped() {
                        is_resizing = true;
                    }
                    let b_resp = ui.interact(bottom_grip, ui.id().with("flt_resize_b"), egui::Sense::drag());
                    if b_resp.hovered() || b_resp.dragged() {
                        ctx.set_cursor_icon(egui::CursorIcon::ResizeVertical);
                    }
                    if b_resp.dragged() {
                        is_resizing = true;
                        let cur_lh = st
                            .list
                            .popup_list_height
                            .unwrap_or((bounds.height() - 265.0).clamp(64.0, 180.0));
                        st.list.popup_list_height = Some(
                            (cur_lh + b_resp.drag_delta().y)
                                .clamp(64.0, (bounds.height() - 180.0).clamp(64.0, 480.0)),
                        );
                    } else if b_resp.drag_stopped() {
                        is_resizing = true;
                    }
                    let c_resp = ui.interact(corner_grip, ui.id().with("flt_resize_c"), egui::Sense::drag());
                    if c_resp.hovered() || c_resp.dragged() {
                        ctx.set_cursor_icon(egui::CursorIcon::ResizeNwSe);
                    }
                    if c_resp.dragged() {
                        is_resizing = true;
                        let d = c_resp.drag_delta();
                        st.list.popup_width =
                            (width + d.x).clamp(min_w, max_w.min(640.0).max(min_w));
                        let cur_lh = st
                            .list
                            .popup_list_height
                            .unwrap_or((bounds.height() - 265.0).clamp(64.0, 180.0));
                        st.list.popup_list_height = Some(
                            (cur_lh + d.y)
                                .clamp(64.0, (bounds.height() - 180.0).clamp(64.0, 480.0)),
                        );
                    } else if c_resp.drag_stopped() {
                        is_resizing = true;
                    }
                    // 右下角细斜线缩放手柄提示
                    let g_stroke = Stroke::new(1.0_f32, pal.text_muted);
                    ui.painter().line_segment(
                        [
                            egui::pos2(popup_rect.right() - 8.0, popup_rect.bottom() - 2.0),
                            egui::pos2(popup_rect.right() - 2.0, popup_rect.bottom() - 8.0),
                        ],
                        g_stroke,
                    );
                    ui.painter().line_segment(
                        [
                            egui::pos2(popup_rect.right() - 4.5, popup_rect.bottom() - 2.0),
                            egui::pos2(popup_rect.right() - 2.0, popup_rect.bottom() - 4.5),
                        ],
                        g_stroke,
                    );
                });
        });
        // 「文本筛选 / 数字筛选」的二级面板
        let mut ops_rect = egui::Rect::NOTHING;
        if st.ops_open {
            let ops: &[sheetcore::sort_filter::CmpOp] = if numeric {
                &[
                    sheetcore::sort_filter::CmpOp::Eq,
                    sheetcore::sort_filter::CmpOp::Ne,
                    sheetcore::sort_filter::CmpOp::Gt,
                    sheetcore::sort_filter::CmpOp::Ge,
                    sheetcore::sort_filter::CmpOp::Lt,
                    sheetcore::sort_filter::CmpOp::Le,
                    sheetcore::sort_filter::CmpOp::Between,
                ]
            } else {
                &[
                    sheetcore::sort_filter::CmpOp::Eq,
                    sheetcore::sort_filter::CmpOp::Ne,
                    sheetcore::sort_filter::CmpOp::Contains,
                    sheetcore::sort_filter::CmpOp::NotContains,
                    sheetcore::sort_filter::CmpOp::Begins,
                    sheetcore::sort_filter::CmpOp::Ends,
                ]
            };
            let parent = resp.response.rect;
            let x = if opens_right {
                parent.right() + 2.0
            } else {
                (parent.left() - 2.0 - sub_width).max(bounds.left())
            };
            let ar = egui::Area::new(egui::Id::new("filter_ops"))
                .fixed_pos(egui::pos2(x, st.ops_anchor.y))
                .constrain_to(bounds)
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    ui_kit::popup_frame(ui.style()).inner_margin(egui::Margin::same(3)).show(ui, |ui| {
                        ui.set_width((sub_width - 8.0).max(1.0));
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let cond_widgets = ui.visuals().widgets.clone();
                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical().id_salt("filter_conditions").min_scrolled_height(0.0)
                            .max_height((bounds.height() - 8.0).max(1.0)).auto_shrink([false, true]).show(ui, |ui| {
                            ui.visuals_mut().widgets = cond_widgets;
                            let action_row = |ui: &mut egui::Ui, label: &str| menu_row(ui, label, true, None, None, false).clicked();
                            for op in ops {
                                if action_row(ui, &format!("{}…", cmp_op_label(*op))) { open_crit = Some(*op); }
                            }
                            if numeric {
                                ui.separator();
                                if action_row(ui, tr("前 10 项…", "Top 10…")) {
                                    open_top = true;
                                }
                                if action_row(ui, tr("高于平均值", "Above Average")) {
                                    dyn_req = Some(sheetcore::sort_filter::DynamicFilter::AboveAverage);
                                }
                                if action_row(ui, tr("低于平均值", "Below Average")) {
                                    dyn_req = Some(sheetcore::sort_filter::DynamicFilter::BelowAverage);
                                }
                            }
                            if has_dates {
                                ui.separator();
                                for df in [
                                    sheetcore::sort_filter::DynamicFilter::Today,
                                    sheetcore::sort_filter::DynamicFilter::Yesterday,
                                    sheetcore::sort_filter::DynamicFilter::Tomorrow,
                                    sheetcore::sort_filter::DynamicFilter::ThisWeek,
                                    sheetcore::sort_filter::DynamicFilter::LastWeek,
                                    sheetcore::sort_filter::DynamicFilter::NextWeek,
                                    sheetcore::sort_filter::DynamicFilter::ThisMonth,
                                    sheetcore::sort_filter::DynamicFilter::LastMonth,
                                    sheetcore::sort_filter::DynamicFilter::NextMonth,
                                    sheetcore::sort_filter::DynamicFilter::ThisYear,
                                    sheetcore::sort_filter::DynamicFilter::LastYear,
                                    sheetcore::sort_filter::DynamicFilter::NextYear,
                                ] {
                                    if action_row(ui, dyn_filter_label(df)) {
                                        dyn_req = Some(df);
                                    }
                                }
                            }
                        });
                    });
                });
            ops_rect = ar.response.rect;
        }
        // Let child inputs process IME events and their combo boxes before
        // deciding which layer owns Escape.
        if st.crit_dlg.is_none() && st.top_dlg.is_none()
            && !ctx.memory(|m| m.any_popup_open())
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            if st.ops_open {
                st.ops_open = false;
            } else {
                cancel = true;
            }
        }
        // 点面板外面 = 取消
        if !is_resizing && ctx.input(|i| i.pointer.any_click()) {
            if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
                if !resp.response.rect.contains(p)
                    && !ops_rect.contains(p)
                    && st.crit_dlg.is_none()
                    && st.top_dlg.is_none()
                    && open_crit.is_none()
                    && !open_top
                {
                    cancel = true;
                    let pass = ctx.cumulative_pass_nr();
                    ctx.data_mut(|d| {
                        d.insert_temp(
                            egui::Id::new(crate::grid::FILTER_POPUP_DISMISSED_CLICK_KEY),
                            (pass, range, col),
                        );
                    });
                }
            }
        }

        if open_top {
            st.ops_open = false;
            let old = self
                .wb
                .sheet(self.sheet_idx)
                .filter_for_range(range)
                .and_then(|f| f.top_filters.get(&col))
                .copied();
            st.top_dlg = Some(match old {
                Some(tf) => {
                    let tf = tf.normalized();
                    (tf.top, tf.percent, tf.count)
                }
                None => (true, false, 10),
            });
            st.ops_open = false;
        }
        if let Some((mut is_top, mut is_pct, mut count_v)) = st.top_dlg {
            count_v = sheetcore::sort_filter::TopFilter::clamped_count(is_pct, count_v);
            let mut top_open = true;
            let mut top_ok = false;
            let mut top_cancel = false;
            ui_kit::window(
                ctx,
                tr("自动筛选前 10 个", "Top 10 AutoFilter"),
                if en { 384.0_f32 } else { 364.0_f32 },
            )
                .open(&mut top_open)
                .show(ctx, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui_kit::dialog_section_title(ui, tr("显示", "Show"));
                        ui.horizontal(|ui| {
                            ui_kit::combo_box(
                                ui,
                                "top_dir",
                                &mut is_top,
                                &[(true, tr("最大", "Top")), (false, tr("最小", "Bottom"))],
                                if en { 96.0_f32 } else { 88.0_f32 },
                            );
                            let max_n = sheetcore::sort_filter::TopFilter::max_count(is_pct);
                            let mut n = count_v as f64;
                            if ui_kit::spin(ui, &mut n, 1.0, max_n as f64, 1.0, 68.0) {
                                count_v = sheetcore::sort_filter::TopFilter::clamped_count(
                                    is_pct,
                                    n.round() as u32,
                                );
                            }
                            if ui_kit::combo_box(
                                ui,
                                "top_unit",
                                &mut is_pct,
                                &[(false, tr("项", "Items")), (true, tr("百分比", "Percent"))],
                                if en { 104.0_f32 } else { 92.0_f32 },
                            ) {
                                count_v = sheetcore::sort_filter::TopFilter::clamped_count(
                                    is_pct,
                                    count_v,
                                );
                            }
                        });
                    });
                    let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                        ui,
                        tr("确定", "OK"),
                        true,
                        tr("取消", "Cancel"),
                    );
                    if ok_clicked {
                        top_ok = true;
                    }
                    if cancel_clicked {
                        top_cancel = true;
                    }
                });
            if top_ok {
                top_req = Some(
                    sheetcore::sort_filter::TopFilter {
                        top: is_top,
                        percent: is_pct,
                        count: count_v,
                    }
                    .normalized(),
                );
                st.top_dlg = None;
            } else if top_cancel || !top_open {
                st.top_dlg = None;
            } else {
                st.top_dlg = Some((
                    is_top,
                    is_pct,
                    sheetcore::sort_filter::TopFilter::clamped_count(is_pct, count_v),
                ));
            }
        }

        // 文本/数字筛选的输入框（支持复合 AND / OR 第二条件 + 通配符提示）
        if let Some(op) = open_crit {
            st.ops_open = false;
            let old = self
                .wb
                .sheet(self.sheet_idx)
                .filter_for_range(range)
                .and_then(|f| f.criteria.get(&col))
                .filter(|c| c.op == op)
                .cloned();
            if let Some(c) = old {
                st.crit_dlg = Some((op, c.val, c.val2.unwrap_or_default()));
                if let Some((is_and, op2, val2)) = c.second {
                    st.crit_and = is_and;
                    st.crit_op2 = Some(op2);
                    st.crit_val2 = val2;
                } else {
                    st.crit_and = true;
                    st.crit_op2 = None;
                    st.crit_val2.clear();
                }
            } else {
                st.crit_dlg = Some((op, String::new(), String::new()));
                st.crit_and = true;
                st.crit_op2 = None;
                st.crit_val2.clear();
            }
        }
        let mut crit_close = false;
        let mut crit_open = true;
        let escape_pressed = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if let Some((op, v1, v2)) = st.crit_dlg.clone() {
            let mut a = v1.clone();
            let mut b = v2.clone();
            let mut ok = false;
            ui_kit::window(
                ctx,
                tr("自定义自动筛选方式", "Custom AutoFilter"),
                if en { 484.0_f32 } else { 424.0_f32 },
            )
            .open(&mut crit_open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(
                        ui,
                        &if en {
                            format!("Show rows where: {}", cmp_op_label(op))
                        } else {
                            format!("显示行：{}", op.label())
                        },
                    );
                    let avail_w = ui.available_width();
                    ui.horizontal(|ui| {
                        let gap = ui.spacing().item_spacing.x;
                        if op == sheetcore::sort_filter::CmpOp::Between {
                            let sep_w = if en { 32.0_f32 } else { 24.0_f32 };
                            let half_w = ((avail_w - sep_w - gap * 2.0) * 0.5).max(100.0);
                            let a_resp = ui_kit::singleline_edit(ui, &mut a, |te| {
                                te.desired_width(half_w)
                                    .font(egui::FontId::proportional(12.0))
                            });
                            ui_kit::autofocus(ui, &a_resp);
                            ui.label(tr("与", "and"));
                            let _ = ui_kit::singleline_edit(ui, &mut b, |te| {
                                te.desired_width(half_w)
                                    .font(egui::FontId::proportional(12.0))
                            });
                        } else {
                            let a_resp = ui_kit::singleline_edit(ui, &mut a, |te| {
                                te.desired_width(avail_w)
                                    .font(egui::FontId::proportional(12.0))
                            });
                            ui_kit::autofocus(ui, &a_resp);
                        }
                    });
                    if op != sheetcore::sort_filter::CmpOp::Between {
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut st.crit_and, true, tr("与 (AND)", "And"));
                            ui.radio_value(&mut st.crit_and, false, tr("或 (OR)", "Or"));
                        });
                        ui.horizontal(|ui| {
                            let combo_w = if en { 188.0_f32 } else { 132.0_f32 };
                            let row_w = if en { 176.0_f32 } else { 120.0_f32 };
                            let none_lbl = tr("（无第二条件）", "(No second condition)");
                            let cur_op2 = st.crit_op2.map(cmp_op_label).unwrap_or(none_lbl);
                            ui_kit::combo_box_custom(ui, "crit_op2", cur_op2, combo_w, |ui, close| {
                                if ui_kit::combo_option_row(
                                    ui,
                                    none_lbl,
                                    st.crit_op2.is_none(),
                                    row_w,
                                )
                                .clicked()
                                {
                                    st.crit_op2 = None;
                                    *close = true;
                                }
                                for cand in [
                                    sheetcore::sort_filter::CmpOp::Eq,
                                    sheetcore::sort_filter::CmpOp::Ne,
                                    sheetcore::sort_filter::CmpOp::Gt,
                                    sheetcore::sort_filter::CmpOp::Ge,
                                    sheetcore::sort_filter::CmpOp::Lt,
                                    sheetcore::sort_filter::CmpOp::Le,
                                    sheetcore::sort_filter::CmpOp::Contains,
                                    sheetcore::sort_filter::CmpOp::NotContains,
                                    sheetcore::sort_filter::CmpOp::Begins,
                                    sheetcore::sort_filter::CmpOp::Ends,
                                ] {
                                    if ui_kit::combo_option_row(
                                        ui,
                                        cmp_op_label(cand),
                                        st.crit_op2 == Some(cand),
                                        row_w,
                                    )
                                    .clicked()
                                    {
                                        st.crit_op2 = Some(cand);
                                        *close = true;
                                    }
                                }
                            });
                            if st.crit_op2.is_some() {
                                let val2_w = (avail_w - combo_w - ui.spacing().item_spacing.x).max(100.0);
                                let _ = ui_kit::singleline_edit(ui, &mut st.crit_val2, |te| {
                                    te.desired_width(val2_w)
                                        .font(egui::FontId::proportional(12.0))
                                });
                            }
                        });
                    }
                    ui.label(
                        egui::RichText::new(tr(
                            "提示：使用 ? 代表单个字符，* 代表任意字符序列，~* 匹配字面星号。",
                            "Tip: Use ? to represent any single character, * for any series of characters, and ~* for a literal asterisk.",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                });
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("确定", "OK"),
                    true,
                    tr("取消", "Cancel"),
                );
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    crit_close = true;
                }
            });
            if ok {
                let mut crit = if op == sheetcore::sort_filter::CmpOp::Between {
                    sheetcore::sort_filter::Criterion::between(a.clone(), b.clone())
                } else {
                    sheetcore::sort_filter::Criterion::new(op, a.clone())
                };
                if let Some(op2) = st.crit_op2 {
                    crit.second = Some((st.crit_and, op2, st.crit_val2.clone()));
                }
                crit_req = Some(Some(crit));
            } else {
                st.crit_dlg = Some((op, a, b));
            }
        }

        // -------- 应用
        if let Some(asc) = sort_req {
            self.sort_filter_range(effective_range, col, asc);
            return;
        }
        if (clear_req || top_req.is_some() || dyn_req.is_some() || color_req.is_some()
            || crit_req.is_some() || apply)
            && (!self.finish_edit_for_selection_command() || self.prot_denied(
                sheetcore::protection::ProtOp::AutoFilter,
                tr("使用自动筛选", "Use AutoFilter"),
            ) || self.block_unsynced_filter_edit(range, tr("筛选", "Filter")))
        {
            return;
        }
        let si = self.sheet_idx;
        let is_ordinary = st.source_table.is_none();
        let maybe_expand_ordinary = |next: &mut sheetcore::sort_filter::Filter,
                                     before: &sheetcore::sort_filter::Filter| {
            if is_ordinary
                && effective_range != range
                && (next.has_any_active() || next != before)
            {
                next.range = effective_range;
            }
        };
        if clear_req {
            let Some(mut next) = self.wb.sheet(si).filter_for_range(range).cloned() else {
                self.dialogs.data.filter_popup = None;
                return;
            };
            let before = next.clone();
            next.clear_col_all(col);
            maybe_expand_ordinary(&mut next, &before);
            let applied_range = next.range;
            if next != before {
                let anchor =
                    crate::structural_ops::capture_filter_viewport_anchor(self, Some(applied_range));
                let before_filter_dirty = self.wb.sheet(si).filter_dirty;
                let Some((before_filter, before_hidden, _)) =
                    self.wb.apply_filter_for_range(si, range, Some(next))
                else {
                    return;
                };
                if !self.record_filter_undo_for_range(
                    tr("清除列筛选", "Clear Column Filter"),
                    before_filter,
                    before_hidden,
                    before_filter_dirty,
                    false,
                    applied_range,
                ) {
                    return;
                }
                crate::structural_ops::reanchor_viewport_after_filter_change(
                    self,
                    anchor,
                    Some(applied_range),
                );
            }
            self.status = self
                .filter_match_summary_for_range(applied_range)
                .unwrap_or_else(|| {
                    if en {
                        format!("Cleared filter on column {}", col_label(col))
                    } else {
                        format!("已清除 {} 列的筛选", cell_name(0, col))
                    }
                });
            self.dialogs.data.filter_popup = None;
            return;
        }
        if let Some(tf) = top_req {
            let Some(mut next) = self.wb.sheet(si).filter_for_range(range).cloned() else {
                self.dialogs.data.filter_popup = None;
                return;
            };
            let before = next.clone();
            next.top_filters.insert(col, tf);
            next.allows.remove(&col);
            next.criteria.remove(&col);
            next.date_groups.remove(&col);
            next.dynamic_filters.remove(&col);
            next.color_filters.remove(&col);
            next.multi_color_filters.remove(&col);
            maybe_expand_ordinary(&mut next, &before);
            let applied_range = next.range;
            if next != before {
                let anchor =
                    crate::structural_ops::capture_filter_viewport_anchor(self, Some(applied_range));
                let before_filter_dirty = self.wb.sheet(si).filter_dirty;
                let Some((before_filter, before_hidden, _)) =
                    self.wb.apply_filter_for_range(si, range, Some(next))
                else {
                    return;
                };
                if !self.record_filter_undo_for_range(
                    tr("前N项筛选", "Top N Filter"),
                    before_filter,
                    before_hidden,
                    before_filter_dirty,
                    false,
                    applied_range,
                ) {
                    return;
                }
                crate::structural_ops::position_viewport_after_filter_apply(
                    self,
                    anchor,
                    applied_range,
                );
            }
            self.status = self
                .filter_match_summary_for_range(applied_range)
                .unwrap_or_else(|| {
                    if en {
                        format!(
                            "Filtered column {} by {} {}",
                            col_label(col),
                            if tf.top { "Top" } else { "Bottom" },
                            tf.count
                        )
                    } else {
                        format!("{} 列已按前/后 {} 筛选", cell_name(0, col), tf.count)
                    }
                });
            self.dialogs.data.filter_popup = None;
            return;
        }
        if let Some(df) = dyn_req {
            let Some(mut next) = self.wb.sheet(si).filter_for_range(range).cloned() else {
                self.dialogs.data.filter_popup = None;
                return;
            };
            let before = next.clone();
            next.dynamic_filters.insert(col, df);
            next.allows.remove(&col);
            next.criteria.remove(&col);
            next.date_groups.remove(&col);
            next.top_filters.remove(&col);
            next.color_filters.remove(&col);
            next.multi_color_filters.remove(&col);
            maybe_expand_ordinary(&mut next, &before);
            let applied_range = next.range;
            if next != before {
                let anchor =
                    crate::structural_ops::capture_filter_viewport_anchor(self, Some(applied_range));
                let before_filter_dirty = self.wb.sheet(si).filter_dirty;
                let Some((before_filter, before_hidden, _)) =
                    self.wb.apply_filter_for_range(si, range, Some(next))
                else {
                    return;
                };
                if !self.record_filter_undo_for_range(
                    tr("动态筛选", "Dynamic Filter"),
                    before_filter,
                    before_hidden,
                    before_filter_dirty,
                    false,
                    applied_range,
                ) {
                    return;
                }
                crate::structural_ops::position_viewport_after_filter_apply(
                    self,
                    anchor,
                    applied_range,
                );
            }
            self.status = self
                .filter_match_summary_for_range(applied_range)
                .unwrap_or_else(|| {
                    if en {
                        format!(
                            "Filtered column {} by \"{}\"",
                            col_label(col),
                            dyn_filter_label(df)
                        )
                    } else {
                        format!("{} 列已按「{}」筛选", cell_name(0, col), df.label())
                    }
                });
            self.dialogs.data.filter_popup = None;
            return;
        }
        if let Some(next_colors) = color_req {
            let color_count = next_colors.len();
            let Some(mut next) = self.wb.sheet(si).filter_for_range(range).cloned() else {
                self.dialogs.data.filter_popup = None;
                return;
            };
            let before = next.clone();
            if !next_colors.is_empty() {
                next.allows.remove(&col);
                next.criteria.remove(&col);
                next.date_groups.remove(&col);
                next.top_filters.remove(&col);
                next.dynamic_filters.remove(&col);
                st.selection_touched = false;
                st.changed_choices = std::sync::Arc::default();
                st.list.clear_drafts_for_color_switch();
                st.date_draft = Default::default();
            }
            next.set_col_colors(col, next_colors);
            maybe_expand_ordinary(&mut next, &before);
            let applied_range = next.range;
            if next != before {
                let anchor =
                    crate::structural_ops::capture_filter_viewport_anchor(self, Some(applied_range));
                let before_filter_dirty = self.wb.sheet(si).filter_dirty;
                let Some((before_filter, before_hidden, _)) =
                    self.wb.apply_filter_for_range(si, range, Some(next))
                else {
                    return;
                };
                if !self.record_filter_undo_for_range(
                    tr("按颜色筛选", "Filter by Color"),
                    before_filter,
                    before_hidden,
                    before_filter_dirty,
                    false,
                    applied_range,
                ) {
                    return;
                }
                st.source.3 = applied_range;
                if color_count == 0 {
                    crate::structural_ops::reanchor_viewport_after_filter_change(
                        self,
                        anchor,
                        Some(applied_range),
                    );
                } else {
                    crate::structural_ops::position_viewport_after_filter_apply(
                        self,
                        anchor,
                        applied_range,
                    );
                }
            }
            self.status = self
                .filter_match_summary_for_range(applied_range)
                .unwrap_or_else(|| {
                    if color_count > 0 {
                        if en {
                            format!("Filtered column {} by {} color(s)", col_label(col), color_count)
                        } else {
                            format!("{} 列已按 {} 种颜色筛选", cell_name(0, col), color_count)
                        }
                    } else if en {
                        format!("Cleared color filter on column {}", col_label(col))
                    } else {
                        format!("{} 列已清除颜色筛选", cell_name(0, col))
                    }
                });
            // 保持筛选面板打开，方便用户连续勾选多种颜色（如 7月 + 8月）
            self.dialogs.data.filter_popup = Some(st);
            return;
        }
        if let Some(c) = crit_req {
            let Some(mut next) = self.wb.sheet(si).filter_for_range(range).cloned() else {
                self.dialogs.data.filter_popup = None;
                return;
            };
            let before = next.clone();
            let is_clear_crit = c.is_none();
            match c {
                Some(crit) => {
                    next.criteria.insert(col, crit);
                    next.allows.remove(&col);
                    next.date_groups.remove(&col);
                    next.top_filters.remove(&col);
                    next.dynamic_filters.remove(&col);
                    next.color_filters.remove(&col);
                    next.multi_color_filters.remove(&col);
                }
                None => {
                    next.criteria.remove(&col);
                }
            }
            maybe_expand_ordinary(&mut next, &before);
            let applied_range = next.range;
            if next != before {
                let anchor =
                    crate::structural_ops::capture_filter_viewport_anchor(self, Some(applied_range));
                let before_filter_dirty = self.wb.sheet(si).filter_dirty;
                let Some((before_filter, before_hidden, _)) =
                    self.wb.apply_filter_for_range(si, range, Some(next))
                else {
                    return;
                };
                if !self.record_filter_undo_for_range(
                    tr("自定义筛选", "Custom Filter"),
                    before_filter,
                    before_hidden,
                    before_filter_dirty,
                    false,
                    applied_range,
                ) {
                    return;
                }
                if is_clear_crit {
                    crate::structural_ops::reanchor_viewport_after_filter_change(
                        self,
                        anchor,
                        Some(applied_range),
                    );
                } else {
                    crate::structural_ops::position_viewport_after_filter_apply(
                        self,
                        anchor,
                        applied_range,
                    );
                }
            }
            self.status = self
                .filter_match_summary_for_range(applied_range)
                .unwrap_or_else(|| {
                    if en {
                        format!("Applied custom filter to column {}", col_label(col))
                    } else {
                        format!("{} 列已按条件筛选", cell_name(0, col))
                    }
                });
            self.dialogs.data.filter_popup = None;
            return;
        }
        if apply {
            // A checklist does not encode numeric predicates or sub-day timestamps.
            // Preserve the original filter unless the user actually edited a choice.
            let has_value_edit_draft = only_item_idx.is_some()
                || !st.search.trim().is_empty()
                || !st.changed_choices.is_empty()
                || st.list.has_bulk_draft()
                || st.selection_touched;
            if !has_value_edit_draft && date_only_req.is_none()
                && !(st.date_mode && has_dates && st.date_selection_changed())
            {
                self.dialogs.data.filter_popup = None;
                return;
            }
            if st.date_mode && has_dates {
                let total_days: usize = st
                    .meta
                    .as_ref()
                    .map(|m| m.dates.values().flat_map(|ms| ms.values()).map(|ds| ds.len()).sum())
                    .unwrap_or(0);
                let query = st.search.trim().to_lowercase();
                let date_only_active = date_only_req.is_some();
                let (final_dates, final_include_blanks) =
                    if let Some((only_dates, only_blanks)) = date_only_req {
                        (only_dates, date_has_blanks && only_blanks)
                    } else if query.is_empty() {
                    (
                        st.date_selected.clone(),
                        date_has_blanks && st.list.date_include_blanks,
                    )
                } else {
                    if st.list.date_search_query != query {
                        st.list.date_search_query = query.clone();
                        st.list.date_search_unchecked.clear();
                        st.list.date_search_blank_unchecked = false;
                    }
                    let compiled = filter_choices::CompiledDateQuery::compile(&query);
                    let mut visible_set = std::collections::HashSet::new();
                    if let Some(m) = st.meta.as_ref() {
                        for (&y, ms) in &m.dates {
                            for (&mo, ds) in ms {
                                for &d in ds {
                                    if compiled.matches(y, mo, d) {
                                        visible_set.insert((y, mo, d));
                                    }
                                }
                            }
                        }
                    }
                    let blank_vis = date_has_blanks && filter_choices::date_blank_matches_query(&query);
                    if !st.list.add_search_to_selection {
                        let kept: std::collections::HashSet<(i32, u32, u32)> = visible_set
                            .into_iter()
                            .filter(|k| !st.list.date_search_unchecked.contains(k))
                            .collect();
                        let kept_blank = blank_vis && !st.list.date_search_blank_unchecked;
                        (kept, kept_blank)
                    } else {
                        let mut kept: std::collections::HashSet<(i32, u32, u32)> = st
                            .date_selected
                            .iter()
                            .copied()
                            .filter(|k| !visible_set.contains(k))
                            .collect();
                        for k in visible_set {
                            if !st.list.date_search_unchecked.contains(&k) {
                                kept.insert(k);
                            }
                        }
                        let kept_blank = if blank_vis {
                            !st.list.date_search_blank_unchecked
                        } else {
                            date_has_blanks && st.list.date_include_blanks
                        };
                        (kept, kept_blank)
                    }
                };
                let all_dates_on = final_dates.len() == total_days;
                // Even selecting every day explicitly can exclude non-date values.
                let has_other_values = st.meta.as_ref().is_some_and(|m| {
                    let total: u64 = m.fill_color_counts.iter().copied().map(u64::from).sum();
                    let dates: u64 = m.date_counts.values().copied().map(u64::from).sum();
                    total > dates + u64::from(m.blank_count)
                });
                let all_on = all_dates_on && (!date_has_blanks || final_include_blanks)
                    && !(has_other_values && (date_only_active || !query.is_empty()));
                let replace_color =
                    date_only_active || !all_on || !query.is_empty() || st.selection_touched;
                let mut applied_range = range;
                if let Some(mut next) = self.wb.sheet(si).filter_for_range(range).cloned() {
                    let before = next.clone();
                    next.criteria.remove(&col);
                    next.top_filters.remove(&col);
                    next.dynamic_filters.remove(&col);
                    if replace_color {
                        next.color_filters.remove(&col);
                        next.multi_color_filters.remove(&col);
                    }
                    if all_on {
                        next.date_groups.remove(&col);
                        next.allows.remove(&col);
                    } else if final_dates.is_empty() {
                        next.date_groups.remove(&col);
                        let mut blanks_set = std::collections::HashSet::new();
                        if final_include_blanks {
                            blanks_set.insert(String::new());
                        }
                        next.allows.insert(col, blanks_set);
                    } else {
                        let mut items: Vec<sheetcore::sort_filter::DateGroupItem> = final_dates
                            .iter()
                            .map(|&(y, m, d)| sheetcore::sort_filter::DateGroupItem {
                                year: y,
                                month: Some(m),
                                day: Some(d),
                                clock: Default::default(),
                            })
                            .collect();
                        items.sort();
                        next.date_groups.insert(col, items);
                        if final_include_blanks {
                            let mut blanks_set = std::collections::HashSet::new();
                            blanks_set.insert(String::new());
                            next.allows.insert(col, blanks_set);
                        } else {
                            next.allows.remove(&col);
                        }
                    }
                    maybe_expand_ordinary(&mut next, &before);
                    applied_range = next.range;
                    if next != before {
                        let anchor = crate::structural_ops::capture_filter_viewport_anchor(
                            self,
                            Some(applied_range),
                        );
                        let before_filter_dirty = self.wb.sheet(si).filter_dirty;
                        let Some((before_filter, before_hidden, _)) =
                            self.wb.apply_filter_for_range(si, range, Some(next))
                        else {
                            return;
                        };
                        if !self.record_filter_undo_for_range(
                            tr("日期筛选", "Date Filter"),
                            before_filter,
                            before_hidden,
                            before_filter_dirty,
                            false,
                            applied_range,
                        ) {
                            return;
                        }
                        if all_on && replace_color {
                            crate::structural_ops::reanchor_viewport_after_filter_change(
                                self,
                                anchor,
                                Some(applied_range),
                            );
                        } else {
                            crate::structural_ops::position_viewport_after_filter_apply(
                                self,
                                anchor,
                                applied_range,
                            );
                        }
                    }
                }
                self.status = self
                    .filter_match_summary_for_range(applied_range)
                    .unwrap_or_else(|| {
                        if all_on {
                            if en {
                                format!("Cleared date filter on column {}", col_label(col))
                            } else {
                                format!("{} 列已取消日期筛选", cell_name(0, col))
                            }
                        } else if final_dates.is_empty() && final_include_blanks {
                            if en {
                                format!("Filtered column {} (blanks only)", col_label(col))
                            } else {
                                format!("{} 列已筛选（仅空白）", cell_name(0, col))
                            }
                        } else if final_include_blanks {
                            if en {
                                format!(
                                    "Filtered column {} by date ({} date(s) and blanks)",
                                    col_label(col),
                                    final_dates.len()
                                )
                            } else {
                                format!(
                                    "{} 列已按日期筛选（保留 {} 个日期及空白）",
                                    cell_name(0, col),
                                    final_dates.len()
                                )
                            }
                        } else if en {
                            format!(
                                "Filtered column {} by date ({} date(s))",
                                col_label(col),
                                final_dates.len()
                            )
                        } else {
                            format!(
                                "{} 列已按日期筛选（保留 {} 个日期）",
                                cell_name(0, col),
                                final_dates.len()
                            )
                        }
                    });
                return;
            }
            let (allowed, all_on, count) = if let Some(idx) = only_item_idx {
                std::mem::take(&mut st.list).into_only_item_for_apply(idx)
            } else {
                std::mem::take(&mut st.list).into_allowed_set_for_apply(&st.search)
            };
            let replace_color = !all_on || has_value_edit_draft;
            let mut applied_range = range;
            if let Some(mut next) = self.wb.sheet(si).filter_for_range(range).cloned() {
                let before = next.clone();
                next.criteria.remove(&col);
                next.date_groups.remove(&col);
                next.top_filters.remove(&col);
                next.dynamic_filters.remove(&col);
                if replace_color {
                    next.color_filters.remove(&col);
                    next.multi_color_filters.remove(&col);
                }
                if all_on {
                    next.allows.remove(&col);
                } else {
                    next.allows.insert(col, allowed);
                }
                maybe_expand_ordinary(&mut next, &before);
                applied_range = next.range;
                if next != before {
                    let anchor = crate::structural_ops::capture_filter_viewport_anchor(
                        self,
                        Some(applied_range),
                    );
                    let before_filter_dirty = self.wb.sheet(si).filter_dirty;
                    let Some((before_filter, before_hidden, _)) =
                        self.wb.apply_filter_for_range(si, range, Some(next))
                    else {
                        return;
                    };
                    if !self.record_filter_undo_for_range(
                        tr("自动筛选", "AutoFilter"),
                        before_filter,
                        before_hidden,
                        before_filter_dirty,
                        false,
                        applied_range,
                    ) {
                        return;
                    }
                    if all_on && replace_color {
                        crate::structural_ops::reanchor_viewport_after_filter_change(
                            self,
                            anchor,
                            Some(applied_range),
                        );
                    } else {
                        crate::structural_ops::position_viewport_after_filter_apply(
                            self,
                            anchor,
                            applied_range,
                        );
                    }
                }
            }
            self.status = self
                .filter_match_summary_for_range(applied_range)
                .unwrap_or_else(|| {
                    if all_on {
                        if en {
                            format!("Cleared filter on column {}", col_label(col))
                        } else {
                            format!("{} 列已取消筛选", cell_name(0, col))
                        }
                    } else if en {
                        format!("Filtered column {} ({} value(s) kept)", col_label(col), count)
                    } else {
                        format!("{} 列已筛选（保留 {} 个值）", cell_name(0, col), count)
                    }
                });
            return;
        }
        if cancel {
            self.dialogs.data.filter_popup = None;
            return;
        }
        if !crit_open {
            if escape_pressed {
                st.crit_dlg = None;
            } else {
                crit_close = true;
            }
        }
        if crit_close {
            self.dialogs.data.filter_popup = None;
            return;
        }
        // 还开着：写回状态
        self.dialogs.data.filter_popup = Some(st);
    }
}

#[cfg(test)]
mod selection_edit_ui_tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn m6_ribbon_selection_edits_dispatch_all_five_commands_on_multiple_ranges() {
        let _env = TestEnv::new("m6-ribbon-selection-edits");
        let actions = crate::ribbon::tests::xml_actions();
        for id in [
            "SelectionUppercase", "SelectionLowercase", "SelectionMultiply",
            "SelectionDivide", "SelectionNumberFormat",
        ] {
            assert!(actions.iter().any(|action| action == id), "{id}");
        }
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        for (col, value) in [
            (0, Value::Text("Ab".into())),
            (1, Value::Number(4.0)),
            (2, Value::Number(7.0)),
            (3, Value::Text("Cd".into())),
            (4, Value::Number(8.0)),
        ] {
            app.wb.sheets[0].set(0, col, Cell { value, formula: None });
        }
        app.sel = (0, 0);
        app.sel_end = (0, 1);
        app.doc.view.extra_sel = vec![(0, 3, 0, 4)];
        app.ribbon_action("SelectionUppercase", &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("AB".into()));
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("CD".into()));
        app.ribbon_action("SelectionLowercase", &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("ab".into()));
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("cd".into()));
        app.ribbon_action("SelectionMultiply", &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(4.0));
        assert!(app.submit_selection_edit_dialog(&ctx, " 2.5 ", false));
        assert!(!app.submit_selection_edit_dialog(&ctx, "2.5", false));
        assert_eq!(app.wb.sheet(0).value(0, 4), Value::Number(20.0));
        app.ribbon_action("SelectionDivide", &ctx);
        assert!(app.submit_selection_edit_dialog(&ctx, "-2", false));
        app.ribbon_action("SelectionNumberFormat", &ctx);
        assert!(app.submit_selection_edit_dialog(&ctx, "3", true));
        let sh = app.wb.sheet(0);
        for (col, expected) in [(1, -5.0), (4, -10.0)] {
            assert_eq!(sh.value(0, col), Value::Number(expected));
            assert_eq!(app.wb.styles.get(sh.style_of(0, col)).format, "#,##0.000");
        }
        assert_eq!(sh.value(0, 2), Value::Number(7.0));
        assert_eq!(sh.style_of(0, 2), 0);
        assert_eq!(app.undo.depth(), (5, 0));
    }

    #[test]
    fn m6_selection_dialog_rejects_invalid_parameters_and_target_changes() {
        let _env = TestEnv::new("m6-selection-target");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(8.0), formula: None });
        app.ribbon_action("SelectionDivide", &ctx);
        for bad in ["", "NaN", "-0", "inf", "x"] {
            assert!(!app.submit_selection_edit_dialog(&ctx, bad, false));
            assert!(!app.selection_edit_draft(&ctx).unwrap().error.is_empty());
        }
        app.doc.view.extra_sel.push((0, 2, 0, 2));
        assert!(!app.submit_selection_edit_dialog(&ctx, "2", false));
        app.doc.view.extra_sel.clear();
        assert!(!app.submit_selection_edit_dialog(&ctx, "2", false));
        app.ribbon_action("SelectionMultiply", &ctx);
        app.doc_uid += 1;
        assert!(!app.submit_selection_edit_dialog(&ctx, "2", false));
        app.ribbon_action("SelectionNumberFormat", &ctx);
        for bad in ["3.1", "16", "-1"] {
            assert!(!app.submit_selection_edit_dialog(&ctx, bad, true));
        }
        assert_eq!(app.undo.depth(), (0, 0));
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(8.0));
        assert!(app.submit_selection_edit_dialog(&ctx, "0", false));
        assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).format, "0");
    }

    #[test]
    fn m6_selection_dialog_enter_and_escape_stay_out_of_grid() {
        let _env = TestEnv::new("m6-selection-keys");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.begin_edit(Some("8".into()));
        for (key, expected) in [(egui::Key::Escape, 8.0), (egui::Key::Enter, 24.0)] {
            app.ribbon_action("SelectionMultiply", &ctx);
            assert!(app.editing.is_none());
            for _ in 0..2 {
                let _ = ctx.run(Default::default(), |ctx| app.selection_edit_dialog(ctx));
            }
            assert!(ui_kit::is_dialog_blocking(&ctx));
            let input = egui::RawInput {
                events: vec![
                    egui::Event::Text("3".into()),
                    egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| app.selection_edit_dialog(ctx));
            assert!(app.selection_edit_draft(&ctx).is_none());
            assert!(!ctx.input(|i| i.key_pressed(key)));
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(expected));
        }
    }

    #[test]
    fn autofilter_date_tree_popup_renders_virtualized_and_caches_across_frames() {
        let _env = TestEnv::new("autofilter-date-tree-virtualized");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("日期".into()), formula: None });
            let mut r = 1u32;
            for y in 2023..=2026 {
                for m in 1..=6u32 {
                    for d in [1u32, 15] {
                        let serial = sheetcore::formula::functions::date_to_serial_in(
                            sheetcore::model::DateSystem::D1900,
                            y,
                            m,
                            d,
                        )
                        .unwrap();
                        sh.set(r, 0, Cell { value: Value::Number(serial), formula: None });
                        sh.set_style(r, 0, date_sid);
                        r += 1;
                    }
                }
            }
            sh.filter = Some(sheetcore::sort_filter::Filter::new(0, 0, r - 1, 0));
        }
        let range = app.wb.sheet(0).filter.as_ref().unwrap().range;
        let mut popup = crate::FilterPopup::open_for_range(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            range,
            0,
            egui::pos2(20.0, 20.0),
            None,
        )
        .expect("open filter popup");
        let meta = sheetcore::sort_filter::collect_column_dates_and_colors(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            range,
            0,
        );
        popup.set_filter_meta(app.wb.sheet(0).filter.as_ref().unwrap(), meta);
        assert!(popup.date_mode);
        app.dialogs.data.filter_popup = Some(popup);

        // Render 4 steady frames -> date tree cache must build exactly ONCE and never rebuild.
        for _ in 0..4 {
            let _ = ctx.run(Default::default(), |ctx| {
                app.filter_dialog(ctx);
            });
        }
        let pop = app.dialogs.data.filter_popup.as_ref().expect("popup stays open");
        assert_eq!(pop.list.date_tree.tree_rebuilds, 1);
        assert_eq!(pop.list.date_tree.flat_rebuilds, 1);
        assert_eq!(pop.list.date_tree.count_rebuilds, 1);
        assert_eq!(pop.list.date_tree.total_days, 4 * 6 * 2);

        // Search narrows visible days and rebuilds tree once.
        app.dialogs.data.filter_popup.as_mut().unwrap().search = "2026-06".into();
        for _ in 0..3 {
            let _ = ctx.run(Default::default(), |ctx| {
                app.filter_dialog(ctx);
            });
        }
        let pop = app.dialogs.data.filter_popup.as_ref().expect("popup stays open");
        assert_eq!(pop.list.date_tree.tree_rebuilds, 2);
        assert_eq!(pop.list.date_tree.visible_days.len(), 2);
    }

    #[test]
    fn autofilter_date_tree_hover_only_this_item_filters_year_month_day_and_blanks() {
        let _env = TestEnv::new("autofilter-date-tree-hover-only");
        fn find_text_rect(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Rect>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text == needle && out.is_none() {
                            *out = Some(ts.visual_bounding_rect());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_rect(inner, needle, out),
                    _ => {}
                }
            }
        }
        let locate = |out: &egui::FullOutput, needle: &str| -> Option<egui::Rect> {
            let mut found = None;
            for clipped in &out.shapes {
                find_text_rect(std::slice::from_ref(&clipped.shape), needle, &mut found);
                if found.is_some() {
                    break;
                }
            }
            found
        };

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("日期".into()), formula: None });
            for (r, ymd) in [
                (1u32, (2025, 5, 10)),
                (2, (2025, 5, 20)),
                (3, (2025, 6, 15)),
                (4, (2026, 6, 15)),
            ] {
                let serial = sheetcore::formula::functions::date_to_serial_in(
                    sheetcore::model::DateSystem::D1900,
                    ymd.0,
                    ymd.1,
                    ymd.2,
                )
                .unwrap();
                sh.set(r, 0, Cell { value: Value::Number(serial), formula: None });
                sh.set_style(r, 0, date_sid);
            }
            // Row 5 is blank within the filter range.
            sh.filter = Some(sheetcore::sort_filter::Filter::new(0, 0, 5, 0));
        }

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            )
        };
        let open_date_popup = |app: &mut SheetApp| {
            let range = app.wb.sheet(0).filter.as_ref().unwrap().range;
            let mut popup = crate::FilterPopup::open_for_range(
                app.wb.sheet(0),
                &app.wb.styles,
                app.wb.date_system,
                app.doc_gen,
                range,
                0,
                egui::pos2(40.0, 40.0),
                Some(ctx.clone()),
            )
            .expect("open date filter popup");
            let meta = sheetcore::sort_filter::collect_column_dates_and_colors(
                app.wb.sheet(0),
                &app.wb.styles,
                app.wb.date_system,
                range,
                0,
            );
            popup.set_filter_meta(app.wb.sheet(0).filter.as_ref().unwrap(), meta);
            assert!(popup.date_mode);
            app.dialogs.data.filter_popup = Some(popup);
            let _ = run(app, vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))]);
            run(app, vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))])
        };
        let click_at = |app: &mut SheetApp, pos: egui::Pos2| {
            let _ = run(app, vec![egui::Event::PointerMoved(pos)]);
            let _ = run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            )
        };

        // Header clicks change only the draft. Even a collapsed year consists of distinct days.
        let mut frame = open_date_popup(&mut app);
        for (label, expected) in [("重复项", 0), ("唯一项", 4), ("反选", 0)] {
            let button = locate(&frame, label).expect("date bulk selection button");
            frame = click_at(&mut app, button.center());
            let pop = app.dialogs.data.filter_popup.as_ref().unwrap();
            assert_eq!(pop.date_selected.len(), expected);
            assert_eq!(pop.list.date_include_blanks, expected != 0);
            assert!(app.wb.sheet(0).hidden_rows.is_empty());
        }

        // 1. Not hovered -> hidden; hovering "(全选日期)" must NOT show 「仅筛选此项」.
        let out = open_date_popup(&mut app);
        assert!(locate(&out, "仅筛选此项").is_none());
        let all_rect = locate(&out, "(全选日期)").expect("(全选日期) row");
        let out_all = run(&mut app, vec![egui::Event::PointerMoved(all_rect.center())]);
        assert!(locate(&out_all, "仅筛选此项").is_none());

        // 2. Year node: hover "2025年" -> click 「仅筛选此项」 -> only rows 1..=3 visible (row 4 & blank row 5 hidden).
        let y2025_rect = locate(&out_all, "2025年").expect("2025年 row");
        let out_hov_y = run(&mut app, vec![egui::Event::PointerMoved(y2025_rect.center())]);
        let only_y = locate(&out_hov_y, "仅筛选此项").expect("仅筛选此项 on 2025年");
        let _ = click_at(&mut app, only_y.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        {
            let sh = app.wb.sheet(0);
            assert!(!sh.hidden_rows.contains(&1) && !sh.hidden_rows.contains(&2) && !sh.hidden_rows.contains(&3));
            assert!(sh.hidden_rows.contains(&4) && sh.hidden_rows.contains(&5));
        }
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).hidden_rows.is_empty());

        // 3. Month node: expand 2025 -> hover "5月" -> click 「仅筛选此项」 -> only rows 1 & 2 visible.
        app.dialogs.data.filter_expanded_years.insert(2025);
        let out_m = open_date_popup(&mut app);
        let m5_rect = locate(&out_m, "5月").expect("5月 row");
        let out_hov_m = run(&mut app, vec![egui::Event::PointerMoved(m5_rect.center())]);
        let only_m = locate(&out_hov_m, "仅筛选此项").expect("仅筛选此项 on 5月");
        let _ = click_at(&mut app, only_m.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        {
            let sh = app.wb.sheet(0);
            assert!(!sh.hidden_rows.contains(&1) && !sh.hidden_rows.contains(&2));
            assert!(sh.hidden_rows.contains(&3) && sh.hidden_rows.contains(&4) && sh.hidden_rows.contains(&5));
        }

        // 4. Day node: expand 2025/5 -> hover "20日" -> click 「仅筛选此项」 -> only row 2 visible.
        app.dialogs.data.filter_expanded_months.insert((2025, 5));
        let out_d = open_date_popup(&mut app);
        let d20_rect = locate(&out_d, "20日").expect("20日 row");
        let out_hov_d = run(&mut app, vec![egui::Event::PointerMoved(d20_rect.center())]);
        let only_d = locate(&out_hov_d, "仅筛选此项").expect("仅筛选此项 on 20日");
        let _ = click_at(&mut app, only_d.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        {
            let sh = app.wb.sheet(0);
            assert!(sh.hidden_rows.contains(&1));
            assert!(!sh.hidden_rows.contains(&2), "2025-05-20 row 2 must stay visible");
            assert!(sh.hidden_rows.contains(&3) && sh.hidden_rows.contains(&4) && sh.hidden_rows.contains(&5));
        }

        // 5. Blanks node: collapse years, hover "(空白)" -> click 「仅筛选此项」 -> only blank row 5 visible.
        app.dialogs.data.filter_expanded_years.clear();
        app.dialogs.data.filter_expanded_months.clear();
        let out_b = open_date_popup(&mut app);
        let blank_rect = locate(&out_b, "(空白)").expect("(空白) row");
        let out_hov_b = run(&mut app, vec![egui::Event::PointerMoved(blank_rect.center())]);
        let only_b = locate(&out_hov_b, "仅筛选此项").expect("仅筛选此项 on (空白)");
        let _ = click_at(&mut app, only_b.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        {
            let sh = app.wb.sheet(0);
            assert!((1..=4).all(|r| sh.hidden_rows.contains(&r)));
            assert!(!sh.hidden_rows.contains(&5), "blank row 5 must stay visible");
        }

        // 6. Search active + add_search_to_selection=true: clicking 「仅筛选此项」 on "15日" under "2026-06" isolates ONLY row 4.
        let _ = open_date_popup(&mut app);
        {
            let pop = app.dialogs.data.filter_popup.as_mut().unwrap();
            pop.search = "2026-06".into();
            pop.list.add_search_to_selection = true;
        }
        let out_s = run(&mut app, vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))]);
        let d15_rect = locate(&out_s, "15日").expect("15日 row in search");
        let out_hov_s = run(&mut app, vec![egui::Event::PointerMoved(d15_rect.center())]);
        let only_s = locate(&out_hov_s, "仅筛选此项").expect("仅筛选此项 on searched 15日");
        let _ = click_at(&mut app, only_s.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        {
            let sh = app.wb.sheet(0);
            assert!(sh.hidden_rows.contains(&1) && sh.hidden_rows.contains(&2) && sh.hidden_rows.contains(&3));
            assert!(!sh.hidden_rows.contains(&4), "2026-06-15 row 4 must stay visible");
            assert!(sh.hidden_rows.contains(&5), "blank row 5 must be hidden even when add_search_to_selection was true");
        }
    }

    #[test]
    fn advanced_filter_392_snapshots_only_the_matched_data_table_output() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::{
            Cell, Value,
            formula::recalc_all_force,
            tx::{TxIntent, WorkbookTx},
            xlsx,
        };
        let env = crate::test_env::TestEnv::new("filter-table-tail-392");
        env.sc("SC_AUTO_SHARE", "0");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let num = |v| Cell {
            value: Value::Number(v),
            formula: None,
        };
        let text = |s: &str| Cell {
            value: Value::text(s),
            formula: None,
        };
        let sh = app.wb.fixture_sheet_mut(0);
        sh.set(0, 0, num(1.));
        sh.set(0, 3, text("Amount"));
        sh.set(
            1,
            3,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*10".into()),
            },
        );
        sh.set(2, 2, num(3.));
        sh.set(3, 2, num(6.));
        sh.set(0, 5, text("Amount"));
        sh.set(1, 5, text(">40"));
        sh.set(2, 7, num(77.));
        recalc_all_force(&mut app.wb);
        let rect = (2, 3, 3, 3);
        let cells =
            sheetcore::formula::compute_data_table_snapshot(&app.wb, 0, rect, "=TABLE(,A1)");
        WorkbookTx::execute(
            &mut app.wb,
            TxIntent::DataTable {
                sheet: 0,
                out_rect: rect,
                cells,
            },
            (0, 2, 3),
        )
        .unwrap();
        recalc_all_force(&mut app.wb);
        assert_eq!(app.wb.sheet(0).value(3, 3), Value::Number(60.));
        app.apply_adv_filter_dlg(&AdvFilterDlg {
            list_range: "D1:D4".into(),
            criteria_range: "F1:F2".into(),
            copy_to: "H1".into(),
            in_place: false,
            unique_only: false,
            msg: String::new(),
        })
        .unwrap();
        let check = |w: &sheetcore::Workbook| {
            let s = w.sheet(0);
            assert_eq!(s.value(1, 7), Value::Number(60.));
            assert!(s.formula_of(1, 7).is_none());
            assert_eq!(s.value(2, 7), Value::Number(77.));
            assert!(
                s.formula_of(3, 3)
                    .is_some_and(sheetcore::formula::is_table_formula)
            );
        };
        check(&app.wb);
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).value(1, 7).is_empty());
        assert!(app.apply_undo(true));
        recalc_all_force(&mut app.wb);
        check(&app.wb);
        let p = env.path("adv-table-392.xlsx");
        xlsx::save_atomic(&p, &app.wb).unwrap();
        let mut reopened = xlsx::load(&p).unwrap();
        recalc_all_force(&mut reopened);
        check(&reopened);
        env.retain_xlsx("adv-table-392", &p);
    }

    #[test]
    fn advanced_filter_392_only_selected_results_survive_recalc_and_redo() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::{Cell, Value, Workbook, formula::recalc_all_force, xlsx};
        let env = crate::test_env::TestEnv::new("adv-filter-392");
        let ctx = egui::Context::default();
        for (case, rule, items) in [
            ("all", ">0", &[1., 2.][..]),
            ("first", "<2", &[1.]),
            ("last", ">1", &[2.]),
            ("fixed", ">0", &[1.]),
        ] {
            let mut app = SheetApp::new_with_context(&ctx, None);
            let sh = app.wb.fixture_sheet_mut(0);
            for col in [0, 5] {
                sh.set(
                    0,
                    col,
                    Cell {
                        value: Value::text("Amount"),
                        formula: None,
                    },
                );
            }
            sh.set(
                1,
                5,
                Cell {
                    value: Value::text(rule),
                    formula: None,
                },
            );
            sh.set(
                1,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=SEQUENCE(2)".into()),
                },
            );
            if case == "fixed" {
                sh.arrays
                    .push((sheetcore::CellRef::new(1, 0), (1, 0, 1, 0)));
            }
            sh.set(
                3,
                3,
                Cell {
                    value: Value::Number(77.0),
                    formula: None,
                },
            );
            recalc_all_force(&mut app.wb);
            app.apply_adv_filter_dlg(&AdvFilterDlg {
                list_range: "A1:A3".into(),
                criteria_range: "F1:F2".into(),
                copy_to: "D1".into(),
                in_place: false,
                unique_only: false,
                msg: String::new(),
            })
            .unwrap();
            let check = |w: &Workbook| {
                let s = w.sheet(0);
                assert_eq!(s.input_state(2, 0).is_spill_tail(), case != "fixed");
                for (i, &amount) in items.iter().enumerate() {
                    assert_eq!(s.value(i as u32 + 1, 3), Value::Number(amount));
                    assert!(s.formula_of(i as u32 + 1, 3).is_none());
                }
                if items.len() == 1 {
                    assert!(s.value(2, 3).is_empty());
                }
                assert_eq!(s.value(3, 3), Value::Number(77.0));
            };
            check(&app.wb);
            assert!(app.apply_undo(false));
            assert!(app.wb.sheet(0).value(1, 3).is_empty());
            assert!(app.apply_undo(true));
            recalc_all_force(&mut app.wb);
            check(&app.wb);
            let key = format!("adv392-{case}");
            let path = env.path(&format!("{key}.xlsx"));
            xlsx::save_atomic(&path, &app.wb).unwrap();
            let mut disk = xlsx::load(&path).unwrap();
            recalc_all_force(&mut disk);
            check(&disk);
            env.retain_xlsx(&key, &path);
        }
    }

    #[test]
    fn c3_copy_to_adv_filter_preflight_rich_undo_noop_and_collab_broadcast() {
        use sheetcore::protection::{ProtPerms, SheetProtection};
        use sheetcore::richtext::RichRun;
        use sheetcore::style::CellStyle;

        let env = crate::test_env::TestEnv::new("c3-adv-filter-copy-to");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let bold_id = app.wb.styles.intern(CellStyle {
            bold: true,
            ..Default::default()
        });
        let unlocked_id = app.wb.styles.intern(CellStyle {
            locked: false,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Score".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("Alice".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(90.0), formula: None });
            sh.set_style(1, 0, bold_id);
            sh.set(2, 0, Cell { value: Value::Text("Bob".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(40.0), formula: None });
            // Criteria D1:D2 -> Score > 50 (matches header + Alice => 2x2 output)
            sh.set(0, 3, Cell { value: Value::Text("Score".into()), formula: None });
            sh.set(1, 3, Cell { value: Value::Text(">50".into()), formula: None });
        }
        app.wb.dirty = false;
        let clean_gen = app.doc_gen;

        // 1. Reject overlap with PivotTable (zero side effects).
        let mut pv = sheetcore::pivot_engine::PivotTableModel::new(
            "P1".into(),
            "Sheet1".into(),
            Some(app.wb.sheets[0].identity),
            0,
            (0, 5),
            sheetcore::pivot_multi::PivotSpec2 {
                source: (0, 0, 2, 1),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: Default::default(),
            },
        );
        pv.rect = (0, 5, 2, 6);
        app.wb.pivots.push(pv);
        let dlg_f1 = AdvFilterDlg {
            list_range: "A1:B3".into(),
            criteria_range: "D1:D2".into(),
            copy_to: "F1".into(),
            in_place: false,
            unique_only: false,
            msg: String::new(),
        };
        assert!(app.apply_adv_filter_dlg(&dlg_f1).is_err());
        assert!(!app.wb.dirty && app.doc_gen == clean_gen);
        app.wb.pivots.clear();

        // 2. Reject overlap with `sheet.merges` (zero side effects).
        app.wb.sheet_mut(0).merges.push((1, 5, 1, 6));
        assert!(app.apply_adv_filter_dlg(&dlg_f1).is_err());
        assert!(!app.wb.dirty && app.doc_gen == clean_gen);
        app.wb.sheet_mut(0).merges.clear();

        // 3. Reject overlap with `sheet.hidden_rows` (zero side effects).
        app.wb.sheet_mut(0).hidden_rows.insert(1);
        assert!(app.apply_adv_filter_dlg(&dlg_f1).is_err());
        assert!(!app.wb.dirty && app.doc_gen == clean_gen);
        app.wb.sheet_mut(0).hidden_rows.clear();

        // 4. Reject partial CSE array overlap (zero side effects).
        app.wb.sheet_mut(0).arrays.push((sheetcore::CellRef::new(0, 5), (0, 5, 3, 6)));
        assert!(app.apply_adv_filter_dlg(&dlg_f1).is_err());
        assert!(!app.wb.dirty && app.doc_gen == clean_gen);
        app.wb.sheet_mut(0).arrays.clear();

        // 5. Enforce `ProtOp::FormatCells` on protected sheet when styles change.
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..=1u32 {
                for c in 5..=6u32 {
                    sh.set_style(r, c, unlocked_id);
                }
            }
            sh.protection = Some(SheetProtection {
                sheet: true,
                perms: ProtPerms {
                    format_cells: false,
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        assert!(app.apply_adv_filter_dlg(&dlg_f1).is_err());
        assert!(!app.wb.dirty && app.doc_gen == clean_gen);
        app.wb.sheet_mut(0).protection = None;
        for r in 0..=1u32 {
            for c in 5..=6u32 {
                app.wb.sheet_mut(0).set_style(r, c, 0);
            }
        }

        // 6. Destination `sheet.rich` is cleared on Copy-To and restored cleanly on Undo;
        //    re-running identical Copy-To is a clean No-Op (wb.dirty stays false, doc_gen unchanged).
        let orig_runs = vec![
            RichRun::plain("Al"),
            RichRun {
                bold: true,
                ..RichRun::plain("ice")
            },
        ];
        app.wb.sheet_mut(0).set(1, 5, Cell { value: Value::Text("Alice".into()), formula: None });
        app.wb.sheet_mut(0).rich.insert((1, 5), orig_runs.clone());
        app.wb.dirty = false;
        assert!(app.apply_adv_filter_dlg(&dlg_f1).is_ok());
        assert_eq!(app.wb.sheet(0).value(0, 5), Value::Text("Name".into()));
        assert_eq!(app.wb.sheet(0).value(1, 5), Value::Text("Alice".into()));
        assert_eq!(app.wb.sheet(0).style_of(1, 5), bold_id);
        assert!(!app.wb.sheet(0).rich.contains_key(&(1, 5)), "Copy-To must clear target rich runs");

        // No-Op rerun must NOT dirty workbook or bump doc_gen.
        app.wb.dirty = false;
        let gen_before_noop = app.doc_gen;
        assert!(app.apply_adv_filter_dlg(&dlg_f1).is_ok());
        assert!(!app.wb.dirty, "No-Op Copy-To must leave wb.dirty == false");
        assert_eq!(app.doc_gen, gen_before_noop, "No-Op Copy-To must not bump doc_gen");

        // Undo restores target `sheet.rich` cleanly!
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).rich.get(&(1, 5)), Some(&orig_runs));

        // 7. Collab room broadcasts both cells AND styles to remote peer.
        let (mut host, mut guest) = crate::data_reorder::sort_apps_with_baseline(&env, |wb| {
            let b = wb.styles.intern(CellStyle {
                bold: true,
                ..Default::default()
            });
            let sh = wb.sheet_mut(0);
            sh.set(0, 3, Cell { value: Value::Text("Name".into()), formula: None });
            sh.set(0, 4, Cell { value: Value::Text("Score".into()), formula: None });
            sh.set(1, 3, Cell { value: Value::Text("Alice".into()), formula: None });
            sh.set(1, 4, Cell { value: Value::Number(90.0), formula: None });
            sh.set_style(1, 3, b);
            sh.set(2, 3, Cell { value: Value::Text("Bob".into()), formula: None });
            sh.set(2, 4, Cell { value: Value::Number(40.0), formula: None });
            sh.set(0, 6, Cell { value: Value::Text("Score".into()), formula: None });
            sh.set(1, 6, Cell { value: Value::Text(">50".into()), formula: None });
        });
        host.apply_adv_filter_dlg(&AdvFilterDlg {
            list_range: "D1:E3".into(),
            criteria_range: "G1:G2".into(),
            copy_to: "I1".into(),
            in_place: false,
            unique_only: false,
            msg: String::new(),
        })
        .expect("collab host Copy-To must succeed");
        crate::data_reorder::until(&mut host, &mut guest, |_, g| {
            let sh = g.wb.sheet(0);
            sh.value(0, 8) == Value::Text("Name".into())
                && sh.value(1, 8) == Value::Text("Alice".into())
                && sh.value(1, 9) == Value::Number(90.0)
                && g.wb.styles.get(sh.style_of(1, 8)).bold
        });
    }
}

#[cfg(test)]
#[test]
fn data_dialog_pick_replies_only_update_the_requested_draft_field() {
    let _env = crate::test_env::TestEnv::new("data_dialog_pick_replies");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.sel = (4, 2);
    app.sel_end = (1, 2);
    let snapshot = |app: &SheetApp| {
        (app.undo.depth(), app.wb.dirty, app.wb.sheets.len(), app.sheet_idx, app.sel, app.sel_end, app.sel_rects())
    };
    let before = snapshot(&app);
    let reply = |app: &mut SheetApp, show: fn(&mut SheetApp, &egui::Context), field: PickField, text: Option<&str>| {
        let _ = ctx.run(Default::default(), |ctx| show(app, ctx));
        let value = text.map(|v| (v.to_owned(), SheetEditTarget::current(app, app.sel)));
        ui_kit::return_pick(&ctx, field, value);
        let _ = ctx.run(Default::default(), |ctx| show(app, ctx));
        assert!(ui_kit::finish_pick_frame(&ctx).is_none());
        assert_eq!(snapshot(app), before, "{field:?}");
    };

    app.open_adv_filter_dialog();
    app.dialogs.data.adv_filter_dlg.as_mut().unwrap().in_place = false;
    reply(&mut app, SheetApp::adv_filter_dialog, PickField::AdvancedList, Some("A1:C7"));
    reply(&mut app, SheetApp::adv_filter_dialog, PickField::AdvancedCriteria, Some("F1:G2"));
    reply(&mut app, SheetApp::adv_filter_dialog, PickField::AdvancedCopy, Some("J1"));
    reply(&mut app, SheetApp::adv_filter_dialog, PickField::AdvancedCriteria, None);
    let d = app.dialogs.data.adv_filter_dlg.take().unwrap();
    assert_eq!((d.list_range.as_str(), d.criteria_range.as_str(), d.copy_to.as_str()), ("A1:C7", "F1:G2", "J1"));
    assert!(app.dialogs.data.adv_filter_job.is_none());

    app.ribbon_action("Consolidate", &ctx);
    app.dialogs.data.cs_dlg.as_mut().unwrap().sources = "Jan!A1:C7".into();
    reply(&mut app, SheetApp::consolidate_dialog, PickField::Consolidate, Some("Feb!A1:C7"));
    reply(&mut app, SheetApp::consolidate_dialog, PickField::Consolidate, None);
    assert_eq!(app.dialogs.data.cs_dlg.take().unwrap().sources, "Jan!A1:C7\nFeb!A1:C7");

    app.open_data_dlg(1);
    reply(&mut app, SheetApp::data_dialog, PickField::SplitDestination, Some("H4"));
    assert_eq!(app.dialogs.data.data_dlg.take().unwrap().destination, "H4");
    app.ribbon_action("ForecastSheet", &ctx);
    reply(&mut app, SheetApp::forecast_dialog, PickField::Forecast, Some("C3:D9"));
    assert_eq!(app.dialogs.data.fc_dlg.take().unwrap().range, "C3:D9");

    app.ribbon_action("Subtotal", &ctx);
    reply(&mut app, SheetApp::subtotal_dialog, PickField::SubtotalRange, Some("D1:F8"));
    reply(&mut app, SheetApp::subtotal_dialog, PickField::SubtotalGroup, Some("D"));
    reply(&mut app, SheetApp::subtotal_dialog, PickField::SubtotalColumns, Some("E,F"));
    let d = app.dialogs.data.st_dlg.take().unwrap();
    assert_eq!((d.range.as_str(), d.key_col.as_str(), d.value_cols.as_str()), ("D1:F8", "D", "E,F"));

    app.dialogs.data.ff_dlg = Some(FlashDlg {
        target: SheetEditTarget::current(&app, app.sel),
        selection: app.sel_rects(),
        range: "A1:B5".into(),
        src_col: "A".into(),
        dst_col: "B".into(),
        aux_col: String::new(),
        msg: String::new(),
    });
    reply(&mut app, SheetApp::flashfill_dialog, PickField::FlashRange, Some("C2:E9"));
    reply(&mut app, SheetApp::flashfill_dialog, PickField::FlashSource, Some("C"));
    reply(&mut app, SheetApp::flashfill_dialog, PickField::FlashTarget, Some("E"));
    reply(&mut app, SheetApp::flashfill_dialog, PickField::FlashHelper, Some("D"));
    let d = app.dialogs.data.ff_dlg.take().unwrap();
    assert_eq!(
        (d.range.as_str(), d.src_col.as_str(), d.dst_col.as_str(), d.aux_col.as_str()),
        ("C2:E9", "C", "E", "D"),
    );
}

#[cfg(test)]
#[test]
fn consolidate_range_pick_appends_one_line_without_replacing_external_sources() {
    let _env = crate::test_env::TestEnv::new("consolidate_range_pick");
    let external = r"'C:\samples\[before.xlsx]Jan'!A1:B3";
    let picked = "'O''Brien 明细'!C1:D4";
    for ending in ["", "\n", "\r\n"] {
        let mut sources = format!("{external}{ending}");
        append_consolidation_source(&mut sources, picked);
        assert_eq!(sources.lines().collect::<Vec<_>>(), [external, picked]);
        let local = sheetcore::consolidate::parse_source_ref(sources.lines().nth(1).unwrap()).unwrap();
        assert!(local.file.is_none());
        assert_eq!(local.sheet.as_deref(), Some("O'Brien 明细"));
        assert_eq!(local.range, "C1:D4");
    }
    let mut empty = String::new();
    append_consolidation_source(&mut empty, picked);
    assert_eq!(empty, picked);
}

#[cfg(test)]
#[test]
fn consolidate_late_result_cannot_discard_an_edited_label_option() {
    let _env = crate::test_env::TestEnv::new("m03-cons08");
    let _display_guard = _env.chinese_controls();

    _env.sc("SC_AUTO_SHARE", "0");
    for edit in [false, true] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.wb.sheets[0].name = "Src".into();
        for (r, c, value) in [
            (0, 0, Value::Text("区域".into())),
            (0, 1, Value::Text("总量".into())),
            (1, 0, Value::Text("北".into())),
            (1, 1, Value::Number(42.)),
        ] {
            a.wb.sheets[0].set(
                r,
                c,
                Cell {
                    value,
                    formula: None,
                },
            );
        }
        a.wb.sheets.push(sheetcore::Sheet::new("Dst"));
        a.sheet_idx = 1;
        a.ribbon_action("Consolidate", &ctx);
        let src = "Src!A1:B10010";
        a.dialogs.data.cs_dlg.as_mut().unwrap().sources = src.into();
        let mut t = 1.;
        let mut render = |a: &mut SheetApp, events| {
            t += 0.04;
            ctx.run(
                egui::RawInput {
                    events,
                    time: Some(t),
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280., 720.),
                    )),
                    ..Default::default()
                },
                |ctx| a.consolidate_dialog(ctx),
            )
        };
        for _ in 0..10 {
            let _ = render(&mut a, vec![]);
        }
        let outcome = a
            .consolidate_run_with_ctx(
                Some(&ctx),
                src,
                sheetcore::consolidate::ConsFn::Sum,
                true,
                true,
            )
            .unwrap();
        assert_eq!(outcome, crate::ConsRunOutcome::RunningBg);
        let mut point = None;
        let mut go = None;
        for _ in 0..4 {
            let o = render(&mut a, vec![]);
            for (_, n) in &o.platform_output.accesskit_update.as_ref().unwrap().nodes {
                if let Some(s) = n.label()
                    && (s.contains("首行") || s == "确定")
                    && let Some(b) = n.bounds()
                {
                    if s == "确定" {
                        go = Some(n.is_disabled());
                    } else {
                        point = Some(egui::pos2(
                            ((b.x0 + b.x1) / 2.) as f32,
                            ((b.y0 + b.y1) / 2.) as f32,
                        ));
                    }
                }
            }
        }
        println!("delayed polling OK disabled={go:?}, first row={point:?}");

        assert_eq!(go, Some(true));
        assert!(a.dialogs.data.cs_dlg.as_ref().unwrap().row_labels);
        assert!(a.doc.calc.bg_consolidate_rx.is_some());
        let history = a.undo.depth();
        let dirty = a.wb.dirty;
        if edit {
            let p = point.unwrap();
            for pressed in [true, false] {
                let _ = render(
                    &mut a,
                    vec![
                        egui::Event::PointerMoved(p),
                        egui::Event::PointerButton {
                            pos: p,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Default::default(),
                        },
                    ],
                );
            }
            assert!(
                !a.dialogs.data.cs_dlg.as_ref().unwrap().row_labels,
                "this case needs an editable first-row checkbox; if deliberately frozen, verify rejection separately"
            );
        }
        println!(
            "before polling active={} top_row={}",
            a.doc.calc.bg_consolidate_rx.is_some(),
            a.dialogs.data.cs_dlg.as_ref().unwrap().row_labels
        );
        for _ in 0..500 {
            a.poll_async_ui_jobs();
            if a.doc.calc.bg_consolidate_rx.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        assert!(a.doc.calc.bg_consolidate_rx.is_none());
        let path = _env.path(if edit { "edited.xlsx" } else { "control.xlsx" });
        if edit {
            let dlg = a
                .dialogs
                .data
                .cs_dlg
                .as_ref()
                .expect("in-flight edits must not be consumed");
            assert!(!dlg.row_labels);
            assert_eq!(dlg.sources, src);
            assert_eq!((a.undo.depth(), a.wb.dirty), (history, dirty));
            for r in 0..=1 {
                for c in 0..=1 {
                    assert_eq!(a.wb.sheet(1).value(r, c), Value::Empty);
                }
            }
        } else {
            assert!(a.dialogs.data.cs_dlg.is_none());
            assert_eq!(a.wb.display_cell(1, 0, 1), "总量");
            assert_eq!(a.wb.display_cell(1, 1, 0), "北");
            assert_eq!(a.wb.sheet(1).value(1, 1), Value::Number(42.));
            assert_eq!(a.undo.depth(), (history.0 + 1, 0));
            a.do_undo(false);
            assert_eq!(a.wb.sheet(1).value(1, 1), Value::Empty);
            a.do_undo(true);
        }
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        let check = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(
            check.sheet(1).value(1, 1),
            if edit {
                Value::Empty
            } else {
                Value::Number(42.)
            }
        );
        assert_eq!(check.sheet(0).value(1, 1), Value::Number(42.));
    }
}

#[cfg(test)]
mod m5p2b_calc;

#[cfg(test)]
mod m5p2c_n1173;
