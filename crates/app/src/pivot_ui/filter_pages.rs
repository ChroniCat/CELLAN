use super::*;
use crate::i18n::{is_en, pick};
use std::collections::HashSet;

pub(super) const MAX_FILTER_PAGE_SHEETS: usize = 256;
const MAX_TOTAL_WORKBOOK_SHEETS_AFTER_PAGES: usize = 512;

#[derive(Clone)]
pub(super) struct FilterPagesDialog {
    id: u64,
    field: u32,
    error: Option<String>,
}

pub(super) struct BgFilterPagesDone {
    pub(super) doc_uid: u64,
    pub(super) doc_gen: u64,
    pub(super) coord_epoch: u64,
    pub(super) pivot_id: u64,
    pub(super) source_id: u64,
    pub(super) source_rev: u64,
    pub(super) styles_len_before: usize,
    pub(super) first: usize,
    pub(super) cache: String,
    pub(super) focus: (usize, u32, u32),
    pub(super) result: Result<(Vec<(Sheet, PivotTableModel)>, sheetcore::style::StyleTable), String>,
}

pub(super) struct ReadyBgFilterPages {
    first: usize,
    cache: String,
    focus: (usize, u32, u32),
    pages: Vec<(Sheet, PivotTableModel)>,
    styles: sheetcore::style::StyleTable,
}

fn build_filter_page_sheets(
    source: &Sheet,
    styles: &mut sheetcore::style::StyleTable,
    date_system: sheetcore::model::DateSystem,
    original: &PivotTableModel,
    col: u32,
    page_models: Vec<PivotTableModel>,
    sheet_names: Vec<String>,
) -> Result<Vec<(Sheet, PivotTableModel)>, String> {
    // Single-pass O(N) source-partitioned multi-page compute instead of K * N rescans.
    let computed_list = sheetcore::formula::with_date_system(date_system, || {
        compute_filter_pages_with_styles(source, Some(styles), original, col, &page_models)
    });
    if computed_list.len() != page_models.len() || sheet_names.len() != page_models.len() {
        return Err(pick("筛选页计算结果不完整", "Incomplete report filter pages").into());
    }
    // A late failure must leave the shared style table untouched too.
    for ((page, sheet_name), computed) in page_models.iter().zip(&sheet_names).zip(&computed_list) {
        pivot_output_rect(page, computed).map_err(|reason| {
            if is_en() {
                format!("Report filter page \"{sheet_name}\" exceeds worksheet or layout limits")
            } else {
                format!("筛选页「{sheet_name}」未生成，{reason}")
            }
        })?;
    }
    let mut pages = Vec::with_capacity(page_models.len());
    for ((mut page, sheet_name), computed) in page_models
        .into_iter()
        .zip(sheet_names)
        .zip(computed_list)
    {
        let mut sheet = Sheet::new_blank(sheet_name);
        // Build new sheet in loading mode so cleared/style_edits delta journals stay empty,
        // making CoW Sheet::clone for Undo O(pages) instead of deep-cloning per-cell journals.
        sheet.loading = true;
        page.rect = SheetApp::write_pivot_report(&mut sheet, styles, &page, &computed);
        page.last_meta = computed.meta;
        page.last_meta.rect = page.rect;
        sheet.loading = false;
        sheet.edited = true;
        sheet.styles_dirty = true;
        sheet.layout_dirty = true;
        sheet.bump_display_style_revision();
        pages.push((sheet, page));
    }
    pages.reverse();
    Ok(pages)
}

fn page_sheet_name(caption: &str, used: &mut HashSet<String>, next_sheet: &mut usize) -> String {
    if caption.is_empty()
        || caption.encode_utf16().count() > 31
        || caption.starts_with('\'')
        || caption.ends_with('\'')
        || caption
            .chars()
            .any(|c| c.is_control() || "[]:*?/\\".contains(c))
    {
        loop {
            let name = format!("Sheet{}", *next_sheet);
            *next_sheet += 1;
            if used.insert(name.to_lowercase()) {
                return name;
            }
        }
    }
    if used.insert(caption.to_lowercase()) {
        return caption.to_owned();
    }
    for i in 2usize.. {
        let suffix = format!(" ({i})");
        let mut units = suffix.len();
        let mut base: String = caption
            .chars()
            .take_while(|c| {
                units += c.len_utf16();
                units <= 31
            })
            .collect();
        base.push_str(&suffix);
        if used.insert(base.to_lowercase()) {
            return base;
        }
    }
    unreachable!()
}

impl SheetApp {
    fn filter_pages_guard(&self, id: u64) -> Result<&PivotTableModel, String> {
        if let Some(reason) = self.pivot_new_sheet_unavailable_reason() {
            return Err(reason.to_owned());
        }
        if self.is_edit_blocked() {
            return Err(pick(
                "当前工作簿不可编辑，无法生成报表筛选页",
                "Workbook is read-only; cannot generate report filter pages",
            )
            .into());
        }
        if self.pivot_ui.bg_rx.is_some() || self.pivot_ui.bg_filter_pages_rx.is_some() {
            return Err(pick(
                "请在透视表刷新完成后生成筛选页",
                "Wait for PivotTable refresh to finish before generating filter pages",
            )
            .into());
        }
        let p = self
            .wb
            .pivots
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| pick("请选择数据透视表", "Select a PivotTable first"))?;
        self.check_pivot_write(p.target_sheet, p.rect)?;
        if p.spec.filters.is_empty() {
            return Err(pick(
                "请先将一个字段拖入“筛选器”区域",
                "Drag a field into the Filters area first",
            )
            .into());
        }
        Ok(p)
    }

    pub(crate) fn can_show_pivot_filter_pages(&self) -> bool {
        self.active_pivot()
            .is_some_and(|p| self.filter_pages_guard(p.id).is_ok())
    }

    pub(super) fn open_pivot_filter_pages(&mut self, id: u64) {
        match self.filter_pages_guard(id) {
            Ok(p) => {
                self.pivot_ui.filter_pages = Some(FilterPagesDialog {
                    id,
                    field: p.spec.filters[0].col,
                    error: None,
                })
            }
            Err(reason) => self.status = reason,
        }
    }

    pub(crate) fn draw_pivot_filter_pages(&mut self, ctx: &egui::Context) {
        if self.pivot_ui.bg_filter_pages_rx.is_some() || self.pivot_ui.bg_drill_rx.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(30));
        }
        let Some(mut dialog) = self.pivot_ui.filter_pages.take() else {
            return;
        };
        let Some(p) = self.wb.pivots.iter().find(|p| p.id == dialog.id) else {
            return;
        };
        let en = is_en();
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;
        ui_kit::window(
            ctx,
            pick("显示报表筛选页", "Show Report Filter Pages"),
            if en { 380.0_f32 } else { 340.0_f32 },
        )
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(pick(
                        "选择要为其创建工作表的报表筛选字段：",
                        "Show all report filter pages of:",
                    ))
                    .size(12.0)
                    .color(theme::palette().text_weak),
                );
                ui.add_space(6.0);
                ui_kit::scroll_list_frame(ui, "pivot_show_filter_pages_list", 220.0, |ui| {
                    for f in &p.spec.filters {
                        if ui
                            .add_sized(
                                [ui.available_width(), 24.0],
                                egui::SelectableLabel::new(
                                    dialog.field == f.col,
                                    self.field_header_name(p, f.col),
                                ),
                            )
                            .clicked()
                        {
                            dialog.field = f.col;
                            dialog.error = None;
                        }
                    }
                });
                if let Some(error) = &dialog.error {
                    ui.add_space(6.0);
                    ui.colored_label(theme::palette().err_fg, error);
                }
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, pick("确定", "OK"), true, pick("取消", "Cancel"));
                apply = ok_clicked;
                cancel = cancel_clicked;
            });
        if apply {
            match self.show_pivot_filter_pages(dialog.id, dialog.field) {
                Ok(_) => return,
                Err(reason) => dialog.error = Some(reason),
            }
        }
        if !cancel && open {
            self.pivot_ui.filter_pages = Some(dialog);
        }
    }

    pub(crate) fn show_pivot_filter_pages(&mut self, id: u64, col: u32) -> Result<usize, String> {
        let (first, count, cache, focus, pages, styles) =
            if let Some(ready) = self.pivot_ui.ready_bg_filter_pages.take() {
                let count = ready.pages.len();
                if count == 0 {
                    return Ok(0);
                }
                (
                    ready.first,
                    count,
                    ready.cache,
                    ready.focus,
                    ready.pages,
                    ready.styles,
                )
            } else {
                self.filter_pages_guard(id)?;
                if !self.finish_pending_edit() {
                    return Err(
                        pick("请先完成当前单元格编辑", "Finish editing the current cell first")
                            .into(),
                    );
                }
                let original = self.filter_pages_guard(id)?.clone();
                let page_idx = original
                    .spec
                    .filters
                    .iter()
                    .position(|f| f.col == col)
                    .ok_or_else(|| {
                        pick(
                            "所选字段已不在筛选器中",
                            "The selected field is no longer in the Filters area",
                        )
                    })?;
                let src = self.source_sheet_index_of(&original).ok_or_else(|| {
                    pick(
                        "找不到透视表的源工作表",
                        "Cannot find the PivotTable source worksheet",
                    )
                })?;
                let mut items = self.distinct_items_for_col(&original, col, &GroupBy::None);
                let keep: HashSet<&str> = original.spec.filters[page_idx]
                    .keep
                    .iter()
                    .map(String::as_str)
                    .collect();
                // A single selected member already has its own report on the original sheet.
                // Multi-selection is a visibility mask; Show Pages expands just those visible items.
                if !keep.is_empty() {
                    // Older settings may select several native members with a single display caption.
                    let current = keep.len() == 1
                        && !original.options.page_multiple.contains(&col)
                        && items
                            .iter()
                            .filter(|i| member_is_selected(&i.key, &keep))
                            .take(2)
                            .count()
                            == 1;
                    items.retain(|i| member_is_selected(&i.key, &keep) != current);
                }
                if items.is_empty() {
                    return Err(pick(
                        "当前筛选字段没有需要另建工作表的项目",
                        "No additional items to create worksheets for in this filter field",
                    )
                    .into());
                }
                let first = original.target_sheet;
                let count = items.len();
                if count > MAX_FILTER_PAGE_SHEETS
                    || self.wb.sheets.len().saturating_add(count)
                        > MAX_TOTAL_WORKBOOK_SHEETS_AFTER_PAGES
                {
                    return Err(if is_en() {
                        format!(
                            "Too many filter items ({count}): Show Report Filter Pages is capped at {MAX_FILTER_PAGE_SHEETS} new sheets (max {MAX_TOTAL_WORKBOOK_SHEETS_AFTER_PAGES} total)"
                        )
                    } else {
                        format!(
                            "筛选项目过多（{count} 项）：单次最多创建 {MAX_FILTER_PAGE_SHEETS} 张筛选页工作表（工作簿总表数上限 {MAX_TOTAL_WORKBOOK_SHEETS_AFTER_PAGES}）"
                        )
                    });
                }
                let mut names: HashSet<_> = self
                    .wb
                    .sheets
                    .iter()
                    .map(|s| s.name.to_lowercase())
                    .collect();
                let mut next_sheet = self.wb.sheets.len() + 1;
                let named: Vec<_> = items
                    .into_iter()
                    .rev()
                    .map(|i| {
                        let name = page_sheet_name(&i.label, &mut names, &mut next_sheet);
                        (name, i.key)
                    })
                    .collect();
                names.extend(self.wb.pivots.iter().map(|p| p.name.to_lowercase()));
                names.extend(
                    self.wb
                        .external_pivots
                        .iter()
                        .map(|p| p.name.to_lowercase()),
                );
                let mut number = self.wb.pivots.len() + 1;
                let cache = original
                    .imported_cache
                    .clone()
                    .unwrap_or_else(|| format!("cellan:report-pages:{id}"));
                let source_id = self.wb.sheets[src].identity;
                let source_rev = self.wb.sheets[src].cell_revision();
                let mut page_models = Vec::with_capacity(count);
                let mut sheet_names = Vec::with_capacity(count);
                for (i, (sheet_name, key)) in named.into_iter().enumerate() {
                    let mut page = original.clone();
                    page.id = next_pivot_id();
                    page.name = loop {
                        let candidate = format!("数据透视表{number}");
                        number += 1;
                        if names.insert(candidate.to_lowercase()) {
                            break candidate;
                        }
                    };
                    page.target_sheet = first + count - i - 1;
                    page.imported_part = None;
                    page.imported_cache = Some(cache.clone());
                    page.spec.filters[page_idx].keep = vec![key];
                    page.options.page_multiple.remove(&col);
                    // Grouping the page field would fold this page's own item into a month,
                    // and the next refresh would then find none of it.
                    page.options.page_groups.remove(&col);
                    page.options.additional_page_groups.remove(&col);
                    page.anchor = (0, 0);
                    page.options.slicers.clear();
                    page.preserved_formats_xml = None;
                    page.preserved_cf_xml = None;
                    page.preserved_chart_formats_xml = None;
                    page.source_sheet_id = Some(source_id);
                    page.last_source_rev = source_rev;
                    page.modified = true;
                    page_models.push(page);
                    sheet_names.push(sheet_name);
                }

                let source_rows =
                    original.spec.source.2.saturating_sub(original.spec.source.0) as usize;
                let offload_bg =
                    source_rows > 8_000 || count.saturating_mul(source_rows) > 32_000;
                let focus = (self.sheet_idx, self.sel.0, self.sel.1);
                if offload_bg {
                    let doc_uid = self.doc_uid;
                    let doc_gen = self.doc_gen;
                    let coord_epoch = self.wb.coord_epoch();
                    let styles_len_before = self.wb.styles.len();
                    let ds = self.wb.date_system;
                    let src_snap = self.wb.sheets[src].clone();
                    let mut styles_snap = self.wb.styles.clone();
                    let orig_snap = original.clone();
                    let cache_clone = cache;
                    let (tx, rx) = std::sync::mpsc::channel();
                    self.pivot_ui.bg_filter_pages_rx = Some(rx);
                    self.status = if is_en() {
                        format!("Generating {count} report filter page(s) in background…")
                    } else {
                        format!("正在后台生成 {count} 个报表筛选页…")
                    };
                    let _ = crate::recalc_sched::bg_calc_worker_pool().submit(move || {
                        let res = build_filter_page_sheets(
                            &src_snap,
                            &mut styles_snap,
                            ds,
                            &orig_snap,
                            col,
                            page_models,
                            sheet_names,
                        )
                        .map(|pages| (pages, styles_snap));
                        let _ = tx.send(BgFilterPagesDone {
                            doc_uid,
                            doc_gen,
                            coord_epoch,
                            pivot_id: id,
                            source_id,
                            source_rev,
                            styles_len_before,
                            first,
                            cache: cache_clone,
                            focus,
                            result: res,
                        });
                    });
                    return Ok(count);
                }

                let mut styles = self.wb.styles.clone();
                let pages = build_filter_page_sheets(
                    &self.wb.sheets[src],
                    &mut styles,
                    self.wb.date_system,
                    &original,
                    col,
                    page_models,
                    sheet_names,
                )?;
                (first, count, cache, focus, pages, styles)
            };

        let before = self.wb.pivots.clone();
        let first_id = pages[0].1.id;
        let (sheets, reports): (Vec<_>, Vec<_>) = pages.into_iter().unzip();
        let inserted = sheets
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, sh)| (first + i, sh))
            .collect();
        if !sheetcore::sheet_ops::insert_sheets(&mut self.wb, first, sheets) {
            return Err(pick(
                "无法插入报表筛选页，工作表名称或位置已发生变化",
                "Could not insert report filter pages; worksheet names or positions changed",
            )
            .into());
        }
        self.wb.styles = styles;
        let origin = self.wb.pivots.iter_mut().find(|p| p.id == id).unwrap();
        origin.imported_cache = Some(cache);
        self.wb.pivots.extend(reports);
        self.commit_pivot_tx(
            "显示报表筛选页",
            focus,
            PivotUndoEdit {
                relocation: None,
                target_sheet: first,
                inserted_sheets: inserted,
                deltas: Vec::new(),
                col_widths: Vec::new(),
                linked_charts: Vec::new(),
                pivots_before: before,
                pivots_after: self.wb.pivots.clone(),
                removed_before: self.wb.pivots_removed_parts.clone(),
                removed_after: self.wb.pivots_removed_parts.clone(),
            },
        );
        if self.pivot_edit_refused() {
            return Err(self.status.clone());
        }
        self.load_sheet_view(first);
        self.sel = (0, 0);
        self.sel_end = self.sel;
        self.doc.view.extra_sel.clear();
        self.pivot_ui.active_pivot_id = Some(first_id);
        self.ensure_visible();
        self.status = if is_en() {
            format!("Created {count} report filter page(s)")
        } else {
            format!("已创建 {count} 个报表筛选页")
        };
        Ok(count)
    }

    pub(super) fn poll_bg_filter_pages(&mut self) {
        let Some(rx) = &self.pivot_ui.bg_filter_pages_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(done) => {
                self.pivot_ui.bg_filter_pages_rx = None;
                if done.doc_uid != self.doc_uid {
                    return;
                }
                let still_valid = self.doc_gen == done.doc_gen
                    && self.wb.coord_epoch() == done.coord_epoch
                    && self.wb.styles.len() == done.styles_len_before
                    && self.wb.pivots.iter().find(|p| p.id == done.pivot_id).is_some_and(|p| {
                        p.target_sheet == done.first
                            && self.source_sheet_index_of(p).is_some_and(|si| {
                                let sh = &self.wb.sheets[si];
                                sh.identity == done.source_id && sh.cell_revision() == done.source_rev
                            })
                    })
                    && self.filter_pages_guard(done.pivot_id).is_ok();
                if !still_valid {
                    self.status = pick(
                        "工作簿在后台生成报表筛选页期间已变更，已取消插入，请重试",
                        "Workbook changed while generating report filter pages; please retry",
                    )
                    .into();
                    return;
                }
                match done.result {
                    Ok((pages, styles)) => {
                        self.pivot_ui.ready_bg_filter_pages = Some(ReadyBgFilterPages {
                            first: done.first,
                            cache: done.cache,
                            focus: done.focus,
                            pages,
                            styles,
                        });
                        if let Err(reason) = self.show_pivot_filter_pages(done.pivot_id, 0) {
                            self.status = reason;
                        }
                    }
                    Err(reason) => {
                        self.status = reason;
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pivot_ui.bg_filter_pages_rx = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::pivot::member_key;

    fn report() -> (Box<SheetApp>, u64) {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheets[0].name = "East".into();
        let mut source = Sheet::new("Data");
        for (col, header) in ["Region", "Brand", "Sales"].into_iter().enumerate() {
            source.set(
                0,
                col as u32,
                Cell {
                    value: Value::text(header),
                    formula: None,
                },
            );
        }
        let records = [
            (Value::text("East"), "X", 20.),
            (Value::text("West"), "X", 30.),
            (Value::text("North"), "Y", 40.),
            (Value::Empty, "X", 80.),
            (Value::text("(空白)"), "X", 15.),
            (Value::text("A/B"), "X", 6.),
            (Value::Number(1.), "X", 11.),
            (Value::text("1"), "X", 12.),
        ];
        for (i, (region, brand, sales)) in records.into_iter().enumerate() {
            for (col, value) in [region, Value::text(brand), Value::Number(sales)]
                .into_iter()
                .enumerate()
            {
                source.set(
                    i as u32 + 1,
                    col as u32,
                    Cell {
                        value,
                        formula: None,
                    },
                );
            }
        }
        let mut model = PivotTableModel::new(
            "Original".into(),
            source.name.clone(),
            Some(source.identity),
            0,
            (4, 5),
            PivotSpec2 {
                source: (0, 0, 8, 2),
                rows: vec![],
                cols: vec![],
                filters: vec![
                    FilterField {
                        col: 0,
                        keep: vec![],
                    },
                    FilterField {
                        col: 1,
                        keep: vec!["X".into()],
                    },
                ],
                values: vec![ValueField {
                    col: 2,
                    agg: Agg::Sum,
                    label: Some("Sales total".into()),
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: Default::default(),
            },
        );
        let computed = compute_table_with_styles(&source, &app.wb.styles, &model);
        model.rect = SheetApp::write_pivot_report(
            &mut app.wb.sheets[0],
            &mut app.wb.styles,
            &model,
            &computed,
        );
        model.last_meta = computed.meta;
        model.last_source_rev = source.cell_revision();
        let id = model.id;
        app.wb.pivots.push(model);
        app.wb.sheets.push(source);
        app.pivot_ui.active_pivot_id = Some(id);
        app.sel = (4, 5);
        app.sel_end = app.sel;
        (app, id)
    }

    #[test]
    fn last_filter_page_at_the_sheet_edge_refuses_the_group_before_rendering() {
        let _env = TestEnv::new("pivot-filter-pages-capacity");
        let (app, _) = report();
        let original = &app.wb.pivots[0];
        let mut first = original.clone();
        first.spec.filters[0].keep = vec!["East".into()];
        first.anchor = (0, 0);
        let mut last = original.clone();
        last.spec.filters[0].keep = vec!["West".into()];
        last.anchor = (sheetcore::sync::MAX_ROWS - 1, 0);
        let mut styles = sheetcore::style::StyleTable::new();
        let before = styles.len();
        let pages = build_filter_page_sheets(
            app.wb.sheet(1), &mut styles, app.wb.date_system, original, 0,
            vec![first, last], vec!["First".into(), "Last".into()],
        );
        assert!(matches!(pages, Err(reason) if reason.contains("Last")));
        assert_eq!(styles.len(), before);
        assert_eq!(app.wb.sheets.len(), 2);
        assert_eq!(app.wb.pivots.len(), 1);
    }

    #[test]
    fn pivot_filter_pages_refuse_batch_when_one_region_exceeds_the_column_limit() {
        let _env = TestEnv::new("pivot-filter-pages-empty-columns");
        let (mut app, id) = report();
        let data = &mut app.wb.sheets[1];
        data.set(0, 3, Cell { value: Value::text("Reference"), formula: None });
        for row in 1..=130 {
            let (region, amount) = match row {
                1 => ("X", 10.),
                130 => ("Z", 20.),
                _ => ("Y", 1.),
            };
            for (col, value) in [
                Value::text(region), Value::text(format!("Brand{row}")),
                Value::Number(amount), Value::text(format!("Ref{row}")),
            ].into_iter().enumerate() {
                data.set(row, col as u32, Cell { value, formula: None });
            }
        }
        let model = &mut app.wb.pivots[0];
        model.spec.source = (0, 0, 130, 3);
        model.spec.filters = vec![FilterField { col: 0, keep: vec!["X".into()] }];
        model.spec.cols = vec![AxisField::plain(1), AxisField::plain(3)];
        model.options.subtotal_pos = SubtotalPos::Off;
        model.ensure_ext_synced();
        model.options.col_ext[1].show_all_items = true;
        assert!(app.recompute_pivot_by_id_checked(id, "刷新原报表", false), "{}", app.status);
        let original = app.wb.pivots.clone();
        let rect = original[0].rect;
        assert_eq!(original[0].last_meta.body_cols, 132);
        assert_eq!(app.wb.sheet(0).value(rect.2, rect.3), Value::Number(10.));

        // The command skips X and processes the remaining members in reverse.
        // Z fits at A1. Y needs 128 brands × 130 references even at A1.
        let items = app.distinct_items_for_col(&original[0], 0, &GroupBy::None);
        assert_eq!(items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(), ["X", "Y", "Z"]);
        let snapshot = |app: &SheetApp| (
            app.undo.depth(), app.doc_gen, app.wb.dirty, app.wb.coord_epoch(),
            app.sheet_idx, app.sel, app.sel_end, app.pivot_ui.active_pivot_id,
            app.wb.sheets.iter().map(|s| (
                s.identity, s.cell_version().clone(), s.display_style_revision(),
            )).collect::<Vec<_>>(),
        );
        let before = snapshot(&app);
        let styles = app.wb.styles.clone();
        app.ribbon_action("PivotShowFilterPages", &egui::Context::default());
        let dialog = app.pivot_ui.filter_pages.take().unwrap();
        assert_eq!((dialog.id, dialog.field), (id, 0));
        let error = app.show_pivot_filter_pages(dialog.id, dialog.field).unwrap_err();
        assert!(error.contains("「Y」") || error.contains("\"Y\""), "{error}");
        assert!(error.contains("工作表边界") || error.contains("worksheet"), "{error}");
        assert!(app.pivot_ui.bg_filter_pages_rx.is_none());
        assert!(app.pivot_ui.ready_bg_filter_pages.is_none());
        assert_eq!(snapshot(&app), before);
        assert_eq!(app.wb.pivots, original);
        assert!(styles.ptr_eq(&app.wb.styles));
        assert_eq!(app.wb.sheet(0).value(rect.2, rect.3), Value::Number(10.));

        // Turning off just that completion rule admits both ordinary pages.
        app.capture_pivot_undo_before();
        app.wb.pivots[0].options.col_ext[1].show_all_items = false;
        assert!(app.recompute_pivot_by_id_checked(id, "隐藏无数据项目", true));
        assert_eq!(app.show_pivot_filter_pages(id, 0).unwrap(), 2);
        for (region, total) in [("Y", 128.), ("Z", 20.)] {
            let page = app.wb.pivots.iter().find(|p| p.spec.filters[0].keep == [region]).unwrap();
            assert_eq!(page.anchor, (0, 0));
            let sheet = app.wb.sheet(page.target_sheet);
            assert_eq!(sheet.name, region);
            assert_eq!(sheet.value(page.rect.2, page.rect.3), Value::Number(total));
        }
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheets.len(), 2);
        assert_eq!(app.wb.pivots.len(), 1);
    }

    #[test]
    fn pivot_filter_pages_create_refreshable_reports_share_cache_and_undo_together() {
        let env = TestEnv::new("pivot-show-filter-pages");
        let (mut app, id) = report();
        let ctx = egui::Context::default();
        app.ribbon_action("PivotShowFilterPages", &ctx);
        assert_eq!(app.pivot_ui.filter_pages.as_ref().map(|d| d.field), Some(0));
        assert_eq!(app.show_pivot_filter_pages(id, 0).unwrap(), 8);
        assert_eq!(app.sheet_idx, 0);
        assert_eq!(app.wb.sheets[8].name, "East");
        assert_eq!(app.wb.sheets[9].name, "Data");
        let before_names: Vec<_> = app.wb.sheets.iter().map(|s| s.name.clone()).collect();
        assert!(before_names.iter().any(|s| s == "East (2)"));
        assert!(before_names.iter().any(|s| s.starts_with("Sheet")));
        let path = env.path("filter-pages.xlsx");
        sheetcore::xlsx::save(&path, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(reopened.pivots.len(), 9);
        let caches: HashSet<_> = reopened
            .pivots
            .iter()
            .filter_map(|p| p.imported_cache.as_ref())
            .collect();
        assert_eq!(caches.len(), 1);
        let mut selected = HashSet::new();
        for p in reopened.pivots.iter().filter(|p| p.name != "Original") {
            assert_eq!(p.anchor, (0, 0));
            let key = &p.spec.filters[0].keep[0];
            assert!(selected.insert(key.clone()));
            assert_eq!(p.spec.filters[1].keep, ["X"]);
            let result = compute_table(&reopened.sheets[9], p);
            let total = result
                .grid
                .rows
                .iter()
                .flatten()
                .filter_map(|v| match v {
                    Value::Number(n) => Some(*n),
                    _ => None,
                })
                .next();
            if key == &member_key(&Value::text("1"), &GroupBy::None) {
                assert_eq!(total, Some(12.));
            }
            if key == &member_key(&Value::Number(1.), &GroupBy::None) {
                assert_eq!(total, Some(11.));
            }
            if key == &member_key(&Value::Empty, &GroupBy::None) {
                assert_eq!(total, Some(80.));
            }
            if key == &member_key(&Value::text("(空白)"), &GroupBy::None) {
                assert_eq!(total, Some(15.));
            }
        }
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheets.len(), 2);
        assert_eq!(app.wb.pivots.len(), 1);
        assert_eq!(app.wb.pivots[0].target_sheet, 0);
        assert_eq!(app.wb.pivots[0].spec.filters[0].keep.len(), 0);
        assert!(app.apply_undo(true));
        assert_eq!(
            app.wb.sheets.iter().map(|s| &s.name).collect::<Vec<_>>(),
            before_names.iter().collect::<Vec<_>>()
        );
        let east = app
            .wb
            .pivots
            .iter()
            .find(|p| p.spec.filters[0].keep == ["East"])
            .unwrap()
            .clone();
        app.wb.sheets[9].set(
            1,
            2,
            Cell {
                value: Value::Number(200.),
                formula: None,
            },
        );
        app.recompute_pivot_by_id(east.id, "刷新筛选页", true);
        assert!(
            app.wb.sheets[east.target_sheet]
                .iter_rect_views(east.rect)
                .any(|(_, c)| *c.value() == Value::Number(200.))
        );
    }

    #[test]
    fn pivot_filter_pages_reanchor_merged_labels_and_scope_metadata_on_undo() {
        let _env = TestEnv::new("pivot-pages-merged-sheets");
        let (mut app, id) = report();
        app.wb.sheets.push(Sheet::new("Other"));
        let mut original = app.wb.pivots[0].clone();
        original.options.merge_labels = true;
        original.spec.rows = vec![AxisField::plain(3), AxisField::plain(4)];
        original.spec.filters[0].keep = vec!["East".into(), "West".into()];
        original.spec.source = (0, 0, 10, 4);
        original.ensure_ext_synced();
        let data = &mut app.wb.sheets[1];
        for (r, c, t) in [
            (0, 3, "Category"),
            (0, 4, "Product"),
            (1, 3, "Fruit"),
            (1, 4, "Peach"),
            (9, 0, "East"),
            (9, 1, "X"),
            (9, 3, "Fruit"),
            (9, 4, "Plum"),
            (10, 0, "East"),
            (10, 1, "X"),
            (10, 3, "Fruit"),
            (10, 4, "Pear"),
        ] {
            data.set(
                r,
                c,
                Cell {
                    value: Value::text(t),
                    formula: None,
                },
            );
        }
        for r in [9, 10] {
            data.set(
                r,
                2,
                Cell {
                    value: Value::Number(24.),
                    formula: None,
                },
            );
        }
        let mut other = original.clone();
        other.id = next_pivot_id();
        other.name = "OtherReport".into();
        other.target_sheet = 2;
        other.anchor = (12, 7);
        app.wb.pivots.clear();
        for mut p in [original, other] {
            let computed = compute_table(&app.wb.sheets[1], &p);
            p.rect = SheetApp::write_pivot_report(
                &mut app.wb.sheets[p.target_sheet],
                &mut app.wb.styles,
                &p,
                &computed,
            );
            p.last_meta = computed.meta;
            assert!(!p.last_meta.label_merges.is_empty());
            app.wb.pivots.push(p);
        }
        let user_merge = (2, 12, 2, 13);
        app.wb.sheets[2].merge_ranges([user_merge]);
        let merges = |s: &Sheet| s.merges.iter().copied().collect::<HashSet<_>>();
        let original_merges = merges(&app.wb.sheets[0]);
        let other_merges = merges(&app.wb.sheets[2]);
        app.wb.names = vec![
            ("OriginalCell".into(), Some(0), "$A$1".into()),
            ("DataCell".into(), Some(1), "$A$1".into()),
            ("OtherCell".into(), Some(2), "$B$1".into()),
            ("Global".into(), None, "Other!$A$1".into()),
        ];
        let names_before = app.wb.names.clone();
        app.wb.pivot_calc_fields = vec![(2, "SourceMetric".into(), "=Sales".into())];
        assert_eq!(app.show_pivot_filter_pages(id, 0).unwrap(), 2);
        let assert_after = |app: &SheetApp| {
            let east = app
                .wb
                .pivots
                .iter()
                .find(|p| p.target_sheet < 2 && p.spec.filters[0].keep == ["East"])
                .unwrap();
            assert_eq!(east.anchor, (0, 0));
            assert_eq!(east.last_meta.anchor, (0, 0));
            assert!(!east.last_meta.label_merges.is_empty());
            assert_eq!(
                merges(&app.wb.sheets[east.target_sheet]),
                east.last_meta.label_merges.iter().copied().collect()
            );
            assert_eq!(merges(&app.wb.sheets[2]), original_merges);
            assert_eq!(merges(&app.wb.sheets[4]), other_merges);
            assert_eq!(
                app.wb.names.iter().map(|d| d.1).collect::<Vec<_>>(),
                [Some(2), Some(3), Some(4), None]
            );
            assert_eq!(app.wb.pivot_calc_fields[0].0, 4);
        };
        assert_after(&app);
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.names, names_before);
        assert_eq!(app.wb.pivot_calc_fields[0].0, 2);
        assert_eq!(merges(&app.wb.sheets[0]), original_merges);
        assert_eq!(merges(&app.wb.sheets[2]), other_merges);
        assert!(app.apply_undo(true));
        assert_after(&app);
    }

    #[test]
    fn pivot_filter_pages_follow_wps_subset_and_recheck_live_protection() {
        let _env = TestEnv::new("pivot-show-filter-security");
        let (mut app, id) = report();
        app.open_pivot_filter_pages(id);
        app.wb.protection = Some(sheetcore::protection::WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        assert!(app.show_pivot_filter_pages(id, 0).is_err());
        assert_eq!(app.wb.sheets.len(), 2);
        app.wb.protection = None;
        app.doc.collab.room_lost = true;
        assert!(app.can_show_pivot_filter_pages());
        assert_eq!(app.show_pivot_filter_pages(id, 0).unwrap(), 8);
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheets.len(), 2);
        app.doc.collab.room_lost = false;
        app.wb.pivots[0].spec.filters[0].keep = vec!["West".into()];
        assert_eq!(app.show_pivot_filter_pages(id, 0).unwrap(), 7);
        assert!(
            !app.wb
                .pivots
                .iter()
                .any(|p| p.id != id && p.spec.filters[0].keep == ["West"])
        );
        assert!(app.apply_undo(false));
        app.wb.pivots[0].options.page_multiple.insert(0);
        assert_eq!(app.show_pivot_filter_pages(id, 0).unwrap(), 1);
        assert_eq!(app.wb.pivots[1].spec.filters[0].keep, ["West"]);
        let file = _env.path("one-checked.xlsx");
        sheetcore::xlsx::save(&file, &app.wb).unwrap();
        let round_trip = sheetcore::xlsx::load(&file).unwrap();
        let original = round_trip
            .pivots
            .iter()
            .find(|p| p.name == "Original")
            .unwrap();
        assert!(original.options.page_multiple.contains(&0));
        assert_eq!(original.spec.filters[0].keep, ["West"]);
        assert!(app.apply_undo(false));
        app.wb.pivots[0].spec.filters[0].keep = vec!["West".into(), "East".into()];
        assert_eq!(app.show_pivot_filter_pages(id, 0).unwrap(), 2);
        let kept: HashSet<_> = app
            .wb
            .pivots
            .iter()
            .filter(|p| p.id != id)
            .map(|p| p.spec.filters[0].keep[0].as_str())
            .collect();
        assert_eq!(kept, HashSet::from(["West", "East"]));
    }

    #[test]
    fn pivot_filter_pages_rejects_excessive_sheet_count_above_cap() {
        let _env = TestEnv::new("pivot-filter-pages-cap");
        let (mut app, id) = report();
        let src_idx = 1;
        let total = MAX_FILTER_PAGE_SHEETS + 10;
        for i in 1..=total {
            app.wb.sheets[src_idx].set(
                i as u32,
                0,
                Cell { value: Value::text(format!("Item{i:04}")), formula: None },
            );
            app.wb.sheets[src_idx].set(
                i as u32,
                1,
                Cell { value: Value::text("X"), formula: None },
            );
            app.wb.sheets[src_idx].set(
                i as u32,
                2,
                Cell { value: Value::Number(1.0), formula: None },
            );
        }
        app.wb.pivots[0].spec.source = (0, 0, total as u32, 2);
        let sheets_before = app.wb.sheets.len();
        let err = app.show_pivot_filter_pages(id, 0).unwrap_err();
        assert!(err.contains("256"), "expected sheet-count cap error, got: {err}");
        assert_eq!(app.wb.sheets.len(), sheets_before);
    }

    #[test]
    fn pivot_h21_show_filter_pages_clears_preserved_xml() {
        let _env = TestEnv::new("pivot-h21-filter-pages-preserved");
        let (mut app, id) = report();
        app.wb.pivots[0].preserved_formats_xml = Some(
            r#"<formats count="1"><format dxfId="0"><pivotArea><references count="1"><reference field="0" count="1"><x v="0"/></reference></references></pivotArea></format></formats>"#.into(),
        );
        app.wb.pivots[0].preserved_cf_xml = Some(
            r#"<conditionalFormats count="1"><conditionalFormat priority="1"><pivotAreas count="1"><pivotArea><references count="1"><reference field="0" count="1"><x v="0"/></reference></references></pivotArea></pivotAreas></conditionalFormat></conditionalFormats>"#.into(),
        );
        app.wb.pivots[0].preserved_chart_formats_xml = Some(
            r#"<chartFormats count="1"><chartFormat chart="0" format="0"><pivotArea><references count="1"><reference field="0" count="1"><x v="0"/></reference></references></pivotArea></chartFormat></chartFormats>"#.into(),
        );
        let created = app.show_pivot_filter_pages(id, 0).unwrap();
        assert!(created > 0);
        for p in &app.wb.pivots {
            if p.id == id {
                assert!(p.preserved_formats_xml.is_some());
                assert!(p.preserved_cf_xml.is_some());
                assert!(p.preserved_chart_formats_xml.is_some());
            } else {
                assert!(p.preserved_formats_xml.is_none(), "cloned page must clear preserved_formats_xml");
                assert!(p.preserved_cf_xml.is_none(), "cloned page must clear preserved_cf_xml");
                assert!(p.preserved_chart_formats_xml.is_none(), "cloned page must clear preserved_chart_formats_xml");
            }
        }
        let file = _env.path("filter-pages-h21.xlsx");
        sheetcore::xlsx::save(&file, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&file).unwrap();
        assert_eq!(reloaded.pivots.len(), created + 1);
    }
}
