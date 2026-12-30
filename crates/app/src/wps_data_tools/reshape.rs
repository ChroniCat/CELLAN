//! 「二维/一维表互转」弹窗：逆透视（二维转一维）与交叉表展开（一维转二维）。
//!
//! 本模块只读工作簿快照；预览扫描与结果建表均在后台线程执行，
//! 结果表落地由宿主通过统一事务提交。

use super::split::{POLL, SplitJob, SplitView, header_spin};
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::model::{Sheet, Workbook, col_label};
use sheetcore::sheet_split::{self, SplitLayout};
use sheetcore::table_reshape::{
    self, AggFunc, BlankFill, ColumnOrder, ColumnProfile, MAX_ROW_KEYS, PivotExpandPreview,
    PivotExpandRequest, ReshapePreview, ReshapeRequest, UnpivotPreview, UnpivotRequest,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ReshapeMode {
    #[default]
    Unpivot,
    PivotExpand,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ReshapeTarget {
    #[default]
    Sheet,
    Workbook,
}

pub(super) enum ReshapeOutput {
    Sheets {
        sheets: Vec<Sheet>,
        styles: sheetcore::style::StyleTable,
        images: sheetcore::cell_images::Assets,
        summary: String,
    },
    Workbook {
        book: Box<Workbook>,
        summary: String,
    },
}

/// 宿主需要响应的事件。
pub(super) enum ReshapeEvent {
    None,
    Close,
    Start,
    Commit(ReshapeOutput),
}

struct SourceInfo {
    layout: SplitLayout,
    auto: SplitLayout,
    profiles: Vec<ColumnProfile>,
    hidden_rows: bool,
    trailing_total_col: Option<u32>,
}

type SourceStamp = (
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    sheetcore::model::DateSystem,
    Option<Option<u32>>,
);

#[derive(Clone, PartialEq)]
struct PlanKey {
    sheet: u64,
    revision: u64,
    style_rev: u64,
    hidden_rows_rev: u64,
    hidden_rows_user_rev: u64,
    merges_rev: u64,
    date_system: sheetcore::model::DateSystem,
    recalc: bool,
    request: ReshapeRequest,
}

struct PreviewState {
    key: PlanKey,
    result: Result<ReshapePreview, String>,
}

pub(super) struct ReshapePanel {
    pub source: u64,
    active: (u32, u32),
    info: Option<(SourceStamp, Option<SourceInfo>)>,
    /// `None` 自动识别；`Some(None)` 没有表头；`Some(Some(r))` 手动指定 0 基表头行。
    pub header: Option<Option<u32>>,
    pub mode: ReshapeMode,

    // Mode 1: 逆透视（二维转一维）
    pub id_cols: Vec<u32>,
    pub attr_name: String,
    pub value_name: String,
    pub skip_blanks: bool,
    pub skip_zeros: bool,
    pub skip_totals: bool,
    pub exclude_trailing_total_col: bool,
    pub visible_only: bool,
    guard_hint: String,

    // Mode 2: 交叉表展开（一维转二维）
    pub row_keys: Vec<u32>,
    pub col_field: Option<u32>,
    pub value_field: Option<u32>,
    pub agg: AggFunc,
    pub join_sep: String,
    pub join_dedup: bool,
    pub col_order: ColumnOrder,
    pub blank_fill: BlankFill,
    pub add_row_total: bool,
    pub add_col_total: bool,
    pub pivot_skip_totals: bool,
    pub pivot_visible_only: bool,

    // 输出与任务状态
    pub target: ReshapeTarget,
    pub output_name: String,
    preview: Option<PreviewState>,
    planning: Option<(PlanKey, SplitJob<ReshapePreview>)>,
    pub job: Option<SplitJob<ReshapeOutput>>,
    job_cancelled: bool,
    pub error: String,

    #[cfg(test)]
    work: (usize, usize),
}

impl ReshapePanel {
    pub(super) fn new(source: u64, active: (u32, u32)) -> Self {
        Self {
            source,
            active,
            info: None,
            header: None,
            mode: ReshapeMode::Unpivot,
            id_cols: Vec::new(),
            attr_name: pick("项目", "Attribute").to_owned(),
            value_name: pick("数值", "Value").to_owned(),
            skip_blanks: true,
            skip_zeros: false,
            skip_totals: true,
            exclude_trailing_total_col: true,
            visible_only: false,
            guard_hint: String::new(),
            row_keys: Vec::new(),
            col_field: None,
            value_field: None,
            agg: AggFunc::Sum,
            join_sep: pick("、", ", ").to_owned(),
            join_dedup: true,
            col_order: ColumnOrder::FirstSeen,
            blank_fill: BlankFill::Empty,
            add_row_total: true,
            add_col_total: true,
            pivot_skip_totals: true,
            pivot_visible_only: false,
            target: ReshapeTarget::Sheet,
            output_name: String::new(),
            preview: None,
            planning: None,
            job: None,
            job_cancelled: false,
            error: String::new(),
            #[cfg(test)]
            work: (0, 0),
        }
    }

    fn source_info(&self) -> Option<&SourceInfo> {
        self.info.as_ref()?.1.as_ref()
    }

    /// 识别表头和列画像；内容与隐藏状态未变时不重复扫描。
    pub(super) fn refresh_source(&mut self, view: &SplitView<'_>) {
        let Some((_, sh)) = view.sheet(self.source) else {
            self.info = None;
            return;
        };
        let stamp: SourceStamp = (
            sh.identity,
            sh.cell_revision(),
            sh.display_style_revision(),
            sh.hidden_rows.revision(),
            sh.hidden_rows_user.revision(),
            sh.merges.revision(),
            view.book.date_system,
            self.header,
        );
        if self.info.as_ref().is_some_and(|(old, _)| *old == stamp) {
            return;
        }
        #[cfg(test)]
        {
            self.work.0 += 1;
        }
        let fresh_sheet = self
            .info
            .as_ref()
            .is_none_or(|((sheet, ..), _)| *sheet != sh.identity);
        let source = sheet_split::detect_layout(sh, self.active).map(|auto| {
            let layout = self.header.map_or(auto, |h| auto.with_header(h));
            let profiles = table_reshape::analyze_columns(
                sh,
                &view.book.styles,
                view.book.date_system,
                &layout,
            );
            let trailing_total_col = table_reshape::trailing_total_column(&profiles);
            let hidden_rows = !sh.hidden_rows.is_empty() || !sh.hidden_rows_user.is_empty();
            SourceInfo {
                layout,
                auto,
                profiles,
                hidden_rows,
                trailing_total_col,
            }
        });
        if let Some(src) = &source {
            self.reconcile_column_selections(&src.profiles, fresh_sheet);
        }
        self.info = Some((stamp, source));
    }

    fn reconcile_column_selections(&mut self, profiles: &[ColumnProfile], fresh: bool) {
        let has_col = |col: u32| profiles.iter().any(|p| p.col == col);

        // Mode 1: 逆透视列分配
        if fresh {
            self.id_cols = table_reshape::suggest_unpivot_id_columns(profiles);
        } else {
            self.id_cols.retain(|&c| has_col(c));
            // 始终保证至少保留 1 列待转置列
            if !profiles.is_empty() && self.id_cols.len() >= profiles.len() {
                self.id_cols.truncate(profiles.len().saturating_sub(1));
            }
        }

        // Mode 2: 交叉表字段
        if fresh {
            let (rks, cf, vf) = table_reshape::suggest_pivot_expand(profiles);
            self.row_keys = rks;
            self.col_field = cf;
            self.value_field = vf;
        } else {
            self.row_keys.retain(|&c| has_col(c));
            if self.row_keys.is_empty()
                && let Some(first) = profiles.first()
            {
                self.row_keys.push(first.col);
            }
            if self.col_field.is_some_and(|c| !has_col(c) || self.row_keys.contains(&c)) {
                self.col_field = profiles
                    .iter()
                    .map(|p| p.col)
                    .find(|c| !self.row_keys.contains(c));
            }
            if self.value_field.is_some_and(|c| !has_col(c)) {
                self.value_field = profiles
                    .iter()
                    .rev()
                    .map(|p| p.col)
                    .find(|&c| !self.row_keys.contains(&c) && Some(c) != self.col_field);
            }
        }
    }

    fn unpivot_cols(&self) -> Vec<u32> {
        let Some(src) = self.source_info() else {
            return Vec::new();
        };
        src.profiles
            .iter()
            .filter(|p| !self.id_cols.contains(&p.col))
            .map(|p| p.col)
            .collect()
    }

    fn build_request(&self) -> Option<ReshapeRequest> {
        let src = self.source_info()?;
        match self.mode {
            ReshapeMode::Unpivot => {
                let unpivot_cols = self.unpivot_cols();
                let id_cols: Vec<u32> = src
                    .profiles
                    .iter()
                    .filter(|p| self.id_cols.contains(&p.col))
                    .map(|p| p.col)
                    .collect();
                Some(ReshapeRequest::Unpivot(UnpivotRequest {
                    layout: src.layout,
                    id_cols,
                    unpivot_cols,
                    attr_name: self.attr_name.clone(),
                    value_name: self.value_name.clone(),
                    skip_blanks: self.skip_blanks,
                    skip_zeros: self.skip_zeros,
                    skip_totals: self.skip_totals,
                    exclude_trailing_total_col: self.exclude_trailing_total_col,
                    visible_only: self.visible_only && src.hidden_rows,
                }))
            }
            ReshapeMode::PivotExpand => {
                let col_field = self.col_field?;
                Some(ReshapeRequest::PivotExpand(PivotExpandRequest {
                    layout: src.layout,
                    row_keys: self.row_keys.clone(),
                    col_field,
                    value_field: self.value_field,
                    agg: self.agg,
                    join_sep: self.join_sep.clone(),
                    join_dedup: self.join_dedup,
                    col_order: self.col_order,
                    blank_fill: if self.agg.is_numeric() {
                        self.blank_fill
                    } else {
                        BlankFill::Empty
                    },
                    add_row_total: self.add_row_total,
                    add_col_total: self.add_col_total,
                    skip_totals: self.pivot_skip_totals,
                    visible_only: self.pivot_visible_only && src.hidden_rows,
                }))
            }
        }
    }

    fn plan_key(&self, view: &SplitView<'_>) -> Option<PlanKey> {
        let (_, sh) = view.sheet(self.source)?;
        let request = self.build_request()?;
        Some(PlanKey {
            sheet: sh.identity,
            revision: sh.cell_revision(),
            style_rev: sh.display_style_revision(),
            hidden_rows_rev: sh.hidden_rows.revision(),
            hidden_rows_user_rev: sh.hidden_rows_user.revision(),
            merges_rev: sh.merges.revision(),
            date_system: view.book.date_system,
            recalc: view.recalc,
            request,
        })
    }

    /// 选项或源表变化时自动在后台重算预览，同时只保留一个后台线程。
    pub(super) fn refresh_preview(&mut self, view: &SplitView<'_>) {
        let wanted = self.plan_key(view);
        if let Some((key, job)) = &self.planning {
            let Some(result) = job.poll() else {
                if Some(key) != wanted.as_ref() {
                    job.cancel();
                }
                return;
            };
            let key = key.clone();
            self.planning = None;
            if Some(&key) == wanted.as_ref() {
                self.preview = Some(PreviewState { key, result });
            }
        }
        let Some(key) = wanted else {
            self.preview = None;
            return;
        };
        if self.preview.as_ref().is_some_and(|p| p.key == key) {
            return;
        }
        let Some((index, _)) = view.sheet(self.source) else {
            return;
        };
        let book = view.book.clone();
        let recalc = view.recalc;
        let req = key.request.clone();
        #[cfg(test)]
        {
            self.work.1 += 1;
        }
        let job = SplitJob::spawn(move |ctl| {
            table_reshape::plan_on_snapshot(book, index, recalc, &req, ctl)
        });
        self.planning = Some((key, job));
    }

    /// 当前是否允许执行；不能执行时返回说明。
    fn blocker(&self, view: &SplitView<'_>) -> Result<&ReshapePreview, String> {
        if self.source_info().is_none() {
            return Err(pick("这张表没有数据", "This sheet has no data").to_owned());
        }
        if self.mode == ReshapeMode::PivotExpand {
            if self.row_keys.is_empty() {
                return Err(pick("请至少选择 1 个行标签列", "Choose at least 1 row key column").to_owned());
            }
            if self.col_field.is_none() {
                return Err(pick("请选择列标题列", "Choose a column field").to_owned());
            }
            if self.agg.requires_value_col() && self.value_field.is_none() {
                return Err(pick("请选择数值/内容列", "Choose a value column").to_owned());
            }
        }
        let waiting = || pick("正在生成预览…", "Preparing preview…").to_owned();
        let Some(key) = self.plan_key(view) else {
            return Err(waiting());
        };
        let Some(preview) = self.preview.as_ref().filter(|p| p.key == key) else {
            return Err(waiting());
        };
        if self.planning.is_some() {
            return Err(waiting());
        }
        let prev = preview.result.as_ref().map_err(Clone::clone)?;
        if view.room && self.target == ReshapeTarget::Sheet && prev.room_exceeds_limit() {
            return Err(pick(
                "协作房间单次最多新增 200,000 个单元格，请改选「新工作簿」输出",
                "Shared rooms allow at most 200,000 cells per new sheet; output to New Workbook instead",
            )
            .to_owned());
        }
        Ok(prev)
    }

    fn effective_sheet_name(&self, source_name: &str) -> String {
        let custom = self.output_name.trim();
        if !custom.is_empty() {
            return custom.to_owned();
        }
        match self.mode {
            ReshapeMode::Unpivot => {
                if is_en() {
                    format!("{source_name}-Unpivot")
                } else {
                    format!("{source_name}-逆透视")
                }
            }
            ReshapeMode::PivotExpand => {
                if is_en() {
                    format!("{source_name}-Pivot")
                } else {
                    format!("{source_name}-交叉表")
                }
            }
        }
    }

    /// 在后台线程执行完整转换（不卡界面，丢弃弹窗自动取消）。
    pub(super) fn start(&mut self, view: &SplitView<'_>) -> Result<(), String> {
        self.blocker(view)?;
        let (index, sheet) = view
            .sheet(self.source)
            .ok_or_else(|| pick("所选工作表已被删除或隐藏", "Selected sheet was deleted or hidden").to_owned())?;
        let req = self
            .build_request()
            .ok_or_else(|| pick("当前配置不完整", "Configuration is incomplete").to_owned())?;
        let sheet_name = self.effective_sheet_name(&sheet.name);
        let draft_title = match self.mode {
            ReshapeMode::Unpivot => {
                if is_en() {
                    format!("{} Unpivot", sheet.name)
                } else {
                    format!("{} 逆透视结果", sheet.name)
                }
            }
            ReshapeMode::PivotExpand => {
                if is_en() {
                    format!("{} Pivot Table", sheet.name)
                } else {
                    format!("{} 交叉表结果", sheet.name)
                }
            }
        };
        let book = view.book.clone();
        let recalc = view.recalc;
        let room = view.room;
        let target = self.target;
        let en = is_en();

        self.error.clear();
        self.job_cancelled = false;
        self.job = Some(SplitJob::spawn(move |ctl| match target {
            ReshapeTarget::Sheet => {
                let built = table_reshape::build_on_snapshot(
                    book,
                    index,
                    recalc,
                    room,
                    &req,
                    &sheet_name,
                    ctl,
                )?;
                let summary = done_summary(&built.preview, false, en);
                Ok(ReshapeOutput::Sheets {
                    sheets: vec![built.sheet],
                    styles: built.styles,
                    images: built.images,
                    summary,
                })
            }
            ReshapeTarget::Workbook => {
                let (out_book, preview) = table_reshape::build_new_workbook(
                    book,
                    index,
                    recalc,
                    &req,
                    &sheet_name,
                    draft_title,
                    ctl,
                )?;
                let summary = done_summary(&preview, true, en);
                Ok(ReshapeOutput::Workbook {
                    book: Box::new(out_book),
                    summary,
                })
            }
        }));
        Ok(())
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, view: &SplitView<'_>) -> ReshapeEvent {
        let mut landed = None;
        if let Some(job) = &self.job {
            match job.poll() {
                None => ctx.request_repaint_after(POLL),
                Some(result) => {
                    let cancelled = self.job_cancelled;
                    self.job = None;
                    self.job_cancelled = false;
                    match result {
                        Ok(output) if !cancelled => landed = Some(output),
                        Ok(_) => {}
                        Err(e) if !cancelled => self.error = e,
                        Err(_) => {}
                    }
                }
            }
        }
        self.refresh_source(view);
        if self.job.is_none() {
            self.refresh_preview(view);
        }
        if self.planning.is_some() {
            ctx.request_repaint_after(POLL);
        }

        let mut open = true;
        let mut event = ReshapeEvent::None;
        ui_kit::window(
            ctx,
            pick("二维/一维表互转", "Unpivot / Pivot Table"),
            640.0,
        )
        .id_salt("table_reshape")
        .open(&mut open)
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            event = self.body(ui, view);
        });
        match landed {
            Some(output) => ReshapeEvent::Commit(output),
            None if !open => ReshapeEvent::Close,
            None => event,
        }
    }

    fn body(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) -> ReshapeEvent {
        let running = self.job.is_some();
        let chrome_h = 172.0
            + if !self.error.is_empty() { 84.0 } else { 0.0 }
            + if running { 28.0 } else { 0.0 };
        let body_max_h = (ui.ctx().screen_rect().height() - chrome_h).clamp(160.0, 620.0);
        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("reshape_body_scroll")
            .max_height(body_max_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 0,
                        right: 10,
                        top: 0,
                        bottom: 2,
                    })
                    .show(ui, |ui| {
                        ui.add_enabled_ui(!running, |ui| {
                            self.mode_row(ui);
                            self.source_rows(ui, view);
                            if self.source_info().is_none() {
                                ui_kit::state_banner(
                                    ui,
                                    ui_kit::StateKind::Empty,
                                    pick("这张表没有数据", "This sheet is empty"),
                                    pick(
                                        "请选择包含数据的源工作表。",
                                        "Choose a source sheet with data.",
                                    ),
                                );
                                return;
                            }
                            match self.mode {
                                ReshapeMode::Unpivot => self.unpivot_controls(ui),
                                ReshapeMode::PivotExpand => self.pivot_controls(ui),
                            }
                            self.preview_section(ui);
                            self.output_rows(ui, view);
                        });
                    });
            });

        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("转换未完成", "Reshape did not finish"),
                &self.error,
            );
        }

        if let Some(job) = &self.job {
            let label = if self.job_cancelled {
                pick("正在取消…", "Cancelling…")
            } else {
                pick("正在生成结果表…", "Building reshaped sheet…")
            };
            ui_kit::progress_bar(ui, 0.35, label);
            let stoppable = !self.job_cancelled;
            ui_kit::footer(ui, |ui| {
                let stop = ui.add_enabled_ui(stoppable, |ui| {
                    ui_kit::secondary_button(ui, pick("停止", "Stop"))
                });
                if stop.inner.clicked() {
                    job.cancel();
                    self.job_cancelled = true;
                }
            });
            return ReshapeEvent::None;
        }

        let ready = self.blocker(view);
        let failed = self.preview.as_ref().is_some_and(|p| p.result.is_err());
        if let Err(reason) = &ready
            && !failed
        {
            ui.label(egui::RichText::new(reason).color(crate::theme::palette().text_weak));
        }
        let action = match (self.mode, self.target, is_en()) {
            (ReshapeMode::Unpivot, ReshapeTarget::Sheet, false) => "生成逆透视表",
            (ReshapeMode::Unpivot, ReshapeTarget::Workbook, false) => "导出到新工作簿",
            (ReshapeMode::PivotExpand, ReshapeTarget::Sheet, false) => "生成交叉表",
            (ReshapeMode::PivotExpand, ReshapeTarget::Workbook, false) => "导出到新工作簿",
            (ReshapeMode::Unpivot, ReshapeTarget::Sheet, true) => "Create Unpivoted Sheet",
            (ReshapeMode::PivotExpand, ReshapeTarget::Sheet, true) => "Create Pivoted Sheet",
            (_, ReshapeTarget::Workbook, true) => "Open in New Workbook",
        };
        let (ok, cancel) =
            ui_kit::footer_ok_cancel(ui, action, ready.is_ok(), pick("取消", "Cancel"));
        if cancel {
            ReshapeEvent::Close
        } else if ok {
            self.error.clear();
            ReshapeEvent::Start
        } else {
            ReshapeEvent::None
        }
    }

    fn mode_row(&mut self, ui: &mut egui::Ui) {
        ui_kit::field(ui, pick("转换模式", "Mode"), |ui| {
            if let Some(m) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.mode),
                &[
                    (
                        ReshapeMode::Unpivot,
                        pick("二维表转一维表（逆透视）", "Wide to Long (Unpivot)"),
                    ),
                    (
                        ReshapeMode::PivotExpand,
                        pick("一维表转二维表（交叉展开）", "Long to Wide (Pivot)"),
                    ),
                ],
            ) {
                self.mode = m;
                self.guard_hint.clear();
                self.error.clear();
            }
        });
    }

    fn source_rows(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) {
        let name = view.sheet(self.source).map_or("", |(_, s)| s.name.as_str());
        let mut picked = None;
        ui_kit::field(ui, pick("源表", "Source"), |ui| {
            let _ = ui_kit::combo_box_custom(ui, "reshape_source", name, 280.0, |ui, close| {
                for s in view.book.sheets.iter().filter(|s| !s.hidden) {
                    if ui_kit::combo_option_row(ui, &s.name, s.identity == self.source, 268.0)
                        .clicked()
                    {
                        picked = Some(s.identity);
                        *close = true;
                    }
                }
            });
        });
        if let Some(id) = picked.filter(|&id| id != self.source) {
            self.source = id;
            self.active = (0, 0);
            self.header = None;
            self.guard_hint.clear();
            self.error.clear();
            self.refresh_source(view);
        }

        let Some((layout, auto, titles)) = self.source_info().map(|s| {
            (
                s.layout,
                s.auto,
                s.profiles
                    .iter()
                    .map(profile_short_name)
                    .collect::<Vec<_>>(),
            )
        }) else {
            return;
        };
        let weak = crate::theme::palette().text_weak;
        ui_kit::field(ui, pick("表头行", "Header Row"), |ui| {
            header_spin(ui, &layout, &auto, &mut self.header);
            if self.header.is_some()
                && ui_kit::small_action(ui, pick("恢复自动识别", "Detect Again")).clicked()
            {
                self.header = None;
            }
            let names = titles.join(pick("、", ", "));
            let note = match layout.header {
                None => pick("没有表头，所有行都是数据", "No header; all rows are data").to_owned(),
                Some(_) if self.header.is_none() => {
                    format!("{}{names}", pick("已识别：", "Detected: "))
                }
                Some(_) => names,
            };
            ui.add(egui::Label::new(egui::RichText::new(&note).color(weak)).truncate())
                .on_hover_text(&note);
        });
    }

    fn unpivot_controls(&mut self, ui: &mut egui::Ui) {
        let Some((profiles, hidden_rows, trailing_total)) = self.source_info().map(|s| {
            (s.profiles.clone(), s.hidden_rows, s.trailing_total_col)
        }) else {
            return;
        };
        let pal = crate::theme::palette();
        let unpivot_count = profiles
            .iter()
            .filter(|p| !self.id_cols.contains(&p.col))
            .count();

        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, pick("列角色分配（勾选保留为标识列，其余转置）", "Columns (Check ID Columns; Rest Unpivot)"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui_kit::small_action(ui, pick("反选", "Invert")).clicked() {
                    let mut next: Vec<u32> = profiles
                        .iter()
                        .filter(|p| !self.id_cols.contains(&p.col))
                        .map(|p| p.col)
                        .collect();
                    if next.len() >= profiles.len() && !profiles.is_empty() {
                        next.pop();
                    }
                    self.id_cols = next;
                    self.guard_hint.clear();
                }
                if ui_kit::small_action(ui, pick("全选数值列", "Unpivot Numeric")).clicked() {
                    let has_num = profiles.iter().any(|p| p.numeric);
                    if has_num {
                        let mut next: Vec<u32> = profiles
                            .iter()
                            .filter(|p| !p.numeric)
                            .map(|p| p.col)
                            .collect();
                        if next.len() >= profiles.len() {
                            next.truncate(profiles.len().saturating_sub(1));
                        }
                        self.id_cols = next;
                        self.guard_hint.clear();
                    } else {
                        self.guard_hint = pick(
                            "未检测到数值列，已保持当前选择",
                            "No numeric columns detected; selection kept",
                        )
                        .to_owned();
                    }
                }
                if ui_kit::small_action(ui, pick("智能识别", "Auto")).clicked() {
                    self.id_cols = table_reshape::suggest_unpivot_id_columns(&profiles);
                    self.guard_hint.clear();
                }
            });
        });

        let extra = usize::from(!self.guard_hint.is_empty())
            + 2 * usize::from(!self.error.is_empty());
        let list_h =
            (ui.ctx().screen_rect().height() - 680.0 - 24.0 * extra as f32).clamp(80.0, 108.0);
        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("reshape_unpivot_cols")
                .max_height(list_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for p in &profiles {
                        let is_id = self.id_cols.contains(&p.col);
                        let auto_excluded = !is_id
                            && self.exclude_trailing_total_col
                            && trailing_total == Some(p.col)
                            && unpivot_count > 1;
                        ui.horizontal(|ui| {
                            let caption = profile_caption(p);
                            let check_w = (ui.available_width() - 140.0).max(180.0);
                            if ui_kit::check_row(ui, &caption, is_id, true, check_w).clicked() {
                                if is_id {
                                    self.id_cols.retain(|&c| c != p.col);
                                    self.guard_hint.clear();
                                } else if unpivot_count > 1 {
                                    self.id_cols.push(p.col);
                                    self.guard_hint.clear();
                                } else {
                                    self.guard_hint = pick(
                                        "至少需保留 1 列待转置列",
                                        "At least 1 column must remain to unpivot",
                                    )
                                    .to_owned();
                                }
                            }
                            let (role_text, role_color) = if is_id {
                                (pick("标识列（保留）", "ID (Keep)"), pal.accent)
                            } else if auto_excluded {
                                (pick("自动排除（合计列）", "Auto-excluded"), pal.warn_fg)
                            } else {
                                (pick("待转置", "Unpivot"), pal.text_weak)
                            };
                            ui.label(
                                egui::RichText::new(role_text)
                                    .size(ui_kit::T_SMALL)
                                    .color(role_color),
                            );
                        });
                    }
                });
        });

        if !self.guard_hint.is_empty() {
            ui.label(
                egui::RichText::new(&self.guard_hint)
                    .size(ui_kit::T_SMALL)
                    .color(pal.warn_fg),
            );
        }

        ui_kit::field(ui, pick("输出列名", "Output Cols"), |ui| {
            ui.label(egui::RichText::new(pick("属性列", "Attribute")).color(pal.text_weak));
            let _ = ui_kit::text_input_sized(
                ui,
                Some(ui.make_persistent_id("reshape_attr_name")),
                &mut self.attr_name,
                pick("项目", "Attribute"),
                egui::vec2(140.0, 26.0),
            );
            ui.add_space(6.0);
            ui.label(egui::RichText::new(pick("数值列", "Value")).color(pal.text_weak));
            let _ = ui_kit::text_input_sized(
                ui,
                Some(ui.make_persistent_id("reshape_val_name")),
                &mut self.value_name,
                pick("数值", "Value"),
                egui::vec2(140.0, 26.0),
            );
        });

        ui_kit::field(ui, pick("选项", "Options"), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                ui_kit::checkbox(ui, &mut self.skip_blanks, pick("跳过空白值", "Skip blanks"));
                ui_kit::checkbox(ui, &mut self.skip_zeros, pick("跳过 0 值", "Skip zeros"));
                ui_kit::checkbox(
                    ui,
                    &mut self.skip_totals,
                    pick("跳过合计/小计行", "Skip total rows"),
                );
                if trailing_total.is_some() {
                    ui_kit::checkbox(
                        ui,
                        &mut self.exclude_trailing_total_col,
                        pick("自动排除末尾合计列", "Exclude trailing total col"),
                    );
                }
                if hidden_rows {
                    ui_kit::checkbox(
                        ui,
                        &mut self.visible_only,
                        pick("仅处理可见行", "Visible rows only"),
                    );
                }
            });
        });
    }

    fn pivot_controls(&mut self, ui: &mut egui::Ui) {
        let Some((profiles, hidden_rows)) = self
            .source_info()
            .map(|s| (s.profiles.clone(), s.hidden_rows))
        else {
            return;
        };
        let pal = crate::theme::palette();

        // 1..=3 行标签列
        let mut remove_idx = None;
        let rk_count = self.row_keys.len();
        for i in 0..rk_count {
            let label = if i == 0 {
                pick("行标签列", "Row Key")
            } else {
                pick("再按", "Then By")
            };
            ui_kit::field(ui, label, |ui| {
                let current_col = self.row_keys[i];
                let caption = profiles
                    .iter()
                    .find(|p| p.col == current_col)
                    .map(profile_caption)
                    .unwrap_or_default();
                let mut chosen = None;
                let _ = ui_kit::combo_box_custom(
                    ui,
                    ("reshape_row_key", i),
                    &caption,
                    220.0,
                    |ui, close| {
                        for p in &profiles {
                            if self
                                .row_keys
                                .iter()
                                .enumerate()
                                .any(|(n, &k)| n != i && k == p.col)
                            {
                                continue;
                            }
                            if ui_kit::combo_option_row(
                                ui,
                                &profile_caption(p),
                                p.col == current_col,
                                208.0,
                            )
                            .clicked()
                            {
                                chosen = Some(p.col);
                                *close = true;
                            }
                        }
                    },
                );
                if let Some(col) = chosen {
                    self.row_keys[i] = col;
                    if self.col_field == Some(col) {
                        self.col_field = profiles
                            .iter()
                            .map(|p| p.col)
                            .find(|c| !self.row_keys.contains(c));
                    }
                }
                if rk_count > 1 && ui_kit::small_action(ui, pick("移除", "Remove")).clicked() {
                    remove_idx = Some(i);
                }
                if i + 1 == rk_count
                    && rk_count < MAX_ROW_KEYS
                    && profiles.len() > rk_count + 1
                    && ui_kit::small_action(ui, pick("+ 再加一列", "+ Add Row Key")).clicked()
                    && let Some(spare) = profiles
                        .iter()
                        .map(|p| p.col)
                        .find(|c| !self.row_keys.contains(c) && Some(*c) != self.col_field)
                {
                    self.row_keys.push(spare);
                }
            });
        }
        if let Some(i) = remove_idx {
            self.row_keys.remove(i);
        }

        // 列标题列 + 排序方式
        ui_kit::field(ui, pick("列标题列", "Column Field"), |ui| {
            let caption = self
                .col_field
                .and_then(|c| profiles.iter().find(|p| p.col == c))
                .map(profile_caption)
                .unwrap_or_else(|| pick("请选择…", "Choose…").to_owned());
            let _ = ui_kit::combo_box_custom(ui, "reshape_col_field", &caption, 220.0, |ui, close| {
                for p in &profiles {
                    if self.row_keys.contains(&p.col) {
                        continue;
                    }
                    if ui_kit::combo_option_row(
                        ui,
                        &profile_caption(p),
                        self.col_field == Some(p.col),
                        208.0,
                    )
                    .clicked()
                    {
                        self.col_field = Some(p.col);
                        *close = true;
                    }
                }
            });
            if let Some(order) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.col_order),
                &[
                    (ColumnOrder::FirstSeen, pick("按出现顺序", "As Seen")),
                    (ColumnOrder::ByName, pick("按名称排序", "Sort Name")),
                ],
            ) {
                self.col_order = order;
            }
        });

        // 汇总方式 + 数值/内容列
        let prev_agg = self.agg;
        ui_kit::field(ui, pick("汇总方式", "Aggregate"), |ui| {
            let options = [
                (AggFunc::Sum, pick("求和 (Sum)", "Sum")),
                (AggFunc::Count, pick("数值计数（未选列时计行数）", "Count numbers or rows")),
                (AggFunc::CountA, pick("非空计数 (CountA)", "Count Non-Empty")),
                (AggFunc::Average, pick("平均值 (Average)", "Average")),
                (AggFunc::Max, pick("最大值 (Max)", "Max")),
                (AggFunc::Min, pick("最小值 (Min)", "Min")),
                (AggFunc::JoinText, pick("文本拼接 (JoinText)", "Join Text")),
                (AggFunc::First, pick("取第一条 (First)", "First")),
            ];
            let _ = ui_kit::combo_box(ui, "reshape_agg_func", &mut self.agg, &options, 170.0);

            ui.label(egui::RichText::new(pick("数值列", "Value")).color(pal.text_weak));
            let val_caption = match self.value_field {
                Some(vc) => profiles
                    .iter()
                    .find(|p| p.col == vc)
                    .map(profile_caption)
                    .unwrap_or_default(),
                None if self.agg == AggFunc::Count => {
                    pick("（按记录行数计数）", "(Count all rows)").to_owned()
                }
                None => pick("请选择…", "Choose…").to_owned(),
            };
            let _ = ui_kit::combo_box_custom(
                ui,
                "reshape_val_field",
                &val_caption,
                210.0,
                |ui, close| {
                    if self.agg == AggFunc::Count {
                        let none_lbl = pick("（按记录行数计数）", "(Count all rows)");
                        if ui_kit::combo_option_row(ui, none_lbl, self.value_field.is_none(), 198.0)
                            .clicked()
                        {
                            self.value_field = None;
                            *close = true;
                        }
                    }
                    for p in &profiles {
                        if ui_kit::combo_option_row(
                            ui,
                            &profile_caption(p),
                            self.value_field == Some(p.col),
                            198.0,
                        )
                        .clicked()
                        {
                            self.value_field = Some(p.col);
                            *close = true;
                        }
                    }
                },
            );
        });
        if self.agg != prev_agg {
            if self.agg.is_numeric() != prev_agg.is_numeric() {
                let numeric = self.agg.is_numeric();
                self.add_row_total = numeric;
                self.add_col_total = numeric;
            }
            if self.agg.requires_value_col() && self.value_field.is_none() {
                self.value_field = profiles
                    .iter()
                    .rev()
                    .map(|p| p.col)
                    .find(|&c| !self.row_keys.contains(&c) && Some(c) != self.col_field)
                    .or_else(|| profiles.last().map(|p| p.col));
            }
        }

        if self.agg == AggFunc::JoinText {
            ui_kit::field(ui, pick("拼接设置", "Join"), |ui| {
                ui.label(egui::RichText::new(pick("分隔符", "Separator")).color(pal.text_weak));
                let _ = ui_kit::text_input_sized(
                    ui,
                    Some(ui.make_persistent_id("reshape_join_sep")),
                    &mut self.join_sep,
                    pick("、", ", "),
                    egui::vec2(72.0, 26.0),
                );
                ui.add_space(8.0);
                ui_kit::checkbox(ui, &mut self.join_dedup, pick("自动去重", "Deduplicate"));
            });
        }

        if self.agg.is_numeric() {
            ui_kit::field(ui, pick("空值填充", "Empty Cells"), |ui| {
                if let Some(v) = ui_kit::dialog_segmented_pills(
                    ui,
                    Some(self.blank_fill),
                    &[
                        (BlankFill::Empty, pick("留空", "Leave Blank")),
                        (BlankFill::Zero, pick("填 0", "Fill 0")),
                    ],
                ) {
                    self.blank_fill = v;
                }
            });
        }

        let total_tip = if self.agg.is_additive() {
            pick(
                "求和与计数汇总将写入实时 =SUM(...) 公式",
                "Sum and Count totals write live =SUM(...) formulas",
            )
        } else {
            pick(
                "按该行/该列全部原始记录计算整体汇总结果",
                "Computes overall summary across all underlying records in each row/column",
            )
        };
        ui_kit::field(ui, pick("选项", "Options"), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                ui_kit::checkbox(
                    ui,
                    &mut self.add_row_total,
                    pick("添加行合计列", "Row total column"),
                )
                .on_hover_text(total_tip);
                ui_kit::checkbox(
                    ui,
                    &mut self.add_col_total,
                    pick("添加列合计行", "Column total row"),
                )
                .on_hover_text(total_tip);
                ui_kit::checkbox(
                    ui,
                    &mut self.pivot_skip_totals,
                    pick("跳过合计/小计行", "Skip total rows"),
                );
                if hidden_rows {
                    ui_kit::checkbox(
                        ui,
                        &mut self.pivot_visible_only,
                        pick("仅处理可见行", "Visible rows only"),
                    );
                }
            });
        });
    }

    fn preview_section(&self, ui: &mut egui::Ui) {
        let pal = crate::theme::palette();
        let slow = self.planning.as_ref().is_some_and(|(_, j)| j.slow());
        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, pick("转换预览", "Preview"));
            if slow {
                ui.spinner();
            }
            if let Some(PreviewState {
                result: Ok(prev), ..
            }) = &self.preview
            {
                let line = preview_summary(prev);
                ui.add(egui::Label::new(egui::RichText::new(&line).color(pal.text_weak)).truncate())
                    .on_hover_text(&line);
            }
        });

        let Some(preview) = &self.preview else {
            ui.add_space(104.0);
            return;
        };

        match &preview.result {
            Err(e) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("按当前设置无法转换", "Cannot reshape with these settings"),
                    e,
                );
            }
            Ok(prev) => {
                let (headers, rows, truncated) = match prev {
                    ReshapePreview::Unpivot(p) => (&p.headers, &p.sample_rows, 0usize),
                    ReshapePreview::PivotExpand(p) => {
                        (&p.headers, &p.sample_rows, p.truncated_cols)
                    }
                };
                let notes = preview_notes(prev);
                if !notes.is_empty() {
                    ui.label(
                        egui::RichText::new(&notes)
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                }
                let extra = self.row_keys.len().saturating_sub(1)
                    + usize::from(self.agg == AggFunc::JoinText)
                    + 2 * usize::from(!self.error.is_empty());
                let preview_h = (ui.ctx().screen_rect().height() - 680.0 - 24.0 * extra as f32)
                    .clamp(72.0, 104.0);
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::both()
                        .id_salt("reshape_preview_table")
                        .max_height(preview_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("reshape_preview_grid")
                                .striped(true)
                                .spacing([12.0, 4.0])
                                .show(ui, |ui| {
                                    for h in headers {
                                        ui.label(
                                            egui::RichText::new(h)
                                                .size(ui_kit::T_SMALL)
                                                .strong()
                                                .color(pal.text),
                                        );
                                    }
                                    if truncated > 0 {
                                        let more = if is_en() {
                                            format!("+{truncated} cols")
                                        } else {
                                            format!("…另 {truncated} 列")
                                        };
                                        ui.label(
                                            egui::RichText::new(more)
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                    }
                                    ui.end_row();

                                    for row in rows {
                                        for cell in row {
                                            ui.label(
                                                egui::RichText::new(cell)
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text),
                                            );
                                        }
                                        if truncated > 0 {
                                            ui.label(
                                                egui::RichText::new("…")
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                });
            }
        }
    }

    fn output_rows(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) {
        let default_hint = view
            .sheet(self.source)
            .map(|(_, s)| self.effective_sheet_name(&s.name))
            .unwrap_or_else(|| pick("转换结果", "Reshaped").to_owned());
        ui_kit::field(ui, pick("输出到", "Output"), |ui| {
            if let Some(t) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.target),
                &[
                    (ReshapeTarget::Sheet, pick("本工作簿新工作表", "New Sheet Here")),
                    (ReshapeTarget::Workbook, pick("新工作簿", "New Workbook")),
                ],
            ) {
                self.target = t;
                self.error.clear();
            }
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(pick("表名", "Name")).color(crate::theme::palette().text_weak),
            );
            let _ = ui_kit::text_input_sized(
                ui,
                Some(ui.make_persistent_id("reshape_sheet_name")),
                &mut self.output_name,
                &default_hint,
                egui::vec2(140.0, 26.0),
            );
        });
    }
}

#[cfg(test)]
impl ReshapePanel {
    /// 阻塞到预览完成，仅供测试使用。
    pub(super) fn settle(&mut self, view: &SplitView<'_>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        self.refresh_source(view);
        loop {
            self.refresh_preview(view);
            if self.planning.is_none() || std::time::Instant::now() > deadline {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    pub(super) fn work_counts(&self) -> (usize, usize) {
        self.work
    }

    pub(super) fn preview_ready(&self, view: &SplitView<'_>) -> bool {
        self.blocker(view).is_ok()
    }

    pub(super) fn preview(&self) -> Option<&Result<ReshapePreview, String>> {
        self.preview.as_ref().map(|p| &p.result)
    }
}

fn profile_short_name(p: &ColumnProfile) -> String {
    if p.title.is_empty() {
        if is_en() {
            format!("Column {}", col_label(p.col))
        } else {
            format!("{} 列", col_label(p.col))
        }
    } else {
        p.title.clone()
    }
}

fn profile_caption(p: &ColumnProfile) -> String {
    if p.title.is_empty() {
        profile_short_name(p)
    } else {
        format!("{} · {}", col_label(p.col), p.title)
    }
}

fn preview_summary(prev: &ReshapePreview) -> String {
    match (prev, is_en()) {
        (ReshapePreview::Unpivot(p), false) => format!(
            "输入 {} 行 × {} 列 → 输出 {} 行 × {} 列",
            p.input_rows, p.input_cols, p.output_rows, p.output_cols
        ),
        (ReshapePreview::Unpivot(p), true) => format!(
            "{} × {} input → {} × {} output",
            p.input_rows, p.input_cols, p.output_rows, p.output_cols
        ),
        (ReshapePreview::PivotExpand(p), false) => format!(
            "输入 {} 行 → {} 行组 × {} 列（{} 个结果格）",
            p.input_rows, p.row_groups, p.col_groups, p.non_empty_cells
        ),
        (ReshapePreview::PivotExpand(p), true) => format!(
            "{} rows → {} groups × {} cols ({} cells)",
            p.input_rows, p.row_groups, p.col_groups, p.non_empty_cells
        ),
    }
}

fn preview_notes(prev: &ReshapePreview) -> String {
    let en = is_en();
    match prev {
        ReshapePreview::Unpivot(UnpivotPreview {
            skipped_blanks,
            skipped_zeros,
            skipped_totals,
            skipped_hidden,
            excluded_total_col,
            ..
        }) => {
            let mut parts = Vec::new();
            if let Some(col) = excluded_total_col {
                parts.push(if en {
                    format!("Excluded trailing total col \"{col}\"")
                } else {
                    format!("已排除末尾合计列「{col}」")
                });
            }
            for (n, zh, e) in [
                (*skipped_blanks, "空白格", "blanks"),
                (*skipped_zeros, "0 值", "zeros"),
                (*skipped_totals, "合计行", "total rows"),
                (*skipped_hidden, "隐藏行", "hidden rows"),
            ] {
                if n > 0 {
                    parts.push(if en {
                        format!("skipped {n} {e}")
                    } else {
                        format!("跳过 {n} 个{zh}")
                    });
                }
            }
            parts.join(pick("；", "; "))
        }
        ReshapePreview::PivotExpand(PivotExpandPreview {
            skipped_totals,
            skipped_hidden,
            non_numeric_values,
            ..
        }) => {
            let mut parts = Vec::new();
            for (n, zh, e) in [
                (*skipped_totals, "合计行", "total rows"),
                (*skipped_hidden, "隐藏行", "hidden rows"),
                (*non_numeric_values, "非数值格已忽略", "non-numeric cells ignored"),
            ] {
                if n > 0 {
                    parts.push(if en {
                        format!("{n} {e}")
                    } else {
                        format!("跳过 {n} 个{zh}")
                    });
                }
            }
            parts.join(pick("；", "; "))
        }
    }
}

fn done_summary(prev: &ReshapePreview, new_book: bool, en: bool) -> String {
    match (prev, new_book, en) {
        (ReshapePreview::Unpivot(p), false, false) => {
            format!("已生成逆透视表：{} 行 × {} 列", p.output_rows, p.output_cols)
        }
        (ReshapePreview::Unpivot(p), true, false) => {
            format!("已在新工作簿生成逆透视表：{} 行 × {} 列", p.output_rows, p.output_cols)
        }
        (ReshapePreview::PivotExpand(p), false, false) => {
            format!("已生成交叉表：{} 行组 × {} 列", p.row_groups, p.col_groups)
        }
        (ReshapePreview::PivotExpand(p), true, false) => {
            format!("已在新工作簿生成交叉表：{} 行组 × {} 列", p.row_groups, p.col_groups)
        }
        (ReshapePreview::Unpivot(p), false, true) => {
            format!("Created unpivoted sheet: {} × {}", p.output_rows, p.output_cols)
        }
        (ReshapePreview::Unpivot(p), true, true) => {
            format!("Opened unpivoted sheet in new workbook: {} × {}", p.output_rows, p.output_cols)
        }
        (ReshapePreview::PivotExpand(p), false, true) => {
            format!("Created pivoted sheet: {} × {}", p.row_groups, p.col_groups)
        }
        (ReshapePreview::PivotExpand(p), true, true) => {
            format!("Opened pivoted sheet in new workbook: {} × {}", p.row_groups, p.col_groups)
        }
    }
}
