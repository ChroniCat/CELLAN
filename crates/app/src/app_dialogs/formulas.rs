//! Formula inspection, function selection and external workbook references.

use crate::*;

fn fn_category_label(cat: &str) -> &str {
    if !crate::i18n::is_en() {
        return cat;
    }
    match cat {
        "" => "All",
        "数学与三角函数" => "Math & Trig",
        "统计" => "Statistical",
        "文本" => "Text",
        "逻辑" => "Logical",
        "查找与引用" => "Lookup & Reference",
        "日期与时间" => "Date & Time",
        "财务" => "Financial",
        "信息" => "Information",
        "工程" => "Engineering",
        "数据库" => "Database",
        "其他" => "Other",
        other => other,
    }
}

/// LET has a fixed tail after the optional pairs. Always grow before
/// the calculation slot, and keep a single spare pair for further input.
fn size_wizard_slots(name: &str, args: &mut Vec<String>, minimum: usize) {
    if name.eq_ignore_ascii_case("LET") {
        let calculation = if args.len() % 2 == 1 { args.pop().unwrap() } else { String::new() };
        if args.len() < minimum.saturating_sub(1) {
            args.resize(minimum - 1, String::new());
        }
        if args.len() <= 252 && args.iter().rev().take(2).any(|s| !s.trim().is_empty()) {
            args.resize(args.len() + 2, String::new());
        }
        args.push(calculation);
        return;
    }
    if args.len() < minimum {
        args.resize(minimum, String::new());
    }
    if args.len() < 255 && args.last().is_some_and(|s| !s.trim().is_empty()) && fn_is_variadic(name) {
        args.resize((args.len() + fn_variadic_step(name)).min(255), String::new());
    }
}

impl FnWizard {
    pub(crate) fn as_formula(&self) -> String {
        if self.explicit_end == 0 {
            fn_formula_from_args(&self.name, &self.args)
        } else {
            crate::formula_edit::formula_from_slots(&self.name, &self.args, self.explicit_end)
        }
    }
}

impl SheetApp {
    pub(crate) fn eval_formula_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.dialogs.formula.eval_formula_dlg.take() else {
            return;
        };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let mut open = true;
        let step = dlg.evaluator.current(&self.wb);
        let (cur_si, cur_r, cur_c) = dlg.evaluator.active_cell();
        let sheet_name = self
            .wb
            .sheets
            .get(cur_si)
            .map(|s| s.name.as_str())
            .unwrap_or("Sheet1");
        let ref_label = format!("{sheet_name}!{}", cell_name(cur_r, cur_c));
        let depth = dlg.evaluator.depth();
        let mut do_step = false;
        let mut do_step_in = false;
        let mut do_step_out = false;
        let mut do_restart = false;

        ui_kit::window(
            ctx,
            tr("公式求值", "Evaluate Formula"),
            if en { 560.0_f32 } else { 520.0_f32 },
        )
            .open(&mut open)
            .show(ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.horizontal(|ui| {
                        ui_kit::dialog_section_title(
                            ui,
                            &if en {
                                format!("Reference: {ref_label}")
                            } else {
                                format!("引用：{ref_label}")
                            },
                        );
                        if depth > 1 {
                            ui.label(
                                egui::RichText::new(if en {
                                    format!(" (Step-In Depth {depth})")
                                } else {
                                    format!("（步入深度 {depth}）")
                                })
                                .size(ui_kit::T_SMALL)
                                .color(pal.accent),
                            );
                        }
                    });
                    ui.label(
                        egui::RichText::new(tr(
                            "求值（带下划线部分将在下一步计算）：",
                            "Evaluation (underlined part will be evaluated next):",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                    egui::Frame::NONE
                        .fill(pal.card_bg)
                        .stroke(Stroke::new(1.0_f32, pal.card_border))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.set_min_height(48.0);
                            let mut job = egui::text::LayoutJob::default();
                            let font = FontId::monospace(12.0);
                            let normal = egui::TextFormat {
                                font_id: font.clone(),
                                color: pal.text,
                                ..Default::default()
                            };
                            let under = egui::TextFormat {
                                font_id: font,
                                color: pal.accent,
                                underline: Stroke::new(1.5_f32, pal.accent),
                                ..Default::default()
                            };
                            if let Some((s, e)) = step.highlight
                                && s <= e
                                && e <= step.expr.len()
                                && step.expr.is_char_boundary(s)
                                && step.expr.is_char_boundary(e)
                            {
                                job.append(&step.expr[..s], 0.0, normal.clone());
                                job.append(&step.expr[s..e], 0.0, under);
                                job.append(&step.expr[e..], 0.0, normal);
                            } else {
                                job.append(&step.expr, 0.0, normal);
                            }
                            ui.label(job);
                        });
                });
                let mut do_restart_left = false;
                let mut do_step_out_right = false;
                ui_kit::footer_split(
                    ui,
                    |ui| {
                        let step_btn = |ui: &mut egui::Ui, label: &str, enabled: bool| -> bool {
                            ui.add_enabled_ui(enabled, |ui| {
                                ui_kit::secondary_button(ui, label).clicked()
                            })
                            .inner
                        };
                        if step_btn(ui, tr("步入", "Step In"), step.step_in_target.is_some()) {
                            do_step_in = true;
                        }
                        if step_btn(ui, tr("步出", "Step Out"), depth > 1) {
                            do_step_out = true;
                        }
                        if !step.done && step_btn(ui, tr("重新开始", "Restart"), true) {
                            do_restart_left = true;
                        }
                    },
                    |ui| {
                        // right_to_left: 先放「关闭」（最右），再放主按钮（位于其左侧）
                        if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                            open = false;
                        }
                        if step.done && depth == 1 {
                            if ui_kit::primary_button(ui, tr("重新开始", "Restart")).clicked() {
                                do_restart = true;
                            }
                        } else if step.done && depth > 1 {
                            if ui_kit::primary_button(ui, tr("步出", "Step Out")).clicked() {
                                do_step_out_right = true;
                            }
                        } else if ui_kit::primary_button(ui, tr("求值", "Evaluate")).clicked() {
                            do_step = true;
                        }
                    },
                );
                do_restart |= do_restart_left;
                do_step_out |= do_step_out_right;
            });
        if do_step {
            dlg.evaluator.step(&self.wb);
            let next = dlg.evaluator.current(&self.wb);
            if dlg.evaluator.depth() == 1 && next.done {
                dlg.finished_value = Some(next.expr);
            }
        } else if do_step_in {
            dlg.evaluator.step_in(&self.wb);
        } else if do_step_out {
            dlg.evaluator.step_out(&self.wb);
            let next = dlg.evaluator.current(&self.wb);
            if dlg.evaluator.depth() == 1 && next.done {
                dlg.finished_value = Some(next.expr);
            } else {
                dlg.finished_value = None;
            }
        } else if do_restart {
            dlg.evaluator.restart(&self.wb);
            dlg.finished_value = None;
        }
        if open {
            self.dialogs.formula.eval_formula_dlg = Some(dlg);
        }
    }

    /// UI-11.4：功能区「插入函数」与编辑栏 fx 共用同一个入口。
    /// 若当前编辑缓冲或活动单元格已包含公式（如 `=VLOOKUP(A1,B1:D10,2,FALSE)`），自动回填函数名与参数列表，
    /// 并记录被编辑的函数调用字符区间，以便确定后原地替换而不重复拼接。
    pub(crate) fn open_fn_wizard(&mut self) {
        let orig_doc_uid = if self.editing.is_some() {
            self.editor.edit_doc_uid.unwrap_or(self.doc_uid)
        } else {
            self.doc_uid
        };
        let orig_sheet = if self.editing.is_some() {
            self.editor.edit_sheet.unwrap_or(self.sheet_idx)
        } else {
            self.sheet_idx
        };
        let orig_sel = if self.editing.is_some() {
            self.editor.edit_sel.unwrap_or(self.sel)
        } else {
            self.sel
        };
        let parsed = if let Some(ed) = self.editing.as_ref() {
            parse_formula_call_at_caret(&ed.buf, ed.caret)
                .map(|(s, e, n, a)| (Some((s, e)), n, a))
        } else {
            let (r, c) = self.sel;
            if self.wb.is_formula_hidden(self.sheet_idx, r, c) {
                None
            } else {
                let sh = self.wb.sheet(self.sheet_idx);
                sh.formula_of(r, c)
                    .map(|f| sheetcore::xlinks::display_formula(&self.wb, f))
                    .and_then(|disp| parse_outer_formula_call(&disp))
                    .map(|(n, a)| (None, n, a))
            }
        };
        let (replace_span, name, args, explicit_end) = parsed
            .map(|(span, n, mut a)| {
                let end = if a.last().is_some_and(|s| s.is_empty()) { a.len() } else { 0 };
                size_wizard_slots(&n, &mut a, fn_arg_names(&n).len());
                (span, n, a, end)
            })
            .unwrap_or_else(|| (None, "SUM".into(), Vec::new(), 0));
        self.dialogs.formula.fn_wizard = Some(FnWizard {
            query: String::new(),
            name,
            args,
            explicit_end,
            scrolled: false,
            editing: self.editing.is_some(),
            cat: String::new(),
            orig_doc_uid,
            orig_sheet,
            orig_sel,
            target: (orig_doc_uid == self.doc_uid && orig_sheet == self.sheet_idx)
                .then(|| crate::sheet_edit_target::SheetEditTarget::current(self, orig_sel)),
            picked_books: self.editor.edit_picked_books.clone(),
            replace_span,
        });
    }

    /// 应用函数向导确认结果：编辑已有公式且存在 `replace_span` 时原地替换调用区间（绝不重复拼接），
    /// 否则在当前光标处插入；跨工作簿/跨表拾取中断时自动恢复原始文档、工作表与目标格。
    pub(crate) fn apply_fn_wizard(&mut self, w: &FnWizard) {
        self.editor.wiz_pick = None;
        self.editor.wiz_pick_armed = false;
        if self.doc_uid != w.orig_doc_uid
            && let Some(ti) = self.find_tab_by_uid(w.orig_doc_uid)
        {
            let _ = self.swap_active_tab_preserving_edit(ti);
        }
        if self.doc_uid != w.orig_doc_uid
            || self.wb.sheets.get(w.orig_sheet).is_none_or(|sh| sh.hidden)
            || self.editing.is_some() != w.editing
            || w.target.as_ref().is_some_and(|target| !target.valid(self))
            || (w.editing && (self.editor.edit_doc_uid.is_some_and(|uid| uid != w.orig_doc_uid)
                || self.editor.edit_sheet.is_some_and(|si| si != w.orig_sheet)
                || self.editor.edit_sel.is_some_and(|cell| cell != w.orig_sel)))
        {
            self.status = crate::i18n::pick("函数输入目标已变化，请重新选择。", "The formula target changed. Reselect the cell.").into();
            return;
        }
        if self.sheet_idx != w.orig_sheet {
            self.remember_sheet_view();
            self.load_sheet_view(w.orig_sheet);
        }
        if !w.editing {
            self.sel = w.orig_sel;
            self.sel_end = w.orig_sel;
        }
        let formula = w.as_formula();
        let inserted = if let Some(span) = w.replace_span.filter(|_| w.editing) {
            self.replace_formula_span(span, &formula)
        } else {
            self.insert_formula_at_caret(&formula)
        };
        if !inserted {
            return;
        }
        self.editor.edit_picked_books.extend(w.picked_books.clone());
        if !cfg!(test) || debug_flags::fnrecent_record() {
            crate::fnrecent::record(&w.name);
        }
        self.status = if crate::i18n::is_en() {
            format!("Inserted function {}", w.name)
        } else {
            format!("已插入函数 {}", w.name)
        };
    }

    /// 完成函数向导区域拾取：跨工作簿/跨表拾取时自动补上限定前缀，
    /// 写入目标参数槽并按需扩展可变长槽位，然后切回打开向导时的原始工作簿、工作表与目标格。
    pub(crate) fn apply_wiz_pick_selection(&mut self) -> Option<String> {
        let i = self.editor.wiz_pick.take()?;
        self.editor.wiz_pick_armed = false;
        let picked_sheet = self.sheet_idx;
        let orig_doc_uid = self.dialogs.formula.fn_wizard.as_ref().map(|w| w.orig_doc_uid);
        let orig_sheet = self.dialogs.formula.fn_wizard.as_ref().map(|w| w.orig_sheet);
        let cross_doc = orig_doc_uid.is_some_and(|u| u != self.doc_uid);
        let mut picked_book_entry: Option<(String, u64)> = None;
        let label = if cross_doc {
            let book = self.picked_book_label();
            picked_book_entry = Some((sheetcore::path_norm::normalize_nfc(&book).to_lowercase(), self.doc_uid));
            let core = wiz_range_label_with_abs(self.sel, self.sel_end, true);
            let sh_name = self
                .wb
                .sheets
                .get(picked_sheet)
                .map(|s| s.name.as_str())
                .unwrap_or("Sheet1");
            format!("{}!{core}", external_sheet_ref_name(&book, sh_name))
        } else {
            let core = wiz_range_label(self.sel, self.sel_end);
            if let Some(os) = orig_sheet
                && os != picked_sheet
                && let Some(sh) = self.wb.sheets.get(picked_sheet)
            {
                format!("{}!{core}", sheet_ref_name(&sh.name))
            } else {
                core
            }
        };
        let mut restore_doc_uid = None;
        let mut restore_sheet = None;
        let mut restore_sel = None;
        if let Some(w) = self.dialogs.formula.fn_wizard.as_mut() {
            if let Some((ref bk, suid)) = picked_book_entry {
                w.picked_books.insert(bk.clone(), suid.into());
            }
            if i >= w.args.len() {
                w.args.resize(i + 1, String::new());
            }
            w.args[i] = label.clone();
            size_wizard_slots(&w.name, &mut w.args, 0);
            restore_doc_uid = Some(w.orig_doc_uid);
            restore_sheet = Some(w.orig_sheet);
            restore_sel = Some(w.orig_sel);
        }
        if let Some((bk, suid)) = picked_book_entry {
            self.editor.edit_picked_books.insert(bk, suid.into());
        }
        if let Some(ouid) = restore_doc_uid
            && self.doc_uid != ouid
            && let Some(ti) = self.find_tab_by_uid(ouid)
        {
            let _ = self.swap_active_tab_preserving_edit(ti);
        }
        if let Some(os) = restore_sheet
            && self.sheet_idx != os
            && os < self.wb.sheets.len()
        {
            self.remember_sheet_view();
            self.load_sheet_view(os);
        }
        if let Some(orig) = restore_sel {
            self.sel = orig;
            self.sel_end = orig;
        }
        self.status = if crate::i18n::is_en() {
            format!("Picked {label}")
        } else {
            format!("拾取 {label}")
        };
        Some(label)
    }

    /// UI-11.4：插入函数向导 —— 搜索 + 参数填空 + 插到光标处。
    pub(crate) fn fn_wizard_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut w) = self.dialogs.formula.fn_wizard.take() else {
            return;
        };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        if w.name.is_empty() {
            w.name = "SUM".into();
        }
        let mut pick_req: Option<usize> = None;
        let mut list: Vec<&'static str> = Vec::new();
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;
        // Focused controls own Enter. Only use the default action without a focus owner.
        let enter_pressed = ctx.memory(|m| m.focused().is_none() && !m.any_popup_open())
            && ctx.input(|i| i.key_pressed(egui::Key::Enter));
        let pal = theme::palette();
        let dlg_out = ui_kit::window(
            ctx,
            tr("插入函数", "Insert Function"),
            if en { 680.0_f32 } else { 640.0_f32 },
        )
            .scrollable(false)
            .open(&mut open)
            .resizable(true)
            .collapsible(false)
            .block_background(self.editor.wiz_pick.is_none())
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;

                ui_kit::body_above_footer(ui, |ui| {
                    // 顶部筛选与搜索条卡片
                    ui_kit::dialog_card_frame(pal)
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let cur_cat = if w.cat.is_empty() {
                                    tr("全部", "All").to_string()
                                } else {
                                    fn_category_label(&w.cat).to_string()
                                };
                                let cat_w = if en { 164.0_f32 } else { 140.0_f32 };
                                let cat_row_w = if en { 152.0_f32 } else { 120.0_f32 };
                                ui_kit::combo_box_custom(ui, "fn_wizard_cat", &cur_cat, cat_w, |ui, close| {
                                    if ui_kit::combo_option_row(ui, tr("全部", "All"), w.cat.is_empty(), cat_row_w).clicked() {
                                        w.cat.clear();
                                        *close = true;
                                    }
                                    for c in sheetcore::formula::fncat::CATEGORIES {
                                        if ui_kit::combo_option_row(ui, fn_category_label(c), w.cat == *c, cat_row_w).clicked() {
                                            w.cat = (*c).to_string();
                                            *close = true;
                                        }
                                    }
                                });
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(tr("搜索函数", "Search"))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                );
                                let search = ui_kit::singleline_edit(ui, &mut w.query, |te| {
                                    te.desired_width(220.0)
                                        .hint_text(tr("输入函数名或首字母", "Type function name or prefix"))
                                });
                                apply |= ui_kit::text_edit_enter_submitted(ui, &search);
                                ui_kit::autofocus(ui, &search);
                                // The search and category controls can change on the
                                // very frame that confirms the dialog.
                                let q = w.query.trim().to_ascii_uppercase();
                                list = sheetcore::formula::fncat::catalog()
                                    .into_iter()
                                    .filter(|n| {
                                        (q.is_empty() || n.contains(&q))
                                            && (w.cat.is_empty() || sheetcore::formula::fncat::category(n) == w.cat)
                                    })
                                    .collect();
                                list.sort_unstable();
                                if !q.is_empty() {
                                    // 前缀命中的排前面
                                    list.sort_by_key(|n| (!n.starts_with(q.as_str())) as u8);
                                }
                                if !list.is_empty() && !list.iter().any(|n| **n == w.name) {
                                    // 搜索把当前函数过滤掉了：选中第一个匹配项
                                    w.name = list[0].to_string();
                                    w.args.clear();
                                    w.explicit_end = 0;
                                    w.scrolled = false;
                                }
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let count_txt = if en {
                                        format!("{} functions", list.len())
                                    } else {
                                        format!("{} 个函数", list.len())
                                    };
                                    egui::Frame::NONE
                                        .fill(pal.card_bg)
                                        .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
                                        .corner_radius(10.0)
                                        .inner_margin(egui::Margin::symmetric(8, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new(count_txt)
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                        });
                                });
                            });
                        });

                    // 主体双栏：左侧函数列表 + 右侧签名与参数详情卡片
                    let total_w = ui.available_width();
                    let left_w = 256.0_f32;
                    let right_w = (total_w - left_w - 8.0).max(280.0);
                    ui.horizontal_top(|ui| {
                        ui.vertical(|ui| {
                            ui.set_width(left_w);
                            ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui_kit::style_list_scrollbar(ui);
                                egui::ScrollArea::vertical()
                                    .id_salt("fn_wizard_list")
                                    .max_height(316.0)
                                    .auto_shrink([false, false])
                                    .min_scrolled_height(316.0)
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 1.5;
                                        for name in &list {
                                            let selected = w.name == **name;
                                            let sec = if en {
                                                fn_category_label(sheetcore::formula::fncat::category(name))
                                            } else {
                                                function_desc(name)
                                            };
                                            let font = if selected {
                                                ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
                                            } else {
                                                egui::FontId::proportional(ui_kit::T_BODY)
                                            };
                                            let ink = if selected && !pal.theme.is_dark() {
                                                pal.accent_hover
                                            } else {
                                                pal.text
                                            };
                                            let resp = ui_kit::dialog_option_row(
                                                ui,
                                                23.0,
                                                selected,
                                                name,
                                                ink,
                                                font,
                                                Some((sec, pal.text_weak, false)),
                                            );
                                            if selected && !w.scrolled {
                                                resp.scroll_to_me(Some(egui::Align::Center));
                                                w.scrolled = true;
                                            }
                                            if resp.clicked() {
                                                w.name = (*name).to_string();
                                                w.args.clear();
                                                w.explicit_end = 0;
                                            }
                                        }
                                    });
                            });
                        });

                        ui.vertical(|ui| {
                            ui.set_width(right_w);
                            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.set_min_height(304.0);
                                ui.spacing_mut().item_spacing.y = 6.0;
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(&w.name)
                                            .font(ui_kit::bold(16.0))
                                            .color(pal.text),
                                    );
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        let url = if en {
                                            format!(
                                                "https://support.microsoft.com/en-us/search/results?query={}%20function",
                                                w.name
                                            )
                                        } else {
                                            help_url(&w.name)
                                        };
                                        ui.hyperlink_to(tr("官方文档 ↗", "Help ↗"), url).on_hover_text(tr(
                                            "在浏览器中查看函数说明",
                                            "Open official documentation for this function in your browser",
                                        ));
                                    });
                                });
                                let desc_txt = if en {
                                    format!(
                                        "Category: {}",
                                        fn_category_label(sheetcore::formula::fncat::category(&w.name))
                                    )
                                } else {
                                    function_desc(&w.name).to_string()
                                };
                                ui.label(
                                    egui::RichText::new(desc_txt)
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                );
                                let sig = formula_signature(&w.name);
                                let sig_disp = if en {
                                    sig.replace("(参数…)", "(args…)")
                                } else {
                                    sig
                                };
                                egui::Frame::NONE
                                    .fill(pal.page_bg)
                                    .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
                                    .corner_radius(4.0)
                                    .inner_margin(egui::Margin::symmetric(8, 5))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(sig_disp)
                                                    .monospace()
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text),
                                            )
                                            .wrap(),
                                        );
                                    });

                                let base_labels = fn_arg_names(&w.name);
                                if base_labels.is_empty() && w.args.is_empty() {
                                    ui.label(
                                        egui::RichText::new(tr(
                                            "此函数参数数量可变，请直接在编辑栏中输入参数。",
                                            "Variable signature: enter arguments directly in the formula bar.",
                                        ))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                    );
                                } else {
                                    size_wizard_slots(&w.name, &mut w.args, base_labels.len());
                                    let labels = fn_arg_labels_for(&w.name, w.args.len());
                                    let arg_w = if en { 164.0_f32 } else { 150.0_f32 };
                                    ui.scope(|ui| {
                                        let base_widgets = ui.visuals().widgets.clone();
                                        ui_kit::style_list_scrollbar(ui);
                                        egui::ScrollArea::vertical()
                                            .id_salt("fn_wizard_args_scroll")
                                            .max_height(172.0)
                                            .auto_shrink([false, true])
                                            .show(ui, |ui| {
                                                ui.visuals_mut().widgets = base_widgets;
                                                egui::Grid::new("fn_wizard_args")
                                                    .num_columns(3)
                                                    .spacing([8.0, 6.0])
                                                    .show(ui, |ui| {
                                                        for i in 0..w.args.len() {
                                                            let label = labels
                                                                .get(i)
                                                                .map(|s| s.as_str())
                                                                .unwrap_or("arg（可选）");
                                                            ui.label(
                                                                egui::RichText::new(fn_arg_plain(label))
                                                                    .size(ui_kit::T_SMALL)
                                                                    .color(pal.text_weak),
                                                            );
                                                            let hint = if label.ends_with("（可选）") {
                                                                tr("可空", "Optional")
                                                            } else {
                                                                ""
                                                            };
                                                            let arg = ui_kit::singleline_edit(ui, &mut w.args[i], |te| {
                                                                te.desired_width(arg_w).hint_text(hint)
                                                            });
                                                            apply |= ui_kit::text_edit_enter_submitted(ui, &arg);
                                                            if ui_kit::compact_button(ui, tr("拾取", "Pick"))
                                                                .on_hover_text(tr(
                                                                    "在工作表中拖选单元格区域",
                                                                    "Drag to select a range on the sheet (supports switching sheets)",
                                                                ))
                                                                .clicked()
                                                            {
                                                                pick_req = Some(i);
                                                            }
                                                            ui.end_row();
                                                        }
                                                    });
                                            });
                                    });
                                }
                                egui::Frame::NONE
                                    .fill(pal.accent_tint)
                                    .stroke(egui::Stroke::new(1.0_f32, pal.accent_border()))
                                    .corner_radius(4.0)
                                    .inner_margin(egui::Margin::symmetric(8, 5))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(w.as_formula())
                                                    .monospace()
                                                    .size(ui_kit::T_SMALL)
                                                    .color(if pal.theme.is_dark() {
                                                        pal.text
                                                    } else {
                                                        pal.accent
                                                    }),
                                            )
                                            .wrap(),
                                        );
                                    });
                            });
                        });
                    });
                });
                // Enter = 确定（Excel 里在向导里回车就是确定）
                if enter_pressed {
                    apply = true;
                }
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("确定", "OK"),
                    !list.is_empty(),
                    tr("取消", "Cancel"),
                );
                if ok_clicked {
                    apply = true;
                }
                if cancel_clicked {
                    cancel = true;
                    open = false;
                }
            });
        let dlg_rect = dlg_out.map(|r| r.response.rect);
        let n_args = w.args.len();
        if std::env::var("SC_WIZ_LOG").is_ok() {
            eprintln!(
                "[wiz] name={:?} matches={} args={} open={} apply={} last_view={:?} used={:?} rect={:?}",
                w.name,
                list.len(),
                n_args,
                open,
                apply,
                self.interaction.last_view,
                ctx.used_rect(),
                dlg_rect
            );
        }
        if apply && !list.is_empty() && open && !cancel {
            // 回车确定后要把这个按键吃掉：同一帧稍后画的格内编辑器
            // 会把它当成「提交并下移」，导致刚插进去的公式被立刻写死。
            ctx.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
            });
            let formula = w.as_formula();
            self.apply_fn_wizard(&w);
            if std::env::var("SC_WIZ_LOG").is_ok() {
                eprintln!(
                    "[wiz] applied formula={:?} editing={:?} sel={:?}",
                    formula,
                    self.editing.as_ref().map(|e| (e.buf.clone(), e.caret)),
                    self.sel
                );
            }
        } else if !cancel && open {
            self.dialogs.formula.fn_wizard = Some(w);
        } else {
            self.editor.wiz_pick = None;
            self.editor.wiz_pick_armed = false;
            if self.doc_uid != w.orig_doc_uid
                && let Some(ti) = self.find_tab_by_uid(w.orig_doc_uid)
            {
                let _ = self.swap_active_tab_preserving_edit(ti);
            }
            if self.sheet_idx != w.orig_sheet && w.orig_sheet < self.wb.sheets.len() {
                self.remember_sheet_view();
                self.load_sheet_view(w.orig_sheet);
            }
        }
        if let Some(i) = pick_req {
            self.editor.wiz_pick = Some(i);
            self.editor.wiz_pick_armed = false;
            self.editor.wiz_pick_time = ctx.input(|i| i.time);
            self.status = tr(
                "请在工作表中拖选单元格区域，松开鼠标完成拾取",
                "Drag to select a range on the sheet (switching sheets/workbooks is supported); release to fill the argument",
            )
            .into();
        }
        // 拾取：在表格内按下拖选并松手那一帧，把选区（含跨表前缀）写入目标参数槽并还原原表与目标格
        if self.editor.wiz_pick.is_some()
            && self.editor.wiz_pick_armed
            && ctx.input(|i| i.time) > self.editor.wiz_pick_time
            && ctx.input(|inp| inp.pointer.any_released())
        {
            self.apply_wiz_pick_selection();
        }
    }

    pub(crate) fn link_dialog(&mut self, ctx: &egui::Context) {
        use super::range_picker::RangePickOutcome;
        use crate::small_dialogs::what_if_formula::{draw_link_dialog, LinkDialogOutcome};

        let Some((target, mut draft)) = self.dialogs.formula.link_dlg.take() else { return };
        if !target.valid(self) || self.wb.sheet(target.sheet).hidden {
            self.chrome.dialog_modal = true;
            self.clear_grid_press();
            self.set_status_warn(i18n::pick("目标工作表已改变，请重新取数", "Destination changed. Start again."));
            return;
        }
        if let Some(pick) = draft.picking.take() {
            // The importer generates a formula even for empty cells.
            let preview = self.dialog_range_preview(None, Some((
                sheetcore::undo::MAX_DENSE_RECT_KEYS as u64,
                i18n::pick("拾取区域最多 50 万格", "Select up to 500,000 cells"),
            )));
            match self.update_dialog_range_pick(
                ctx, pick, &target,
                i18n::pick("拾取来源区域", "Select Source Range"),
                i18n::pick(
                    "可切换工作表，拖选后按 Enter 确认，按 Esc 取消。",
                    "Switch sheets and drag to select. Enter to accept, Esc to cancel.",
                ),
                preview,
            ) {
                RangePickOutcome::Pending(pick) => draft.picking = Some(pick),
                RangePickOutcome::Accepted { address, source } => {
                    draft.text = address;
                    draft.picked_source = Some(source);
                }
                RangePickOutcome::Cancelled => {}
                RangePickOutcome::Invalidated => return,
            }
        } else {
            match draw_link_dialog(ctx, &mut draft) {
                LinkDialogOutcome::Pick => {
                    draft.picking = Some(self.begin_dialog_range_pick());
                    ctx.request_repaint();
                }
                LinkDialogOutcome::Apply => {
                    if let Some(source) = &draft.picked_source
                        && !self.picked_range_valid(source, &draft.text)
                    {
                        self.set_status_warn(i18n::pick("来源表已改变，请重新拾取", "Source changed. Select the range again."));
                    } else {
                        self.start_sheet_link(&draft.text, target);
                        return;
                    }
                }
                LinkDialogOutcome::Close => return,
                LinkDialogOutcome::KeepOpen => {}
            }
        }
        self.dialogs.formula.link_dlg = Some((target, draft));
    }

    /// 外部链接：看看有哪些、缓存多少格、需不需要更新、打开源工作簿或断开链接
    pub(crate) fn xlink_dialog(&mut self, ctx: &egui::Context) {
        if !self.dialogs.formula.xlink_dlg {
            return;
        }
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let mut open = self.dialogs.formula.xlink_dlg;
        // None = no command, Some(None) = all, Some(Some(index)) = this relationship.
        let mut refresh = None;
        let mut forget: Option<usize> = None;
        let mut change: Option<usize> = None;
        let mut open_source: Option<PathBuf> = None;
        let mut switch_open_tab: Option<usize> = None;
        let uid = self.doc_uid;
        let offline_binary = crate::doc_io::xlinks::is_offline_binary_xlinks(&self.wb);
        let offline_tip = tr(
            "旧版 .xls/.xlsb 原包模式保持外部链接缓存离线以确保可原位保存；请先「另存为 .xlsx」后再刷新、更改源或断开链接",
            "Legacy .xls/.xlsb preserve mode keeps external link caches offline so in-place saves succeed; Save As .xlsx first to update, change, or break links.",
        );
        let win_w = if en { 720.0_f32 } else { 640.0_f32 };
        ui_kit::window(ctx, tr("外部链接", "External Links"), win_w)
            .open(&mut open)
            .resizable(true)
            .default_width(win_w)
            .show(ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                if self.wb.links.is_empty() {
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            egui::RichText::new(tr(
                                "当前工作簿没有外部链接。",
                                "This workbook has no external workbook links.",
                            ))
                            .color(pal.text_weak),
                        );
                    });
                } else {
                    ui_kit::dialog_section_title(
                        ui,
                        tr("已关联的外部工作簿", "Linked Workbooks"),
                    );
                    let hdr = |ui: &mut egui::Ui, text: &str| {
                        ui.label(
                            egui::RichText::new(text)
                                .font(ui_kit::medium_in(ctx, 12.0))
                                .color(pal.text),
                        );
                    };
                    let base_widgets = ui.visuals().widgets.clone();
                    ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("xlink_list_scroll")
                            .max_height(220.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.visuals_mut().widgets = base_widgets;
                                egui::Grid::new("xlink_grid")
                                    .striped(true)
                                    .spacing([10.0, 6.0])
                                    .num_columns(6)
                                    .show(ui, |ui| {
                                        hdr(ui, tr("工作簿", "Workbook"));
                                        hdr(ui, tr("引用工作表", "Sheets"));
                                        hdr(ui, tr("状态 / 缓存", "Status / Cache"));
                                        hdr(ui, tr("更新", "Update"));
                                        hdr(ui, tr("源文件", "Source"));
                                        hdr(ui, tr("操作", "Action"));
                                        ui.end_row();
                                        for (i, l) in self.wb.links.iter().enumerate() {
                                            let open_tab = self.find_open_tab_for_link(l);
                                            // 区分“尚未解析(None)”与“已解析但文件缺失(Some(None))”，绝不在每帧渲染时重复扫目录或访问离线网络盘
                                            let resolved = self.app.xlink_resolved.get(&(uid, l.index))
                                                .cloned().flatten();
                                            let hover_src = resolved
                                                .as_ref()
                                                .map(|p| {
                                                    if en {
                                                        format!("Linked source file: {}", p.display())
                                                    } else {
                                                        format!("已关联源文件：{}", p.display())
                                                    }
                                                })
                                                .unwrap_or_else(|| {
                                                    if l.target.is_empty() {
                                                        l.abs.clone().unwrap_or_default()
                                                    } else {
                                                        l.target.clone()
                                                    }
                                                });
                                            let bounded = |ui: &mut egui::Ui, value: &str, tip: &str| {
                                                let text = egui::WidgetText::from(value.replace(['\r', '\n'], " "));
                                                let galley = text.into_galley(ui, Some(egui::TextWrapMode::Truncate), 136.0, egui::TextStyle::Body);
                                                ui.label(galley).on_hover_text(tip);
                                            };
                                            bounded(ui, &sheetcore::xlinks::label(l), &hover_src);
                                            let sheets = if l.sheets.is_empty() {
                                                "—".to_string()
                                            } else if en {
                                                l.sheets.join(", ")
                                            } else {
                                                l.sheets.join("、")
                                            };
                                            bounded(ui, &sheets, &sheets);
                                            let (status_txt, status_col, status_tip) = if offline_binary {
                                                (
                                                    if !l.cache.is_empty() {
                                                        if en {
                                                            format!("Offline cache ({} cells)", l.cache.len())
                                                        } else {
                                                            format!("离线缓存（{} 格）", l.cache.len())
                                                        }
                                                    } else {
                                                        tr("离线引用", "Offline link").to_string()
                                                    },
                                                    pal.warn_fg,
                                                    offline_tip,
                                                )
                                            } else if open_tab.is_some() {
                                                (
                                                    if en {
                                                        format!("Live ({} cells)", l.cache.len())
                                                    } else {
                                                        format!("实时联动中（{} 格）", l.cache.len())
                                                    },
                                                    pal.accent,
                                                    tr(
                                                        "该源工作簿已在当前窗口标签页中打开，修改将实时自动同步",
                                                        "Source workbook is open in a tab; edits sync automatically in real time.",
                                                    ),
                                                )
                                            } else if resolved.is_some() {
                                                (
                                                    if en {
                                                        format!("Auto-sync ({} cells)", l.cache.len())
                                                    } else {
                                                        format!("自动同步中（{} 格）", l.cache.len())
                                                    },
                                                    pal.accent,
                                                    tr(
                                                        "源文件已就绪，磁盘保存修改后会自动读取最新数据并重算",
                                                        "Source file is available; changes saved to disk will reload and recalculate automatically.",
                                                    ),
                                                )
                                            } else if !l.cache.is_empty() {
                                                (
                                                    if en {
                                                        format!("Cached ({} cells)", l.cache.len())
                                                    } else {
                                                        format!("内嵌缓存（{} 格）", l.cache.len())
                                                    },
                                                    pal.warn_fg,
                                                    tr(
                                                        "暂未在原路径、同目录、子目录或最近打开记录中找到该源文件；将源文件放入同目录或点「更改源…」后即会自动同步",
                                                        "Source file not found in the original path, folder, subfolders, or recent files. Place it nearby or click \"Change Source…\" to resume auto-sync.",
                                                    ),
                                                )
                                            } else {
                                                (
                                                    tr("未找到源文件", "Source not found").to_string(),
                                                    pal.err_fg,
                                                    tr(
                                                        "未找到该源文件且无内嵌缓存，请放入同目录或点击「更改源…」定位文件",
                                                        "Source file not found and no cached values exist. Place it in the same folder or click \"Change Source…\" to locate it.",
                                                    ),
                                                )
                                            };
                                            let status = egui::WidgetText::from(egui::RichText::new(status_txt).color(status_col));
                                            ui.label(status.into_galley(ui, Some(egui::TextWrapMode::Truncate), 156.0, egui::TextStyle::Body))
                                                .on_hover_text(status_tip);
                                            ui.add_enabled_ui(!offline_binary, |ui| {
                                                if ui_kit::compact_button(ui, tr("立即同步", "Update"))
                                                    .on_hover_text(tr(
                                                        "立即强制重读源文件并重算",
                                                        "Reload source file and recalculate now",
                                                    ))
                                                    .on_disabled_hover_text(offline_tip)
                                                    .clicked()
                                                {
                                                    refresh = Some(Some(l.index));
                                                }
                                            });
                                            ui.horizontal(|ui| {
                                                if let Some(ti) = open_tab {
                                                    if ui_kit::compact_button(ui, tr("切到源表", "Go to Tab")).clicked() {
                                                        switch_open_tab = Some(ti);
                                                    }
                                                } else if let Some(ref p) = resolved {
                                                    if ui_kit::compact_button(ui, tr("打开", "Open")).clicked() {
                                                        open_source = Some(p.clone());
                                                    }
                                                }
                                                ui.add_enabled_ui(!offline_binary, |ui| {
                                                    if ui_kit::compact_button(ui, tr("更改源…", "Change Source…"))
                                                        .on_disabled_hover_text(offline_tip)
                                                        .clicked()
                                                    {
                                                        change = Some(i);
                                                    }
                                                });
                                            });
                                            ui.add_enabled_ui(!offline_binary, |ui| {
                                                if ui_kit::compact_danger_button(ui, tr("断开", "Break Link"))
                                                    .on_hover_text(tr(
                                                        "断开外部链接并将关联公式替换为当前数值",
                                                        "Break external link and replace linked formulas with static values",
                                                    ))
                                                    .on_disabled_hover_text(offline_tip)
                                                    .clicked()
                                                {
                                                    forget = Some(i);
                                                }
                                            });
                                            ui.end_row();
                                        }
                                    });
                            });
                    });
                }
                if !self.wb.links.is_empty() {
                    ui.label(
                        egui::RichText::new(if offline_binary {
                            offline_tip
                        } else {
                            tr(
                                "源文件修改保存后将自动同步并重算；断开链接会将关联公式转为静态数值。",
                                "Saved changes in source workbooks sync automatically. Breaking a link converts formulas to static values.",
                            )
                        })
                        .size(ui_kit::T_SMALL)
                        .color(if offline_binary { pal.warn_fg } else { pal.text_weak }),
                    );
                }
                if self.wb.links.is_empty() {
                    if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                        self.dialogs.formula.xlink_dlg = false;
                    }
                } else {
                    ui_kit::footer_split(
                        ui,
                        |ui| {
                            ui.add_enabled_ui(!offline_binary, |ui| {
                                if ui_kit::secondary_button(ui, tr("全部立即同步", "Update All"))
                                    .on_hover_text(tr(
                                        "立即重读全部外部源文件与已打开标签页并重算",
                                        "Reload all external source files and open tabs and recalculate now",
                                    ))
                                    .on_disabled_hover_text(offline_tip)
                                    .clicked()
                                {
                                    refresh = Some(None);
                                }
                            });
                        },
                        |ui| {
                            if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                                self.dialogs.formula.xlink_dlg = false;
                            }
                        },
                    );
                }
            });
        if let Some(ti) = switch_open_tab {
            self.dialogs.formula.xlink_dlg = false;
            self.switch_tab(ti);
            return;
        }
        if let Some(p) = open_source {
            self.open_in_new_tab(p);
            self.dialogs.formula.xlink_dlg = false;
        }
        if let Some(i) = change {
            if self.can_change_external_link_source(i) {
                if let Some(p) = crate::native_dialog::FileDialog::new()
                    .add_filter(tr("Excel 工作簿", "Excel Workbooks"), &["xlsx", "xlsm", "xls"])
                    .pick_file()
                {
                    if let Some(link_idx) = self.change_external_link_source(i, p) {
                        refresh = Some(Some(link_idx));
                    }
                }
            }
        }
        if let Some(i) = forget {
            if !offline_binary && i < self.wb.links.len() {
                if self.execute_break_link_tx(i).is_none() {
                    self.dialogs.formula.xlink_dlg = open;
                    return;
                }
            }
        }
        if let Some(only) = refresh {
            crate::doc_io::xlinks::request_refresh(self, ctx, only);
        }
        if !open {
            self.dialogs.formula.xlink_dlg = false;
        }
    }

    /// 预检是否允许更改第 `i` 个外部链接的源文件：
    /// 校验离线二进制模式、编辑冻结、工作簿结构保护、全工作簿引用单元格的跨表写入保护与协作同步准入。
    pub(crate) fn can_change_external_link_source(&mut self, i: usize) -> bool {
        let tr = crate::i18n::pick;
        if crate::doc_io::xlinks::is_offline_binary_xlinks(&self.wb)
            || i >= self.wb.links.len()
            || self.edit_blocked_non_lock()
        {
            return false;
        }
        if self.wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
            self.status = tr(
                "工作簿结构受保护，无法更改外部链接源",
                "Workbook structure is protected; cannot change external link source",
            )
            .into();
            return false;
        }
        let change_lbl = tr("更改外部链接源", "Change External Link Source");
        let affected_by_sheet = sheetcore::xlinks::link_source_affected_cells(&self.wb, i);
        for (si, coords) in &affected_by_sheet {
            if !self.write_preflight_on(*si, coords, change_lbl) {
                return false;
            }
        }
        if self.net.is_some() || self.doc.collab.room_lost {
            let (before, removed_before) = self.wb.capture_external_links();
            let probe_kind = sheetcore::sync::SheetMetaKind::ExternalLinks {
                before: before.clone(),
                after: before,
                removed_before,
                removed_after: removed_before,
            };
            let sendable = !self.doc.collab.room_lost
                && self
                    .net
                    .as_ref()
                    .is_some_and(|n| n.can_send_peer_eq_meta(0, &probe_kind));
            if !sendable {
                self.status = tr(
                    "当前协作房间无法同步外部链接变更，请退出共享后再更改源",
                    "This shared session cannot sync external links. Leave it to change link source",
                )
                .into();
                return false;
            }
        }
        true
    }

    /// 校验并应用外部链接新源文件（返回成功更新后的 `link_idx`，供刷新源缓存使用）。
    pub(crate) fn change_external_link_source(&mut self, i: usize, p: PathBuf) -> Option<usize> {
        let tr = crate::i18n::pick;
        if !self.can_change_external_link_source(i) {
            return None;
        }
        let Some((target, absolute)) = Self::xlink_file_targets(self.wb.path.as_deref(), &p) else {
            self.status = tr(
                "文件路径无法写入工作簿外部关系",
                "Cannot store this file path as an external workbook relationship",
            )
            .into();
            return None;
        };
        let before_links = self.wb.capture_external_links();
        if self.net.is_some() || self.doc.collab.room_lost {
            let mut after = before_links.0.clone();
            if let Some(l) = after.get_mut(i) {
                l.target = target.clone();
                l.abs = Some(absolute.clone());
                l.cache.clear();
                l.refreshed = true;
            }
            let kind = sheetcore::sync::SheetMetaKind::ExternalLinks {
                before: before_links.0.clone(),
                after,
                removed_before: before_links.1,
                removed_after: before_links.1,
            };
            let sendable = !self.doc.collab.room_lost
                && self
                    .net
                    .as_ref()
                    .is_some_and(|n| n.can_send_peer_eq_meta(0, &kind));
            if !sendable {
                self.status = tr(
                    "当前协作房间无法同步外部链接变更，请退出共享后再更改源",
                    "This shared session cannot sync external links. Leave it to change link source",
                )
                .into();
                return None;
            }
        }
        recent::touch(&p);
        self.app.recent_cache = None;
        let uid = self.doc_uid;
        let link_idx = self.wb.links[i].index;
        let was_shared = self.only_shared_cell_edits();
        {
            let l = &mut self.wb.links[i];
            l.target = target;
            l.abs = Some(absolute);
            l.cache.clear();
            l.refreshed = true; // persist the cleared cache even when the new source cannot be read
        }
        self.app.xlink_stamps.remove(&(uid, link_idx));
        self.app.xlink_tab_gens.remove(&(uid, link_idx));
        self.app.xlink_tab_uids.remove(&(uid, link_idx));
        self.app.xlink_resolved.insert((uid, link_idx), Some(p));
        self.finish_post_mutation_effects(
            &sheetcore::tx::RecalcScope::None,
            false,
            true,
            false,
            None,
        );
        self.sync_external_links_meta(before_links, was_shared);
        self.app.xlink_bg_rx = None;
        // A missing or empty replacement source must not leave formulas
        // displaying values from the old workbook.
        self.request_silent_bg_recalc();
        Some(link_idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h12_change_external_link_source_enforces_cross_sheet_and_structure_protection() {
        let _env = crate::test_env::TestEnv::new("h12-xlink-change-source");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.path = Some(_env.path("host.xlsx"));
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        app.wb.links.push(sheetcore::xlinks::ExternalBook {
            index: 1,
            part: "xl/externalLinks/externalLink1.xml".into(),
            target: "old_source.xlsx".into(),
            abs: Some(_env.path("old_source.xlsx").to_string_lossy().into_owned()),
            sheets: vec!["Data".into()],
            cache: Default::default(),
            defined_names: Default::default(),
            refreshed: false,
        });
        app.wb.sheet_mut(1).set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(10.0),
                formula: Some("=[1]Data!A1".into()),
            },
        );
        app.sheet_idx = 0; // Active sheet is unprotected Sheet1!
        let new_src = _env.path("new_source.xlsx");

        // 1) Sheet2 (referencing [1]) is protected -> blocked even though Sheet1 is unprotected!
        app.wb.sheet_mut(1).protection = Some(sheetcore::protection::SheetProtection::default());
        assert!(!app.can_change_external_link_source(0));
        assert!(app.change_external_link_source(0, new_src.clone()).is_none());
        assert_eq!(app.wb.links[0].target, "old_source.xlsx");

        // 2) Unprotect Sheet2, but enable workbook structure protection -> blocked!
        app.wb.sheet_mut(1).protection = None;
        app.wb.protection = Some(sheetcore::protection::WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        assert!(!app.can_change_external_link_source(0));
        assert!(app.change_external_link_source(0, new_src.clone()).is_none());
        assert_eq!(app.wb.links[0].target, "old_source.xlsx");

        // 3) Clear workbook protection -> Change Source succeeds!
        app.wb.protection = None;
        assert!(app.can_change_external_link_source(0));
        assert_eq!(app.change_external_link_source(0, new_src), Some(1));
        assert_eq!(app.wb.links[0].target, "new_source.xlsx");
    }
}

#[cfg(test)]
mod m5p2c_n1219;
