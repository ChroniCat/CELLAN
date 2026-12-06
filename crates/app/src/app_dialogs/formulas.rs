//! Formula inspection, function selection and external workbook references.

use crate::*;

impl SheetApp {
    pub(crate) fn eval_formula_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.dialogs.formula.eval_formula_dlg.take() else {
            return;
        };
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

        ui_kit::window(ctx, "公式求值", 480.0)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("引用：{ref_label}"))
                            .font(ui_kit::medium_in(ctx, 12.0)),
                    );
                    if depth > 1 {
                        ui.label(
                            egui::RichText::new(format!("（步入深度 {depth}）"))
                                .size(11.0)
                                .color(theme::palette().accent),
                        );
                    }
                });
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("求值（带下划线部分将在下一步计算）：")
                        .size(11.0)
                        .color(theme::palette().text_weak),
                );
                egui::Frame::group(ui.style())
                    .fill(theme::palette().card_bg)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.set_min_height(48.0);
                        let mut job = egui::text::LayoutJob::default();
                        let font = FontId::monospace(12.0);
                        let pal = theme::palette();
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
                let mut do_restart_left = false;
                ui_kit::footer_split(
                    ui,
                    |ui| {
                        let pal = theme::palette();
                        let step_btn = |ui: &mut egui::Ui, label: &str, enabled: bool| -> bool {
                            ui.add_enabled(
                                enabled,
                                egui::Button::new(
                                    egui::RichText::new(label)
                                        .size(12.0)
                                        .color(if enabled { pal.text } else { pal.text_weak }),
                                )
                                .corner_radius(6.0)
                                .min_size(egui::vec2(56.0, 32.0)),
                            )
                            .clicked()
                        };
                        if step_btn(ui, "步入", step.step_in_target.is_some()) {
                            do_step_in = true;
                        }
                        if step_btn(ui, "步出", depth > 1) {
                            do_step_out = true;
                        }
                        if !step.done && step_btn(ui, "重新开始", true) {
                            do_restart_left = true;
                        }
                    },
                    |ui| {
                        // right_to_left: 先放「关闭」（最右），再放主按钮（位于其左侧）
                        if ui_kit::secondary_button(ui, "关闭").clicked() {
                            open = false;
                        }
                        if step.done {
                            if ui_kit::primary_button(ui, "重新开始").clicked() {
                                do_restart = true;
                            }
                        } else if ui_kit::primary_button(ui, "求值").clicked() {
                            do_step = true;
                        }
                    },
                );
                do_restart |= do_restart_left;
            });
        if do_step {
            dlg.evaluator.step(&self.wb);
            let next = dlg.evaluator.current(&self.wb);
            if next.done {
                dlg.finished_value = Some(next.expr);
            }
        } else if do_step_in {
            dlg.evaluator.step_in(&self.wb);
        } else if do_step_out {
            dlg.evaluator.step_out(&self.wb);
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
            let sh = self.wb.sheet(self.sheet_idx);
            let hidden = sh.protection.is_some()
                && self.wb.styles.get(sh.style_of(r, c)).hidden;
            if hidden {
                None
            } else {
                sh.formula_of(r, c)
                    .map(|f| sheetcore::xlinks::display_formula(&self.wb, f))
                    .and_then(|disp| parse_outer_formula_call(&disp))
                    .map(|(n, a)| (None, n, a))
            }
        };
        let (replace_span, name, args) = parsed
            .map(|(span, n, mut a)| {
                let labels = fn_arg_names(&n);
                if !labels.is_empty() && a.len() < labels.len() {
                    a.resize(labels.len(), String::new());
                }
                if fn_is_variadic(&n)
                    && a.len() < 255
                    && a.last().is_some_and(|s| !s.trim().is_empty())
                {
                    let step = fn_variadic_step(&n);
                    let target = (a.len() + step).min(255);
                    a.resize(target, String::new());
                }
                (span, n, a)
            })
            .unwrap_or_else(|| (None, "SUM".into(), Vec::new()));
        self.dialogs.formula.fn_wizard = Some(FnWizard {
            query: String::new(),
            name,
            args,
            scrolled: false,
            editing: self.editing.is_some(),
            cat: String::new(),
            orig_doc_uid,
            orig_sheet,
            orig_sel,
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
        if self.sheet_idx != w.orig_sheet && w.orig_sheet < self.wb.sheets.len() {
            self.remember_sheet_view();
            self.load_sheet_view(w.orig_sheet);
        }
        if !w.editing {
            self.sel = w.orig_sel;
            self.sel_end = w.orig_sel;
        }
        let formula = fn_formula_from_args(&w.name, &w.args);
        if w.editing {
            if let Some(span) = w.replace_span {
                self.replace_formula_span(span, &formula);
            } else {
                self.insert_formula_at_caret(&formula);
            }
        } else {
            self.insert_formula_at_caret(&formula);
        }
        self.editor.edit_picked_books.extend(w.picked_books.clone());
        if !cfg!(test) || debug_flags::fnrecent_record() {
            crate::fnrecent::record(&w.name);
        }
        self.status = format!("已插入函数 {}", w.name);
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
            let book = self.current_doc_book_name();
            picked_book_entry = Some((book.to_lowercase(), self.doc_uid));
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
                w.picked_books.insert(bk.clone(), suid);
            }
            if i >= w.args.len() {
                w.args.resize(i + 1, String::new());
            }
            w.args[i] = label.clone();
            if fn_is_variadic(&w.name)
                && w.args.len() < 255
                && w.args.last().is_some_and(|s| !s.trim().is_empty())
            {
                let step = fn_variadic_step(&w.name);
                let target = (w.args.len() + step).min(255);
                w.args.resize(target, String::new());
            }
            restore_doc_uid = Some(w.orig_doc_uid);
            restore_sheet = Some(w.orig_sheet);
            restore_sel = Some(w.orig_sel);
        }
        if let Some((bk, suid)) = picked_book_entry {
            self.editor.edit_picked_books.insert(bk, suid);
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
        self.status = format!("拾取 {label}");
        Some(label)
    }

    /// UI-11.4：插入函数向导 —— 搜索 + 参数填空 + 插到光标处。
    pub(crate) fn fn_wizard_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut w) = self.dialogs.formula.fn_wizard.take() else {
            return;
        };
        if w.name.is_empty() {
            w.name = "SUM".into();
        }
        let mut pick_req: Option<usize> = None;
        let q = w.query.trim().to_ascii_uppercase();
        let mut list: Vec<&'static str> = sheetcore::formula::fncat::catalog()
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
        let mut open = true;
        let mut apply = false;
        if !list.is_empty() && !list.iter().any(|n| **n == w.name) {
            // 搜索把当前函数过滤掉了：选中第一个匹配项
            w.name = list[0].to_string();
            w.args.clear();
            w.scrolled = false;
        }
        let mut cancel = false;
        // 在画控件之前读回车：单行 TextEdit 拿到焦点后会消费这个按键事件
        let enter_pressed = ctx.input(|i| i.key_pressed(egui::Key::Enter));
        let dlg_out = ui_kit::window(ctx, "插入函数", 620.0)
            .open(&mut open)
            .resizable(true)
            .block_background(self.editor.wiz_pick.is_none())
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let cur_cat = if w.cat.is_empty() {
                        "全部".to_string()
                    } else {
                        w.cat.clone()
                    };
                    ui_kit::combo_box_custom(ui, "fn_wizard_cat", &cur_cat, 140.0, |ui, close| {
                        if ui_kit::combo_option_row(ui, "全部", w.cat.is_empty(), 120.0).clicked() {
                            w.cat.clear();
                            *close = true;
                        }
                        for c in sheetcore::formula::fncat::CATEGORIES {
                            if ui_kit::combo_option_row(ui, c, w.cat == *c, 120.0).clicked() {
                                w.cat = (*c).to_string();
                                *close = true;
                            }
                        }
                    });
                    ui.label("搜索函数");
                    let search = ui.add(
                        egui::TextEdit::singleline(&mut w.query)
                            .desired_width(220.0)
                            .hint_text("输入函数名或首字母"),
                    );
                    ui_kit::autofocus(ui, &search);
                    ui.weak(format!("{} 个", list.len()));
                });
                ui.separator();
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), 330.0),
                    egui::Layout::left_to_right(egui::Align::TOP),
                    |ui| {
                    egui::ScrollArea::vertical()
                        .max_width(250.0)
                        .id_salt("fn_wizard_list")
                        .max_height(300.0)
                        .auto_shrink([false, false])
                        .min_scrolled_height(300.0)
                        .show(ui, |ui| {
                            ui.set_min_width(244.0);
                            // 关键：ScrollArea 会继承外层 horizontal 的布局，
                            // 不显式 vertical 的话数百行会被排成一行（窗口宽 4 万像素）
                            ui.vertical(|ui| {
                                for name in &list {
                                    let label = format!("{name:<14} {}", function_desc(name));
                                    let resp = ui.selectable_label(w.name == **name, label);
                                    if w.name == **name && !w.scrolled {
                                        // 打开时把当前函数滚进视野（和 Excel 的对话框一致）
                                        resp.scroll_to_me(Some(egui::Align::Center));
                                        w.scrolled = true;
                                    }
                                    if resp.clicked() {
                                        w.name = (*name).to_string();
                                        w.args.clear();
                                    }
                                }
                            });
                        });
                    ui.separator();
                    ui.vertical(|ui| {
                        ui.set_min_width(280.0);
                        ui.set_max_width(300.0);
                        ui.horizontal(|ui| {
                            ui.heading(&w.name);
                            ui.hyperlink_to("帮助", help_url(&w.name))
                                .on_hover_text("在浏览器里打开这个函数的官方说明");
                        });
                        ui.label(function_desc(&w.name));
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(formula_signature(&w.name)).monospace(),
                        );
                        ui.add_space(6.0);
                        let base_labels = fn_arg_names(&w.name);
                        if base_labels.is_empty() && w.args.is_empty() {
                            ui.weak("签名不固定：参数直接在编辑框里输入。");
                        } else {
                            // 绝不截断已有参数（例如 4 参 SUM 或 5 参 SUMIFS）；
                            // 可变长函数在末尾槽位非空时自动追加下一组可选输入槽。
                            if w.args.len() < base_labels.len() {
                                w.args.resize(base_labels.len(), String::new());
                            }
                            if fn_is_variadic(&w.name)
                                && w.args.len() < 255
                                && w.args.last().is_some_and(|s| !s.trim().is_empty())
                            {
                                let step = fn_variadic_step(&w.name);
                                let target = (w.args.len() + step).min(255);
                                w.args.resize(target, String::new());
                            }
                            let labels = fn_arg_labels_for(&w.name, w.args.len());
                            egui::ScrollArea::vertical()
                                .id_salt("fn_wizard_args_scroll")
                                .max_height(190.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    egui::Grid::new("fn_wizard_args")
                                        .num_columns(3)
                                        .spacing([8.0, 6.0])
                                        .show(ui, |ui| {
                                            for i in 0..w.args.len() {
                                                let label = labels
                                                    .get(i)
                                                    .map(|s| s.as_str())
                                                    .unwrap_or("arg（可选）");
                                                ui.label(fn_arg_plain(label));
                                                ui.add(
                                                    egui::TextEdit::singleline(&mut w.args[i])
                                                        .desired_width(140.0)
                                                        .hint_text(if label.ends_with("（可选）") {
                                                            "可空"
                                                        } else {
                                                            ""
                                                        }),
                                                );
                                                if ui
                                                    .small_button("拾取")
                                                    .on_hover_text("点这里，然后在表格里拖选区域（支持切表）")
                                                    .clicked()
                                                {
                                                    pick_req = Some(i);
                                                }
                                                ui.end_row();
                                            }
                                        });
                                });
                        }
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(fn_formula_from_args(&w.name, &w.args))
                                .monospace()
                                .color(theme::palette().accent),
                        );
                    });
                });
                // Enter = 确定（Excel 里在向导里回车就是确定）
                if enter_pressed {
                    apply = true;
                }
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, "确定", true, "取消");
                if ok_clicked {
                    apply = true;
                }
                if cancel_clicked {
                    cancel = true;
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
        if apply {
            // 回车确定后要把这个按键吃掉：同一帧稍后画的格内编辑器
            // 会把它当成「提交并下移」，导致刚插进去的公式被立刻写死。
            ctx.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
            });
            let formula = fn_formula_from_args(&w.name, &w.args);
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
            self.status = "在表格里拖选区域（可切工作表或工作簿标签），松手后填进参数".into();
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

    /// 外部链接：看看有哪些、缓存多少格、需不需要更新、打开源工作簿或断开链接
    pub(crate) fn xlink_dialog(&mut self, ctx: &egui::Context) {
        if !self.dialogs.formula.xlink_dlg {
            return;
        }
        let mut open = self.dialogs.formula.xlink_dlg;
        let mut do_refresh = false;
        let mut forget: Option<usize> = None;
        let mut change: Option<usize> = None;
        let mut open_source: Option<PathBuf> = None;
        let mut switch_open_tab: Option<usize> = None;
        let hints = self.xlink_hint_paths();
        let uid = self.doc_uid;
        ui_kit::window(ctx, "外部链接", 580.0)
            .open(&mut open)
            .resizable(true)
            .default_width(580.0)
            .show(ctx, |ui| {
                let pal = theme::palette();
                if self.wb.links.is_empty() {
                    ui.label("这个工作簿没有跨工作簿引用。");
                    ui.weak("支持 =[预算.xlsx]Sheet1!A1、=SUM([预算.xlsx]First:Third!A1) 等跨工作簿公式。");
                } else {
                    let hdr = |ui: &mut egui::Ui, text: &str| {
                        ui.label(
                            egui::RichText::new(text)
                                .font(ui_kit::medium_in(ctx, 12.0))
                                .color(pal.text),
                        );
                    };
                    egui::ScrollArea::vertical()
                        .id_salt("xlink_list_scroll")
                        .max_height(220.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            egui::Grid::new("xlink_grid")
                                .striped(true)
                                .num_columns(6)
                                .show(ui, |ui| {
                                    hdr(ui, "工作簿");
                                    hdr(ui, "引用工作表");
                                    hdr(ui, "状态 / 缓存");
                                    hdr(ui, "更新");
                                    hdr(ui, "源文件");
                                    hdr(ui, "操作");
                                    ui.end_row();
                                    for (i, l) in self.wb.links.iter().enumerate() {
                                        let open_tab = self.find_open_tab_for_link(l);
                                        // 区分“尚未解析(None)”与“已解析但文件缺失(Some(None))”，绝不在每帧渲染时重复扫目录或访问离线网络盘
                                        let resolved = match self.app.xlink_resolved.get(&(uid, l.index)) {
                                            Some(cached) => cached.clone(),
                                            None => {
                                                let found = sheetcore::xlinks::resolve_link_path_with_hints(&self.wb, l, &hints);
                                                self.app.xlink_resolved.insert((uid, l.index), found.clone());
                                                found
                                            }
                                        };
                                        let hover_src = resolved
                                            .as_ref()
                                            .map(|p| format!("已关联源文件：{}", p.display()))
                                            .unwrap_or_else(|| {
                                                if l.target.is_empty() {
                                                    l.abs.clone().unwrap_or_default()
                                                } else {
                                                    l.target.clone()
                                                }
                                            });
                                        ui.label(sheetcore::xlinks::label(l)).on_hover_text(hover_src);
                                        ui.label(if l.sheets.is_empty() {
                                            "—".to_string()
                                        } else {
                                            l.sheets.join("、")
                                        });
                                        let (status_txt, status_col, status_tip) = if open_tab.is_some() {
                                            (
                                                format!("实时联动中（{} 格）", l.cache.len()),
                                                pal.accent,
                                                "该源工作簿已在当前窗口标签页中打开，修改将实时自动同步",
                                            )
                                        } else if resolved.is_some() {
                                            (
                                                format!("自动同步中（{} 格）", l.cache.len()),
                                                pal.accent,
                                                "源文件已就绪，磁盘保存修改后会自动读取最新数据并重算",
                                            )
                                        } else if !l.cache.is_empty() {
                                            (
                                                format!("内嵌缓存（{} 格）", l.cache.len()),
                                                pal.warn_fg,
                                                "暂未在原路径、同目录、子目录或最近打开记录中找到该源文件；将源文件放入同目录或点「更改源…」后即会自动同步",
                                            )
                                        } else {
                                            (
                                                "未找到源文件".to_string(),
                                                pal.err_fg,
                                                "未找到该源文件且无内嵌缓存，请放入同目录或点击「更改源…」定位文件",
                                            )
                                        };
                                        ui.label(egui::RichText::new(status_txt).color(status_col))
                                            .on_hover_text(status_tip);
                                        if ui.small_button("立即同步").on_hover_text("立即强制重读源文件并重算").clicked() {
                                            do_refresh = true;
                                        }
                                        ui.horizontal(|ui| {
                                            if let Some(ti) = open_tab {
                                                if ui.small_button("切到源表").clicked() {
                                                    switch_open_tab = Some(ti);
                                                }
                                            } else if let Some(ref p) = resolved {
                                                if ui.small_button("打开").clicked() {
                                                    open_source = Some(p.clone());
                                                }
                                            }
                                            if ui.small_button("更改源…").clicked() {
                                                change = Some(i);
                                            }
                                        });
                                        if ui
                                            .small_button("断开")
                                            .on_hover_text("断开外部链接并将关联公式替换为当前数值")
                                            .clicked()
                                        {
                                            forget = Some(i);
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                }
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("已启用全自动同步：源工作簿（原路径 / 同级目录 / 子目录 / 本窗口标签页）修改保存后会自动拉取并重算；断开链接会将公式转为静态数值。")
                        .size(11.0)
                        .color(pal.text_weak),
                );
                if self.wb.links.is_empty() {
                    if ui_kit::footer_close(ui, "关闭") {
                        self.dialogs.formula.xlink_dlg = false;
                    }
                } else {
                    ui_kit::footer_split(
                        ui,
                        |ui| {
                            if ui_kit::secondary_button(ui, "全部立即同步")
                                .on_hover_text("立即重读全部外部源文件与已打开标签页并重算")
                                .clicked()
                            {
                                do_refresh = true;
                            }
                        },
                        |ui| {
                            if ui_kit::secondary_button(ui, "关闭").clicked() {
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
            if i < self.wb.links.len() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("Excel 工作簿", &["xlsx", "xlsm", "xls"])
                    .pick_file()
                {
                    recent::touch(&p);
                    self.app.recent_cache = None;
                    let Some((target,absolute))=Self::xlink_file_targets(self.wb.path.as_deref(),&p) else {
                        self.status="文件路径无法写入工作簿外部关系".into(); return;
                    };
                    let link_idx = self.wb.links[i].index;
                    {
                        let l = &mut self.wb.links[i];
                        l.target = target;
                        l.abs = Some(absolute);
                        l.cache.clear();
                        l.refreshed = true; // persist the cleared cache even when the new source cannot be read
                    }
                    self.app.xlinks_trusted_docs.insert(uid);
                    self.app.xlink_stamps.remove(&(uid, link_idx));
                    self.app.xlink_tab_gens.remove(&(uid, link_idx));
                    self.app.xlink_tab_uids.remove(&(uid, link_idx));
                    self.app.xlink_resolved.insert((uid, link_idx), Some(p));
                    let new_hints = self.xlink_hint_paths();
                    let (rep, _) = sheetcore::xlinks::refresh_with_hints(&mut self.wb, &new_hints);
                    self.wb.dirty = true;
                    self.doc_gen = self.doc_gen.wrapping_add(1);
                    self.caches.cf_stats_gen = u64::MAX;
                    self.tasks.last_edit = None;
                    self.request_silent_bg_recalc();
                    self.status = if rep.failed.is_empty() {
                        format!("已更改源并自动同步 {} 个链接", rep.ok)
                    } else {
                        format!(
                            "改源后仍有 {} 个失败：{}",
                            rep.failed.len(),
                            rep.failed.iter().map(|(n, e)| format!("{n}（{e}）")).collect::<Vec<_>>().join("，")
                        )
                    };
                }
            }
        }
        if let Some(i) = forget {
            if i < self.wb.links.len() {
                if self.edit_blocked() {
                    self.dialogs.formula.xlink_dlg = open;
                    return;
                }
                let link_idx = self.wb.links[i].index;
                let name = sheetcore::xlinks::label(&self.wb.links[i]);
                let affected_by_sheet: Vec<(usize, Vec<(u32, u32)>)> = self
                    .wb
                    .sheets
                    .iter()
                    .enumerate()
                    .filter_map(|(si, sh)| {
                        let coords: Vec<(u32, u32)> = sh
                            .formula_cells()
                            .filter_map(|(cref, cell)| {
                                let f = cell.formula.as_deref()?;
                                (f.contains('[') || f.contains('!')).then_some((cref.row, cref.col))
                            })
                            .collect();
                        (!coords.is_empty()).then_some((si, coords))
                    })
                    .collect();
                for (si, coords) in &affected_by_sheet {
                    if !self.write_preflight_on(*si, coords, "断开外部链接") {
                        self.dialogs.formula.xlink_dlg = open;
                        return;
                    }
                }
                let captures: Vec<(usize, Vec<sheetcore::undo::CellDelta>)> = affected_by_sheet
                    .iter()
                    .map(|(si, coords)| {
                        (*si, sheetcore::undo::capture(self.wb.sheet(*si), *si, coords))
                    })
                    .collect();
                let converted = sheetcore::xlinks::break_link(&mut self.wb, i);
                let mut deltas = Vec::new();
                let mut broadcast_keys = Vec::new();
                for (si, before) in captures {
                    let sh_deltas = sheetcore::undo::finish(before, self.wb.sheet(si));
                    for d in &sh_deltas {
                        broadcast_keys.push((d.sheet, d.row, d.col));
                    }
                    deltas.extend(sh_deltas);
                }
                if !deltas.is_empty() {
                    self.record_revision("断开外部链接", &deltas);
                    self.undo.push(sheetcore::undo::Action {
                        label: "断开外部链接".into(),
                        deltas,
                        focus: (self.sheet_idx, self.sel.0, self.sel.1),
                        merges: None,
                        snap_before: None,
                        snap_after: None,
                        by_site: 0,
                        pictures: None,
                        shapes: None,
                        refresh_sizes: None,
                    });
                }
                if !broadcast_keys.is_empty() && (self.net.is_some() || self.doc.collab.room_lost) {
                    self.broadcast_cells(&broadcast_keys);
                }
                let old_max = self.wb.links.len() + 1;
                self.app.xlink_stamps.remove(&(uid, link_idx));
                self.app.xlink_resolved.remove(&(uid, link_idx));
                self.app.xlink_tab_gens.remove(&(uid, link_idx));
                self.app.xlink_tab_uids.remove(&(uid, link_idx));
                for k in (link_idx + 1)..=old_max {
                    if let Some(v) = self.app.xlink_stamps.remove(&(uid, k)) {
                        self.app.xlink_stamps.insert((uid, k - 1), v);
                    }
                    if let Some(v) = self.app.xlink_resolved.remove(&(uid, k)) {
                        self.app.xlink_resolved.insert((uid, k - 1), v);
                    }
                    if let Some(v) = self.app.xlink_tab_gens.remove(&(uid, k)) {
                        self.app.xlink_tab_gens.insert((uid, k - 1), v);
                    }
                    if let Some(v) = self.app.xlink_tab_uids.remove(&(uid, k)) {
                        self.app.xlink_tab_uids.insert((uid, k - 1), v);
                    }
                }
                self.set_deps(sheetcore::formula::deps::Deps::build(&self.wb).into());
                self.doc.calc.deps_built = true;
                self.wb.dirty = true;
                self.doc_gen = self.doc_gen.wrapping_add(1);
                self.status = format!("已断开 {name}，并将 {converted} 处公式转为当前数值");
            }
        }
        if do_refresh {
            self.app.xlinks_trusted_docs.insert(uid);
            if self
                .doc.load.notice
                .as_ref()
                .is_some_and(|n| n.tag == Some("xlink_trust"))
            {
                self.doc.load.notice = None;
            }
            let tab_synced = self.sync_xlinks_from_open_tabs(Some(ctx));
            let (rep, _) = sheetcore::xlinks::refresh_with_hints(&mut self.wb, &hints);
            for l in &mut self.wb.links {
                if !l.cache.is_empty() {
                    l.refreshed = true;
                }
            }
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.caches.cf_stats_gen = u64::MAX;
            self.tasks.last_edit = None;
            self.request_silent_bg_recalc();
            self.status = if rep.failed.is_empty() {
                format!("已同步 {} 个外部链接", rep.ok.max(tab_synced.len()))
            } else {
                format!(
                    "已同步 {} 个，未找到源文件 {} 个（保留内嵌缓存）：{}",
                    rep.ok,
                    rep.failed.len(),
                    rep.failed.iter().map(|(n, e)| format!("{n}（{e}）")).collect::<Vec<_>>().join("，")
                )
            };
        }
        if !open {
            self.dialogs.formula.xlink_dlg = false;
        }
    }
}
