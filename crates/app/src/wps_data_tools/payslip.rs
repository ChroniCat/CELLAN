//! 「生成工资条」弹窗：多级表头识别、排版与分页设置、列隐私筛选、后台预览和后台生成/导出。
//!
//! 本模块只读工作簿快照，不引用 `SheetApp`；扫描、建表、按每人导出均在后台线程完成，
//! 写入当前工作簿或打开新工作簿由宿主通过统一事务提交。

use super::split::{
    POLL, SplitJob, SplitView, export_password_notice, host_password_unavailable,
};
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::model::{Sheet, Workbook, col_label};
use sheetcore::payslip::{
    self, PayslipColumn, PayslipControl, PayslipLayout, PayslipPlan, PayslipRequest,
};
use sheetcore::sheet_split;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum PayslipTarget {
    #[default]
    ThisWorkbook,
    NewWorkbook,
    PerPersonFiles,
}

pub(super) enum PayslipOutput {
    Sheets {
        sheets: Vec<Sheet>,
        styles: sheetcore::style::StyleTable,
        images: sheetcore::cell_images::Assets,
        records: usize,
    },
    Workbook {
        book: Box<Workbook>,
        records: usize,
    },
    Files {
        count: usize,
        folder: PathBuf,
    },
}

/// 宿主需要处理的动作。
pub(super) enum PayslipEvent {
    None,
    Close,
    Start,
    PickFolder,
    OpenFolder(PathBuf),
    Commit(PayslipOutput),
}

/// 组合 `SplitJob`（丢弃自动取消线程）与 `PayslipControl`（精确进度 `done/total`）。
pub(super) struct PayslipJob<T> {
    job: Option<SplitJob<T>>,
    ctl: Arc<PayslipControl>,
}

impl<T> Drop for PayslipJob<T> {
    fn drop(&mut self) {
        self.ctl.cancel();
    }
}

impl<T: Send + 'static> PayslipJob<T> {
    fn spawn(
        work: impl FnOnce(&PayslipControl) -> anyhow::Result<T> + Send + 'static,
    ) -> Self {
        let ctl = Arc::new(PayslipControl::default());
        let worker_ctl = ctl.clone();
        let job = SplitJob::spawn(move |split_ctl| {
            // 同步外层取消标记（若 SplitJob 先被取消，也能立即响应）。
            if split_ctl.is_cancelled() {
                worker_ctl.cancel();
            }
            work(&worker_ctl)
        });
        Self {
            job: Some(job),
            ctl,
        }
    }

    pub(super) fn cancel(&self) {
        self.ctl.cancel();
        if let Some(job) = &self.job {
            job.cancel();
        }
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.ctl.is_cancelled()
    }

    pub(super) fn progress(&self) -> (usize, usize) {
        self.ctl.progress()
    }

    pub(super) fn slow(&self) -> bool {
        self.job.as_ref().is_some_and(SplitJob::slow)
    }

    pub(super) fn poll(&self) -> Option<Result<T, String>> {
        self.job.as_ref()?.poll()
    }

    #[cfg(test)]
    pub(super) fn wait(mut self) -> Result<T, String> {
        self.job.take().expect("payslip job already waited").wait()
    }
}

struct SourceInfo {
    layout: PayslipLayout,
    auto: PayslipLayout,
    columns: Vec<PayslipColumn>,
    has_hidden_rows: bool,
    has_filter: bool,
    has_formulas: bool,
}

type SourceStamp = (
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    sheetcore::model::DateSystem,
    Option<(u32, u32)>,
);

#[derive(Clone, PartialEq)]
struct PlanKey {
    sheet: u64,
    cell_rev: u64,
    style_rev: u64,
    hidden_rows_rev: u64,
    hidden_rows_user_rev: u64,
    merges_rev: u64,
    date_system: sheetcore::model::DateSystem,
    recalc: bool,
    request: PayslipRequest,
}

struct Preview {
    key: PlanKey,
    plan: Result<Arc<PayslipPlan>, String>,
}

type OutputKey = (PlanKey, PayslipTarget, Option<PathBuf>, String, bool, bool);

pub(super) struct PayslipPanel {
    question: super::snapshot::SnapshotQuestion<OutputKey>,
    pub source: u64,
    active: (u32, u32),
    info: Option<(SourceStamp, Option<SourceInfo>)>,
    /// `None` 表示自动识别表头；`Some((start, end))` 为手动调整的 0 基表头闭区间。
    pub manual_header: Option<(u32, u32)>,
    /// 每条工资条上方是否添加合并标题横幅。
    pub include_banner: bool,
    pub banner_text: String,
    banner_edited: bool,
    pub skip_totals: bool,
    pub skip_blank_rows: bool,
    pub visible_only: bool,
    pub keep_formulas: bool,
    pub spacer_rows: u32,
    pub cut_line: bool,
    pub records_per_page: u32,
    pub fit_to_width: bool,
    /// 被用户取消勾选的源表列（默认空，即全部非空列输出）。
    pub excluded_cols: HashSet<u32>,
    /// `excluded_cols` as it stood for the columns in `info`.
    placed_excluded: HashSet<u32>,
    /// Columns moved in a way that no longer tells which ones were excluded.
    columns_unclear: bool,
    show_columns: bool,
    pub target: PayslipTarget,
    pub sheet_name: String,
    pub folder: Option<PathBuf>,
    pub name_col: Option<u32>,
    pub file_template: String,
    /// 每人一个文件时不加密：本工作簿有打开密码则去掉，协作副本则表示已知晓。
    pub plaintext_files: bool,
    preview: Option<Preview>,
    planning: Option<(PlanKey, PayslipJob<PayslipPlan>)>,
    pub job: Option<PayslipJob<PayslipOutput>>,
    finished: Option<(usize, PathBuf)>,
    pub error: String,
    #[cfg(test)]
    work: (usize, usize),
}

impl PayslipPanel {
    pub(super) fn new(source: u64, active: (u32, u32), folder: Option<PathBuf>) -> Self {
        Self {
            source,
            active,
            info: None,
            manual_header: None,
            include_banner: false,
            banner_text: String::new(),
            banner_edited: false,
            skip_totals: true,
            skip_blank_rows: true,
            visible_only: false,
            keep_formulas: false,
            spacer_rows: 1,
            cut_line: false,
            records_per_page: 0,
            fit_to_width: true,
            excluded_cols: HashSet::new(),
            placed_excluded: HashSet::new(),
            columns_unclear: false,
            show_columns: false,
            target: PayslipTarget::ThisWorkbook,
            sheet_name: payslip::DEFAULT_SHEET_NAME.into(),
            folder,
            name_col: None,
            file_template: payslip::DEFAULT_FILE_TEMPLATE.into(),
            plaintext_files: false,
            preview: None,
            planning: None,
            job: None,
            finished: None,
            question: super::snapshot::SnapshotQuestion::new(),
            error: String::new(),
            #[cfg(test)]
            work: (0, 0),
        }
    }

    /// 导出独立文件完成后保持弹窗打开，方便直接点击「打开文件夹」。
    pub(super) fn stays_open(&self) -> bool {
        self.finished.is_some()
    }

    fn source_info(&self) -> Option<&SourceInfo> {
        self.info.as_ref()?.1.as_ref()
    }

    fn included_cols(&self, source: &SourceInfo) -> Vec<u32> {
        source
            .columns
            .iter()
            .map(|c| c.col)
            .filter(|c| !self.excluded_cols.contains(c))
            .collect()
    }

    /// 刷新源表布局与列清单；内容、样式、隐藏行未变时不重复扫描。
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
            self.manual_header,
        );
        if self.info.as_ref().is_some_and(|(old, _)| *old == stamp) {
            // Whatever is ticked now was ticked for the columns in `info`.
            self.placed_excluded.clone_from(&self.excluded_cols);
            return;
        }
        let fresh_sheet = self
            .info
            .as_ref()
            .is_none_or(|((old_id, ..), _)| *old_id != sh.identity);
        #[cfg(test)]
        {
            self.work.0 += 1;
        }
        let book = view.book;
        let detected = payslip::detect_layout(sh, &book.styles, book.date_system, self.active).map(
            |auto| {
                let layout = match self.manual_header {
                    Some((h0, h1)) => auto.clone().with_header_rows(h0, h1),
                    None => auto.clone(),
                };
                let columns = payslip::columns(sh, &book.styles, book.date_system, &layout);
                let has_filter = sh.filter.is_some();
                let has_hidden_rows =
                    !sh.hidden_rows.is_empty() || !sh.hidden_rows_user.is_empty();
                SourceInfo {
                    layout,
                    auto,
                    columns,
                    has_hidden_rows,
                    has_filter,
                    has_formulas: sh.has_formulas(),
                }
            },
        );
        if let Some(src) = &detected {
            if fresh_sheet {
                // 源表启用筛选或存在筛选隐藏行时，默认勾选「仅处理可见行」。
                self.visible_only = src.has_filter || !sh.hidden_rows.is_empty();
                self.excluded_cols.clear();
                self.columns_unclear = false;
                self.name_col = payslip::suggest_name_column(&src.columns);
                if !self.banner_edited {
                    self.banner_text = src.layout.suggested_banner.clone().unwrap_or_default();
                }
            } else {
                self.follow_columns(&src.columns);
                let valid: HashSet<u32> = src.columns.iter().map(|c| c.col).collect();
                self.excluded_cols.retain(|c| valid.contains(c));
                if self.name_col.is_none_or(|c| !valid.contains(&c)) {
                    self.name_col = payslip::suggest_name_column(&src.columns);
                }
                if !self.banner_edited && self.banner_text.is_empty()
                    && let Some(suggested) = &src.layout.suggested_banner
                {
                    self.banner_text = suggested.clone();
                }
            }
        }
        self.info = Some((stamp, detected));
        self.placed_excluded.clone_from(&self.excluded_cols);
    }

    /// Choices belong to a column, not to its position. When columns were inserted, removed or
    /// moved, find each chosen column again by its header. If an excluded column cannot be told
    /// apart any more, nothing is generated until the user has chosen again.
    fn follow_columns(&mut self, fresh: &[payslip::PayslipColumn]) {
        let Some(old) = self.info.as_ref().and_then(|(_, old)| old.as_ref()).map(|old| &old.columns)
        else {
            return;
        };
        if old.iter().map(|c| c.col).eq(fresh.iter().map(|c| c.col)) && old.len() == fresh.len() {
            let titles = |list: &[payslip::PayslipColumn]| {
                let mut t: Vec<_> = list.iter().map(|c| c.title.clone()).collect();
                t.sort_unstable();
                t
            };
            // Same places: the headers were edited, unless the same headers changed places.
            if titles(old) != titles(fresh)
                || old.iter().map(|c| &c.title).eq(fresh.iter().map(|c| &c.title))
            {
                return;
            }
        }
        let nth = |list: &[payslip::PayslipColumn], title: &str| -> Vec<u32> {
            list.iter().filter(|c| c.title == title).map(|c| c.col).collect()
        };
        let next = |col: u32| -> Option<u32> {
            let title = &old.iter().find(|c| c.col == col)?.title;
            let (from, to) = (nth(old, title), nth(fresh, title));
            let k = from.iter().position(|&c| c == col)?;
            // Columns with one shared header stay apart only while all of them are treated alike.
            let alike = from
                .iter()
                .all(|c| self.placed_excluded.contains(c) == self.placed_excluded.contains(&col));
            (from.len() == to.len() && (from.len() == 1 || alike)).then(|| to[k])
        };
        let gone = |col: u32| {
            old.iter().find(|c| c.col == col).is_none_or(|c| nth(fresh, &c.title).is_empty())
        };
        // A choice made since then already refers to the new places.
        if self.excluded_cols == self.placed_excluded {
            let mut moved = HashSet::new();
            let mut unclear = false;
            for &col in &self.placed_excluded {
                match next(col) {
                    Some(to) => {
                        moved.insert(to);
                    }
                    None if gone(col) && fresh.len() < old.len() => {}
                    None => unclear = true,
                }
            }
            let name = self.name_col.and_then(next);
            self.excluded_cols = moved;
            self.name_col = name;
            self.columns_unclear |= unclear;
        }
    }

    /// The user chose the output columns for the headers shown now.
    fn columns_chosen(&mut self) {
        self.placed_excluded.clone_from(&self.excluded_cols);
        self.columns_unclear = false;
    }

    fn build_request(&self, source: &SourceInfo) -> PayslipRequest {
        let banner = if self.include_banner {
            let trimmed = self.banner_text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        } else {
            None
        };
        PayslipRequest {
            layout: source.layout.clone(),
            included_cols: self.included_cols(source),
            banner,
            skip_totals: self.skip_totals,
            skip_blank_rows: self.skip_blank_rows,
            visible_only: self.visible_only,
            keep_formulas: self.keep_formulas && source.has_formulas,
            spacer_rows: self.spacer_rows.min(payslip::MAX_SPACER_ROWS),
            cut_line: self.cut_line && self.spacer_rows > 0,
            records_per_page: self.records_per_page.min(payslip::MAX_RECORDS_PER_PAGE),
            fit_to_width: self.fit_to_width,
            name_col: self.name_col,
            file_template: self.file_template.clone(),
        }
    }

    fn plan_key(&self, view: &SplitView<'_>) -> Option<PlanKey> {
        let source = self.source_info()?;
        let (_, sh) = view.sheet(self.source)?;
        Some(PlanKey {
            sheet: sh.identity,
            cell_rev: sh.cell_revision(),
            style_rev: sh.display_style_revision(),
            hidden_rows_rev: sh.hidden_rows.revision(),
            hidden_rows_user_rev: sh.hidden_rows_user.revision(),
            merges_rev: sh.merges.revision(),
            date_system: view.book.date_system,
            recalc: view.recalc,
            request: self.build_request(source),
        })
    }

    /// 选项或源表变化时在后台重新扫描预览；同一时刻只留一个统计线程，旧线程自动取消。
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
                self.preview = Some(Preview {
                    key,
                    plan: result.map(Arc::new),
                });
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
        let request = key.request.clone();
        #[cfg(test)]
        {
            self.work.1 += 1;
        }
        let job = PayslipJob::spawn(move |ctl| {
            let (book, source) = sheet_split::prepare_source(book, index, recalc);
            payslip::plan_payslip(
                &source,
                &book.styles,
                book.date_system,
                &request,
                ctl,
            )
        });
        self.planning = Some((key, job));
    }

    #[cfg(test)]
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

    #[cfg(test)]
    pub(super) fn work_counts(&self) -> (usize, usize) {
        self.work
    }

    #[cfg(test)]
    pub(super) fn preview_plan(&self) -> Option<Arc<PayslipPlan>> {
        self.preview.as_ref()?.plan.as_ref().ok().cloned()
    }

    /// 检查当前是否可以启动生成，返回可生成的记录数或阻断原因。
    fn blocker(&self, view: &SplitView<'_>) -> Result<usize, String> {
        let waiting = || pick("正在统计工资条…", "Analyzing payslips…").to_owned();
        let Some(source) = self.source_info() else {
            return Err(pick("这张表没有数据", "This sheet has no data").into());
        };
        if self.included_cols(source).is_empty() {
            return Err(pick("请至少保留一列", "Select at least one column").into());
        }
        if self.columns_unclear {
            return Err(pick(
                "表格的列已变动，请重新选择输出列",
                "The columns have changed. Choose the output columns again",
            )
            .into());
        }
        let Some(preview) = &self.preview else {
            return Err(waiting());
        };
        if self.planning.is_some() || Some(&preview.key) != self.plan_key(view).as_ref() {
            return Err(waiting());
        }
        let plan = preview.plan.as_ref().map_err(Clone::clone)?;
        let count = plan.record_count();
        if count == 0 {
            return Err(pick("没有可生成的记录", "No records to generate").into());
        }
        match self.target {
            PayslipTarget::PerPersonFiles => {
                if count > payslip::MAX_FILES {
                    return Err(if is_en() {
                        format!(
                            "{count} records found; at most {} files can be exported at once",
                            payslip::MAX_FILES
                        )
                    } else {
                        format!(
                            "一次最多导出 {} 份独立文件，当前共 {count} 条记录",
                            payslip::MAX_FILES
                        )
                    });
                }
                if self.folder.is_none() {
                    return Err(pick("请选择输出文件夹", "Choose an output folder").into());
                }
                if host_password_unavailable(view.book) && !self.plaintext_files {
                    return Err(pick(
                        "请先勾选确认明文导出，或改为输出到「新工作簿」后再加密保存",
                        "Confirm unencrypted export first, or switch to New Workbook to encrypt on save",
                    )
                    .into());
                }
            }
            PayslipTarget::ThisWorkbook | PayslipTarget::NewWorkbook => {
                if plan.exceeds_sheet_row_limit() {
                    return Err(if is_en() {
                        format!(
                            "Output needs {} rows, exceeding the {}-row worksheet limit. Reduce spacer rows or export one file per person.",
                            plan.total_output_rows,
                            sheetcore::sync::MAX_ROWS
                        )
                    } else {
                        format!(
                            "预计生成 {} 行，超过单表 {} 行上限；请减少间隔空行或改用「按每人拆分独立文件」",
                            plan.total_output_rows,
                            sheetcore::sync::MAX_ROWS
                        )
                    });
                }
                if self.target == PayslipTarget::ThisWorkbook && view.room {
                    if plan.estimated_cells > sheetcore::room_tx::MAX_SHEET_TAB_CELLS {
                        return Err(if is_en() {
                            format!(
                                "Collab rooms allow at most {} cells per new sheet; use New Workbook or One File per Person.",
                                sheetcore::room_tx::MAX_SHEET_TAB_CELLS
                            )
                        } else {
                            format!(
                                "协作房间单次新增工作表上限 {} 格；请改为输出到「新工作簿」或「按每人拆分独立文件」",
                                sheetcore::room_tx::MAX_SHEET_TAB_CELLS
                            )
                        });
                    }
                    if plan.estimated_merges > sheetcore::room_tx::MAX_SHEET_TAB_MERGES {
                        return Err(if is_en() {
                            format!(
                                "Collab rooms allow at most {} merged ranges per new sheet ({} estimated); use New Workbook or One File per Person.",
                                sheetcore::room_tx::MAX_SHEET_TAB_MERGES,
                                plan.estimated_merges
                            )
                        } else {
                            format!(
                                "协作房间单张新建工作表上限 {} 个合并单元格（预计 {} 个）；请改为输出到「新工作簿」或「按每人拆分独立文件」",
                                sheetcore::room_tx::MAX_SHEET_TAB_MERGES,
                                plan.estimated_merges
                            )
                        });
                    }
                    if plan.estimated_images > sheetcore::room_tx::MAX_SHEET_TAB_IMAGES {
                        return Err(if is_en() {
                            format!(
                                "Collab rooms allow at most {} embedded cell images per new sheet ({} estimated); use New Workbook or One File per Person.",
                                sheetcore::room_tx::MAX_SHEET_TAB_IMAGES,
                                plan.estimated_images
                            )
                        } else {
                            format!(
                                "协作房间单张新建工作表上限 {} 张单元格图片（预计 {} 张）；请改为输出到「新工作簿」或「按每人拆分独立文件」",
                                sheetcore::room_tx::MAX_SHEET_TAB_IMAGES,
                                plan.estimated_images
                            )
                        });
                    }
                }
            }
        }
        Ok(count)
    }

    /// 在工作簿快照上启动后台生成/导出任务。
    pub(super) fn start(&mut self, view: &SplitView<'_>) -> Result<(), String> {
        self.blocker(view)?;
        let (index, _) = view
            .sheet(self.source)
            .ok_or_else(|| pick("所选工作表已被删除或隐藏", "The selected sheet was deleted or hidden").to_owned())?;
        let preview = self
            .preview
            .as_ref()
            .ok_or_else(|| pick("请等待预览统计完成", "Wait for preview to finish").to_owned())?;
        let plan = preview.plan.clone()?;
        let sheet_name = {
            let trimmed = self.sheet_name.trim();
            if trimmed.is_empty() {
                payslip::DEFAULT_SHEET_NAME.to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        let mut book = view.book.clone();
        if self.target == PayslipTarget::PerPersonFiles && self.plaintext_files {
            book.encryption = None;
        }
        let work = PayslipWork {
            book,
            index,
            recalc: view.recalc,
            room: view.room,
            plan,
            target: self.target,
            sheet_name,
            folder: self.folder.clone(),
        };
        self.error.clear();
        self.finished = None;
        self.job = Some(PayslipJob::spawn(move |ctl| work.run(ctl)));
        Ok(())
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, view: &SplitView<'_>) -> PayslipEvent {
        let mut landed = None;
        if let Some(job) = &self.job {
            match job.poll() {
                None => ctx.request_repaint_after(POLL),
                Some(result) => {
                    let cancelled = job.is_cancelled();
                    self.job = None;
                    match result {
                        Ok(output @ PayslipOutput::Files { .. }) => landed = Some(output),
                        Ok(output) if !cancelled => landed = Some(output),
                        Ok(_) => {}
                        Err(e) if !cancelled => self.error = e,
                        Err(_) => {}
                    }
                }
            }
        }
        if let Some(PayslipOutput::Files { count, folder }) = &landed {
            self.finished = Some((*count, folder.clone()));
        }
        self.refresh_source(view);
        if self.job.is_none() {
            self.refresh_preview(view);
        }
        if self.planning.is_some() {
            ctx.request_repaint_after(POLL);
        }

        let mut open = true;
        let mut event = PayslipEvent::None;
        ui_kit::window(ctx, pick("生成工资条", "Payslip Generator"), 590.0)
            .id_salt("wps_payslip")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                event = self.body(ui, view);
            });
        match landed {
            Some(output) => PayslipEvent::Commit(output),
            None if !open => PayslipEvent::Close,
            None => event,
        }
    }

    pub(super) fn clear_snapshot(&mut self) {
        self.question.clear();
    }

    pub(super) fn review_snapshot(
        &mut self, owner: (u64, u64), view: &SplitView<'_>,
    ) -> Result<(), String> {
        if let Err(error) = self.blocker(view) {
            self.clear_snapshot();
            return Err(error);
        }
        let preview = self.preview.as_ref().ok_or("请等待预览完成")?;
        let example = preview.plan.as_ref().ok()
            .and_then(|plan| plan.snapshot_example.clone());
        self.question.check(owner, example, || (
            preview.key.clone(), self.target, self.folder.clone(), self.sheet_name.clone(),
            view.room, self.plaintext_files,
        ))
    }

    fn body(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) -> PayslipEvent {
        if let Some(accept) = self.question.render(ui) {
            self.error.clear();
            return if accept { PayslipEvent::Start } else { PayslipEvent::None };
        }
        let running = self.job.is_some();
        let mut event = PayslipEvent::None;
        let status_h = if running { 34.0_f32 } else { 26.0_f32 }
            + if self.finished.is_some() { 96.0_f32 } else { 0.0_f32 }
            + if !self.error.is_empty() { 84.0_f32 } else { 0.0_f32 };
        let body_max_h = (ui_kit::body_height_above_footer(ui) - status_h).max(1.0);

        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("payslip_body_scroll")
            .max_height(body_max_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.add_enabled_ui(!running, |ui| {
                    self.source_section(ui, view);
                    if self.source_info().is_none() {
                        ui_kit::state_banner(
                            ui,
                            ui_kit::StateKind::Empty,
                            pick("这张表没有数据", "This sheet is empty"),
                            pick("请选择有工资数据的源工作表。", "Choose a sheet with payroll data."),
                        );
                        return;
                    }
                    self.layout_section(ui);
                    self.columns_section(ui);
                    if self.output_section(ui, view.book) {
                        event = PayslipEvent::PickFolder;
                    }
                    self.preview_section(ui);
                });
            });

        if let Some((count, folder)) = &self.finished {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Info,
                &if is_en() {
                    format!("{count} payslip files exported")
                } else {
                    format!("已导出 {count} 份工资条文件")
                },
                &folder.display().to_string(),
            );
            if ui_kit::small_action(ui, pick("打开文件夹", "Open Folder")).clicked() {
                event = PayslipEvent::OpenFolder(folder.clone());
            }
        }
        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("未能生成工资条", "Could not generate payslips"),
                &self.error,
            );
        }
        if let Some(job) = &self.job {
            let (done, total) = job.progress();
            let label = if job.is_cancelled() {
                pick("正在取消…", "Cancelling…").to_owned()
            } else if total == 0 {
                pick("正在准备数据…", "Preparing…").to_owned()
            } else if self.target == PayslipTarget::PerPersonFiles {
                format!("{} {done}/{total}", pick("正在导出工资条", "Exporting"))
            } else {
                format!("{} {done}/{total}", pick("正在生成工资条", "Generating"))
            };
            ui_kit::progress_bar(ui, done as f32 / total.max(1) as f32, &label);
            let stoppable = !job.is_cancelled();
            ui_kit::footer(ui, |ui| {
                let stop = ui.add_enabled_ui(stoppable, |ui| {
                    ui_kit::secondary_button(ui, pick("停止", "Stop"))
                });
                if stop.inner.clicked() {
                    job.cancel();
                }
            });
            return event;
        }

        let ready = self.blocker(view);
        if let Err(reason) = &ready {
            ui.label(egui::RichText::new(reason).color(crate::theme::palette().text_weak));
        }
        let count = *ready.as_ref().unwrap_or(&0);
        let action = match (self.target, count, is_en()) {
            (PayslipTarget::PerPersonFiles, 0, false) => "导出独立文件".into(),
            (PayslipTarget::PerPersonFiles, 0, true) => "Export Files".into(),
            (PayslipTarget::PerPersonFiles, n, false) => format!("导出 {n} 份文件"),
            (PayslipTarget::PerPersonFiles, n, true) => format!("Export {n} Files"),
            (_, 0, false) => "生成工资条".into(),
            (_, 0, true) => "Generate Payslips".into(),
            (_, n, false) => format!("生成 {n} 条工资条"),
            (_, n, true) => format!("Generate {n} Payslips"),
        };
        let dismiss = if self.finished.is_some() {
            pick("关闭", "Close")
        } else {
            pick("取消", "Cancel")
        };
        let (ok, cancel) = ui_kit::footer_ok_cancel(ui, &action, ready.is_ok(), dismiss);
        if cancel {
            PayslipEvent::Close
        } else if ok {
            PayslipEvent::Start
        } else {
            event
        }
    }

    fn source_section(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) {
        let name = view.sheet(self.source).map_or("", |(_, s)| s.name.as_str());
        let mut picked = None;
        ui_kit::field(ui, pick("源表", "Source"), |ui| {
            let _ = ui_kit::combo_box_custom(ui, "payslip_source", name, 280.0, |ui, close| {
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
            self.manual_header = None;
            self.banner_edited = false;
            self.error.clear();
            self.finished = None;
            self.refresh_source(view);
        }

        let Some((layout, auto, col_count)) = self
            .source_info()
            .map(|s| (s.layout.clone(), s.auto.clone(), s.columns.len()))
        else {
            return;
        };
        let weak = crate::theme::palette().text_weak;
        let min_r = f64::from(layout.rows.0 + 1);
        let max_r = f64::from(layout.rows.1 + 1);
        let mut h0 = f64::from(layout.header_rows.0 + 1);
        let mut h1 = f64::from(layout.header_rows.1 + 1);

        ui_kit::field(ui, pick("表头行", "Headers"), |ui| {
            ui.label(egui::RichText::new(pick("起", "From")).color(weak));
            let changed_start = ui_kit::spin(ui, &mut h0, min_r, max_r, 1.0, 74.0);
            ui.label(egui::RichText::new(pick("止", "To")).color(weak));
            let changed_end = ui_kit::spin(ui, &mut h1, min_r, max_r, 1.0, 74.0);
            if changed_start || changed_end {
                let mut r0 = (h0 as u32).saturating_sub(1);
                let mut r1 = (h1 as u32).saturating_sub(1);
                if changed_start && r0 > r1 {
                    r1 = r0;
                } else if changed_end && r1 < r0 {
                    r0 = r1;
                }
                self.manual_header = ((r0, r1) != auto.header_rows).then_some((r0, r1));
            }
            if self.manual_header.is_some()
                && ui_kit::small_action(ui, pick("恢复自动识别", "Auto Detect")).clicked()
            {
                self.manual_header = None;
            }
            let hdr_rows = layout.header_len();
            let note = if is_en() {
                format!("{hdr_rows} row(s), {col_count} cols")
            } else {
                format!("{hdr_rows} 行表头，{col_count} 列")
            };
            ui.label(egui::RichText::new(note).color(weak));
        });

        let suggested_banner = layout.suggested_banner.clone();
        ui_kit::field(ui, pick("标题横幅", "Banner"), |ui| {
            ui_kit::checkbox(
                ui,
                &mut self.include_banner,
                pick("每条上方添加标题行", "Add title row"),
            );
            if self.include_banner {
                let resp = ui_kit::text_input_sized(
                    ui,
                    None,
                    &mut self.banner_text,
                    pick("例如：2026年12月工资条", "e.g. Dec 2026 Payslip"),
                    egui::vec2(210.0, 26.0),
                );
                if resp.changed() {
                    self.banner_edited = true;
                }
                if let Some(suggested) = &suggested_banner
                    && self.banner_text.trim() != suggested
                    && ui_kit::action_chip(ui, pick("用源表标题", "Use Title"), false).clicked()
                {
                    self.banner_text = suggested.clone();
                    self.banner_edited = true;
                }
            } else if let Some(suggested) = &suggested_banner {
                let hint = format!("{}「{suggested}」", pick("已识别标题：", "Detected: "));
                ui.add(egui::Label::new(egui::RichText::new(&hint).color(weak)).truncate())
                    .on_hover_text(&hint);
            }
        });
    }

    fn layout_section(&mut self, ui: &mut egui::Ui) {
        let weak = crate::theme::palette().text_weak;
        let Some((has_hidden, has_filter, has_formulas)) = self
            .source_info()
            .map(|s| (s.has_hidden_rows, s.has_filter, s.has_formulas))
        else {
            return;
        };

        ui_kit::field(ui, pick("间隔与裁剪", "Spacing"), |ui| {
            ui.label(egui::RichText::new(pick("间隔空行", "Blank rows")).color(weak));
            let mut sp = f64::from(self.spacer_rows);
            if ui_kit::spin(ui, &mut sp, 0.0, f64::from(payslip::MAX_SPACER_ROWS), 1.0, 68.0) {
                self.spacer_rows = sp as u32;
            }
            ui_kit::checkbox_enabled(
                ui,
                self.spacer_rows > 0,
                &mut self.cut_line,
                pick("添加裁剪分隔线", "Add dashed cut line"),
            )
            .on_hover_text(pick(
                "在间隔空行绘制虚线底边框，打印后便于沿线裁切分发。",
                "Draws a dashed bottom border across the spacer row for printing and cutting.",
            ));
        });

        ui_kit::field(ui, pick("打印分页", "Print"), |ui| {
            ui.label(egui::RichText::new(pick("每页条数", "Per page")).color(weak));
            let mut pp = f64::from(self.records_per_page);
            if ui_kit::spin(
                ui,
                &mut pp,
                0.0,
                f64::from(payslip::MAX_RECORDS_PER_PAGE),
                1.0,
                68.0,
            ) {
                self.records_per_page = pp as u32;
            }
            ui.label(egui::RichText::new(pick("0 = 自动", "0 = auto")).color(weak));
            ui_kit::checkbox(
                ui,
                &mut self.fit_to_width,
                pick("适应 1 页宽", "Fit 1 page wide"),
            );
        });

        ui_kit::field(ui, pick("过滤与公式", "Options"), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui_kit::checkbox(
                    ui,
                    &mut self.skip_totals,
                    pick("跳过合计、小计与落款行", "Skip totals & footers"),
                );
                ui_kit::checkbox(
                    ui,
                    &mut self.skip_blank_rows,
                    pick("跳过空白行", "Skip blank rows"),
                );
                if has_hidden || has_filter {
                    ui_kit::checkbox(
                        ui,
                        &mut self.visible_only,
                        pick("仅处理可见行", "Visible rows only"),
                    );
                }
                if has_formulas {
                    ui_kit::checkbox(
                        ui,
                        &mut self.keep_formulas,
                        pick("保留同行公式", "Keep same-row formulas"),
                    )
                    .on_hover_text(pick(
                        "默认转为数值快照，避免分发后出现 #REF! 或泄漏薪资公式；勾选后保留仅引用本行且所引列均保留的相对公式。",
                        "Snapshots values by default so distributed payslips never break or leak formulas. Check to preserve relative same-row formulas.",
                    ));
                }
            });
        });
    }

    fn columns_section(&mut self, ui: &mut egui::Ui) {
        let Some(columns) = self.source_info().map(|s| s.columns.clone()) else {
            return;
        };
        let total = columns.len();
        let kept = total.saturating_sub(self.excluded_cols.len());
        ui_kit::field(ui, pick("输出列", "Columns"), |ui| {
            let toggle_text = if self.show_columns {
                if is_en() {
                    format!("Hide columns ({kept}/{total})")
                } else {
                    format!("收起列选择（已选 {kept}/{total}）")
                }
            } else if is_en() {
                format!("Select columns ({kept}/{total})")
            } else {
                format!("选择输出列（已选 {kept}/{total}）")
            };
            if ui_kit::compact_button(ui, &toggle_text).clicked() {
                self.show_columns = !self.show_columns;
            }
            if !self.excluded_cols.is_empty()
                && ui_kit::small_action(ui, pick("全选", "Select All")).clicked()
            {
                self.excluded_cols.clear();
                self.columns_chosen();
            }
            if !self.excluded_cols.is_empty() {
                let hidden_n = self.excluded_cols.len();
                let note = if is_en() {
                    format!("{hidden_n} excluded")
                } else {
                    format!("已排除 {hidden_n} 列")
                };
                ui.label(egui::RichText::new(note).color(crate::theme::palette().text_weak));
            }
        });

        if self.show_columns {
            let pal = crate::theme::palette();
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("payslip_cols_scroll")
                    .max_height(110.0_f32)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                        let row_w = (ui.available_width() - 4.0_f32).max(120.0_f32);
                        for col in &columns {
                            let on = !self.excluded_cols.contains(&col.col);
                            let cap = column_caption(col);
                            if ui_kit::check_row(ui, &cap, on, true, row_w).clicked() {
                                if on {
                                    self.excluded_cols.insert(col.col);
                                } else {
                                    self.excluded_cols.remove(&col.col);
                                }
                                self.columns_chosen();
                            }
                        }
                    });
            });
        }
    }

    /// 返回是否点击了「选择文件夹」。
    fn output_section(&mut self, ui: &mut egui::Ui, book: &Workbook) -> bool {
        let mut pick_folder = false;
        ui_kit::field(ui, pick("输出到", "Output"), |ui| {
            if let Some(t) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.target),
                &[
                    (PayslipTarget::ThisWorkbook, pick("本工作簿新表", "New Sheet")),
                    (PayslipTarget::NewWorkbook, pick("新工作簿", "New Workbook")),
                    (
                        PayslipTarget::PerPersonFiles,
                        pick("按每人拆分独立文件", "One File per Person"),
                    ),
                ],
            ) {
                self.target = t;
                self.plaintext_files = false;
                self.finished = None;
                self.error.clear();
            }
        });

        match self.target {
            PayslipTarget::ThisWorkbook => {
                ui_kit::field(ui, pick("工作表名", "Sheet Name"), |ui| {
                    let _ = ui_kit::text_input_sized(
                        ui,
                        None,
                        &mut self.sheet_name,
                        payslip::DEFAULT_SHEET_NAME,
                        egui::vec2(200.0, 26.0),
                    );
                });
            }
            PayslipTarget::NewWorkbook => {}
            PayslipTarget::PerPersonFiles => {
                let columns = self
                    .source_info()
                    .map(|s| s.columns.clone())
                    .unwrap_or_default();
                ui_kit::field(ui, pick("文件夹", "Folder"), |ui| {
                    if ui_kit::compact_button(ui, pick("选择…", "Choose…")).clicked() {
                        pick_folder = true;
                    }
                    if let Some(folder) = &self.folder {
                        let path = folder.display().to_string();
                        ui.label(crate::small_dialogs::elide_middle(&path, 46))
                            .on_hover_text(&path);
                    }
                });
                ui_kit::field(ui, pick("命名列", "Name Col"), |ui| {
                    let current = self
                        .name_col
                        .and_then(|c| columns.iter().find(|item| item.col == c));
                    let caption = current.map(column_caption).unwrap_or_default();
                    let _ = ui_kit::combo_box_custom(
                        ui,
                        "payslip_name_col",
                        &caption,
                        220.0,
                        |ui, close| {
                            for c in &columns {
                                if ui_kit::combo_option_row(
                                    ui,
                                    &column_caption(c),
                                    self.name_col == Some(c.col),
                                    208.0,
                                )
                                .clicked()
                                {
                                    self.name_col = Some(c.col);
                                    *close = true;
                                }
                            }
                        },
                    );
                });
                ui_kit::field(ui, pick("文件命名", "Filename"), |ui| {
                    let _ = ui_kit::text_input_sized(
                        ui,
                        None,
                        &mut self.file_template,
                        payslip::DEFAULT_FILE_TEMPLATE,
                        egui::vec2(200.0, 26.0),
                    );
                    for (token, label) in [
                        ("{姓名}", pick("姓名", "Name")),
                        ("{源表}", pick("源表", "Source")),
                        ("{序号}", pick("序号", "No.")),
                    ] {
                        if ui_kit::action_chip(ui, label, false).clicked() {
                            self.file_template.push_str(token);
                        }
                    }
                });
                if book.has_open_password() {
                    if !self.plaintext_files {
                        ui_kit::state_banner(
                            ui,
                            ui_kit::StateKind::Warn,
                            pick(
                                "每份工资条都会用本工作簿的打开密码加密",
                                "Payslips will be encrypted with this workbook's open password",
                            ),
                            pick(
                                "收件人要知道这个密码才能打开，而知道密码的人也能打开本工作簿。",
                                "Recipients need that password, and anyone who has it can also open this workbook.",
                            ),
                        );
                    }
                    ui_kit::checkbox(
                        ui,
                        &mut self.plaintext_files,
                        pick(
                            "不加密，收件人可直接打开",
                            "Do not encrypt; recipients can open the files directly",
                        ),
                    );
                } else {
                    export_password_notice(ui, book, &mut self.plaintext_files);
                }
            }
        }
        pick_folder
    }

    fn preview_section(&self, ui: &mut egui::Ui) {
        let pal = crate::theme::palette();
        let weak = pal.text_weak;
        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, pick("生成预览", "Preview"));
            if self.planning.as_ref().is_some_and(|(_, j)| j.slow()) {
                ui.spinner();
            }
            if let Some(Preview { plan: Ok(plan), .. }) = &self.preview {
                ui.label(egui::RichText::new(plan_summary(plan, self.target)).color(weak));
            }
        });
        let Some(preview) = &self.preview else {
            return;
        };
        match &preview.plan {
            Err(e) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("按当前设置无法生成工资条", "Cannot generate payslips"),
                    e,
                );
            }
            Ok(plan) => {
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for (idx, sample) in plan.samples.iter().enumerate() {
                        let fields = sample
                            .cells
                            .iter()
                            .filter(|(_, v)| !v.is_empty())
                            .map(|(k, v)| format!("{k}: {v}"))
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let fields = if fields.is_empty() {
                            pick("(空白行)", "(blank row)").to_owned()
                        } else {
                            fields
                        };
                        let line = if self.target == PayslipTarget::PerPersonFiles {
                            format!("#{}  {}  ·  {}", idx + 1, sample.file_name, fields)
                        } else {
                            format!("#{}  {}", idx + 1, fields)
                        };
                        ui.add(egui::Label::new(line).truncate());
                    }
                    if plan.record_count() > plan.samples.len() {
                        let more = plan.record_count() - plan.samples.len();
                        let text = if is_en() {
                            format!("… and {more} more records")
                        } else {
                            format!("… 其余还有 {more} 条记录")
                        };
                        ui.label(egui::RichText::new(text).color(weak));
                    }
                });
            }
        }
    }
}

fn column_caption(c: &PayslipColumn) -> String {
    if c.title.is_empty() {
        if is_en() {
            format!("Column {}", col_label(c.col))
        } else {
            format!("{} 列", col_label(c.col))
        }
    } else {
        format!("{} · {}", col_label(c.col), c.title)
    }
}

fn plan_summary(plan: &PayslipPlan, target: PayslipTarget) -> String {
    let n = plan.record_count();
    let hdr = plan.header_row_count;
    let mut text = match (target, is_en()) {
        (PayslipTarget::PerPersonFiles, false) => {
            format!("共 {n} 份独立文件，表头 {hdr} 行")
        }
        (PayslipTarget::PerPersonFiles, true) => {
            format!("{n} files, {hdr}-row header")
        }
        (_, false) => {
            format!("共 {n} 条，表头 {hdr} 行，预计输出 {} 行", plan.total_output_rows)
        }
        (_, true) => {
            format!(
                "{n} records, {hdr}-row header, {} output rows",
                plan.total_output_rows
            )
        }
    };
    let skipped = [
        (plan.skipped_totals, pick("合计/落款行", "total/footer")),
        (plan.skipped_blank, pick("空白行", "blank")),
        (plan.skipped_hidden, pick("隐藏行", "hidden")),
    ];
    let skipped: Vec<String> = skipped
        .iter()
        .filter(|(c, _)| *c > 0)
        .map(|(c, label)| format!("{c} {}{label}", pick("行", " ")))
        .collect();
    if !skipped.is_empty() {
        text.push_str(pick("；已跳过 ", "; skipped "));
        text.push_str(&skipped.join(pick("、", ", ")));
    }
    text
}

struct PayslipWork {
    book: Workbook,
    index: usize,
    recalc: bool,
    room: bool,
    plan: Arc<PayslipPlan>,
    target: PayslipTarget,
    sheet_name: String,
    folder: Option<PathBuf>,
}

impl PayslipWork {
    fn run(self, ctl: &PayslipControl) -> anyhow::Result<PayslipOutput> {
        let mut plan = self.plan;
        let (book, source) = sheet_split::prepare_source(self.book, self.index, self.recalc);
        if self.recalc {
            plan = Arc::new(payslip::plan_payslip(
                &source,
                &book.styles,
                book.date_system,
                &plan.request,
                ctl,
            )?);
        }
        let records = plan.record_count();
        match self.target {
            PayslipTarget::PerPersonFiles => {
                let folder = self
                    .folder
                    .ok_or_else(|| anyhow::anyhow!("请选择输出文件夹"))?;
                let exported = sheetcore::xlsx::export_folder(&folder, "工资条", 1, |stage| {
                    payslip::export_per_person_files(&book, &source, &plan, stage, ctl)?;
                    Ok(())
                })?;
                Ok(PayslipOutput::Files {
                    count: records,
                    folder: exported,
                })
            }
            PayslipTarget::NewWorkbook => {
                let out = payslip::build_payslip_workbook(&book, &source, &plan, ctl)?;
                Ok(PayslipOutput::Workbook {
                    book: Box::new(out),
                    records,
                })
            }
            PayslipTarget::ThisWorkbook => {
                let mut styles = book.styles.clone();
                let sheet = payslip::build_payslip_sheet(
                    &source,
                    &mut styles,
                    &plan,
                    &self.sheet_name,
                    ctl,
                )?;
                let sheets = if self.room {
                    sheetcore::room_tx::prepare_sheets_for_room(vec![sheet])?
                } else {
                    vec![sheet]
                };
                Ok(PayslipOutput::Sheets {
                    sheets,
                    styles,
                    images: book.cell_images,
                    records,
                })
            }
        }
    }
}

#[cfg(test)]
mod m3x_e_payroll {
    use super::*;

    use crate::test_env::{FixtureSheets as _, TestEnv};
    use crate::wps_data_tools::split_tests::fill;
    #[test]
    fn m3x1466_payroll_cannot_include_the_excluded_amount_after_a_column_insert() {
        let env = TestEnv::new("m3x1466");
        env.sc("SC_AUTO_SHARE", "0");
        for mode in ["unchanged", "reselect", "insert"] {
            let ctx = egui::Context::default();
            let mut a = crate::SheetApp::new_with_context(&ctx, None);
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            fill(
                a.wb.fixture_sheet_mut(0),
                0,
                &[
                    &["编号", "姓名", "金额", "类别", "补助", "绩效", "实发", "其他"],
                    &["1", "甲", "10", "常规", "2", "300", "312", "是"],
                    &["2", "乙", "20", "常规", "3", "400", "423", "否"],
                ],
            );
            let mut p = PayslipPanel::new(a.wb.sheet(0).identity, (0, 0), None);
            p.settle(&a.split_view());
            p.name_col = Some(1);
            p.excluded_cols.insert(5);
            p.settle(&a.split_view());
            assert!(!p.preview_plan().unwrap().request.included_cols.contains(&5));
            if mode != "unchanged" {
                a.apply_local_structural(0, sheetcore::structural::Structural::InsertCols { at: 2, n: 1 });
            }
            if mode == "reselect" {
                p.excluded_cols.clear();
                p.excluded_cols.insert(6);
            }
            p.settle(&a.split_view());
            if let Err(e) = p.start(&a.split_view()) {
                assert_eq!(mode, "insert");
                assert!(!e.is_empty());
                assert!(p.job.is_none());
                continue;
            }
            let PayslipOutput::Sheets { sheets, .. } = p.job.take().unwrap().wait().unwrap() else {
                panic!("expected detached sheets")
            };
            let w = sheetcore::sheet_split::detached_workbook(&a.wb, sheets);
            let out = env.path(&format!("pay-{mode}.xlsx"));
            sheetcore::xlsx::save_atomic(&out, &w).unwrap();
            let re = sheetcore::xlsx::load(&out).unwrap();
            let header =
                |t: &str| (0..10).find(|&c| re.sheet(0).value(0, c) == sheetcore::Value::Text(t.into()));
            assert!(header("绩效").is_none());
            let subsidy = header("补助").expect("unaffected amount column");
            assert_eq!(re.sheet(0).value(1, subsidy), sheetcore::Value::Number(2.));
        }
    }
}
