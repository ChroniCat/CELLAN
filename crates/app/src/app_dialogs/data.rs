//! Workbook data dialogs and their draft state.

use crate::*;
use crate::selection_edit::SelectionEdit;
use crate::sheet_edit_target::SheetEditTarget;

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
        let input = self.input.trim();
        match self.edit {
            SelectionEdit::Multiply(_) => input.parse().map(SelectionEdit::Multiply).map_err(|_| "请输入乘数"),
            SelectionEdit::Divide(_) => input.parse().map(SelectionEdit::Divide).map_err(|_| "请输入除数"),
            SelectionEdit::NumberFormat { .. } => Ok(SelectionEdit::NumberFormat {
                decimals: input.parse().map_err(|_| "小数位数应为 0 到 15 之间的整数")?,
                thousands: self.thousands,
            }),
            edit => Ok(edit),
        }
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
            self.status = "工作表或选区已变更，请重新选择操作".into();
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
        let (field, hint) = match draft.edit {
            SelectionEdit::Multiply(_) => ("乘数", "例如 1.05"),
            SelectionEdit::Divide(_) => ("除数", "例如 10000"),
            SelectionEdit::NumberFormat { .. } => ("小数位数", "0 到 15"),
            _ => return,
        };
        let is_format = matches!(draft.edit, SelectionEdit::NumberFormat { .. });
        let mut open = true;
        let mut submitted = false;
        let focused = ctx.memory(|m| m.focused());
        let mut enter = false;
        ui_kit::window(ctx, draft.edit.label(), 368.0).open(&mut open).show(ctx, |ui| {
            let target = match draft.rects.as_ref() {
                &[(r, c, rr, cc)] if (r, c) == (rr, cc) => cell_name(r, c),
                &[(r, c, rr, cc)] => range_label((r, c), (rr, cc)),
                ranges => format!("{} 个选区", ranges.len()),
            };
            ui.label(format!("应用到 {target}"));
            ui_kit::field(ui, field, |ui| {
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
                ui.checkbox(&mut draft.thousands, "使用千分位分隔符");
                ui.weak("可设置 0 到 15 位小数，仅改变显示方式。");
            } else {
                ui.weak("仅处理直接输入的数值，跳过公式、文本和筛选隐藏行。");
            }
            if !draft.error.is_empty() {
                ui.colored_label(crate::theme::palette().err_fg, &draft.error);
            }
            ui_kit::footer(ui, |ui| {
                if ui_kit::secondary_button(ui, "取消").clicked() {
                    open = false;
                }
                if (ui_kit::primary_button(ui, "确定").clicked() || enter) && open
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
            if reg.2 > reg.0 || reg.3 > reg.1 {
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
        let config = (dlg.header, dlg.cols.clone(), self.doc_gen, sheet.cell_revision());
        let mut dup = dlg.cached_dup.as_ref().filter(|(key, _)| key == &config).map(|(_, count)| *count);
        if dup.is_none() && !chosen.is_empty() && dlg.preview.is_none() {
            let rect = dlg.rect;
            let header = dlg.header;
            let area = u64::from(rect.2 - rect.0 + 1) * u64::from(rect.3 - rect.1 + 1);
            if area > 100_000 {
                let snapshot = sheet.search_snapshot();
                let columns = chosen.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                let repaint = ctx.clone();
                std::thread::spawn(move || {
                    let count = sheetcore::data_tools::count_duplicates(&snapshot, rect, &columns, header);
                    let _ = tx.send((config, count));
                    repaint.request_repaint();
                });
                dlg.preview = Some(rx);
            } else {
                let count = sheetcore::data_tools::count_duplicates(sheet, rect, &chosen, header);
                dlg.cached_dup = Some((config, count));
                dup = Some(count);
            }
        }
        let mut open = true;
        let mut run = false;
        ui_kit::window(ctx, "删除重复", 360.0)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.checkbox(&mut dlg.header, "数据包含标题");
                ui.separator();
                ui.label("用于判断重复的列：");
                let row_height = ui.spacing().interact_size.y;
                let columns = dlg.cols.len();
                egui::ScrollArea::vertical()
                    .max_height(240.0)
                    .auto_shrink([false, true])
                    .show_rows(
                    ui, row_height, columns.div_ceil(2), |ui, visible| {
                        for row in visible {
                            ui.horizontal(|ui| {
                                for i in row * 2..(row * 2 + 2).min(columns) {
                                    let col = c1 + i as u32;
                                    let name = self.wb.display_cell(self.sheet_idx, dlg.rect.0, col);
                                    let label = if dlg.header && !name.is_empty() {
                                        format!("{} 列（{}）", col_label(col), name)
                                    } else {
                                        format!("{} 列", col_label(col))
                                    };
                                    ui.checkbox(&mut dlg.cols[i], label);
                                }
                            });
                        }
                    },
                );
                ui.separator();
                ui.label(if chosen.is_empty() {
                    "至少要选一列".to_string()
                } else {
                    match dup {
                        Some(0) => "没有重复行".to_string(),
                        Some(count) => format!("预览：将删除 {count} 行重复"),
                        None => "正在计算重复行数…".to_string(),
                    }
                });
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, "执行", !chosen.is_empty(), "取消");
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
        let mut open = true;
        let mut ok = false;
        ui_kit::window(ctx, "ETS 预测工作表", 450.0)
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui_kit::field(ui, "数据区域", |ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut d.range)
                            .desired_width(ui.available_width())
                            .hint_text("A1:B13（时间列+数值列）或 A1:A13"),
                    );
                    ui_kit::autofocus(ui, &r);
                });
                ui_kit::field(ui, "预测期数", |ui| {
                    let mut v = d.periods as f64;
                    if ui_kit::spin(ui, &mut v, 1.0, 120.0, 1.0, 70.0) {
                        d.periods = v as u32;
                    }
                });
                ui_kit::field(ui, "季节周期", |ui| {
                    let mut sv = d.season_len as f64;
                    if ui_kit::spin(ui, &mut sv, 0.0, 52.0, 1.0, 70.0) {
                        d.season_len = sv as usize;
                    }
                    ui.label(egui::RichText::new("0 = 自动检测周期（如 4 季度 / 12 月）").size(11.0).weak());
                });
                ui_kit::field(ui, "置信区间", |ui| {
                    let mut cv = d.confidence as f64;
                    if ui_kit::spin(ui, &mut cv, 50.0, 99.0, 1.0, 70.0) {
                        d.confidence = cv as u8;
                    }
                    ui.label("%");
                });
                ui.label(
                    egui::RichText::new("采用 Holt-Winters 指数平滑（ETS）模型，自动估计水平/趋势/季节性并输出置信上下界与模型评估指标。")
                        .size(11.0)
                        .weak(),
                );
                if !d.msg.is_empty() {
                    ui.label(
                        egui::RichText::new(&d.msg)
                            .size(11.0)
                            .color(theme::palette().err_fg),
                    );
                }
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, "创建", true, "取消");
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
        let mut open = true;
        let mut ok = false;
        ui_kit::window(ctx, "分类汇总", 450.0)
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui_kit::field(ui, "区域", |ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut d.range)
                            .desired_width(ui.available_width())
                            .hint_text("A1:C20（含表头）"),
                    );
                    ui_kit::autofocus(ui, &r);
                });
                ui_kit::field(ui, "分组列", |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut d.key_col)
                            .desired_width(80.0)
                            .hint_text("A"),
                    );
                });
                ui_kit::field(ui, "汇总方式", |ui| {
                    ui_kit::combo_box_custom(ui, "sub_fn", d.funcs.label(), 132.0, |ui, close| {
                        for f in [
                            sheetcore::subtotal::SubFn::Sum,
                            sheetcore::subtotal::SubFn::Average,
                            sheetcore::subtotal::SubFn::Count,
                            sheetcore::subtotal::SubFn::Max,
                            sheetcore::subtotal::SubFn::Min,
                        ] {
                            if ui_kit::combo_option_row(ui, f.label(), d.funcs == f, 120.0).clicked() {
                                d.funcs = f;
                                *close = true;
                            }
                        }
                    });
                });
                ui_kit::field(ui, "汇总列", |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut d.value_cols)
                            .desired_width(160.0)
                            .hint_text("B,C"),
                    );
                });
                ui.checkbox(&mut d.replace_existing, "替换当前分类汇总（取消勾选以支持多级嵌套汇总）");
                ui.checkbox(&mut d.page_break_between_groups, "每组数据分页（自动在组间插入打印分页符）");
                ui.label(
                    egui::RichText::new("同值必须相邻（先按分组列排序）；汇总标签写入分组列，明细自动分级")
                        .size(11.0)
                        .weak(),
                );
                if !d.msg.is_empty() {
                    ui.label(
                        egui::RichText::new(&d.msg)
                            .size(11.0)
                            .color(theme::palette().err_fg),
                    );
                }
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, "确定", true, "取消");
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });
        if ok {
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

    /// 快速填充对话框
    pub(crate) fn flashfill_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.data.ff_dlg.clone() else { return };
        let mut open = true;
        let mut ok = false;
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            self.dialogs.data.ff_dlg = None;
            return;
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
            ok = true;
        }
        ui_kit::window(ctx, "智能快速填充", 430.0)
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let pal = theme::palette();
                ui_kit::field(ui, "区域", |ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut d.range)
                            .desired_width(ui.available_width())
                            .hint_text("A1:C20"),
                    );
                    ui_kit::autofocus(ui, &r);
                });
                let avail_w = ui.available_width();
                let gap = ui.spacing().item_spacing.x;
                let col_input_w = ((avail_w - 64.0 - 44.0 - 44.0 - gap * 5.0 - 16.0) / 3.0)
                    .clamp(40.0, 62.0);
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(64.0, 22.0),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.label(egui::RichText::new("源列").size(12.0).color(pal.text_weak));
                        },
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut d.src_col).desired_width(col_input_w),
                    );
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("目标列").size(12.0).color(pal.text_weak));
                    ui.add(
                        egui::TextEdit::singleline(&mut d.dst_col).desired_width(col_input_w),
                    );
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("辅助列").size(12.0).color(pal.text_weak));
                    ui.add(
                        egui::TextEdit::singleline(&mut d.aux_col)
                            .desired_width(col_input_w)
                            .hint_text("可空"),
                    );
                });
                ui.label(
                    egui::RichText::new("支持提取、拆分、脱敏、日期重组与多列拼接；相邻列可直接按 Ctrl+E 一键填充")
                        .size(11.0)
                        .weak(),
                );
                if !d.msg.is_empty() {
                    ui.label(
                        egui::RichText::new(&d.msg)
                            .size(11.0)
                            .color(pal.err_fg),
                    );
                }
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, "填充", true, "取消");
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });
        if ok {
            match self.flashfill_run(&d.range, &d.src_col, &d.dst_col, &d.aux_col) {
                Ok(_) => self.dialogs.data.ff_dlg = None,
                Err(e) => {
                    d.msg = e;
                    self.dialogs.data.ff_dlg = Some(d);
                }
            }
        } else {
            self.dialogs.data.ff_dlg = if open { Some(d) } else { None };
        }
    }

    /// 合并计算对话框
    pub(crate) fn consolidate_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.data.cs_dlg.clone() else { return };
        let mut open = true;
        let mut ok = false;
        ui_kit::window(ctx, "合并计算", 460.0)
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui_kit::field(ui, "函数", |ui| {
                    ui_kit::combo_box_custom(ui, "cons_fn", d.funcs.label(), 132.0, |ui, close| {
                        for f in [
                            sheetcore::consolidate::ConsFn::Sum,
                            sheetcore::consolidate::ConsFn::Count,
                            sheetcore::consolidate::ConsFn::Average,
                            sheetcore::consolidate::ConsFn::Max,
                            sheetcore::consolidate::ConsFn::Min,
                        ] {
                            if ui_kit::combo_option_row(ui, f.label(), d.funcs == f, 120.0).clicked() {
                                d.funcs = f;
                                *close = true;
                            }
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("引用位置（每行一个，支持外部工作簿）").size(12.0).weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::secondary_button(ui, "添加外部工作簿…").clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("Excel 工作簿", &["xlsx", "xlsm", "xls", "xlsb"])
                                .pick_file()
                            {
                                match sheetcore::xlsx::load(&path) {
                                    Ok(ext_wb) => {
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
                                                format!(
                                                    "{}:{}",
                                                    cell_name(r1, c1),
                                                    cell_name(r2, c2)
                                                )
                                            })
                                            .unwrap_or_else(|| "A1:B10".to_string());
                                        let entry = sheetcore::consolidate::format_external_ref(
                                            &path,
                                            sh_name,
                                            &rng,
                                        );
                                        if !d.sources.trim().is_empty() && !d.sources.ends_with('\n')
                                        {
                                            d.sources.push('\n');
                                        }
                                        d.sources.push_str(&entry);
                                        d.msg.clear();
                                    }
                                    Err(e) => {
                                        d.msg = format!("无法读取外部工作簿：{e}");
                                    }
                                }
                            }
                        }
                    });
                });
                let src_resp = ui.add(
                    egui::TextEdit::multiline(&mut d.sources)
                        .desired_rows(4)
                        .desired_width(f32::INFINITY)
                        .hint_text("一月!A1:B10\n'C:\\path\\[外部.xlsx]Sheet1'!A1:B10"),
                );
                ui_kit::autofocus(ui, &src_resp);
                ui.horizontal(|ui| {
                    ui.checkbox(&mut d.row_labels, "首行（列标签）");
                    ui.checkbox(&mut d.col_labels, "最左列（行标签）");
                });
                ui.label(
                    egui::RichText::new(format!("结果写在当前选中格 {}", cell_name(self.sel.0, self.sel.1)))
                        .size(11.0)
                        .weak(),
                );
                if !d.msg.is_empty() {
                    ui.label(
                        egui::RichText::new(&d.msg)
                            .size(11.0)
                            .color(theme::palette().err_fg),
                    );
                }
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, "确定", true, "取消");
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });
        if ok {
            let src = d.sources.clone();
            match self.consolidate_run(&src, d.funcs, d.row_labels, d.col_labels) {
                Ok(_) => self.dialogs.data.cs_dlg = None,
                Err(e) => {
                    d.msg = e;
                    self.dialogs.data.cs_dlg = Some(d);
                }
            }
        } else {
            self.dialogs.data.cs_dlg = if open { Some(d) } else { None };
        }
    }

    /// 打开高级筛选对话框
    pub(crate) fn open_adv_filter_dialog(&mut self) {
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
        let Some(mut d) = self.dialogs.data.adv_filter_dlg.clone() else { return };
        let mut open = true;
        let mut ok = false;
        ui_kit::window(ctx, "高级筛选", 460.0)
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.radio_value(&mut d.in_place, true, "在原有区域显示筛选结果");
                    ui.radio_value(&mut d.in_place, false, "将筛选结果复制到其他位置");
                });
                ui.add_space(4.0);
                ui_kit::field(ui, "列表区域", |ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut d.list_range)
                            .desired_width(ui.available_width())
                            .hint_text("如 A1:D20（含表头）"),
                    );
                    ui_kit::autofocus(ui, &r);
                });
                ui_kit::field(ui, "条件区域", |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut d.criteria_range)
                            .desired_width(ui.available_width())
                            .hint_text("可留空（仅去重）或填如 F1:G3（同行AND，多行OR）"),
                    );
                });
                if !d.in_place {
                    ui_kit::field(ui, "复制到", |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut d.copy_to)
                                .desired_width(140.0)
                                .hint_text("目标起点，如 I1"),
                        );
                    });
                }
                ui.checkbox(&mut d.unique_only, "选择不重复的记录");
                ui.label(
                    egui::RichText::new("条件区域支持 >、>=、<、<=、<>、= 以及 * / ? 通配符；同行条件为「且」，多行条件为「或」。")
                        .size(11.0)
                        .weak(),
                );
                if !d.msg.is_empty() {
                    ui.label(
                        egui::RichText::new(&d.msg)
                            .size(11.0)
                            .color(theme::palette().err_fg),
                    );
                }
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, "确定", true, "取消");
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });
        if ok {
            let res = self.apply_adv_filter_dlg(&d);
            match res {
                Ok(msg) => {
                    self.status = msg;
                    self.dialogs.data.adv_filter_dlg = None;
                }
                Err(e) => {
                    d.msg = e;
                    self.dialogs.data.adv_filter_dlg = Some(d);
                }
            }
        } else {
            self.dialogs.data.adv_filter_dlg = if open { Some(d) } else { None };
        }
    }

    pub(crate) fn apply_adv_filter_dlg(&mut self, d: &AdvFilterDlg) -> Result<String, String> {
        let list_rect = Self::parse_rect(&d.list_range)
            .ok_or_else(|| format!("列表区域「{}」格式无效", d.list_range))?;
        let crit_rect = if d.criteria_range.trim().is_empty() {
            None
        } else {
            Some(
                Self::parse_rect(&d.criteria_range)
                    .ok_or_else(|| format!("条件区域「{}」格式无效", d.criteria_range))?,
            )
        };
        let copy_to = if d.in_place {
            None
        } else {
            Some(
                Self::parse_addr(d.copy_to.trim())
                    .ok_or_else(|| format!("目标位置「{}」格式无效，请写成如 I1", d.copy_to))?,
            )
        };
        let si = self.sheet_idx;
        if let Some((dr, dc)) = copy_to {
            let h = list_rect.2.saturating_sub(list_rect.0) + 1;
            let w = list_rect.3.saturating_sub(list_rect.1) + 1;
            let keys = sheetcore::undo::rect_keys(
                dr,
                dc,
                (dr + h - 1).min(1_048_575),
                (dc + w - 1).min(16_383),
            );
            if !self.write_preflight(&keys, "高级筛选") {
                return Err(self.status.clone());
            }
            let txn = self.txn_begin(&keys);
            let rep = sheetcore::sort_filter::advanced_filter(
                self.wb.sheet_mut(si),
                list_rect,
                crit_rect,
                Some((dr, dc)),
                d.unique_only,
            )?;
            self.txn_end("高级筛选（复制到新位置）", txn);
            if let Some((cr1, cc1, cr2, cc2)) = rep.copied_range {
                let copied_keys: Vec<(usize, u32, u32)> =
                    sheetcore::undo::rect_keys(cr1, cc1, cr2, cc2)
                        .into_iter()
                        .map(|(r, c)| (si, r, c))
                        .collect();
                self.fast_recalc_cells(&copied_keys);
            }
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            Ok(format!(
                "高级筛选完成：匹配 {} / {} 条记录，已复制到 {}",
                rep.matched,
                rep.total,
                cell_name(dr, dc)
            ))
        } else {
            // 高级筛选只写入当前工作表的隐藏行，不能作为表格列条件同步。
            if self.block_unsynced_guest_edit("高级筛选") {
                return Err(self.status.clone());
            }
            let before_filter = self.wb.sheet(si).filter.clone();
            let before_hidden = self.wb.sheet(si).hidden_rows.clone();
            let rep = sheetcore::sort_filter::advanced_filter(
                self.wb.sheet_mut(si),
                list_rect,
                crit_rect,
                None,
                d.unique_only,
            )?;
            let sh = self.wb.sheet(si);
            if !sh.tables.is_empty() {
                // 原地高级筛选会重置隐藏行，须保留各表格自动筛选已隐藏的行。
                let hidden = sh.filtered_rows(&self.wb.styles, self.wb.date_system);
                if !hidden.is_empty() {
                    let mut intervals = sh.hidden_rows.intervals().to_vec();
                    intervals.extend_from_slice(hidden.intervals());
                    self.wb.sheet_mut(si).hidden_rows = sheetcore::layout::HiddenIndices::from_intervals(intervals);
                }
            }
            let visibility_changed = self.wb.sheet(si).hidden_rows != before_hidden;
            self.record_filter_undo("高级筛选", before_filter, before_hidden);
            if visibility_changed {
                self.recalc_after_filter_visibility_change(si);
            }
            Ok(format!(
                "高级筛选完成：已筛选，找到 {} / {} 条记录",
                rep.matched, rep.total
            ))
        }
    }

    pub(crate) fn sort_filter_range(&mut self, range: (u32, u32, u32, u32), col: u32, asc: bool) {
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
        let Some(mut st) = self.dialogs.data.filter_popup.take() else {
            return;
        };
        let bounds = ctx.screen_rect().shrink(4.0);
        let pal = theme::palette();
        let max_w = (bounds.width() - 2.0).max(1.0);
        let min_w = 220.0_f32.min(max_w);
        let default_w = 280.0_f32;
        let raw_w = if st.list.popup_width > 0.0 {
            st.list.popup_width
        } else {
            default_w
        };
        let width = raw_w.clamp(min_w, max_w.min(640.0).max(min_w));
        let sub_width = 156.0_f32.min(bounds.width());
        let parent_right = (st.anchor.x.max(bounds.left()) + width + 2.0).min(bounds.right());
        let opens_right = parent_right + 2.0 + sub_width <= bounds.right();
        let col = st.col;
        let range = st.source.3;
        let sh = self.wb.sheet(self.sheet_idx);
        if !st.refresh_source(sh, self.doc_gen, &self.wb.styles, self.wb.date_system) {
            return;
        }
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
            let meta = sheetcore::sort_filter::collect_column_dates_and_colors_for_filter(
                sh,
                &self.wb.styles,
                self.wb.date_system,
                filter,
                col,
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
                    self.status = "筛选值读取失败，请重新打开筛选".into();
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    let panel = egui::Area::new(egui::Id::new("filter_dd"))
                        .fixed_pos(st.anchor).constrain_to(bounds).order(egui::Order::Foreground).show(ctx, |ui| {
                            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                                ui.set_width((width - 12.0).max(1.0));
                                ui.horizontal(|ui| { ui.spinner(); ui.label("正在读取筛选值…"); });
                            });
                        });
                    if !ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !panel.response.clicked_elsewhere() {
                        if st.crit_dlg.is_none() && st.top_dlg.is_none() {
                            st.focus_search = true;
                        }
                        self.dialogs.data.filter_popup = Some(st);
                        ctx.request_repaint_after(std::time::Duration::from_millis(16));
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
        let has_dates = st.meta.as_ref().is_some_and(|m| !m.dates.is_empty());
        let date_has_blanks = st.meta.as_ref().is_some_and(|m| m.has_blanks);
        let has_colors = st.meta.as_ref().is_some_and(|m| {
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
                    egui::ScrollArea::vertical().id_salt("filter_controls")
                        .min_scrolled_height(0.0).max_height((bounds.height() - 50.0).max(1.0))
                        .auto_shrink([false, true]).show(ui, |ui| {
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
                    if menu_row(ui, "升序", true, Some(Icon::SortAsc), None, false).clicked() {
                        sort_req = Some(true);
                    }
                    if menu_row(ui, "降序", true, Some(Icon::SortDesc), None, false).clicked() {
                        sort_req = Some(false);
                    }
                    sep_row(ui);
                    if menu_row(
                        ui,
                        &format!("从“{col_name}”中清除筛选器"),
                        has_crit || has_allows || has_date_grp || has_color_flt || has_top_flt || has_dyn_flt,
                        Some(Icon::Eraser), None, false,
                    ).clicked() {
                        clear_req = true;
                    }
                    // 按颜色筛选（支持多色叠加 OR 筛选；单点即生效，再次点击同一色块取消）
                    if has_colors {
                        let color_label = if cur_colors.is_empty() {
                            "按颜色筛选".to_string()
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
                                    for (idx, &fill) in meta.fill_colors.iter().enumerate() {
                                        let cf = sheetcore::sort_filter::ColorFilter::Fill(fill);
                                        let active = cur_colors.contains(&cf);
                                        let (sw, sw_resp) = ui.allocate_exact_size(
                                            egui::vec2(22.0, 20.0),
                                            egui::Sense::click(),
                                        );
                                        let bg_rgb = fill.unwrap_or([255, 255, 255]);
                                        let bg = Color32::from_rgb(bg_rgb[0], bg_rgb[1], bg_rgb[2]);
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
                                        let cnt_suffix = meta
                                            .fill_color_counts
                                            .get(idx)
                                            .copied()
                                            .filter(|&c| c > 0)
                                            .map(|c| format!("（共 {} 个）", ui_kit::format_count(u64::from(c))))
                                            .unwrap_or_default();
                                        let tip = match (fill, active) {
                                            (Some([r, g, b]), true) => format!("取消填充色 #{r:02X}{g:02X}{b:02X}{cnt_suffix}（支持多选）"),
                                            (Some([r, g, b]), false) => format!("按填充色 #{r:02X}{g:02X}{b:02X} 筛选{cnt_suffix}（可叠加多选）"),
                                            (None, true) => format!("取消无填充筛选{cnt_suffix}（支持多选）"),
                                            (None, false) => format!("按无填充筛选{cnt_suffix}（可叠加多选）"),
                                        };
                                        ui_kit::a11y_name(&sw_resp, &tip, true, Some(active));
                                        if sw_resp.on_hover_text(tip).clicked() {
                                            color_req = Some(toggle_color(cf));
                                        }
                                    }
                                    if meta.font_colors.len() > 1
                                        || meta.font_colors.iter().any(|&c| c != [0, 0, 0])
                                    {
                                        for (idx, &fc) in meta.font_colors.iter().enumerate() {
                                            let cf = sheetcore::sort_filter::ColorFilter::Font(fc);
                                            let active = cur_colors.contains(&cf);
                                            let (sw, sw_resp) = ui.allocate_exact_size(
                                                egui::vec2(22.0, 20.0),
                                                egui::Sense::click(),
                                            );
                                            ui.painter().rect_filled(sw, 3.0, Color32::WHITE);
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
                                                let st_ck = Stroke::new(1.2_f32, Color32::WHITE);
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
                                            let cnt_suffix = meta
                                                .font_color_counts
                                                .get(idx)
                                                .copied()
                                                .filter(|&c| c > 0)
                                                .map(|c| format!("（共 {} 个）", ui_kit::format_count(u64::from(c))))
                                                .unwrap_or_default();
                                            let tip = if active {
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
                                        && ui.small_button("清除").clicked()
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
                        "日期筛选"
                    } else if numeric {
                        "数字筛选"
                    } else {
                        "文本筛选"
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
                            for (mode, label) in [(true, "按年/月日期"), (false, "按原始值")] {
                                let selected = mode == st.date_mode;
                                let button = ui.selectable_label(selected, egui::RichText::new(label)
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
                            ui_kit::text_input(ui, &mut st.search, "搜索")
                        });
                        let te = field.inner;
                        let _ = te.ctx.accesskit_node_builder(te.id, |node| node.set_label("搜索筛选值"));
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
                            let dates = st.meta.as_ref().map(|m| m.dates.clone()).unwrap_or_default();
                            let date_counts = st
                                .meta
                                .as_ref()
                                .map(|m| m.date_counts.clone())
                                .unwrap_or_default();
                            let query = st.search.trim().to_lowercase();
                            let searching = !query.is_empty();
                            if !searching {
                                if !st.list.date_search_query.is_empty() {
                                    st.list.date_search_query.clear();
                                    st.list.date_search_unchecked.clear();
                                    st.list.date_search_blank_unchecked = false;
                                    st.list.add_search_to_selection = false;
                                }
                            } else if st.list.date_search_query != query {
                                st.list.date_search_query = query.clone();
                                st.list.date_search_unchecked.clear();
                                st.list.date_search_blank_unchecked = false;
                            }
                            let total_days: usize = dates
                                .values()
                                .flat_map(|ms| ms.values())
                                .map(|ds| ds.len())
                                .sum();
                            let mut visible_days: Vec<(i32, u32, u32)> = Vec::new();
                            if searching {
                                for (&y, ms) in &dates {
                                    for (&m, ds) in ms {
                                        for &d in ds {
                                            if filter_choices::date_day_matches_query(y, m, d, &query) {
                                                visible_days.push((y, m, d));
                                            }
                                        }
                                    }
                                }
                            }
                            let blank_rows = u64::from(
                                st.meta.as_ref().map_or(0, |m| m.blank_count),
                            );
                            let blank_visible = date_has_blanks
                                && (!searching || filter_choices::date_blank_matches_query(&query));

                            ui_kit::style_list_scrollbar(&mut child);
                            egui::ScrollArea::vertical()
                                .id_salt("filter_date_tree")
                                .max_height(list_h - 4.0)
                                .auto_shrink([false, false])
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                                )
                                .show(&mut child, |ui| {
                                if searching {
                                    let vis_total = visible_days.len() + usize::from(blank_visible);
                                    let vis_checked = visible_days
                                        .iter()
                                        .filter(|k| !st.list.date_search_unchecked.contains(k))
                                        .count()
                                        + usize::from(blank_visible && !st.list.date_search_blank_unchecked);
                                    let vis_rows: u64 = visible_days
                                        .iter()
                                        .map(|k| u64::from(date_counts.get(k).copied().unwrap_or(0)))
                                        .sum::<u64>()
                                        + if blank_visible { blank_rows } else { 0 };
                                    let all_checked = vis_total > 0 && vis_checked == vis_total;
                                    let all_mixed = vis_checked > 0 && !all_checked;
                                    let vis_cnt_str = (vis_rows > 0)
                                        .then(|| ui_kit::format_count(vis_rows));
                                    if ui_kit::checklist_row_with_count(
                                        ui,
                                        "(全选搜索结果)",
                                        vis_cnt_str.as_deref(),
                                        all_checked,
                                        all_mixed,
                                        20.0,
                                    ) {
                                        if all_checked {
                                            st.list.date_search_unchecked.extend(visible_days.iter().copied());
                                            if blank_visible {
                                                st.list.date_search_blank_unchecked = true;
                                            }
                                        } else {
                                            st.list.date_search_unchecked.clear();
                                            st.list.date_search_blank_unchecked = false;
                                        }
                                    }
                                } else {
                                    let total_date_rows: u64 = date_counts
                                        .values()
                                        .map(|&c| u64::from(c))
                                        .sum::<u64>()
                                        + if date_has_blanks { blank_rows } else { 0 };
                                    let total_slots = total_days + usize::from(date_has_blanks);
                                    let sel_slots = st.date_selected.len()
                                        + usize::from(date_has_blanks && st.list.date_include_blanks);
                                    let all_checked = total_slots > 0 && sel_slots == total_slots;
                                    let all_mixed = sel_slots > 0 && !all_checked;
                                    let total_cnt_str = (total_date_rows > 0)
                                        .then(|| ui_kit::format_count(total_date_rows));
                                    if ui_kit::checklist_row_with_count(
                                        ui,
                                        "(全选日期)",
                                        total_cnt_str.as_deref(),
                                        all_checked,
                                        all_mixed,
                                        20.0,
                                    ) {
                                        if !all_checked {
                                            for (&y, ms) in &dates {
                                                for (&m, ds) in ms {
                                                    for &d in ds {
                                                        st.date_selected.insert((y, m, d));
                                                    }
                                                }
                                            }
                                            if date_has_blanks {
                                                st.list.date_include_blanks = true;
                                            }
                                        } else {
                                            st.date_selected.clear();
                                            st.list.date_include_blanks = false;
                                        }
                                    }
                                }
                                let mut any_rendered = false;
                                let q_ref = query.as_str();
                                for (&year, months) in &dates {
                                    let y_days: Vec<(i32, u32, u32)> = months
                                        .iter()
                                        .flat_map(|(&m, ds)| {
                                            ds.iter().filter_map(move |&d| {
                                                if !searching
                                                    || filter_choices::date_day_matches_query(year, m, d, q_ref)
                                                {
                                                    Some((year, m, d))
                                                } else {
                                                    None
                                                }
                                            })
                                        })
                                        .collect();
                                    if y_days.is_empty() {
                                        continue;
                                    }
                                    any_rendered = true;
                                    let y_str = format!("{year}年");
                                    let expanded = searching || self.dialogs.data.filter_expanded_years.contains(&year);
                                    let y_rows: u64 = y_days
                                        .iter()
                                        .map(|k| u64::from(date_counts.get(k).copied().unwrap_or(0)))
                                        .sum();
                                    let y_sel = if searching {
                                        y_days
                                            .iter()
                                            .filter(|k| !st.list.date_search_unchecked.contains(k))
                                            .count()
                                    } else {
                                        y_days
                                            .iter()
                                            .filter(|k| st.date_selected.contains(k))
                                            .count()
                                    };
                                    let y_on = !y_days.is_empty() && y_sel == y_days.len();
                                    let y_mixed = y_sel > 0 && !y_on;
                                    let y_cnt = (y_rows > 0).then(|| ui_kit::format_count(y_rows));
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 2.0;
                                        if ui
                                            .small_button(if expanded { "▼" } else { "▶" })
                                            .clicked()
                                        {
                                            if !searching {
                                                if expanded {
                                                    self.dialogs.data.filter_expanded_years.remove(&year);
                                                } else {
                                                    self.dialogs.data.filter_expanded_years.insert(year);
                                                }
                                            }
                                        }
                                        if ui_kit::checklist_row_with_count(
                                            ui,
                                            &y_str,
                                            y_cnt.as_deref(),
                                            y_on,
                                            y_mixed,
                                            20.0,
                                        ) {
                                            let target = !y_on;
                                            for k in y_days {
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
                                        }
                                    });
                                    if expanded {
                                        for (&month, days) in months {
                                            let m_days: Vec<(i32, u32, u32)> = days
                                                .iter()
                                                .filter_map(|&d| {
                                                    if !searching
                                                        || filter_choices::date_day_matches_query(year, month, d, &query)
                                                    {
                                                        Some((year, month, d))
                                                    } else {
                                                        None
                                                    }
                                                })
                                                .collect();
                                            if m_days.is_empty() {
                                                continue;
                                            }
                                            let m_rows: u64 = m_days
                                                .iter()
                                                .map(|k| {
                                                    u64::from(date_counts.get(k).copied().unwrap_or(0))
                                                })
                                                .sum();
                                            let m_sel = if searching {
                                                m_days
                                                    .iter()
                                                    .filter(|k| !st.list.date_search_unchecked.contains(k))
                                                    .count()
                                            } else {
                                                m_days
                                                    .iter()
                                                    .filter(|k| st.date_selected.contains(k))
                                                    .count()
                                            };
                                            let m_on = !m_days.is_empty() && m_sel == m_days.len();
                                            let m_mixed = m_sel > 0 && !m_on;
                                            let m_cnt = (m_rows > 0)
                                                .then(|| ui_kit::format_count(m_rows));
                                            let m_exp = searching
                                                || self.dialogs.data.filter_expanded_months.contains(&(year, month));
                                            ui.horizontal(|ui| {
                                                ui.add_space(16.0);
                                                ui.spacing_mut().item_spacing.x = 2.0;
                                                if ui
                                                    .small_button(if m_exp { "▼" } else { "▶" })
                                                    .clicked()
                                                {
                                                    if !searching {
                                                        if m_exp {
                                                            self.dialogs.data.filter_expanded_months.remove(&(year, month));
                                                        } else {
                                                            self.dialogs.data.filter_expanded_months.insert((year, month));
                                                        }
                                                    }
                                                }
                                                if ui_kit::checklist_row_with_count(
                                                    ui,
                                                    &format!("{month}月"),
                                                    m_cnt.as_deref(),
                                                    m_on,
                                                    m_mixed,
                                                    20.0,
                                                ) {
                                                    let target = !m_on;
                                                    for k in &m_days {
                                                        if searching {
                                                            if target {
                                                                st.list.date_search_unchecked.remove(k);
                                                            } else {
                                                                st.list.date_search_unchecked.insert(*k);
                                                            }
                                                        } else if target {
                                                            st.date_selected.insert(*k);
                                                        } else {
                                                            st.date_selected.remove(k);
                                                        }
                                                    }
                                                }
                                            });
                                            if m_exp {
                                                for &(_, _, day) in &m_days {
                                                    let key = (year, month, day);
                                                    let d_on = if searching {
                                                        !st.list.date_search_unchecked.contains(&key)
                                                    } else {
                                                        st.date_selected.contains(&key)
                                                    };
                                                    let d_rows = date_counts
                                                        .get(&key)
                                                        .copied()
                                                        .unwrap_or(0);
                                                    let d_cnt = (d_rows > 0).then(|| {
                                                        ui_kit::format_count(u64::from(d_rows))
                                                    });
                                                    ui.horizontal(|ui| {
                                                        ui.add_space(36.0);
                                                        if ui_kit::checklist_row_with_count(
                                                            ui,
                                                            &format!("{day}日"),
                                                            d_cnt.as_deref(),
                                                            d_on,
                                                            false,
                                                            20.0,
                                                        ) {
                                                            let target = !d_on;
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
                                                        }
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                                if blank_visible {
                                    any_rendered = true;
                                    let b_on = if searching {
                                        !st.list.date_search_blank_unchecked
                                    } else {
                                        st.list.date_include_blanks
                                    };
                                    let b_cnt = (blank_rows > 0).then(|| ui_kit::format_count(blank_rows));
                                    if ui_kit::checklist_row_with_count(
                                        ui,
                                        "(空白)",
                                        b_cnt.as_deref(),
                                        b_on,
                                        false,
                                        20.0,
                                    ) {
                                        if searching {
                                            st.list.date_search_blank_unchecked = b_on;
                                        } else {
                                            st.list.date_include_blanks = !b_on;
                                        }
                                    }
                                }
                                if searching && !any_rendered {
                                    ui.horizontal(|ui| {
                                        ui.add_space(8.0);
                                        ui.label(egui::RichText::new("无匹配项").size(12.0).weak());
                                    });
                                }
                            });
                        } else {
                            st.list.draw(&mut child, list_h - 2.0, &st.search, &mut st.changed_choices);
                        }
                    }
                    if !st.search.trim().is_empty() {
                        ui.horizontal(|ui| {
                            ui.add_space(6.0);
                            ui.checkbox(
                                &mut st.list.add_search_to_selection,
                                "将当前所选内容添加到筛选器",
                            );
                        });
                    }
                    });
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        let (summary_text, summary_tip) = if st.date_mode && has_dates {
                            let blank_r = if date_has_blanks {
                                u64::from(st.meta.as_ref().map_or(0, |m| m.blank_count))
                            } else {
                                0
                            };
                            let total_r: u64 = st
                                .meta
                                .as_ref()
                                .map(|m| m.date_counts.values().map(|&c| u64::from(c)).sum())
                                .unwrap_or(0)
                                + blank_r;
                            let total_days: usize = st
                                .meta
                                .as_ref()
                                .map(|m| m.dates.values().flat_map(|ms| ms.values()).map(|ds| ds.len()).sum())
                                .unwrap_or(0);
                            let query = st.search.trim().to_lowercase();
                            if !query.is_empty() {
                                let mut matched_days = 0usize;
                                let mut sel_vis_days = 0usize;
                                let mut sel_vis_r = 0u64;
                                if let Some(m) = st.meta.as_ref() {
                                    for (&y, ms) in &m.dates {
                                        for (&mo, ds) in ms {
                                            for &d in ds {
                                                if filter_choices::date_day_matches_query(y, mo, d, &query) {
                                                    matched_days += 1;
                                                    if !st.list.date_search_unchecked.contains(&(y, mo, d)) {
                                                        sel_vis_days += 1;
                                                        sel_vis_r += u64::from(
                                                            m.date_counts.get(&(y, mo, d)).copied().unwrap_or(0),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                let blank_vis = date_has_blanks
                                    && filter_choices::date_blank_matches_query(&query);
                                let matched_slots = matched_days + usize::from(blank_vis);
                                let sel_vis_slots = sel_vis_days
                                    + usize::from(blank_vis && !st.list.date_search_blank_unchecked);
                                if blank_vis && !st.list.date_search_blank_unchecked {
                                    sel_vis_r += blank_r;
                                }
                                let txt = format!(
                                    "匹配 {} 项 · {} 行",
                                    ui_kit::format_count(matched_slots as u64),
                                    ui_kit::format_count(sel_vis_r),
                                );
                                let tip = format!(
                                    "搜索匹配 {} 项，已选 {} 项（约 {} / {} 行）",
                                    ui_kit::format_count(matched_slots as u64),
                                    ui_kit::format_count(sel_vis_slots as u64),
                                    ui_kit::format_count(sel_vis_r),
                                    ui_kit::format_count(total_r),
                                );
                                (txt, tip)
                            } else {
                                let sel_r: u64 = st
                                    .meta
                                    .as_ref()
                                    .map(|m| {
                                        st.date_selected
                                            .iter()
                                            .map(|k| u64::from(m.date_counts.get(k).copied().unwrap_or(0)))
                                            .sum()
                                    })
                                    .unwrap_or(0)
                                    + if date_has_blanks && st.list.date_include_blanks {
                                        blank_r
                                    } else {
                                        0
                                    };
                                let txt = if sel_r == total_r {
                                    format!("共 {} 行", ui_kit::format_count(total_r))
                                } else {
                                    format!(
                                        "已选 {}/{}",
                                        ui_kit::format_count(sel_r),
                                        ui_kit::format_count(total_r)
                                    )
                                };
                                let tip = format!(
                                    "已选 {}/{} 个日期，本列共 {}/{} 行",
                                    ui_kit::format_count(st.date_selected.len() as u64),
                                    ui_kit::format_count(total_days as u64),
                                    ui_kit::format_count(sel_r),
                                    ui_kit::format_count(total_r),
                                );
                                (txt, tip)
                            }
                        } else if st.list.is_search_active() {
                            let total_r = st.list.total_rows;
                            let matched = st.list.shown_len();
                            let sel_in = st.list.search_checked_count();
                            let eff_items = st.list.preview_apply_count();
                            let eff_r = st.list.preview_apply_rows();
                            let txt = if st.list.add_search_to_selection {
                                format!(
                                    "合计 {} 项 · {} 行",
                                    ui_kit::format_count(eff_items as u64),
                                    ui_kit::format_count(eff_r),
                                )
                            } else {
                                format!(
                                    "匹配 {} 项 · {} 行",
                                    ui_kit::format_count(matched as u64),
                                    ui_kit::format_count(eff_r),
                                )
                            };
                            let tip = format!(
                                "搜索匹配 {} 项，已选 {} 项；确定后保留 {} 个唯一项，共 {}/{} 行",
                                ui_kit::format_count(matched as u64),
                                ui_kit::format_count(sel_in as u64),
                                ui_kit::format_count(eff_items as u64),
                                ui_kit::format_count(eff_r),
                                ui_kit::format_count(total_r),
                            );
                            (txt, tip)
                        } else {
                            let total_r = st.list.total_rows;
                            let sel_r = st.list.checked_rows_total;
                            let distinct = st.list.items.len();
                            let sel_distinct = st.list.checked_total;
                            let txt = if sel_r == total_r {
                                format!("共 {} 行", ui_kit::format_count(total_r))
                            } else {
                                format!(
                                    "已选 {}/{}",
                                    ui_kit::format_count(sel_r),
                                    ui_kit::format_count(total_r)
                                )
                            };
                            let tip = format!(
                                "已选 {}/{} 个唯一项，本列共 {}/{} 行",
                                ui_kit::format_count(sel_distinct as u64),
                                ui_kit::format_count(distinct as u64),
                                ui_kit::format_count(sel_r),
                                ui_kit::format_count(total_r),
                            );
                            (txt, tip)
                        };
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(6.0);
                            if ui_kit::secondary_button(ui, "取消").clicked() { cancel = true; }
                            if ui_kit::primary_button(ui, "确定").clicked() { apply = true; }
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
                        egui::ScrollArea::vertical().id_salt("filter_conditions").min_scrolled_height(0.0)
                            .max_height((bounds.height() - 8.0).max(1.0)).auto_shrink([false, true]).show(ui, |ui| {
                            let action_row = |ui: &mut egui::Ui, label: &str| menu_row(ui, label, true, None, None, false).clicked();
                            for op in ops {
                                if action_row(ui, &format!("{}…", op.label())) { open_crit = Some(*op); }
                            }
                            if numeric {
                                ui.separator();
                                if action_row(ui, "前 10 项…") {
                                    open_top = true;
                                }
                                if action_row(ui, "高于平均值") {
                                    dyn_req = Some(sheetcore::sort_filter::DynamicFilter::AboveAverage);
                                }
                                if action_row(ui, "低于平均值") {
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
                                    if action_row(ui, df.label()) {
                                        dyn_req = Some(df);
                                    }
                                }
                            }
                        });
                    });
                });
            ops_rect = ar.response.rect;
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            if st.crit_dlg.is_some() {
                st.crit_dlg = None;
            } else if st.top_dlg.is_some() {
                st.top_dlg = None;
            } else if st.ops_open {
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
                Some(tf) => (tf.top, tf.percent, tf.count),
                None => (true, false, 10),
            });
            st.ops_open = false;
        }
        if let Some((mut is_top, mut is_pct, mut count_v)) = st.top_dlg {
            let mut top_open = true;
            let mut top_ok = false;
            let mut top_cancel = false;
            ui_kit::window(ctx, "自动筛选前 10 个", 340.0)
                .open(&mut top_open)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui_kit::combo_box(
                            ui,
                            "top_dir",
                            &mut is_top,
                            &[(true, "最大"), (false, "最小")],
                            88.0,
                        );
                        let mut n = count_v as f64;
                        if ui_kit::spin(ui, &mut n, 1.0, 500.0, 1.0, 68.0) {
                            count_v = n as u32;
                        }
                        ui_kit::combo_box(
                            ui,
                            "top_unit",
                            &mut is_pct,
                            &[(false, "项"), (true, "百分比")],
                            92.0,
                        );
                    });
                    let (ok_clicked, cancel_clicked) =
                        ui_kit::footer_ok_cancel(ui, "确定", true, "取消");
                    if ok_clicked {
                        top_ok = true;
                    }
                    if cancel_clicked {
                        top_cancel = true;
                    }
                });
            if top_ok {
                top_req = Some(sheetcore::sort_filter::TopFilter {
                    top: is_top,
                    percent: is_pct,
                    count: count_v.max(1),
                });
                st.top_dlg = None;
            } else if top_cancel || !top_open {
                st.top_dlg = None;
            } else {
                st.top_dlg = Some((is_top, is_pct, count_v));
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
        if let Some((op, v1, v2)) = st.crit_dlg.clone() {
            let mut a = v1.clone();
            let mut b = v2.clone();
            let mut ok = false;
            ui_kit::window(ctx, "自定义自动筛选方式", 400.0).open(&mut crit_open).show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(format!("显示行：{}", op.label()))
                        .size(12.0),
                );
                let avail_w = ui.available_width();
                ui.horizontal(|ui| {
                    let gap = ui.spacing().item_spacing.x;
                    if op == sheetcore::sort_filter::CmpOp::Between {
                        let half_w = ((avail_w - 24.0 - gap * 2.0) * 0.5).max(100.0);
                        let a_resp = ui.add(
                            egui::TextEdit::singleline(&mut a)
                                .desired_width(half_w)
                                .font(egui::FontId::proportional(12.0)),
                        );
                        ui_kit::autofocus(ui, &a_resp);
                        ui.label("与");
                        ui.add(
                            egui::TextEdit::singleline(&mut b)
                                .desired_width(half_w)
                                .font(egui::FontId::proportional(12.0)),
                        );
                    } else {
                        let a_resp = ui.add(
                            egui::TextEdit::singleline(&mut a)
                                .desired_width(avail_w)
                                .font(egui::FontId::proportional(12.0)),
                        );
                        ui_kit::autofocus(ui, &a_resp);
                    }
                });
                if op != sheetcore::sort_filter::CmpOp::Between {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut st.crit_and, true, "与 (AND)");
                        ui.radio_value(&mut st.crit_and, false, "或 (OR)");
                    });
                    ui.horizontal(|ui| {
                        let combo_w = 132.0;
                        let cur_op2 = st.crit_op2.map(|o| o.label()).unwrap_or("（无第二条件）");
                        ui_kit::combo_box_custom(ui, "crit_op2", cur_op2, combo_w, |ui, close| {
                            if ui_kit::combo_option_row(
                                ui,
                                "（无第二条件）",
                                st.crit_op2.is_none(),
                                120.0,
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
                                    cand.label(),
                                    st.crit_op2 == Some(cand),
                                    120.0,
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
                            ui.add(
                                egui::TextEdit::singleline(&mut st.crit_val2)
                                    .desired_width(val2_w)
                                    .font(egui::FontId::proportional(12.0)),
                            );
                        }
                    });
                }
                ui.label(
                    egui::RichText::new("提示：使用 ? 代表单个字符，* 代表任意字符序列，~* 匹配字面星号。")
                        .size(11.0)
                        .weak(),
                );
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, "确定", true, "取消");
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
            self.sort_filter_range(range, col, asc);
            return;
        }
        if (clear_req || top_req.is_some() || dyn_req.is_some() || color_req.is_some()
            || crit_req.is_some() || apply)
            && self.block_unsynced_filter_edit(range, "筛选")
        {
            return;
        }
        if clear_req {
            let before_filter = self.wb.sheet(self.sheet_idx).filter_for_range(range).cloned();
            let before_hidden = self.wb.sheet(self.sheet_idx).hidden_rows.clone();
            {
                let sh = self.wb.sheet_mut(self.sheet_idx);
                if let Some(f) = sh.filter_for_range_mut(range) {
                    f.clear_col_all(col);
                }
            }
            self.recalc_filter_hidden();
            if !self.record_filter_undo_for_range("清除列筛选", before_filter, before_hidden, range) { return; }
            self.wb.dirty = true;
            self.status = self
                .filter_match_summary_for_range(range)
                .unwrap_or_else(|| format!("已清除 {} 列的筛选", cell_name(0, col)));
            self.dialogs.data.filter_popup = None;
            return;
        }
        if let Some(tf) = top_req {
            let before_filter = self.wb.sheet(self.sheet_idx).filter_for_range(range).cloned();
            let before_hidden = self.wb.sheet(self.sheet_idx).hidden_rows.clone();
            if let Some(f) = self.wb.sheet_mut(self.sheet_idx).filter_for_range_mut(range) {
                f.top_filters.insert(col, tf);
                f.allows.remove(&col);
                f.criteria.remove(&col);
                f.date_groups.remove(&col);
                f.dynamic_filters.remove(&col);
            }
            self.recalc_filter_hidden();
            if !self.record_filter_undo_for_range("前N项筛选", before_filter, before_hidden, range) { return; }
            self.wb.dirty = true;
            self.status = self
                .filter_match_summary_for_range(range)
                .unwrap_or_else(|| format!("{} 列已按前/后 {} 筛选", cell_name(0, col), tf.count));
            self.dialogs.data.filter_popup = None;
            return;
        }
        if let Some(df) = dyn_req {
            let before_filter = self.wb.sheet(self.sheet_idx).filter_for_range(range).cloned();
            let before_hidden = self.wb.sheet(self.sheet_idx).hidden_rows.clone();
            if let Some(f) = self.wb.sheet_mut(self.sheet_idx).filter_for_range_mut(range) {
                f.dynamic_filters.insert(col, df);
                f.allows.remove(&col);
                f.criteria.remove(&col);
                f.date_groups.remove(&col);
                f.top_filters.remove(&col);
            }
            self.recalc_filter_hidden();
            if !self.record_filter_undo_for_range("动态筛选", before_filter, before_hidden, range) { return; }
            self.wb.dirty = true;
            self.status = self
                .filter_match_summary_for_range(range)
                .unwrap_or_else(|| format!("{} 列已按「{}」筛选", cell_name(0, col), df.label()));
            self.dialogs.data.filter_popup = None;
            return;
        }
        if let Some(next_colors) = color_req {
            let before_filter = self.wb.sheet(self.sheet_idx).filter_for_range(range).cloned();
            let before_hidden = self.wb.sheet(self.sheet_idx).hidden_rows.clone();
            let color_count = next_colors.len();
            {
                let sh = self.wb.sheet_mut(self.sheet_idx);
                if let Some(f) = sh.filter_for_range_mut(range) {
                    f.set_col_colors(col, next_colors);
                }
            }
            self.recalc_filter_hidden();
            if !self.record_filter_undo_for_range("按颜色筛选", before_filter, before_hidden, range) { return; }
            self.wb.dirty = true;
            self.status = self.filter_match_summary_for_range(range).unwrap_or_else(|| {
                if color_count > 0 {
                    format!("{} 列已按 {} 种颜色筛选", cell_name(0, col), color_count)
                } else {
                    format!("{} 列已清除颜色筛选", cell_name(0, col))
                }
            });
            // 保持筛选面板打开，方便用户连续勾选多种颜色（如 7月 + 8月）
            self.dialogs.data.filter_popup = Some(st);
            return;
        }
        if let Some(c) = crit_req {
            let before_filter = self.wb.sheet(self.sheet_idx).filter_for_range(range).cloned();
            let before_hidden = self.wb.sheet(self.sheet_idx).hidden_rows.clone();
            {
                let sh = self.wb.sheet_mut(self.sheet_idx);
                if let Some(f) = sh.filter_for_range_mut(range) {
                    match c {
                        Some(crit) => {
                            f.criteria.insert(col, crit);
                            f.allows.remove(&col);
                            f.date_groups.remove(&col);
                            f.top_filters.remove(&col);
                            f.dynamic_filters.remove(&col);
                        }
                        None => {
                            f.criteria.remove(&col);
                        }
                    }
                }
            }
            self.recalc_filter_hidden();
            if !self.record_filter_undo_for_range("自定义筛选", before_filter, before_hidden, range) { return; }
            self.wb.dirty = true;
            self.status = self
                .filter_match_summary_for_range(range)
                .unwrap_or_else(|| format!("{} 列已按条件筛选", cell_name(0, col)));
            self.dialogs.data.filter_popup = None;
            return;
        }
        if apply {
            let before_filter = self.wb.sheet(self.sheet_idx).filter_for_range(range).cloned();
            let before_hidden = self.wb.sheet(self.sheet_idx).hidden_rows.clone();
            if st.date_mode && has_dates {
                let dates = st.meta.as_ref().map(|m| m.dates.clone()).unwrap_or_default();
                let total_days: usize = dates
                    .values()
                    .flat_map(|ms| ms.values())
                    .map(|ds| ds.len())
                    .sum();
                let query = st.search.trim().to_lowercase();
                let (final_dates, final_include_blanks) = if query.is_empty() {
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
                    let mut visible_set = std::collections::HashSet::new();
                    for (&y, ms) in &dates {
                        for (&m, ds) in ms {
                            for &d in ds {
                                if filter_choices::date_day_matches_query(y, m, d, &query) {
                                    visible_set.insert((y, m, d));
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
                let all_on = all_dates_on && (!date_has_blanks || final_include_blanks);
                let mut changed = false;
                if let Some(f) = self.wb.sheet_mut(self.sheet_idx).filter_for_range_mut(range) {
                    changed |= f.criteria.remove(&col).is_some();
                    changed |= f.top_filters.remove(&col).is_some();
                    changed |= f.dynamic_filters.remove(&col).is_some();
                    if all_on {
                        changed |= f.date_groups.remove(&col).is_some();
                        changed |= f.allows.remove(&col).is_some();
                    } else if final_dates.is_empty() {
                        changed |= f.date_groups.remove(&col).is_some();
                        let mut blanks_set = std::collections::HashSet::new();
                        if final_include_blanks {
                            blanks_set.insert(String::new());
                        }
                        if f.allows.get(&col) != Some(&blanks_set) {
                            f.allows.insert(col, blanks_set);
                            changed = true;
                        }
                    } else {
                        let mut items: Vec<sheetcore::sort_filter::DateGroupItem> = final_dates
                            .iter()
                            .map(|&(y, m, d)| sheetcore::sort_filter::DateGroupItem {
                                year: y,
                                month: Some(m),
                                day: Some(d),
                            })
                            .collect();
                        items.sort();
                        if f.date_groups.get(&col) != Some(&items) {
                            f.date_groups.insert(col, items);
                            changed = true;
                        }
                        if final_include_blanks {
                            let mut blanks_set = std::collections::HashSet::new();
                            blanks_set.insert(String::new());
                            if f.allows.get(&col) != Some(&blanks_set) {
                                f.allows.insert(col, blanks_set);
                                changed = true;
                            }
                        } else {
                            changed |= f.allows.remove(&col).is_some();
                        }
                    }
                }
                if changed {
                    self.recalc_filter_hidden();
                    if !self.record_filter_undo_for_range("日期筛选", before_filter, before_hidden, range) { return; }
                    self.wb.dirty = true;
                }
                self.status = self.filter_match_summary_for_range(range).unwrap_or_else(|| {
                    if all_on {
                        format!("{} 列已取消日期筛选", cell_name(0, col))
                    } else if final_dates.is_empty() && final_include_blanks {
                        format!("{} 列已筛选（仅空白）", cell_name(0, col))
                    } else if final_include_blanks {
                        format!(
                            "{} 列已按日期筛选（保留 {} 个日期及空白）",
                            cell_name(0, col),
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
            let (allowed, all_on, count) =
                std::mem::take(&mut st.list).into_allowed_set_for_apply(&st.search);
            let mut changed = false;
            if let Some(f) = self.wb.sheet_mut(self.sheet_idx).filter_for_range_mut(range) {
                changed |= f.criteria.remove(&col).is_some();
                changed |= f.date_groups.remove(&col).is_some();
                changed |= f.top_filters.remove(&col).is_some();
                changed |= f.dynamic_filters.remove(&col).is_some();
                if all_on {
                    changed |= f.allows.remove(&col).is_some();
                } else if f.allows.get(&col) != Some(&allowed) {
                    f.allows.insert(col, allowed);
                    changed = true;
                }
            }
            if changed {
                self.recalc_filter_hidden();
                if !self.record_filter_undo_for_range("自动筛选", before_filter, before_hidden, range) { return; }
                self.wb.dirty = true;
            }
            self.status = self.filter_match_summary_for_range(range).unwrap_or_else(|| {
                if all_on {
                    format!("{} 列已取消筛选", cell_name(0, col))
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
            crit_close = true;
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
}
