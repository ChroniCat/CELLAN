use crate::{theme, ui_kit, win_chrome, SheetApp};
use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, Vec2};

const PAGE_SETUP_TAB_ID: &str = "page_setup_active_tab";

impl SheetApp {
    fn page_setup_pagination_key(
        &self,
        setup: &sheetcore::page::PageSetup,
    ) -> crate::app_state::PageSetupPaginationKey {
        let sheet = self.wb.sheet(self.sheet_idx);
        let objects_fp = crate::print_studio::sheet_print_objects_fingerprint(sheet);
        crate::app_state::PageSetupPaginationKey {
            doc_uid: self.doc_uid,
            sheet_idx: self.sheet_idx,
            sheet_id: sheet.identity,
            doc_gen: self.doc_gen,
            cells: sheet.cell_version().clone(),
            style_rev: sheet.display_style_revision(),
            rows_rev: sheet.rows.revision(),
            cols_rev: sheet.cols.revision(),
            hidden_rows_rev: sheet.hidden_rows.revision(),
            hidden_rows_user_rev: sheet.hidden_rows_user.revision(),
            hidden_cols_rev: sheet.hidden_cols.revision(),
            merges_rev: sheet.merges_revision(),
            objects_fp,
            setup: setup.clone(),
        }
    }

    pub(super) fn cached_page_setup_layout(
        &mut self,
        setup: &sheetcore::page::PageSetup,
    ) -> std::sync::Arc<sheetcore::print::Layout> {
        let key = self.page_setup_pagination_key(setup);
        if let Some(cached) = self.dialogs.page_setup.pagination_cache.as_ref()
            && cached.key == key
        {
            return cached.layout.clone();
        }
        let layout = std::sync::Arc::new(sheetcore::print::paginate(
            self.wb.sheet(self.sheet_idx),
            setup,
        ));
        #[cfg(test)]
        {
            self.dialogs.page_setup.pagination_recompute_count += 1;
        }
        self.dialogs.page_setup.pagination_cache =
            Some(crate::app_state::PageSetupPaginationCache {
                key,
                layout: layout.clone(),
            });
        layout
    }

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
        self.dialogs.page_setup.pagination_cache = None;
        self.dialogs.page_setup.page_setup_open = true;
        if !self.print_studio.printers_requested {
            self.refresh_printers();
        }
        if self.dialogs.page_setup.print_range == 2 {
            let eff_page = sheetcore::print::effective_page_setup(&self.wb, self.sheet_idx);
            let total = self.cached_page_setup_layout(&eff_page).pages.len().max(1) as u32;
            self.dialogs.page_setup.print_to = self.dialogs.page_setup.print_to.clamp(self.dialogs.page_setup.print_from.max(1), total);
        }
    }

    /// Only an accepted page setup becomes eligible for saving.
    pub(super) fn apply_page_setup_draft(&mut self) {
        let draft = self.dialogs.page_setup.page_setup_draft.clone();
        let si = self.sheet_idx;
        let Some(before) = self.wb.capture_page_setup(si) else {
            return;
        };
        if before == draft {
            return;
        }
        let _ = self.commit_peer_eq_meta(
            si,
            "页面设置",
            sheetcore::sync::SheetMetaKind::PageSetup {
                before: Box::new(before),
                after: Box::new(draft),
            },
        );
    }

    pub(super) fn cancel_page_setup(&mut self) {
        self.dialogs.page_setup.page_setup_open = false;
        self.dialogs.page_setup.pagination_cache = None;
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
        crate::bg_gate::spawn_named("cellan-page-setup", move || {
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
        let tab_id = egui::Id::new(PAGE_SETUP_TAB_ID);
        if self.wb.sheet(self.sheet_idx).identity != self.dialogs.page_setup.page_setup_sheet {
            self.dialogs.page_setup.page_setup_open = false;
            self.dialogs.page_setup.pagination_cache = None;
            ctx.data_mut(|d| d.remove::<u8>(tab_id));
            return;
        }
        let sel = self.sel;
        let sel_rect = self.sel_rect();
        let printers = self.dialogs.page_setup.page_setup_printers.clone();
        let printer_cur = self.dialogs.page_setup.page_setup_printer.clone();
        let mut draft = self.dialogs.page_setup.page_setup_draft.clone();
        let total_pages = self
            .cached_page_setup_layout(&draft)
            .pages
            .len()
            .max(1) as u32;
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
        let pal = theme::palette();
        let win_w = if en { 624.0_f32 } else { 580.0_f32 };
        ui_kit::window(ctx, tr("页面设置", "Page Setup"), win_w)
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let mut tab = ctx
                    .data(|d| d.get_temp::<u8>(tab_id))
                    .unwrap_or(0)
                    .min(3);
                ui_kit::dialog_tabs(
                    ui,
                    &mut tab,
                    &[
                        tr("页面", "Page"),
                        tr("页边距", "Margins"),
                        tr("页眉/页脚", "Header/Footer"),
                        tr("工作表与打印", "Sheet & Print"),
                    ],
                );
                ctx.data_mut(|d| d.insert_temp(tab_id, tab));

                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("page_setup_scroll")
                    .max_height(420.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_min_height(284.0);
                        ui.spacing_mut().item_spacing.y = 8.0;
                        match tab {
                            // 0. 页面：纸张、方向与缩放
                            0 => {
                                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui_kit::dialog_section_title(ui, tr("纸张与方向", "Paper & Orientation"));
                                    ui.add_space(6.0);
                                    egui::Grid::new("ps_paper_grid")
                                        .num_columns(2)
                                        .spacing([12.0, 8.0])
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new(tr("纸张大小", "Paper size"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            let paper = draft.paper_label().to_string();
                                            let _ = ui_kit::combo_box_custom(
                                                ui,
                                                "page_paper",
                                                &paper,
                                                224.0,
                                                |ui, close| {
                                                    for &(code, name) in sheetcore::page::PAPER_SIZES {
                                                        if ui_kit::combo_option_row(
                                                            ui,
                                                            name,
                                                            draft.paper == code,
                                                            212.0,
                                                        )
                                                        .clicked()
                                                        {
                                                            draft.paper = code;
                                                            *close = true;
                                                        }
                                                    }
                                                },
                                            );
                                            ui.end_row();

                                            ui.label(
                                                egui::RichText::new(tr("页面方向", "Orientation"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            if let Some(land) = ui_kit::dialog_segmented_pills(
                                                ui,
                                                Some(draft.landscape),
                                                &[
                                                    (false, tr("纵向", "Portrait")),
                                                    (true, tr("横向", "Landscape")),
                                                ],
                                            ) {
                                                draft.landscape = land;
                                            }
                                            ui.end_row();
                                        });
                                });

                                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui_kit::dialog_section_title(ui, tr("缩放比例", "Scaling"));
                                    ui.add_space(6.0);
                                    ui.horizontal(|ui| {
                                        ui.radio_value(
                                            &mut draft.fit_to_page,
                                            false,
                                            tr("缩放为正常尺寸的", "Adjust to"),
                                        );
                                        ui.add_enabled_ui(!draft.fit_to_page, |ui| {
                                            let mut scale = draft.scale as f64;
                                            if ui_kit::spin(ui, &mut scale, 10.0, 400.0, 5.0, 82.0) {
                                                draft.scale = scale.round().clamp(10.0, 400.0) as u16;
                                            }
                                            ui.label("%");
                                        });
                                    });
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.radio_value(
                                            &mut draft.fit_to_page,
                                            true,
                                            tr("调整为", "Fit to"),
                                        );
                                        ui.add_enabled_ui(draft.fit_to_page, |ui| {
                                            let mut fw = draft.fit_width as f64;
                                            if ui_kit::spin(ui, &mut fw, 0.0, 10.0, 1.0, 68.0) {
                                                draft.fit_width = fw.round().clamp(0.0, 10.0) as u16;
                                            }
                                            ui.label(tr("页宽", "page(s) wide"));
                                            ui.label("×");
                                            let mut fh = draft.fit_height as f64;
                                            if ui_kit::spin(ui, &mut fh, 0.0, 10.0, 1.0, 68.0) {
                                                draft.fit_height = fh.round().clamp(0.0, 10.0) as u16;
                                            }
                                            ui.label(tr("页高", "tall"));
                                        });
                                        ui.label(
                                            egui::RichText::new(tr("（0 = 自动）", "(0 = Auto)"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                    });
                                });

                                ui_kit::dialog_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(if en {
                                                    format!("Estimated pagination: {total_pages} page(s)")
                                                } else {
                                                    format!("当前预计分页：共 {total_pages} 页")
                                                })
                                                .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY))
                                                .color(pal.accent),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "{} · {}",
                                                            draft.paper_label(),
                                                            if draft.landscape {
                                                                tr("横向", "Landscape")
                                                            } else {
                                                                tr("纵向", "Portrait")
                                                            }
                                                        ))
                                                        .size(ui_kit::T_SMALL)
                                                        .color(pal.text_weak),
                                                    );
                                                },
                                            );
                                        });
                                    });
                            }
                            // 1. 页边距 + 实时页面示意图 + 居中方式
                            1 => {
                                let total_w = ui.available_width();
                                let left_w = (total_w - 186.0 - 8.0).max(260.0);
                                let right_w = (total_w - left_w - 8.0).max(160.0);
                                ui.horizontal_top(|ui| {
                                    ui.vertical(|ui| {
                                        ui.set_width(left_w);
                                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui_kit::dialog_section_title(
                                                ui,
                                                tr("页边距（毫米）", "Margins (mm)"),
                                            );
                                            ui.add_space(6.0);
                                            let labels = [
                                                (2usize, tr("上", "Top"), 50.0),
                                                (3, tr("下", "Bottom"), 50.0),
                                                (0, tr("左", "Left"), 50.0),
                                                (1, tr("右", "Right"), 50.0),
                                                (4, tr("页眉", "Header"), 30.0),
                                                (5, tr("页脚", "Footer"), 30.0),
                                            ];
                                            egui::Grid::new("page_margins_grid")
                                                .num_columns(4)
                                                .spacing([8.0, 8.0])
                                                .show(ui, |ui| {
                                                    for pair in labels.chunks_exact(2) {
                                                        for &(idx, lbl, max_mm) in pair {
                                                            ui.label(
                                                                egui::RichText::new(lbl)
                                                                    .size(ui_kit::T_SMALL)
                                                                    .color(pal.text_weak),
                                                            );
                                                            let mut mm_val =
                                                                ((draft.margins[idx] * 25.4) as f64 * 10.0)
                                                                    .round()
                                                                    / 10.0;
                                                            ui.horizontal(|ui| {
                                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                                if ui_kit::spin(
                                                                    ui,
                                                                    &mut mm_val,
                                                                    0.0,
                                                                    max_mm,
                                                                    1.0,
                                                                    72.0,
                                                                ) {
                                                                    draft.margins[idx] =
                                                                        (mm_val / 25.4) as f32;
                                                                }
                                                                ui.label(
                                                                    egui::RichText::new("mm")
                                                                        .size(ui_kit::T_SMALL)
                                                                        .color(pal.text_muted),
                                                                );
                                                            });
                                                        }
                                                        ui.end_row();
                                                    }
                                                });
                                        });
                                    });

                                    ui.vertical(|ui| {
                                        ui.set_width(right_w);
                                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui_kit::dialog_section_title(ui, tr("页面预览", "Preview"));
                                            ui.add_space(4.0);
                                            paint_page_margin_preview(ui, &draft, pal);
                                        });
                                    });
                                });

                                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui_kit::dialog_section_title(ui, tr("居中方式", "Center on page"));
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.checkbox(
                                            &mut draft.center_h,
                                            tr("水平居中", "Horizontally"),
                                        );
                                        ui.add_space(12.0);
                                        ui.checkbox(
                                            &mut draft.center_v,
                                            tr("垂直居中", "Vertically"),
                                        );
                                    });
                                });
                            }
                            // 2. 页眉和页脚
                            2 => {
                                let tokens = [
                                    ("&P", tr("页码", "Page")),
                                    ("&N", tr("总页数", "Pages")),
                                    ("&D", tr("日期", "Date")),
                                    ("&T", tr("时间", "Time")),
                                    ("&F", tr("文件名", "File")),
                                    ("&A", tr("工作表", "Sheet")),
                                ];
                                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui_kit::dialog_section_title(ui, tr("页眉", "Header"));
                                    ui.add_space(4.0);
                                    let _ = ui_kit::singleline_edit(ui, &mut draft.header, |te| {
                                        te.desired_width(f32::INFINITY).hint_text(tr(
                                            "例如 &L公司名称&C&A&R第 &P 页",
                                            "e.g. &LLeft&C&A&RPage &P",
                                        ))
                                    });
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                        ui.label(
                                            egui::RichText::new(tr("快捷插入：", "Insert:"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        for (code, lbl) in tokens {
                                            let chip = format!("{code} {lbl}");
                                            if ui_kit::dialog_chip(ui, false, &chip, false, 21.0, code)
                                                .clicked()
                                            {
                                                draft.header.push_str(code);
                                            }
                                        }
                                    });
                                });

                                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui_kit::dialog_section_title(ui, tr("页脚", "Footer"));
                                    ui.add_space(4.0);
                                    let _ = ui_kit::singleline_edit(ui, &mut draft.footer, |te| {
                                        te.desired_width(f32::INFINITY).hint_text(tr(
                                            "例如 &C第 &P 页，共 &N 页",
                                            "e.g. &CPage &P of &N",
                                        ))
                                    });
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                        ui.label(
                                            egui::RichText::new(tr("快捷插入：", "Insert:"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        for (code, lbl) in tokens {
                                            let chip = format!("{code} {lbl}");
                                            if ui_kit::dialog_chip(ui, false, &chip, false, 21.0, code)
                                                .clicked()
                                            {
                                                draft.footer.push_str(code);
                                            }
                                        }
                                    });
                                });

                                ui.label(
                                    egui::RichText::new(tr(
                                        "对齐代码：&L 左对齐 · &C 居中对齐 · &R 右对齐（可组合使用）。",
                                        "Alignment codes: &L Left · &C Center · &R Right.",
                                    ))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                                );
                            }
                            // 3. 工作表与打印
                            _ => {
                                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui_kit::dialog_section_title(
                                        ui,
                                        tr("打印区域、重复标题与分页符", "Print Area, Titles & Page Breaks"),
                                    );
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        let area = match draft.print_area {
                                            Some((r1, c1, r2, c2)) => format!(
                                                "{}:{}",
                                                sheetcore::model::cell_name(r1, c1),
                                                sheetcore::model::cell_name(r2, c2)
                                            ),
                                            None => tr("未设置（整个已用区域）", "Not set (used range)").into(),
                                        };
                                        ui.label(
                                            egui::RichText::new(tr("打印区域：", "Print area:"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        page_setup_value_pill(ui, &area, pal);
                                        if ui_kit::compact_button(ui, tr("用当前选区", "Use Selection")).clicked() {
                                            draft.print_area = Some(sel_rect);
                                        }
                                        ui.add_enabled_ui(draft.print_area.is_some(), |ui| {
                                            if ui_kit::compact_button(ui, tr("清除", "Clear")).clicked() {
                                                draft.print_area = None;
                                            }
                                        });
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
                                        ui.label(
                                            egui::RichText::new(tr("顶端标题行：", "Repeat rows:"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        page_setup_value_pill(ui, &rows, pal);
                                        if ui_kit::compact_button(ui, tr("用选区行", "Selected Rows")).clicked() {
                                            draft.title_rows = Some((sel_rect.0, sel_rect.2));
                                        }
                                        if ui_kit::compact_button(ui, tr("用当前行", "Current Row")).clicked() {
                                            draft.title_rows = Some((sel.0, sel.0));
                                        }
                                        ui.add_enabled_ui(draft.title_rows.is_some(), |ui| {
                                            if ui_kit::compact_button(ui, tr("清除", "Clear")).clicked() {
                                                draft.title_rows = None;
                                            }
                                        });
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
                                        ui.label(
                                            egui::RichText::new(tr("左侧标题列：", "Repeat cols:"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        page_setup_value_pill(ui, &cols, pal);
                                        if ui_kit::compact_button(ui, tr("用选区列", "Selected Cols")).clicked() {
                                            draft.title_cols = Some((sel_rect.1, sel_rect.3));
                                        }
                                        if ui_kit::compact_button(ui, tr("用当前列", "Current Col")).clicked() {
                                            draft.title_cols = Some((sel.1, sel.1));
                                        }
                                        ui.add_enabled_ui(draft.title_cols.is_some(), |ui| {
                                            if ui_kit::compact_button(ui, tr("清除", "Clear")).clicked() {
                                                draft.title_cols = None;
                                            }
                                        });
                                    });
                                    ui.add_space(2.0);
                                    ui.horizontal_wrapped(|ui| {
                                        let ins_h = if en {
                                            format!("+ Row {} break", sel.0 + 1)
                                        } else {
                                            format!("第 {} 行前分页", sel.0 + 1)
                                        };
                                        ui.add_enabled_ui(sel.0 > 0, |ui| {
                                            if ui_kit::compact_button(ui, &ins_h).clicked() {
                                                draft.row_breaks.push(sel.0);
                                                draft.row_breaks.sort_unstable();
                                                draft.row_breaks.dedup();
                                            }
                                        });
                                        let clr_h = if en {
                                            format!("Clear H ({})", draft.row_breaks.len())
                                        } else {
                                            format!("清水平分页（{}）", draft.row_breaks.len())
                                        };
                                        ui.add_enabled_ui(!draft.row_breaks.is_empty(), |ui| {
                                            if ui_kit::compact_button(ui, &clr_h).clicked() {
                                                draft.row_breaks.clear();
                                            }
                                        });
                                        let ins_v = if en {
                                            format!("+ Col {} break", sel.1 + 1)
                                        } else {
                                            format!("第 {} 列前分页", sel.1 + 1)
                                        };
                                        ui.add_enabled_ui(sel.1 > 0, |ui| {
                                            if ui_kit::compact_button(ui, &ins_v).clicked() {
                                                draft.col_breaks.push(sel.1);
                                                draft.col_breaks.sort_unstable();
                                                draft.col_breaks.dedup();
                                            }
                                        });
                                        let clr_v = if en {
                                            format!("Clear V ({})", draft.col_breaks.len())
                                        } else {
                                            format!("清垂直分页（{}）", draft.col_breaks.len())
                                        };
                                        ui.add_enabled_ui(!draft.col_breaks.is_empty(), |ui| {
                                            if ui_kit::compact_button(ui, &clr_v).clicked() {
                                                draft.col_breaks.clear();
                                            }
                                        });
                                    });
                                });

                                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui_kit::dialog_section_title(ui, tr("打印选项与输出", "Print Options & Output"));
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.checkbox(&mut draft.gridlines, tr("打印网格线", "Gridlines"));
                                        ui.checkbox(&mut draft.headings, tr("打印行号列标", "Row & col headings"));
                                        ui.checkbox(&mut draft.black_and_white, tr("黑白单色", "Black and white"));
                                        ui.checkbox(&mut draft.draft, tr("草稿模式", "Draft quality"));
                                    });
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            egui::RichText::new(tr("页序：", "Order:"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        if let Some(ov) = ui_kit::dialog_segmented_pills(
                                            ui,
                                            Some(draft.page_order_over_then_down),
                                            &[
                                                (false, tr("先列后行", "Down, then over")),
                                                (true, tr("先行后列", "Over, then down")),
                                            ],
                                        ) {
                                            draft.page_order_over_then_down = ov;
                                        }
                                        ui.add_space(4.0);
                                        ui.label(
                                            egui::RichText::new(tr("批注：", "Comments:"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        if let Some(c) = ui_kit::dialog_segmented_pills(
                                            ui,
                                            Some(draft.print_comments),
                                            &[
                                                (0u8, tr("无", "None")),
                                                (1, tr("末尾汇总", "At end")),
                                                (2, tr("原位角标", "As displayed")),
                                            ],
                                        ) {
                                            draft.print_comments = c;
                                        }
                                    });
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            egui::RichText::new(tr("错误值：", "Errors:"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        if let Some(e) = ui_kit::dialog_segmented_pills(
                                            ui,
                                            Some(draft.print_errors),
                                            &[
                                                (0u8, tr("显示", "Displayed")),
                                                (1, tr("空白", "<blank>")),
                                                (2, "--"),
                                                (3, "#N/A"),
                                            ],
                                        ) {
                                            draft.print_errors = e;
                                        }
                                    });
                                    ui.add_space(2.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(tr("打印机", "Printer"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        let sys_def = tr("系统默认", "System Default");
                                        let text = if printer.is_empty() {
                                            sys_def.to_string()
                                        } else {
                                            printer.clone()
                                        };
                                        let _ = ui_kit::combo_box_custom(
                                            ui,
                                            "page_printer",
                                            &text,
                                            292.0,
                                            |ui, close| {
                                                if ui_kit::combo_option_row(
                                                    ui,
                                                    sys_def,
                                                    printer.is_empty(),
                                                    280.0,
                                                )
                                                .clicked()
                                                {
                                                    printer.clear();
                                                    *close = true;
                                                }
                                                for p in &printers {
                                                    if ui_kit::combo_option_row(
                                                        ui,
                                                        p,
                                                        &printer == p,
                                                        280.0,
                                                    )
                                                    .clicked()
                                                    {
                                                        printer = p.clone();
                                                        *close = true;
                                                    }
                                                }
                                            },
                                        );
                                        if ui_kit::compact_button(ui, tr("刷新", "Refresh")).clicked() {
                                            self.dialogs.page_setup.page_setup_printers.clear();
                                            self.refresh_printers();
                                        }
                                    });
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            egui::RichText::new(tr("份数", "Copies"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        let mut cp = copies as f64;
                                        if ui_kit::spin(ui, &mut cp, 1.0, 99.0, 1.0, 64.0) {
                                            copies = cp.round().clamp(1.0, 99.0) as u32;
                                        }
                                        ui.add_space(6.0);
                                        ui.label(
                                            egui::RichText::new(tr("页码", "Pages"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        if let Some(rg) = ui_kit::dialog_segmented_pills(
                                            ui,
                                            Some(range),
                                            &[
                                                (0u8, tr("全部", "All")),
                                                (1, tr("当前页", "Current")),
                                                (2, tr("自定义", "Custom")),
                                            ],
                                        ) {
                                            range = rg;
                                        }
                                        if range == 2 {
                                            let mut f = from as f64;
                                            let max_p = total_pages.max(1) as f64;
                                            ui.label(tr("从", "From"));
                                            if ui_kit::spin(ui, &mut f, 1.0, max_p, 1.0, 56.0) {
                                                from = f.round().clamp(1.0, max_p) as u32;
                                            }
                                            let mut t = to as f64;
                                            ui.label(tr("到", "To"));
                                            if ui_kit::spin(ui, &mut t, 1.0, max_p, 1.0, 56.0) {
                                                to = t.round().clamp(1.0, max_p) as u32;
                                            }
                                        }
                                    });
                                    ui.label(
                                        egui::RichText::new(if en {
                                            format!("Pagination: {total_pages} page(s)")
                                        } else {
                                            format!("当前分页：共 {total_pages} 页")
                                        })
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                    );
                                });
                            }
                        }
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
            self.dialogs.page_setup.pagination_cache = None;
            ctx.data_mut(|d| d.remove::<u8>(tab_id));
            self.status = tr("页面设置已应用", "Page Setup applied").into();
            if do_export {
                self.export_pdf_dialog();
            }
            if do_print {
                self.print_to_printer();
            }
        } else if cancel || !open {
            ctx.data_mut(|d| d.remove::<u8>(tab_id));
            self.cancel_page_setup();
        }
    }

    /// 页眉和页脚
    pub(super) fn header_footer_dialog(&mut self, ctx: &egui::Context) {
        self.draw_modern_header_footer_dialog(ctx);
    }
}

fn page_setup_value_pill(ui: &mut egui::Ui, text: &str, pal: theme::ThemePalette) {
    egui::Frame::NONE
        .fill(pal.card_bg)
        .stroke(Stroke::new(1.0_f32, pal.card_border))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(text)
                    .size(ui_kit::T_SMALL)
                    .color(pal.text),
            );
        });
}

fn paint_page_margin_preview(
    ui: &mut egui::Ui,
    draft: &sheetcore::page::PageSetup,
    pal: theme::ThemePalette,
) {
    let avail = ui.available_width().max(120.0);
    let (box_rect, _) = ui.allocate_exact_size(Vec2::new(avail, 114.0), Sense::hover());
    ui.painter().rect(
        box_rect,
        4.0,
        pal.page_bg,
        Stroke::new(1.0_f32, pal.card_border),
        egui::StrokeKind::Inside,
    );
    let (pw, ph) = if draft.landscape { (104.0, 74.0) } else { (72.0, 96.0) };
    let sheet = Rect::from_center_size(box_rect.center(), Vec2::new(pw, ph));
    ui.painter().rect(
        sheet,
        2.0,
        pal.card_bg,
        Stroke::new(1.0_f32, pal.text_muted),
        egui::StrokeKind::Inside,
    );
    let norm = |inch: f32, max_px: f32| (inch * 25.4 / 50.0).clamp(0.05, 0.34) * max_px;
    let ml = norm(draft.margins[0], pw);
    let mr = norm(draft.margins[1], pw);
    let mt = norm(draft.margins[2], ph);
    let mb = norm(draft.margins[3], ph);
    let inner = Rect::from_min_max(
        egui::pos2((sheet.left() + ml).min(sheet.center().x - 4.0), (sheet.top() + mt).min(sheet.center().y - 4.0)),
        egui::pos2((sheet.right() - mr).max(sheet.center().x + 4.0), (sheet.bottom() - mb).max(sheet.center().y + 4.0)),
    );
    let guide = Stroke::new(0.8_f32, pal.accent_border());
    ui.painter().line_segment([egui::pos2(sheet.left(), inner.top()), egui::pos2(sheet.right(), inner.top())], guide);
    ui.painter().line_segment([egui::pos2(sheet.left(), inner.bottom()), egui::pos2(sheet.right(), inner.bottom())], guide);
    ui.painter().line_segment([egui::pos2(inner.left(), sheet.top()), egui::pos2(inner.left(), sheet.bottom())], guide);
    ui.painter().line_segment([egui::pos2(inner.right(), sheet.top()), egui::pos2(inner.right(), sheet.bottom())], guide);

    let blk_w = (inner.width() * 0.62).max(12.0);
    let blk_h = (inner.height() * 0.56).max(12.0);
    let bx = if draft.center_h {
        inner.center().x - blk_w * 0.5
    } else {
        inner.left() + 2.0
    };
    let by = if draft.center_v {
        inner.center().y - blk_h * 0.5
    } else {
        inner.top() + 2.0
    };
    let blk = Rect::from_min_size(egui::pos2(bx, by), Vec2::new(blk_w, blk_h)).intersect(inner);
    ui.painter().rect(
        blk,
        1.5,
        pal.accent_tint,
        Stroke::new(1.0_f32, pal.accent),
        egui::StrokeKind::Inside,
    );
    for r in 1..3 {
        let y = blk.top() + blk.height() * (r as f32 / 3.0);
        ui.painter().line_segment(
            [egui::pos2(blk.left(), y), egui::pos2(blk.right(), y)],
            Stroke::new(0.7_f32, pal.accent_border()),
        );
    }
    let _ = (Align2::CENTER_CENTER, Color32::TRANSPARENT, FontId::default());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::model::{Cell, Value};

    #[test]
    fn page_setup_dialog_caches_pagination_across_redraws_and_invalidates_on_change() {
        let _env = TestEnv::new("page_setup_pagination_cache");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        for r in 0..120u32 {
            app.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(r as f64 + 1.0),
                    formula: None,
                },
            );
        }

        app.open_page_setup();
        app.dialogs.page_setup.pagination_recompute_count = 0;

        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 760.0))),
            ..Default::default()
        };

        // 连续 5 帧重绘期间草稿与工作表均未变动：仅计算 1 次分页，后续帧全部命中缓存。
        for _ in 0..5 {
            let _ = ctx.run(input(), |c| {
                app.page_setup_dialog(c);
            });
        }
        assert_eq!(
            app.dialogs.page_setup.pagination_recompute_count, 1,
            "page_setup_dialog must reuse cached pagination across unchanged redraws"
        );
        assert!(app.dialogs.page_setup.pagination_cache.is_some());

        // 修改页面方向草稿后失效并仅重算 1 次。
        app.dialogs.page_setup.page_setup_draft.landscape = true;
        for _ in 0..3 {
            let _ = ctx.run(input(), |c| {
                app.page_setup_dialog(c);
            });
        }
        assert_eq!(
            app.dialogs.page_setup.pagination_recompute_count, 2,
            "changing page_setup_draft must invalidate pagination cache once"
        );

        // 工作表单元格变化后失效并仅重算 1 次。
        app.wb.sheets[0].set(
            260,
            0,
            Cell {
                value: Value::Text("Bottom".into()),
                formula: None,
            },
        );
        for _ in 0..3 {
            let _ = ctx.run(input(), |c| {
                app.page_setup_dialog(c);
            });
        }
        assert_eq!(
            app.dialogs.page_setup.pagination_recompute_count, 3,
            "sheet cell change must invalidate page_setup pagination cache once"
        );

        // 工作表行高布局变化后失效并仅重算 1 次。
        app.wb.sheets[0].rows.set(0, 80.0);
        for _ in 0..2 {
            let _ = ctx.run(input(), |c| {
                app.page_setup_dialog(c);
            });
        }
        assert_eq!(
            app.dialogs.page_setup.pagination_recompute_count, 4,
            "row height revision change must invalidate page_setup pagination cache once"
        );

        // 浮动对象（图表/图片）数量不变但锚点坐标变化时，即使未递增 doc_gen 也必须失效并重算。
        let mut ch = sheetcore::charts::Chart::default();
        ch.anchor = (0, 0, 10, 3);
        app.wb.sheets[0].charts.push(ch);
        let _ = ctx.run(input(), |c| {
            app.page_setup_dialog(c);
        });
        assert_eq!(app.dialogs.page_setup.pagination_recompute_count, 5);
        app.wb.sheets[0].charts[0].anchor = (0, 0, 10, 18);
        for _ in 0..2 {
            let _ = ctx.run(input(), |c| {
                app.page_setup_dialog(c);
            });
        }
        assert_eq!(
            app.dialogs.page_setup.pagination_recompute_count, 6,
            "moving chart anchor without changing count or doc_gen must invalidate pagination cache once"
        );

        // 取消对话框时清理分页缓存。
        app.cancel_page_setup();
        assert!(app.dialogs.page_setup.pagination_cache.is_none());
    }
}
