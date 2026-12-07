use crate::{dlg_section, ui_kit, win_chrome, SheetApp};
use eframe::egui;

impl SheetApp {
    /// UI-26：打开页面设置。先记快照，取消时完整恢复。
    pub(super) fn open_page_setup(&mut self) {
        if self.dialogs.page_setup.page_setup_open {
            return;
        }
        let page = self.wb.sheet(self.sheet_idx).page.clone();
        self.dialogs.page_setup.page_setup_sheet = self.wb.sheet(self.sheet_idx).identity;
        if std::env::var("SC_PAGE_LOG").is_ok() {
            eprintln!(
                "[page] landscape={} paper={} fit={} w={} h={} scale={} titles={:?} margins={:?}",
                page.landscape, page.paper, page.fit_to_page, page.fit_width, page.fit_height,
                page.scale, page.title_rows, page.margins
            );
        }
        self.dialogs.page_setup.page_setup_draft = page;
        self.dialogs.page_setup.page_setup_open = true;
        if !self.print_studio.printers_requested {
            self.refresh_printers();
        }
        if self.dialogs.page_setup.print_range == 2 {
            let eff_page = sheetcore::print::effective_page_setup(&self.wb, self.sheet_idx);
            let total = sheetcore::print::paginate(
                self.wb.sheet(self.sheet_idx),
                &eff_page,
            )
            .pages
            .len()
            .max(1) as u32;
            self.dialogs.page_setup.print_to = self.dialogs.page_setup.print_to.clamp(self.dialogs.page_setup.print_from.max(1), total);
        }
    }

    /// Only an accepted page setup becomes eligible for saving.
    pub(super) fn apply_page_setup_draft(&mut self) {
        let draft = self.dialogs.page_setup.page_setup_draft.clone();
        if self.wb.sheet(self.sheet_idx).page == draft {
            return;
        }
        let sh = self.wb.sheet_mut(self.sheet_idx);
        sh.page = draft;
        sh.page_dirty = true;
        self.wb.dirty = true;
    }

    pub(super) fn cancel_page_setup(&mut self) {
        self.dialogs.page_setup.page_setup_open = false;
        self.status = crate::i18n::pick("已取消页面设置", "Page Setup canceled").into();
    }

    /// 系统打印机列表：使用 Win32 `winspool.drv` 原生接口在后台异步快速枚举，不阻塞界面线程，不拉起 PowerShell。
    pub(super) fn refresh_printers(&mut self) {
        if self.app.bg_printers_rx.is_some() {
            return;
        }
        self.print_studio.printers_requested = true;
        let (tx, rx) = std::sync::mpsc::channel();
        self.app.bg_printers_rx = Some(rx);
        std::thread::spawn(move || {
            let (list, def) = win_chrome::enumerate_printers_fast();
            let def_opt = (!def.is_empty()).then_some(def);
            let _ = tx.send((list, def_opt));
        });
    }

    /// Preview the draft while the workbook continues saving committed edits.
    pub(super) fn page_setup_dialog(&mut self, ctx: &egui::Context) {
        if !self.dialogs.page_setup.page_setup_open {
            return;
        }
        if self.wb.sheet(self.sheet_idx).identity != self.dialogs.page_setup.page_setup_sheet {
            self.dialogs.page_setup.page_setup_open = false;
            return;
        }
        let sel = self.sel;
        let sel_rect = self.sel_rect();
        let printers = self.dialogs.page_setup.page_setup_printers.clone();
        let printer_cur = self.dialogs.page_setup.page_setup_printer.clone();
        let total_pages = sheetcore::print::paginate(
            self.wb.sheet(self.sheet_idx),
            &self.dialogs.page_setup.page_setup_draft,
        )
        .pages
        .len()
        .max(1) as u32;
        let mut draft = self.dialogs.page_setup.page_setup_draft.clone();
        let mut printer = printer_cur;
        let mut copies = self.dialogs.page_setup.print_copies;
        let mut range = self.dialogs.page_setup.print_range;
        let mut from = self.dialogs.page_setup.print_from;
        let mut to = self.dialogs.page_setup.print_to;
        let mut open = true;
        let mut ok = false;
        let mut cancel = false;
        let mut do_print = false;
        let mut do_export = false;

        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        ui_kit::window(
            ctx,
            tr("页面设置", "Page Setup"),
            if en { 600.0_f32 } else { 560.0_f32 },
        )
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("page_setup_scroll")
                    .max_height(560.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                    dlg_section(ui, tr("纸张与方向", "Paper & Orientation"));
                    ui.horizontal(|ui| {
                        let paper = draft.paper_label().to_string();
                        let _ = ui_kit::combo_box_custom(ui, "page_paper", &paper, 196.0, |ui, close| {
                            for &(code, name) in sheetcore::page::PAPER_SIZES {
                                if ui_kit::combo_option_row(ui, name, draft.paper == code, 184.0).clicked() {
                                    draft.paper = code;
                                    *close = true;
                                }
                            }
                        });
                        ui.selectable_value(&mut draft.landscape, false, tr("纵向", "Portrait"));
                        ui.selectable_value(&mut draft.landscape, true, tr("横向", "Landscape"));
                    });

                    dlg_section(ui, tr("页边距（毫米）", "Margins (mm)"));
                    let mut mm = [
                        draft.margins[0] * 25.4,
                        draft.margins[1] * 25.4,
                        draft.margins[2] * 25.4,
                        draft.margins[3] * 25.4,
                        draft.margins[4] * 25.4,
                        draft.margins[5] * 25.4,
                    ];
                    egui::Grid::new("page_margins").num_columns(2).show(ui, |ui| {
                        ui.label(tr("左", "Left"));
                        ui.add(egui::Slider::new(&mut mm[0], 0.0..=50.0).suffix(" mm"));
                        ui.end_row();
                        ui.label(tr("右", "Right"));
                        ui.add(egui::Slider::new(&mut mm[1], 0.0..=50.0).suffix(" mm"));
                        ui.end_row();
                        ui.label(tr("上", "Top"));
                        ui.add(egui::Slider::new(&mut mm[2], 0.0..=50.0).suffix(" mm"));
                        ui.end_row();
                        ui.label(tr("下", "Bottom"));
                        ui.add(egui::Slider::new(&mut mm[3], 0.0..=50.0).suffix(" mm"));
                        ui.end_row();
                        ui.label(tr("页眉", "Header"));
                        ui.add(egui::Slider::new(&mut mm[4], 0.0..=30.0).suffix(" mm"));
                        ui.end_row();
                        ui.label(tr("页脚", "Footer"));
                        ui.add(egui::Slider::new(&mut mm[5], 0.0..=30.0).suffix(" mm"));
                        ui.end_row();
                    });
                    for i in 0..6 {
                        draft.margins[i] = mm[i] / 25.4;
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(&mut draft.center_h, tr("水平居中", "Center horizontally"));
                        ui.checkbox(&mut draft.center_v, tr("垂直居中", "Center vertically"));
                        ui.checkbox(&mut draft.gridlines, tr("打印网格线", "Gridlines"));
                        ui.checkbox(&mut draft.headings, tr("打印行号列标", "Row & col headings"));
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(&mut draft.black_and_white, tr("黑白单色", "Black and white"));
                        ui.checkbox(&mut draft.draft, tr("草稿模式", "Draft quality"));
                        ui.separator();
                        ui.label(tr("页序：", "Page order:"));
                        ui.selectable_value(
                            &mut draft.page_order_over_then_down,
                            false,
                            tr("先列后行", "Down, then over"),
                        );
                        ui.selectable_value(
                            &mut draft.page_order_over_then_down,
                            true,
                            tr("先行后列", "Over, then down"),
                        );
                    });
                    if en {
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Comments:");
                            ui.selectable_value(&mut draft.print_comments, 0, "None");
                            ui.selectable_value(&mut draft.print_comments, 1, "At end of sheet");
                            ui.selectable_value(&mut draft.print_comments, 2, "As displayed");
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Cell errors:");
                            ui.selectable_value(&mut draft.print_errors, 0, "Displayed");
                            ui.selectable_value(&mut draft.print_errors, 1, "<blank>");
                            ui.selectable_value(&mut draft.print_errors, 2, "--");
                            ui.selectable_value(&mut draft.print_errors, 3, "#N/A");
                        });
                    } else {
                        ui.horizontal_wrapped(|ui| {
                            ui.label("批注：");
                            ui.selectable_value(&mut draft.print_comments, 0, "无");
                            ui.selectable_value(&mut draft.print_comments, 1, "末尾汇总");
                            ui.selectable_value(&mut draft.print_comments, 2, "原位角标");
                            ui.separator();
                            ui.label("错误值：");
                            ui.selectable_value(&mut draft.print_errors, 0, "显示");
                            ui.selectable_value(&mut draft.print_errors, 1, "空白");
                            ui.selectable_value(&mut draft.print_errors, 2, "--");
                            ui.selectable_value(&mut draft.print_errors, 3, "#N/A");
                        });
                    }

                    dlg_section(ui, tr("缩放", "Scaling"));
                    ui.horizontal_wrapped(|ui| {
                        ui.selectable_value(&mut draft.fit_to_page, false, tr("缩放", "Adjust to"));
                        ui.add_enabled(
                            !draft.fit_to_page,
                            egui::Slider::new(&mut draft.scale, 10..=400).suffix("%"),
                        );
                        ui.selectable_value(&mut draft.fit_to_page, true, tr("调整为", "Fit to"));
                        ui.add_enabled(
                            draft.fit_to_page,
                            egui::Slider::new(&mut draft.fit_width, 0..=10).text(tr("页宽", "wide")),
                        );
                        ui.label("×");
                        ui.add_enabled(
                            draft.fit_to_page,
                            egui::Slider::new(&mut draft.fit_height, 0..=10).text(tr("页高", "tall")),
                        );
                        ui.label(tr("（0=自动）", "(0 = Auto)"));
                    });

                    dlg_section(ui, tr("打印区域与重复标题", "Print Area & Print Titles"));
                    ui.horizontal_wrapped(|ui| {
                        let area = match draft.print_area {
                            Some((r1, c1, r2, c2)) => format!(
                                "{}:{}",
                                sheetcore::model::cell_name(r1, c1),
                                sheetcore::model::cell_name(r2, c2)
                            ),
                            None => tr("未设置（打印整个已用区域）", "Not set (entire used range)").into(),
                        };
                        ui.label(if en {
                            format!("Print area: {area}")
                        } else {
                            format!("打印区域：{area}")
                        });
                        if ui.button(tr("用当前选区", "Use Selection")).clicked() {
                            draft.print_area = Some(sel_rect);
                        }
                        if ui.button(tr("清除", "Clear")).clicked() {
                            draft.print_area = None;
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        let rows = draft
                            .title_rows
                            .map(|(a, b)| {
                                if en {
                                    format!("Rows {}–{}", a + 1, b + 1)
                                } else {
                                    format!("第 {}–{} 行", a + 1, b + 1)
                                }
                            })
                            .unwrap_or_else(|| tr("无", "None").into());
                        ui.label(if en {
                            format!("Rows to repeat at top: {rows}")
                        } else {
                            format!("顶端标题行：{rows}")
                        });
                        if ui.button(tr("用选区行", "Use Selected Rows")).clicked() {
                            draft.title_rows = Some((sel_rect.0, sel_rect.2));
                        }
                        if ui.button(tr("用当前行", "Use Current Row")).clicked() {
                            draft.title_rows = Some((sel.0, sel.0));
                        }
                        if ui.button(tr("清除", "Clear")).clicked() {
                            draft.title_rows = None;
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        let cols = draft
                            .title_cols
                            .map(|(a, b)| {
                                if en {
                                    format!("Cols {}–{}", a + 1, b + 1)
                                } else {
                                    format!("第 {}–{} 列", a + 1, b + 1)
                                }
                            })
                            .unwrap_or_else(|| tr("无", "None").into());
                        ui.label(if en {
                            format!("Columns to repeat at left: {cols}")
                        } else {
                            format!("左侧标题列：{cols}")
                        });
                        if ui.button(tr("用选区列", "Use Selected Cols")).clicked() {
                            draft.title_cols = Some((sel_rect.1, sel_rect.3));
                        }
                        if ui.button(tr("用当前列", "Use Current Col")).clicked() {
                            draft.title_cols = Some((sel.1, sel.1));
                        }
                        if ui.button(tr("清除", "Clear")).clicked() {
                            draft.title_cols = None;
                        }
                    });

                    dlg_section(ui, tr("页眉和页脚", "Header & Footer"));
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.header)
                            .desired_width(f32::INFINITY)
                            .hint_text(tr(
                                "页眉，例如 &L左&C中&R右",
                                "Header, e.g. &LLeft&CCenter&RRight",
                            )),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.footer)
                            .desired_width(f32::INFINITY)
                            .hint_text(tr(
                                "页脚，例如 第 &P 页，共 &N 页",
                                "Footer, e.g. Page &P of &N",
                            )),
                    );

                    dlg_section(ui, tr("分页符", "Page Breaks"));
                    ui.horizontal_wrapped(|ui| {
                        let ins_h = if en {
                            format!("Insert horizontal break before row {}", sel.0 + 1)
                        } else {
                            format!("在第 {} 行前插入水平分页", sel.0 + 1)
                        };
                        if ui.add_enabled(sel.0 > 0, egui::Button::new(ins_h)).clicked() {
                            draft.row_breaks.push(sel.0);
                            draft.row_breaks.sort_unstable();
                            draft.row_breaks.dedup();
                        }
                        let clr_h = if en {
                            format!("Clear horizontal breaks ({})", draft.row_breaks.len())
                        } else {
                            format!("清除水平分页（{}）", draft.row_breaks.len())
                        };
                        if ui
                            .add_enabled(!draft.row_breaks.is_empty(), egui::Button::new(clr_h))
                            .clicked()
                        {
                            draft.row_breaks.clear();
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        let ins_v = if en {
                            format!("Insert vertical break before col {}", sel.1 + 1)
                        } else {
                            format!("在第 {} 列前插入垂直分页", sel.1 + 1)
                        };
                        if ui.add_enabled(sel.1 > 0, egui::Button::new(ins_v)).clicked() {
                            draft.col_breaks.push(sel.1);
                            draft.col_breaks.sort_unstable();
                            draft.col_breaks.dedup();
                        }
                        let clr_v = if en {
                            format!("Clear vertical breaks ({})", draft.col_breaks.len())
                        } else {
                            format!("清除垂直分页（{}）", draft.col_breaks.len())
                        };
                        if ui
                            .add_enabled(!draft.col_breaks.is_empty(), egui::Button::new(clr_v))
                            .clicked()
                        {
                            draft.col_breaks.clear();
                        }
                    });

                    dlg_section(ui, tr("打印", "Print"));
                    ui.horizontal(|ui| {
                        ui.label(tr("打印机", "Printer"));
                        let sys_def = tr("系统默认", "System Default");
                        let text = if printer.is_empty() { sys_def.to_string() } else { printer.clone() };
                        let _ = ui_kit::combo_box_custom(ui, "page_printer", &text, 300.0, |ui, close| {
                            if ui_kit::combo_option_row(ui, sys_def, printer.is_empty(), 288.0).clicked() {
                                printer.clear();
                                *close = true;
                            }
                            for p in &printers {
                                if ui_kit::combo_option_row(ui, p, &printer == p, 288.0).clicked() {
                                    printer = p.clone();
                                    *close = true;
                                }
                            }
                        });
                        if ui.button(tr("刷新", "Refresh")).clicked() {
                            self.dialogs.page_setup.page_setup_printers.clear();
                            self.refresh_printers();
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.label(tr("份数", "Copies"));
                        ui.add(egui::Slider::new(&mut copies, 1..=99));
                        ui.label(tr("页码", "Pages"));
                        ui.selectable_value(&mut range, 0, tr("全部", "All"));
                        ui.selectable_value(&mut range, 1, tr("当前页", "Current"));
                        ui.selectable_value(&mut range, 2, tr("自定义", "Custom"));
                        if range == 2 {
                            ui.add(egui::Slider::new(&mut from, 1..=total_pages.max(1)).text(tr("从", "From")));
                            ui.add(egui::Slider::new(&mut to, 1..=total_pages.max(1)).text(tr("到", "To")));
                        }
                    });
                    ui.label(if en {
                        format!("Pagination: {total_pages} page(s)")
                    } else {
                        format!("当前分页：共 {total_pages} 页")
                    });
                });
                let mut ok_left = false;
                ui_kit::footer_split(
                    ui,
                    |ui| {
                        if ui_kit::secondary_button(ui, tr("打印…", "Print…")).clicked() {
                            do_print = true;
                            ok_left = true;
                        }
                        if ui_kit::secondary_button(ui, tr("导出 PDF…", "Export PDF…")).clicked() {
                            do_export = true;
                            ok_left = true;
                        }
                    },
                    |ui| {
                        if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                            cancel = true;
                        }
                        if ui_kit::primary_button(ui, tr("确定", "OK")).clicked() {
                            ok = true;
                        }
                    },
                );
                ok |= ok_left;
            });

        self.dialogs.page_setup.page_setup_draft = draft;
        self.dialogs.page_setup.page_setup_printer = printer;
        self.dialogs.page_setup.print_copies = copies;
        self.dialogs.page_setup.print_range = range;
        self.dialogs.page_setup.print_from = from;
        self.dialogs.page_setup.print_to = to;
        if ok {
            self.apply_page_setup_draft();
            self.dialogs.page_setup.page_setup_open = false;
            self.status = tr("页面设置已应用", "Page Setup applied").into();
            if do_export {
                self.export_pdf_dialog();
            }
            if do_print {
                self.print_to_printer();
            }
        } else if cancel || !open {
            self.cancel_page_setup();
        }
    }

    /// 页眉和页脚
    pub(super) fn header_footer_dialog(&mut self, ctx: &egui::Context) {
        self.draw_modern_header_footer_dialog(ctx);
    }
}
