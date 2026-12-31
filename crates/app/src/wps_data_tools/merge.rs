//! 「合并多表」弹窗：四种合并模式、当前工作簿/多文件/整文件夹来源管理、后台预览与后台合并。
//!
//! 这里只读工作簿快照，不直接修改工作簿或引用宿主状态。
//! 文件读取、文件夹扫描、预览统计和最终合并都在后台线程完成，支持随时取消；
//! 落盘到当前工作簿由宿主通过统一事务（`SheetTabIntent::AppendMany`）单步提交。

use super::pair::OtherSource;
use super::split::{POLL, SplitJob, SplitView};
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::merge_tables::{
    self, AggregateColumnSpec, AggregateFunc, DetectedColumn, ExternalBookSnapshot, HeaderMode,
    MergeMode, MergeOptions, MergePreview, MergeProgress, MergeSnapshot, MergeTarget,
};
use sheetcore::model::{Sheet, Workbook};
use sheetcore::other_book;
use sheetcore::sheet_split::{self, SplitControl};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// 宿主持有的已打开标签页快照，用于在添加文件或扫描文件夹时自动复用未保存修改。
pub(super) struct OpenTabBook {
    pub path: PathBuf,
    pub book: Box<Workbook>,
    pub recalc: bool,
}

/// 后台合并产出的最终结果，交由宿主统一提交。
pub(super) enum MergeOutput {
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

/// 弹窗向宿主发出的事件。
pub(super) enum MergeEvent {
    None,
    Close,
    PickFiles,
    PickFolder,
    ReloadFile(PathBuf),
    Start,
    Commit(MergeOutput),
}

struct ExternalFileEntry {
    path: PathBuf,
    file_name: String,
    file_stem: String,
    book: Arc<Workbook>,
    selected_sheets: HashSet<u64>,
    expanded: bool,
    from_open_tab: bool,
    generation: u64,
}

impl Drop for ExternalFileEntry {
    fn drop(&mut self) {
        let book = std::mem::replace(&mut self.book, Arc::new(Workbook::new_blank()));
        if let Some(book) = Arc::into_inner(book) {
            crate::recalc_sched::drop_large_workbook_and_collect(book);
        }
    }
}

impl ExternalFileEntry {
    fn visible_sheets(&self) -> impl Iterator<Item = &Sheet> {
        self.book.sheets.iter().filter(|s| !s.hidden)
    }

    fn selected_ordered_ids(&self) -> Vec<u64> {
        self.visible_sheets()
            .filter(|s| self.selected_sheets.contains(&s.identity))
            .map(|s| s.identity)
            .collect()
    }
}

struct LoadedFileItem {
    path: PathBuf,
    file_name: String,
    file_stem: String,
    book: Arc<Workbook>,
    from_open_tab: bool,
}

struct LoadBatchOutcome {
    loaded: Vec<LoadedFileItem>,
    warnings: Vec<String>,
    /// 单文件重载时保留路径对应关系
    reload_generation: Option<u64>,
}

struct RunningJob<T> {
    job: SplitJob<T>,
    progress: Arc<MergeProgress>,
    cancelled_flag: Arc<AtomicBool>,
}

impl<T: Send + 'static> RunningJob<T> {
    fn spawn(
        work: impl FnOnce(&SplitControl, &MergeProgress) -> anyhow::Result<T> + Send + 'static,
    ) -> Self {
        let progress = Arc::new(MergeProgress::new());
        let p_worker = Arc::clone(&progress);
        let job = SplitJob::spawn(move |ctl| work(ctl, &p_worker));
        Self {
            job,
            progress,
            cancelled_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn cancel(&self) {
        self.cancelled_flag.store(true, Ordering::Relaxed);
        self.job.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled_flag.load(Ordering::Relaxed)
    }

    fn progress(&self) -> (usize, usize) {
        self.progress.get()
    }

    fn poll(&self) -> Option<Result<T, String>> {
        self.job.poll()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PlanKey {
    /// Source names participate in filtering, provenance and output tab names.
    current_stamps: Vec<(super::split::SourceStamp, String)>,
    /// 外部文件 `(path, generation, selected_sheet_ids)`
    external_stamps: Vec<(PathBuf, u64, Vec<u64>)>,
    recalc: bool,
    room: bool,
    options: MergeOptions,
}

struct PreviewState {
    key: PlanKey,
    result: Result<Arc<MergePreview>, String>,
}

type OutputKey = (PlanKey, String);

pub(super) struct MergePanel {
    question: super::snapshot::SnapshotQuestion<OutputKey>,
    current_title: String,
    current_stem: String,
    pub folder: Option<PathBuf>,
    pub options: MergeOptions,
    pub include_subfolders: bool,
    pub selected_current: HashSet<u64>,
    current_search: String,
    manual_header_row: f64,
    external_files: Vec<ExternalFileEntry>,
    next_generation: u64,
    file_warnings: Vec<String>,
    loading: Option<RunningJob<LoadBatchOutcome>>,
    planning: Option<(PlanKey, SplitJob<MergePreview>)>,
    preview: Option<PreviewState>,
    detected_columns: Vec<DetectedColumn>,
    suggested_agg_keys: Vec<String>,
    exec_job: Option<RunningJob<MergeOutput>>,
    pub error: String,
    #[cfg(test)]
    preview_runs: usize,
}

impl MergePanel {
    pub(super) fn new(
        current_title: String,
        current_path: Option<PathBuf>,
        visible_sheets: &[u64],
    ) -> Self {
        let current_stem = current_path
            .as_deref()
            .map(merge_tables::path_stem)
            .unwrap_or_else(|| current_title.clone());
        let folder = current_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        Self {
            current_title,
            current_stem,
            folder,
            options: MergeOptions::default(),
            include_subfolders: false,
            selected_current: visible_sheets.iter().copied().collect(),
            current_search: String::new(),
            manual_header_row: 1.0,
            external_files: Vec::new(),
            next_generation: 1,
            file_warnings: Vec::new(),
            loading: None,
            planning: None,
            preview: None,
            detected_columns: Vec::new(),
            suggested_agg_keys: Vec::new(),
            exec_job: None,
            question: super::snapshot::SnapshotQuestion::new(),
            error: String::new(),
            #[cfg(test)]
            preview_runs: 0,
        }
    }

    pub(super) fn has_uncancelled_external_reader(&self) -> bool {
        self.loading
            .as_ref()
            .is_some_and(|job| !job.is_cancelled())
    }

    #[cfg(test)]
    pub(super) fn cancel_loading_for_test(&self) {
        if let Some(job) = &self.loading {
            job.cancel();
        }
    }

    #[cfg(test)]
    pub(super) fn is_loading_for_test(&self) -> bool {
        self.loading.is_some()
    }

    /// 后台加载选中的外部文件（支持已打开标签页的未保存快照复用）。
    pub(super) fn add_sources(
        &mut self,
        sources: Vec<Result<OtherSource, String>>,
        asker: crate::file_password::Asker,
    ) {
        if sources.is_empty() {
            return;
        }
        self.error.clear();
        self.loading = Some(RunningJob::spawn(move |ctl, progress| {
            progress.begin(sources.len());
            let mut loaded = Vec::new();
            let mut warnings = Vec::new();
            for item in sources {
                if ctl.is_cancelled() {
                    anyhow::bail!("已取消读取");
                }
                match item {
                    Err(msg) => warnings.push(msg),
                    Ok(source) => match load_other_source(source, ctl, &asker) {
                        Ok(file) => loaded.push(file),
                        Err(e) => warnings.push(e),
                    },
                }
                progress.step();
            }
            Ok(LoadBatchOutcome {
                loaded,
                warnings,
                reload_generation: None,
            })
        }));
    }

    /// 后台重新读取单个外部文件，成功后保留其原先勾选的工作表名。
    pub(super) fn reload_source(
        &mut self,
        path: PathBuf,
        source: Result<OtherSource, String>,
        asker: crate::file_password::Asker,
    ) {
        // Removing and re-adding the same path creates a new source.
        let Some(generation) = self.reload_generation(&path) else { return };
        self.error.clear();
        self.loading = Some(RunningJob::spawn(move |ctl, progress| {
            progress.begin(1);
            let mut loaded = Vec::new();
            let mut warnings = Vec::new();
            match source {
                Err(msg) => warnings.push(format!("{}: {msg}", merge_tables::path_file_name(&path))),
                Ok(src) => match load_other_source(src, ctl, &asker) {
                    Ok(file) => loaded.push(file),
                    Err(e) => warnings.push(e),
                },
            }
            progress.step();
            Ok(LoadBatchOutcome {
                loaded,
                warnings,
                reload_generation: Some(generation),
            })
        }));
    }

    /// 后台扫描整个文件夹并读取其中的全部受支持表格文件（跳过临时文件，复用已打开标签页未保存内容）。
    pub(super) fn add_folder(
        &mut self,
        folder: PathBuf,
        open_tabs: Vec<OpenTabBook>,
        current_path: Option<PathBuf>,
        asker: crate::file_password::Asker,
    ) {
        self.folder = Some(folder.clone());
        self.error.clear();
        let recursive = self.include_subfolders;
        self.loading = Some(RunningJob::spawn(move |ctl, progress| {
            let scan = merge_tables::scan_folder_files(&folder, recursive, ctl)?;
            let mut warnings = scan.warnings;
            if scan.files.is_empty() {
                warnings.push(if is_en() {
                    format!("No supported spreadsheet files found in {}", folder.display())
                } else {
                    format!("文件夹 {} 中未找到可合并的表格文件", folder.display())
                });
                return Ok(LoadBatchOutcome {
                    loaded: Vec::new(),
                    warnings,
                    reload_generation: None,
                });
            }
            progress.begin(scan.files.len());
            let mut open_pool = open_tabs;
            let mut loaded = Vec::new();
            for path in scan.files {
                if ctl.is_cancelled() {
                    anyhow::bail!("已取消读取");
                }
                if current_path
                    .as_ref()
                    .is_some_and(|cp| crate::recent::same_spelling(cp, &path))
                {
                    warnings.push(format!(
                        "{}（当前已打开文件，请直接在上方选择其工作表）",
                        merge_tables::path_file_name(&path)
                    ));
                    progress.step();
                    continue;
                }
                let open_pos = open_pool
                    .iter()
                    .position(|t| crate::recent::same_spelling(&t.path, &path));
                let source = if let Some(idx) = open_pos {
                    let tab = open_pool.swap_remove(idx);
                    OtherSource::Open {
                        path: tab.path,
                        book: tab.book,
                        recalc: tab.recalc,
                    }
                } else {
                    OtherSource::Disk(path)
                };
                match load_other_source(source, ctl, &asker) {
                    Ok(file) => loaded.push(file),
                    Err(e) => warnings.push(e),
                }
                progress.step();
            }
            Ok(LoadBatchOutcome {
                loaded,
                warnings,
                reload_generation: None,
            })
        }));
    }

    fn reload_generation(&self, path: &Path) -> Option<u64> {
        self.external_files.iter().find(|file| crate::recent::same_spelling(&file.path, path))
            .map(|file| file.generation)
    }

    fn poll_loading(&mut self) {
        let Some(job) = &self.loading else {
            return;
        };
        let Some(result) = job.poll() else {
            return;
        };
        let cancelled = job.is_cancelled();
        self.loading = None;
        if cancelled {
            return;
        }
        match result {
            Ok(outcome) => {
                if let Some(generation) = outcome.reload_generation {
                    if !self.external_files.iter().any(|f| f.generation == generation) {
                        return;
                    }
                    self.file_warnings.clear();
                }
                for item in outcome.loaded {
                    self.install_loaded_file(item);
                }
                for warn in outcome.warnings {
                    if !self.file_warnings.contains(&warn) {
                        self.file_warnings.push(warn);
                    }
                }
            }
            Err(e) => {
                self.file_warnings.push(e);
            }
        }
    }

    fn install_loaded_file(&mut self, item: LoadedFileItem) {
        let visible: Vec<(u64, String)> = item
            .book
            .sheets
            .iter()
            .filter(|s| !s.hidden)
            .map(|s| (s.identity, s.name.clone()))
            .collect();
        if visible.is_empty() {
            self.file_warnings.push(format!(
                "「{}」中没有可见的工作表",
                item.file_name
            ));
            return;
        }
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);

        if let Some(existing) = self
            .external_files
            .iter_mut()
            .find(|f| crate::recent::same_spelling(&f.path, &item.path))
        {
            let prev_names: HashSet<String> = existing
                .book
                .sheets
                .iter()
                .filter(|s| existing.selected_sheets.contains(&s.identity))
                .map(|s| s.name.to_lowercase())
                .collect();
            let next_selected: HashSet<u64> = visible
                .iter()
                .filter(|(_, name)| prev_names.contains(&name.to_lowercase()))
                .map(|(id, _)| *id)
                .collect();
            // Only first load selects all. A cleared or vanished selection stays empty.
            existing.book = item.book;
            existing.file_name = item.file_name;
            existing.file_stem = item.file_stem;
            existing.selected_sheets = next_selected;
            existing.from_open_tab = item.from_open_tab;
            existing.generation = generation;
        } else {
            let selected_sheets = visible.iter().map(|(id, _)| *id).collect();
            let expanded = visible.len() > 1 && self.external_files.len() < 4;
            self.external_files.push(ExternalFileEntry {
                path: item.path,
                file_name: item.file_name,
                file_stem: item.file_stem,
                book: item.book,
                selected_sheets,
                expanded,
                from_open_tab: item.from_open_tab,
                generation,
            });
        }
    }

    fn has_any_selected_source(&self, view: &SplitView<'_>) -> bool {
        let cur = view
            .book
            .sheets
            .iter()
            .any(|s| !s.hidden && self.selected_current.contains(&s.identity));
        cur || self
            .external_files
            .iter()
            .any(|f| !f.selected_ordered_ids().is_empty())
    }

    fn plan_key(&self, view: &SplitView<'_>) -> PlanKey {
        let current_stamps: Vec<_> = view
            .book
            .sheets
            .iter()
            .filter(|s| !s.hidden && self.selected_current.contains(&s.identity))
            .map(|s| (super::split::SourceStamp::capture(view.book, s), s.name.clone()))
            .collect();
        let external_stamps: Vec<_> = self
            .external_files
            .iter()
            .map(|f| (f.path.clone(), f.generation, f.selected_ordered_ids()))
            .collect();
        PlanKey {
            current_stamps,
            external_stamps,
            recalc: view.recalc,
            room: view.room,
            options: self.options.clone(),
        }
    }

    fn build_snapshot(&self, view: &SplitView<'_>, current_title: &str) -> MergeSnapshot {
        let current_sheet_ids: Vec<u64> = view
            .book
            .sheets
            .iter()
            .filter(|s| !s.hidden && self.selected_current.contains(&s.identity))
            .map(|s| s.identity)
            .collect();
        let external_books: Vec<ExternalBookSnapshot> = self
            .external_files
            .iter()
            .filter_map(|f| {
                let ids = f.selected_ordered_ids();
                (!ids.is_empty()).then(|| ExternalBookSnapshot {
                    path: f.path.clone(),
                    file_name: f.file_name.clone(),
                    file_stem: f.file_stem.clone(),
                    book: Arc::clone(&f.book),
                    selected_sheet_ids: ids,
                })
            })
            .collect();
        MergeSnapshot {
            current_book: view.book.clone(),
            current_title: current_title.to_owned(),
            current_stem: self.current_stem.clone(),
            current_recalc: view.recalc,
            current_sheet_ids,
            external_books,
        }
    }

    fn refresh_preview(&mut self, view: &SplitView<'_>) {
        // 剔除已被删除或隐藏的当前工作簿表 ID
        let valid_cur: HashSet<u64> = view
            .book
            .sheets
            .iter()
            .filter(|s| !s.hidden)
            .map(|s| s.identity)
            .collect();
        self.selected_current.retain(|id| valid_cur.contains(id));

        let wanted = self
            .has_any_selected_source(view)
            .then(|| self.plan_key(view));

        if let Some((key, result)) = SplitJob::take_preview(&mut self.planning, wanted.as_ref()) {
            if let Ok(prev) = &result {
                if !prev.columns.is_empty() {
                    self.detected_columns = prev.columns.clone();
                }
                if !prev.suggested_agg_keys.is_empty() {
                    self.suggested_agg_keys = prev.suggested_agg_keys.clone();
                }
            }
            self.preview = Some(PreviewState {
                key,
                result: result.map(Arc::new),
            });
        } else if self.planning.is_some() {
            return;
        }
        let Some(key) = wanted else {
            self.preview = None;
            return;
        };
        if self.preview.as_ref().is_some_and(|p| p.key == key) {
            return;
        }
        let snapshot = self.build_snapshot(view, &self.current_title);
        let options = key.options.clone();
        #[cfg(test)]
        {
            self.preview_runs += 1;
        }
        let job = SplitJob::spawn(move |ctl| {
            merge_tables::preview_on_snapshot(snapshot, &options, ctl)
        });
        self.planning = Some((key, job));
    }

    fn blocker(&self, view: &SplitView<'_>) -> Result<Arc<MergePreview>, String> {
        if self.loading.is_some() {
            return Err(pick("正在读取外部文件…", "Loading external files…").to_owned());
        }
        if !self.has_any_selected_source(view) {
            return Err(pick("请至少选择一张要合并的工作表", "Select at least one sheet to merge").to_owned());
        }
        let waiting = || pick("正在分析源表与预览结果…", "Analyzing source sheets…").to_owned();
        let key = self.plan_key(view);
        let Some(preview_state) = self.preview.as_ref().filter(|p| p.key == key) else {
            return Err(waiting());
        };
        if self.planning.is_some() {
            return Err(waiting());
        }
        let preview = preview_state.result.clone()?;
        if preview.output_sheets > merge_tables::MAX_SHEETS {
            return Err(if is_en() {
                format!(
                    "{} sheets selected; at most {} can be merged at once",
                    preview.output_sheets,
                    merge_tables::MAX_SHEETS
                )
            } else {
                format!(
                    "一次最多生成 {} 张表，当前选中 {} 张",
                    merge_tables::MAX_SHEETS,
                    preview.output_sheets
                )
            });
        }
        if self.options.target == MergeTarget::CurrentWorkbook && view.room {
            let max_s = sheetcore::room_tx::MAX_SHEET_TAB_OPS;
            let max_c = sheetcore::room_tx::MAX_SHEET_TAB_CELLS;
            if preview.output_sheets > max_s || preview.estimated_cells > max_c {
                return Err(if is_en() {
                    format!(
                        "Collaboration rooms allow at most {max_s} sheets and {max_c} cells per merge. Select fewer sheets or output to a New Workbook"
                    )
                } else {
                    format!(
                        "协作房间一次最多新增 {max_s} 张表、{max_c} 个单元格；请减少源表，或改为输出到新工作簿"
                    )
                });
            }
        }
        Ok(preview)
    }

    /// 在后台启动最终合并任务。
    pub(super) fn start(
        &mut self,
        view: &SplitView<'_>,
        current_title: &str,
    ) -> Result<(), String> {
        self.blocker(view)?;
        self.current_title = current_title.to_owned();
        let snapshot = self.build_snapshot(view, current_title);
        let options = self.options.clone();
        let date_system = view.book.date_system;
        let room = view.room;
        self.error.clear();
        self.exec_job = Some(RunningJob::spawn(move |ctl, progress| {
            let mut result =
                merge_tables::execute_on_snapshot(snapshot, &options, ctl, Some(progress))?;
            let summary = done_message(&options, &result);
            match options.target {
                MergeTarget::NewWorkbook => {
                    let draft = options.effective_output_sheet_name().to_owned();
                    let book = merge_tables::build_detached_workbook(result, date_system, draft);
                    Ok(MergeOutput::Workbook {
                        book: Box::new(book),
                        summary,
                    })
                }
                MergeTarget::CurrentWorkbook => {
                    if room {
                        result.sheets = sheet_split::prepare_for_room(result.sheets)?;
                    }
                    Ok(MergeOutput::Sheets {
                        sheets: result.sheets,
                        styles: result.styles,
                        images: result.images,
                        summary,
                    })
                }
            }
        }));
        Ok(())
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, view: &SplitView<'_>) -> MergeEvent {
        let mut landed = None;
        if let Some(job) = &self.exec_job {
            match job.poll() {
                None => ctx.request_repaint_after(POLL),
                Some(result) => {
                    let cancelled = job.is_cancelled();
                    self.exec_job = None;
                    match result {
                        Ok(output) if !cancelled => landed = Some(output),
                        Ok(_) => {}
                        Err(e) if !cancelled => self.error = e,
                        Err(_) => {}
                    }
                }
            }
        }
        self.poll_loading();
        if landed.is_none() && self.exec_job.is_none() && self.loading.is_none() {
            self.refresh_preview(view);
        }
        if self.loading.is_some() || self.planning.is_some() {
            ctx.request_repaint_after(POLL);
        }

        let mut open = true;
        let mut event = MergeEvent::None;
        ui_kit::window(ctx, pick("合并多表", "Merge Tables"), 680.0)
            .id_salt("wps_merge_tables")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                event = self.body(ui, view);
            });
        match landed {
            Some(output) => MergeEvent::Commit(output),
            None if !open => MergeEvent::Close,
            None => event,
        }
    }

    pub(super) fn clear_snapshot(&mut self) {
        self.question.clear();
    }

    pub(super) fn review_snapshot(
        &mut self, owner: (u64, u64), view: &SplitView<'_>, title: &str,
    ) -> Result<(), String> {
        if let Err(error) = self.blocker(view) {
            self.clear_snapshot();
            return Err(error);
        }
        let preview = self.preview.as_ref().ok_or("请等待预览完成")?;
        let example = preview.result.as_ref().ok()
            .and_then(|plan| plan.snapshot_example.clone());
        self.question.check(owner, example, || (preview.key.clone(), title.to_owned()))
    }

    fn body(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) -> MergeEvent {
        if let Some(accept) = self.question.render(ui) {
            self.error.clear();
            return if accept { MergeEvent::Start } else { MergeEvent::None };
        }
        let running = self.exec_job.is_some();
        let mut event = MergeEvent::None;
        let status_h = if running { 34.0 } else { 26.0 }
            + if self.error.is_empty() { 0.0 } else { 76.0 };
        let body_max_h = (ui_kit::body_height_above_footer(ui) - status_h).max(1.0);

        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("merge_dialog_body_scroll")
            .max_height(body_max_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.add_enabled_ui(!running, |ui| {
                    self.mode_section(ui);
                    if let Some(ev) = self.sources_section(ui, view) {
                        event = ev;
                    }
                    self.options_section(ui);
                    self.output_section(ui, view);
                });
                self.preview_section(ui);
            });

        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("合并未完成", "Merge did not finish"),
                &self.error,
            );
        }

        if let Some(job) = &self.exec_job {
            let (done, total) = job.progress();
            let label = if job.is_cancelled() {
                pick("正在取消…", "Cancelling…").to_owned()
            } else if total == 0 {
                pick("正在准备合并数据…", "Preparing merge…").to_owned()
            } else {
                format!("{} {done}/{total}", pick("正在合并", "Merging"))
            };
            ui_kit::progress_bar(ui, done as f32 / total.max(1) as f32, &label);
            let stoppable = !job.is_cancelled();
            ui_kit::footer(ui, |ui| {
                let stop = ui.add_enabled_ui(stoppable, |ui| {
                    ui_kit::secondary_button(ui, pick("停止合并", "Stop"))
                });
                if stop.inner.clicked() {
                    job.cancel();
                }
            });
            return event;
        }

        let ready = self.blocker(view);
        if let Err(reason) = &ready {
            ui.label(
                egui::RichText::new(reason)
                    .size(ui_kit::T_SMALL)
                    .color(crate::theme::palette().text_weak),
            );
        }
        let action = match (&ready, self.options.mode, is_en()) {
            (Ok(p), MergeMode::CombineAsSheets, false) => {
                format!("合并为 {} 张表", p.output_sheets)
            }
            (Ok(p), MergeMode::CombineAsSheets, true) => {
                format!("Combine {} Sheets", p.output_sheets)
            }
            (Ok(p), MergeMode::AggregateByKey, false) => {
                format!("生成汇总（{} 组）", p.estimated_rows)
            }
            (Ok(p), MergeMode::AggregateByKey, true) => {
                format!("Aggregate ({} Groups)", p.estimated_rows)
            }
            (Ok(p), _, false) => format!("开始合并（{} 行）", p.estimated_rows),
            (Ok(p), _, true) => format!("Merge ({} Rows)", p.estimated_rows),
            (Err(_), _, false) => "开始合并".into(),
            (Err(_), _, true) => "Merge".into(),
        };
        let (ok, cancel) =
            ui_kit::footer_ok_cancel(ui, &action, ready.is_ok(), pick("取消", "Cancel"));
        if cancel {
            MergeEvent::Close
        } else if ok {
            self.error.clear();
            MergeEvent::Start
        } else {
            event
        }
    }

    fn mode_section(&mut self, ui: &mut egui::Ui) {
        ui_kit::field(ui, pick("合并方式", "Mode"), |ui| {
            if let Some(mode) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.options.mode),
                &[
                    (MergeMode::ByHeaderName, pick("按表头合并", "By Header")),
                    (MergeMode::ByColumnPosition, pick("按列位置合并", "By Position")),
                    (MergeMode::AggregateByKey, pick("按表头汇总", "Aggregate")),
                    (MergeMode::CombineAsSheets, pick("合为多工作表", "As Sheets")),
                ],
            ) {
                self.options.mode = mode;
                if mode != MergeMode::ByColumnPosition
                    && self.options.header_mode == HeaderMode::NoHeader
                {
                    self.options.header_mode = HeaderMode::Auto;
                }
                self.error.clear();
            }
        });
        let hint = match self.options.mode {
            MergeMode::ByHeaderName => pick(
                "自动识别每张表的真实表头（跳过大标题行），按同名列对齐纵向堆叠到一张总表。",
                "Detects headers on each sheet (skipping banner titles) and stacks rows aligned by column name.",
            ),
            MergeMode::ByColumnPosition => pick(
                "按列位置顺序纵向堆叠，适合各表无表头、表头空白或列名略有差异的情况。",
                "Stacks rows by column position; works even when headers differ or are absent.",
            ),
            MergeMode::AggregateByKey => pick(
                "按 1–3 列关键字段跨表归组并汇总数值（支持求和、计数、平均、最大、最小与总计行）。",
                "Groups across all sheets by 1–3 key columns and computes Sum/Count/Average/Max/Min.",
            ),
            MergeMode::CombineAsSheets => pick(
                "将所选工作表作为独立工作表合并到同一工作簿，完整保留原表样式、合并、列宽行高与图片。",
                "Combines selected sheets as separate preserved tabs keeping styles, merges, sizes, and images.",
            ),
        };
        ui_kit::field(ui, "", |ui| {
            ui.label(
                egui::RichText::new(hint)
                    .size(ui_kit::T_SMALL)
                    .color(crate::theme::palette().text_weak),
            );
        });
    }

    fn sources_section(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) -> Option<MergeEvent> {
        let mut event = None;
        let pal = crate::theme::palette();

        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, pick("数据来源", "Sources"));
            ui.add_space(6.0);
            ui.add_enabled_ui(self.loading.is_none(), |ui| {
                if ui_kit::compact_button(ui, pick("添加文件…", "Add Files…"))
                    .on_hover_text(pick(
                        "支持 .xlsx / .xlsm / .xls / .xlsb / .csv / .tsv，已打开文件自动复用未保存内容",
                        "Supports .xlsx/.xlsm/.xls/.xlsb/.csv/.tsv; reuses unsaved snapshots for open tabs",
                    ))
                    .clicked()
                {
                    event = Some(MergeEvent::PickFiles);
                }
                if ui_kit::compact_button(ui, pick("添加文件夹…", "Add Folder…"))
                    .on_hover_text(pick(
                        "批量扫描文件夹内所有表格文件（自动跳过 ~$ 与临时文件，上限 500 个）",
                        "Scans all spreadsheets in a folder (skips ~$ temp files, up to 500 files)",
                    ))
                    .clicked()
                {
                    event = Some(MergeEvent::PickFolder);
                }
            });
            ui_kit::checkbox(
                ui,
                &mut self.include_subfolders,
                pick("含子文件夹", "Subfolders"),
            );
        });

        // 工作表名关键词筛选（跨当前工作簿与外部工作簿统一生效）
        ui_kit::field(ui, pick("表名筛选", "Sheet Filter"), |ui| {
            let w = (ui.available_width() - 32.0).max(160.0);
            let _ = ui_kit::text_input_sized(
                ui,
                Some(egui::Id::new("merge_sheet_name_filter")),
                &mut self.options.sheet_name_filter,
                pick("可选：只合并表名包含此文字的工作表（如「明细」）", "Optional: only include sheets containing text"),
                egui::vec2(w, 26.0),
            );
            if !self.options.sheet_name_filter.is_empty()
                && ui_kit::close_icon_button(ui, pick("清除筛选", "Clear filter")).clicked()
            {
                self.options.sheet_name_filter.clear();
            }
        });

        // 后台读取进度条
        if let Some(job) = &self.loading {
            let (done, total) = job.progress();
            let text = if job.is_cancelled() {
                pick("正在取消读取…", "Cancelling…").to_owned()
            } else if total == 0 {
                pick("正在扫描文件夹…", "Scanning folder…").to_owned()
            } else {
                format!("{} {done}/{total}", pick("正在读取外部文件", "Loading files"))
            };
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(egui::RichText::new(text).size(ui_kit::T_SMALL).color(pal.text_weak));
                if !job.is_cancelled()
                    && ui_kit::small_action(ui, pick("停止", "Stop")).clicked()
                {
                    job.cancel();
                    ui.ctx().request_repaint();
                }
            });
        }

        // 读取告警（不静默丢弃失败文件）
        if !self.file_warnings.is_empty() {
            let shown: Vec<&str> = self
                .file_warnings
                .iter()
                .take(3)
                .map(String::as_str)
                .collect();
            let extra = self.file_warnings.len().saturating_sub(shown.len());
            let mut body = shown.join("；");
            if extra > 0 {
                body.push_str(&if is_en() {
                    format!(" (+{extra} more)")
                } else {
                    format!("（另有 {extra} 条）")
                });
            }
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                pick("部分文件未读入或有提示", "Some files had warnings"),
                &body,
            );
            if ui_kit::small_action(ui, pick("清除提示", "Dismiss")).clicked() {
                self.file_warnings.clear();
            }
        }

        // 来源列表框：当前工作簿工作表 + 已添加的外部工作簿及其工作表勾选
        let visible_cur: Vec<(u64, &str)> = view
            .book
            .sheets
            .iter()
            .filter(|s| !s.hidden)
            .map(|s| (s.identity, s.name.as_str()))
            .collect();
        let list_h = if self.external_files.is_empty() { 130.0 } else { 175.0 };
        let mut remove_file: Option<usize> = None;
        let mut reload_file: Option<PathBuf> = None;

        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("merge_sources_list_scroll")
                .max_height(list_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    // --- 当前工作簿区块 ---
                    let cur_sel_count = visible_cur
                        .iter()
                        .filter(|(id, _)| self.selected_current.contains(id))
                        .count();
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "{}（{cur_sel_count}/{}）",
                                pick("当前工作簿", "Current Workbook"),
                                visible_cur.len()
                            ))
                            .strong()
                            .size(ui_kit::T_SMALL),
                        );
                        if ui_kit::small_action(ui, pick("全选", "All")).clicked() {
                            self.selected_current =
                                visible_cur.iter().map(|(id, _)| *id).collect();
                        }
                        if ui_kit::small_action(ui, pick("清空", "Clear")).clicked() {
                            self.selected_current.clear();
                        }
                        if visible_cur.len() > 6 {
                            let _ = ui_kit::text_input_sized(
                                ui,
                                Some(egui::Id::new("merge_cur_sheet_search")),
                                &mut self.current_search,
                                pick("搜索表名…", "Search sheets…"),
                                egui::vec2(140.0, 22.0),
                            );
                        }
                    });
                    let q_cur = self.current_search.trim().to_lowercase();
                    let row_w = (ui.available_width() - 8.0).max(160.0);
                    for &(id, name) in &visible_cur {
                        if !q_cur.is_empty() && !name.to_lowercase().contains(&q_cur) {
                            continue;
                        }
                        let on = self.selected_current.contains(&id);
                        if ui_kit::check_row(ui, name, on, true, row_w).clicked() {
                            if on {
                                self.selected_current.remove(&id);
                            } else {
                                self.selected_current.insert(id);
                            }
                        }
                    }

                    // --- 外部文件区块 ---
                    if !self.external_files.is_empty() {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{}（{}）",
                                    pick("外部文件", "External Files"),
                                    self.external_files.len()
                                ))
                                .strong()
                                .size(ui_kit::T_SMALL),
                            );
                            if ui_kit::small_action(ui, pick("清空文件", "Clear Files")).clicked() {
                                self.external_files.clear();
                            }
                        });
                        for (fi, entry) in self.external_files.iter_mut().enumerate() {
                            let vis_sheets: Vec<(u64, String)> = entry
                                .visible_sheets()
                                .map(|s| (s.identity, s.name.clone()))
                                .collect();
                            let checked_n = vis_sheets
                                .iter()
                                .filter(|(id, _)| entry.selected_sheets.contains(id))
                                .count();
                            ui.horizontal(|ui| {
                                let tag = if entry.from_open_tab {
                                    pick(" [已打开]", " [Open]")
                                } else {
                                    ""
                                };
                                let title = format!(
                                    "{}{tag} ({checked_n}/{})",
                                    entry.file_name,
                                    vis_sheets.len()
                                );
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&title).size(ui_kit::T_SMALL),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(entry.path.display().to_string());
                                if vis_sheets.len() > 1 {
                                    let toggle_lbl = if entry.expanded {
                                        pick("收起", "Hide")
                                    } else {
                                        pick("选表", "Sheets")
                                    };
                                    if ui_kit::small_action(ui, toggle_lbl).clicked() {
                                        entry.expanded = !entry.expanded;
                                    }
                                }
                                if ui_kit::small_action(ui, pick("重载", "Reload")).clicked() {
                                    reload_file = Some(entry.path.clone());
                                }
                                if ui_kit::small_action(ui, pick("移除", "Remove")).clicked() {
                                    remove_file = Some(fi);
                                }
                            });
                            if entry.expanded {
                                ui.indent(("merge_ext_sheets", fi), |ui| {
                                    ui.horizontal(|ui| {
                                        if ui_kit::small_action(ui, pick("全选", "All")).clicked() {
                                            entry.selected_sheets =
                                                vis_sheets.iter().map(|(id, _)| *id).collect();
                                        }
                                        if ui_kit::small_action(ui, pick("清空", "Clear")).clicked() {
                                            entry.selected_sheets.clear();
                                        }
                                    });
                                    let sub_w = (ui.available_width() - 8.0).max(120.0);
                                    for (sid, sname) in &vis_sheets {
                                        let on = entry.selected_sheets.contains(sid);
                                        if ui_kit::check_row(ui, sname, on, true, sub_w).clicked() {
                                            if on {
                                                entry.selected_sheets.remove(sid);
                                            } else {
                                                entry.selected_sheets.insert(*sid);
                                            }
                                        }
                                    }
                                });
                            }
                        }
                    }
                });
        });

        if let Some(fi) = remove_file {
            self.external_files.remove(fi);
        }
        if let Some(path) = reload_file {
            event = Some(MergeEvent::ReloadFile(path));
        }
        event
    }

    fn options_section(&mut self, ui: &mut egui::Ui) {
        match self.options.mode {
            MergeMode::CombineAsSheets => {
                ui_kit::field(ui, pick("工作表命名", "Sheet Names"), |ui| {
                    ui_kit::checkbox(
                        ui,
                        &mut self.options.sheet_name_prefix,
                        pick(
                            "加上来源工作簿前缀（文件名-表名）",
                            "Prefix with workbook filename ({file}-{sheet})",
                        ),
                    );
                });
            }
            MergeMode::ByHeaderName | MergeMode::ByColumnPosition | MergeMode::AggregateByKey => {
                self.header_mode_row(ui);
                ui_kit::field(ui, pick("数据选项", "Options"), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui_kit::checkbox(
                            ui,
                            &mut self.options.skip_totals,
                            pick("跳过合计、小计与表尾行", "Skip total/footer rows"),
                        );
                        ui_kit::checkbox(
                            ui,
                            &mut self.options.visible_only,
                            pick("只合并可见行", "Visible rows only"),
                        );
                        if matches!(
                            self.options.mode,
                            MergeMode::ByHeaderName | MergeMode::ByColumnPosition
                        ) {
                            ui_kit::checkbox(
                                ui,
                                &mut self.options.include_source_cols,
                                pick("附带来源工作簿/表名列", "Include source columns"),
                            );
                            ui_kit::checkbox(
                                ui,
                                &mut self.options.deduplicate_rows,
                                pick("去除完全重复行", "Remove duplicate rows"),
                            );
                        }
                    });
                });
                if self.options.mode == MergeMode::AggregateByKey {
                    self.aggregate_options_rows(ui);
                }
            }
        }
    }

    fn header_mode_row(&mut self, ui: &mut egui::Ui) {
        let cur_kind: u8 = match self.options.header_mode {
            HeaderMode::Auto => 0,
            HeaderMode::ManualRow(_) => 1,
            HeaderMode::NoHeader => 2,
        };
        ui_kit::field(ui, pick("表头行", "Header Row"), |ui| {
            let mut choices: Vec<(u8, &str)> = vec![
                (0, pick("每表自动识别", "Auto-detect")),
                (1, pick("指定统一行", "Manual Row")),
            ];
            if self.options.mode == MergeMode::ByColumnPosition {
                choices.push((2, pick("无表头", "No Header")));
            }
            if let Some(kind) = ui_kit::dialog_segmented_pills(ui, Some(cur_kind), &choices) {
                self.options.header_mode = match kind {
                    0 => HeaderMode::Auto,
                    1 => HeaderMode::ManualRow((self.manual_header_row as u32).max(1)),
                    _ => HeaderMode::NoHeader,
                };
            }
            if let HeaderMode::ManualRow(r) = self.options.header_mode {
                self.manual_header_row = f64::from(r.max(1));
                ui.label(pick("第", "Row"));
                if ui_kit::spin(ui, &mut self.manual_header_row, 1.0, 200.0, 1.0, 72.0) {
                    self.options.header_mode =
                        HeaderMode::ManualRow((self.manual_header_row as u32).max(1));
                }
                ui.label(pick("行", ""));
            }
        });
    }

    fn effective_agg_keys(&self) -> Vec<String> {
        let known: HashSet<&str> = self
            .detected_columns
            .iter()
            .map(|c| c.header_key.as_str())
            .collect();
        let kept: Vec<String> = self
            .options
            .agg_key_columns
            .iter()
            .filter(|k| known.contains(k.as_str()))
            .take(merge_tables::MAX_AGG_KEYS)
            .cloned()
            .collect();
        if !kept.is_empty() {
            kept
        } else {
            self.suggested_agg_keys.clone()
        }
    }

    fn effective_agg_values(&self, keys: &[String]) -> Vec<AggregateColumnSpec> {
        let known: HashSet<&str> = self
            .detected_columns
            .iter()
            .map(|c| c.header_key.as_str())
            .collect();
        let key_set: HashSet<&str> = keys.iter().map(String::as_str).collect();
        let kept: Vec<AggregateColumnSpec> = self
            .options
            .agg_value_columns
            .iter()
            .filter(|v| known.contains(v.header_key.as_str()) && !key_set.contains(v.header_key.as_str()))
            .cloned()
            .collect();
        if !kept.is_empty() {
            return kept;
        }
        self.detected_columns
            .iter()
            .filter(|c| c.mostly_numeric && !key_set.contains(c.header_key.as_str()))
            .map(|c| AggregateColumnSpec {
                header_key: c.header_key.clone(),
                title: c.title.clone(),
                func: self.options.agg_default_func,
            })
            .collect()
    }

    fn aggregate_options_rows(&mut self, ui: &mut egui::Ui) {
        if self.detected_columns.is_empty() {
            return;
        }
        let cols = self.detected_columns.clone();
        let mut keys = self.effective_agg_keys();
        let mut keys_changed = false;
        let mut remove_key = None;

        for i in 0..keys.len() {
            let lbl = if i == 0 {
                pick("分组列", "Group By")
            } else {
                pick("再按", "Then By")
            };
            ui_kit::field(ui, lbl, |ui| {
                let current_key = keys[i].clone();
                let current_title = cols
                    .iter()
                    .find(|c| c.header_key == current_key)
                    .map_or(current_key.as_str(), |c| c.title.as_str());
                let mut picked = None;
                let _ = ui_kit::combo_box_custom(
                    ui,
                    ("merge_agg_key", i),
                    current_title,
                    200.0,
                    |ui, close| {
                        for c in &cols {
                            if keys
                                .iter()
                                .enumerate()
                                .any(|(n, k)| n != i && *k == c.header_key)
                            {
                                continue;
                            }
                            if ui_kit::combo_option_row(
                                ui,
                                &c.title,
                                c.header_key == current_key,
                                188.0,
                            )
                            .clicked()
                            {
                                picked = Some(c.header_key.clone());
                                *close = true;
                            }
                        }
                    },
                );
                if let Some(nk) = picked {
                    keys[i] = nk;
                    keys_changed = true;
                }
                if keys.len() > 1 && ui_kit::small_action(ui, pick("移除", "Remove")).clicked() {
                    remove_key = Some(i);
                }
                if i + 1 == keys.len() && keys.len() < merge_tables::MAX_AGG_KEYS {
                    if let Some(spare) = cols.iter().find(|c| !keys.contains(&c.header_key))
                        && ui_kit::small_action(ui, pick("+ 添加分组列", "+ Add Key")).clicked()
                    {
                        keys.push(spare.header_key.clone());
                        keys_changed = true;
                    }
                }
            });
        }
        if let Some(idx) = remove_key {
            keys.remove(idx);
            keys_changed = true;
        }
        if keys_changed {
            self.options
                .agg_value_columns
                .retain(|v| !keys.contains(&v.header_key));
            self.options.agg_key_columns = keys.clone();
        }

        // 默认聚合函数与总计行开关
        ui_kit::field(ui, pick("汇总方式", "Function"), |ui| {
            let prev = self.options.agg_default_func;
            let funcs = [
                (AggregateFunc::Sum, pick("求和", "Sum")),
                (AggregateFunc::Count, pick("计数", "Count")),
                (AggregateFunc::Average, pick("平均值", "Average")),
                (AggregateFunc::Max, pick("最大值", "Max")),
                (AggregateFunc::Min, pick("最小值", "Min")),
            ];
            let _ = ui_kit::combo_box(
                ui,
                "merge_agg_default_func",
                &mut self.options.agg_default_func,
                &funcs,
                110.0,
            );
            if self.options.agg_default_func != prev {
                for spec in &mut self.options.agg_value_columns {
                    spec.func = self.options.agg_default_func;
                }
            }
            ui_kit::checkbox(
                ui,
                &mut self.options.include_grand_total,
                pick("末尾添加总计行", "Add grand total row"),
            );
        });

        // 汇总数值列多选与单列函数设置
        let mut vals = self.effective_agg_values(&keys);
        let mut vals_changed = false;
        ui_kit::field(ui, pick("汇总列", "Values"), |ui| {
            let pal = crate::theme::palette();
            ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("merge_agg_value_cols_scroll")
                    .max_height(88.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        let funcs = [
                            (AggregateFunc::Sum, pick("求和", "Sum")),
                            (AggregateFunc::Count, pick("计数", "Count")),
                            (AggregateFunc::Average, pick("平均值", "Average")),
                            (AggregateFunc::Max, pick("最大值", "Max")),
                            (AggregateFunc::Min, pick("最小值", "Min")),
                        ];
                        for c in &cols {
                            if keys.contains(&c.header_key) {
                                continue;
                            }
                            let existing_idx =
                                vals.iter().position(|v| v.header_key == c.header_key);
                            let checked = existing_idx.is_some();
                            ui.horizontal(|ui| {
                                if ui_kit::check_row(ui, &c.title, checked, true, 220.0).clicked() {
                                    if let Some(pos) = existing_idx {
                                        vals.remove(pos);
                                    } else {
                                        vals.push(AggregateColumnSpec {
                                            header_key: c.header_key.clone(),
                                            title: c.title.clone(),
                                            func: self.options.agg_default_func,
                                        });
                                    }
                                    vals_changed = true;
                                }
                                if let Some(pos) = existing_idx
                                    && let Some(spec) = vals.get_mut(pos)
                                {
                                    let before = spec.func;
                                    let _ = ui_kit::combo_box(
                                        ui,
                                        ("merge_agg_col_fn", &c.header_key),
                                        &mut spec.func,
                                        &funcs,
                                        88.0,
                                    );
                                    if spec.func != before {
                                        vals_changed = true;
                                    }
                                }
                            });
                        }
                    });
            });
        });
        if vals_changed {
            self.options.agg_value_columns = vals;
        }
    }

    fn output_section(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) {
        ui_kit::field(ui, pick("输出到", "Output"), |ui| {
            if let Some(t) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.options.target),
                &[
                    (
                        MergeTarget::CurrentWorkbook,
                        pick("当前工作簿新表", "Current Workbook"),
                    ),
                    (MergeTarget::NewWorkbook, pick("新建工作簿", "New Workbook")),
                ],
            ) {
                self.options.target = t;
                self.error.clear();
            }
        });
        let cur_selected = view
            .book
            .sheets
            .iter()
            .any(|s| !s.hidden && self.selected_current.contains(&s.identity));
        let mut single_pw: Option<&str> = None;
        let mut multi_or_host_pw = false;
        let mut ext_has_pw = false;
        if cur_selected {
            if let Some(enc) = view.book.encryption.as_ref().filter(|e| !e.is_default()) {
                single_pw = Some(enc.password.as_str());
            } else if view.book.host_has_open_password {
                multi_or_host_pw = true;
            }
        }
        for ext in &self.external_files {
            if !ext
                .visible_sheets()
                .any(|s| ext.selected_sheets.contains(&s.identity))
            {
                continue;
            }
            if let Some(enc) = ext.book.encryption.as_ref().filter(|e| !e.is_default()) {
                ext_has_pw = true;
                match single_pw {
                    None => single_pw = Some(enc.password.as_str()),
                    Some(prev) if prev != enc.password => multi_or_host_pw = true,
                    Some(_) => {}
                }
            } else if ext.book.host_has_open_password {
                ext_has_pw = true;
                multi_or_host_pw = true;
            }
        }
        if self.options.target == MergeTarget::NewWorkbook {
            if multi_or_host_pw {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick(
                        "新建工作簿保存前将提示设置打开密码",
                        "You will be prompted to set an open password when saving",
                    ),
                    pick(
                        "合并来源包含受打开密码保护的协作副本或多个不同密码，为避免静默明文落盘，保存新工作簿时会提醒您设置密码或明确选择不加密。",
                        "Sources include a password-protected host workbook or multiple passwords; saving the new workbook will ask whether to encrypt it.",
                    ),
                );
            } else if single_pw.is_some() {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Info,
                    pick(
                        "新建工作簿将继承原打开密码",
                        "New workbook will inherit the open password",
                    ),
                    pick(
                        "合并来源设有打开密码，生成的新工作簿将自动沿用该打开密码，保存时继续加密。",
                        "Because the merged source is password-protected, the new workbook will keep its open password.",
                    ),
                );
            }
        } else if ext_has_pw && !view.book.has_open_password() && !view.book.host_has_open_password
        {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                pick(
                    "加密外部表将写入未加密的当前工作簿",
                    "Encrypted external data will be added to an unencrypted workbook",
                ),
                pick(
                    "当前工作簿未设置打开密码；如需保持加密，请改为输出到「新建工作簿」或为当前工作簿设置打开密码。",
                    "The current workbook has no open password. Output to a New Workbook or set an open password to keep data encrypted.",
                ),
            );
        }
        if self.options.mode != MergeMode::CombineAsSheets {
            let default_name = match self.options.mode {
                MergeMode::AggregateByKey => pick("合并汇总", "Merged Summary"),
                _ => pick("合并总表", "Merged Sheet"),
            };
            ui_kit::field(ui, pick("结果表名", "Sheet Name"), |ui| {
                let _ = ui_kit::text_input_sized(
                    ui,
                    Some(egui::Id::new("merge_output_sheet_name")),
                    &mut self.options.output_sheet_name,
                    default_name,
                    egui::vec2(220.0, 26.0),
                );
            });
        }
    }

    fn preview_section(&self, ui: &mut egui::Ui) {
        let pal = crate::theme::palette();
        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, pick("合并预览", "Preview"));
            if self.planning.as_ref().is_some_and(|(_, j)| j.slow()) {
                ui.spinner();
            }
        });
        let Some(state) = &self.preview else {
            return;
        };
        match &state.result {
            Err(e) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("按当前设置无法合并", "Cannot merge with these settings"),
                    e,
                );
            }
            Ok(p) => {
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let headline = match (self.options.mode, is_en()) {
                        (MergeMode::CombineAsSheets, false) => format!(
                            "共 {} 张源表 → 生成 {} 张独立工作表（合计约 {} 行）",
                            p.source_tables, p.output_sheets, p.estimated_rows
                        ),
                        (MergeMode::CombineAsSheets, true) => format!(
                            "{} source sheets → {} preserved tabs (~{} rows total)",
                            p.source_tables, p.output_sheets, p.estimated_rows
                        ),
                        (MergeMode::AggregateByKey, false) => format!(
                            "共 {} 张源表 → 汇总为 {} 组、{} 列",
                            p.source_tables, p.estimated_rows, p.estimated_cols
                        ),
                        (MergeMode::AggregateByKey, true) => format!(
                            "{} source sheets → {} groups, {} columns",
                            p.source_tables, p.estimated_rows, p.estimated_cols
                        ),
                        (_, false) => format!(
                            "共 {} 张源表 → 预计输出 {} 行、{} 列",
                            p.source_tables, p.estimated_rows, p.estimated_cols
                        ),
                        (_, true) => format!(
                            "{} source sheets → ~{} rows, {} columns",
                            p.source_tables, p.estimated_rows, p.estimated_cols
                        ),
                    };
                    ui.label(egui::RichText::new(headline).size(ui_kit::T_BODY));

                    if !p.columns.is_empty() {
                        let names: Vec<&str> = p.columns.iter().map(|c| c.title.as_str()).collect();
                        let col_line = format!(
                            "{}{}",
                            pick("识别到字段：", "Detected columns: "),
                            names.join(pick("、", ", "))
                        );
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&col_line)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&col_line);
                    }

                    let skipped = skipped_summary(p);
                    if !skipped.is_empty() {
                        ui.label(
                            egui::RichText::new(skipped)
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                    }
                    for w in p.warnings.iter().take(3) {
                        ui.label(
                            egui::RichText::new(w)
                                .size(ui_kit::T_SMALL)
                                .color(pal.warn_fg),
                        );
                    }
                });
            }
        }
    }
}

fn load_other_source(
    source: OtherSource,
    ctl: &SplitControl,
    asker: &crate::file_password::Asker,
) -> Result<LoadedFileItem, String> {
    let (path, book, from_open_tab) = match source {
        OtherSource::Disk(path) => {
            let book = merge_tables::load_external_workbook_with_password(
                &path,
                ctl,
                &|p, wrong| {
                    if ctl.is_cancelled() {
                        return None;
                    }
                    asker.ask(p, wrong)
                },
            )
            .map_err(|e| format!("{}：{e:#}", merge_tables::path_file_name(&path)))?;
            (path, book, false)
        }
        OtherSource::Open { path, book, recalc } => {
            let mut book = other_book::from_open(*book, recalc);
            book.path = Some(path.clone());
            (path, book, true)
        }
    };
    let file_name = merge_tables::path_file_name(&path);
    let file_stem = merge_tables::path_stem(&path);
    Ok(LoadedFileItem {
        path,
        file_name,
        file_stem,
        book: Arc::new(book),
        from_open_tab,
    })
}

fn skipped_summary(p: &MergePreview) -> String {
    let items = [
        (p.skipped_empty_sheets, pick("张空表", " empty sheets")),
        (p.skipped_totals, pick("行合计/表尾", " total/footer rows")),
        (p.skipped_hidden, pick("行隐藏行", " hidden rows")),
        (p.skipped_duplicates, pick("行重复行", " duplicate rows")),
        (p.skipped_blank_keys, pick("行空关键列", " blank-key rows")),
    ];
    let parts: Vec<String> = items
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, lbl)| format!("{n}{lbl}"))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(
            "{}{}",
            pick("已跳过：", "Skipped: "),
            parts.join(pick("、", ", "))
        )
    }
}

fn done_message(opts: &MergeOptions, res: &merge_tables::MergeResult) -> String {
    let dest = match (opts.target, is_en()) {
        (MergeTarget::NewWorkbook, false) => "已在新工作簿中",
        (MergeTarget::NewWorkbook, true) => "Opened new workbook: ",
        (MergeTarget::CurrentWorkbook, false) => "已",
        (MergeTarget::CurrentWorkbook, true) => "",
    };
    match (opts.mode, is_en()) {
        (MergeMode::CombineAsSheets, false) => {
            format!("{dest}合并 {} 张工作表", res.sheets.len())
        }
        (MergeMode::CombineAsSheets, true) => {
            format!("{dest}Combined {} sheets", res.sheets.len())
        }
        (MergeMode::AggregateByKey, false) => format!(
            "{dest}汇总 {} 张源表为 {} 组",
            res.source_tables, res.total_rows
        ),
        (MergeMode::AggregateByKey, true) => format!(
            "{dest}Aggregated {} sheets into {} groups",
            res.source_tables, res.total_rows
        ),
        (_, false) => format!(
            "{dest}合并 {} 张源表，共 {} 行",
            res.source_tables, res.total_rows
        ),
        (_, true) => format!(
            "{dest}Merged {} sheets, {} rows",
            res.source_tables, res.total_rows
        ),
    }
}

#[cfg(test)]
impl MergePanel {
    /// 阻塞直到外部文件加载与后台预览均完成（供测试使用）。
    pub(super) fn settle(&mut self, view: &SplitView<'_>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            self.poll_loading();
            if self.loading.is_none() {
                self.refresh_preview(view);
                if self.planning.is_none() {
                    return;
                }
            }
            assert!(std::time::Instant::now() < deadline, "合并预览超时");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    pub(super) fn wait_exec(&mut self) -> Result<MergeOutput, String> {
        let job = self.exec_job.take().expect("merge exec_job not started");
        job.job.wait()
    }

    pub(super) fn has_exec_job(&self) -> bool {
        self.exec_job.is_some()
    }

    pub(super) fn is_loading_or_planning(&self) -> bool {
        self.loading.is_some() || self.planning.is_some()
    }

    pub(super) fn preview_result(&self) -> Option<Result<&MergePreview, &str>> {
        self.preview.as_ref().map(|p| match &p.result {
            Ok(arc) => Ok(arc.as_ref()),
            Err(e) => Err(e.as_str()),
        })
    }

    pub(super) fn file_warnings(&self) -> &[String] {
        &self.file_warnings
    }

    pub(super) fn external_file_count(&self) -> usize {
        self.external_files.len()
    }

    pub(super) fn set_external_sheet_enabled(
        &mut self,
        file_name: &str,
        sheet_name: &str,
        enabled: bool,
    ) {
        let entry = self
            .external_files
            .iter_mut()
            .find(|f| f.file_name == file_name)
            .expect("external file not found");
        let id = entry
            .book
            .sheets
            .iter()
            .find(|s| s.name == sheet_name)
            .expect("sheet not found in external file")
            .identity;
        if enabled {
            entry.selected_sheets.insert(id);
        } else {
            entry.selected_sheets.remove(&id);
        }
    }

    pub(super) fn preview_runs(&self) -> usize {
        self.preview_runs
    }
}

#[cfg(test)]
#[test]
fn preview_aba_retries_cancelled_merge_once() {
    let _env = crate::test_env::TestEnv::new("qvsplitmerge");
    let _display_guard = _env.chinese_controls();

    use super::split_tests::fill;
    let ctx = eframe::egui::Context::default();
    let mut a = crate::SheetApp::new_with_context(&ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    fill(
        a.wb.sheet_mut(0),
        0,
        &[&["部门", "金额"], &["甲", "10"], &["乙", "20"]],
    );
    let v = a.split_view();
    let mut p = MergePanel::new("test".into(), None, &[a.wb.sheet(0).identity]);
    p.options.mode = MergeMode::CombineAsSheets;
    let key = p.plan_key(&v);
    let req = key.options.clone();
    let snap = p.build_snapshot(&v, &p.current_title);
    let (tx, rx) = std::sync::mpsc::channel();
    let job = SplitJob::spawn(move |ctl| {
        rx.recv_timeout(std::time::Duration::from_secs(8)).unwrap();
        merge_tables::preview_on_snapshot(snap, &req, ctl)
    });
    p.planning = Some((key, job));
    let old = p.options.sheet_name_prefix;
    p.options.sheet_name_prefix = !old;
    p.refresh_preview(&v);
    p.options.sheet_name_prefix = old;
    p.refresh_preview(&v);
    tx.send(()).unwrap();
    p.settle(&v);
    for _ in 0..12 {
        p.refresh_preview(&v);
    }

    assert!(p.preview.as_ref().unwrap().result.is_ok());
    assert!(p.planning.is_none());
    let runs = p.preview_runs();
    for _ in 0..12 {
        p.refresh_preview(&v);
    }
    assert_eq!(p.preview_runs(), runs);
    assert!(p.planning.is_none());
    p.options.sheet_name_prefix = !old;
    p.settle(&v);
    assert!(p.preview.as_ref().unwrap().result.is_ok());
    p.options.sheet_name_prefix = old;
    p.settle(&v);
    assert!(p.preview.as_ref().unwrap().result.is_ok());
}

#[cfg(test)]
#[test]
fn merge_reloads_preserve_empty_intent_and_removed_source_identity() {
    use super::split_tests::fill;
    let env = crate::test_env::TestEnv::new("qvmergeind");
    let _display_guard = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    let item = |draft_only: bool| {
        let mut w = Workbook::new_blank();
        w.sheet_mut(0).name = "Draft".into();
        fill(w.sheet_mut(0), 0, &[&["ID", "Cost"], &["DRAFT", "900"]]);
        if !draft_only {
            w.sheets.push(Sheet::new("Approved"));
            fill(w.sheet_mut(1), 0, &[&["ID", "Cost"], &["APPROVED", "300"]]);
        }
        LoadedFileItem {
            path: env.path("test.xlsx"),
            file_name: "test.xlsx".into(),
            file_stem: "test".into(),
            book: Arc::new(w),
            from_open_tab: false,
        }
    };
    let selected = |p: &MergePanel| {
        p.external_files
            .iter()
            .flat_map(|f| {
                f.visible_sheets()
                    .filter(|s| f.selected_sheets.contains(&s.identity))
                    .map(|s| s.name.clone())
            })
            .collect::<Vec<_>>()
    };
    for mode in [
        "kept",
        "remove",
        "stop",
        "clearfiles",
        "clearselection",
        "missing",
        "readd",
    ] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        assert!(a.net.is_none());
        let v = a.split_view();
        let mut p = MergePanel::new("current".into(), None, &[]);
        p.install_loaded_file(item(false));
        assert_eq!(
            selected(&p),
            ["Draft", "Approved"],
            "first load selects all"
        );
        p.set_external_sheet_enabled("test.xlsx", "Draft", false);
        p.settle(&v);
        let frame = |p: &mut MergePanel, events: Vec<egui::Event>| {
            let mut reload = false;
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1250., 1040.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    if let MergeEvent::ReloadFile(_) = p.show(ctx, &v) {
                        reload = true;
                    }
                },
            );
            (out, reload)
        };
        let click = |p: &mut MergePanel, zh: &str, en: &str| {
            for _ in 0..4 {
                frame(p, vec![]);
            }
            let (out, _) = frame(p, vec![]);
            let choices = out
                .shapes
                .iter()
                .filter_map(|s| {
                    if let egui::Shape::Text(t) = &s.shape {
                        let pos = t.pos + t.galley.size() / 2.;
                        if (t.galley.text() == zh || t.galley.text() == en)
                            && s.clip_rect.contains(pos)
                        {
                            Some(pos)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            let Some(&pos) = choices.last() else {
                return (false, false);
            };
            frame(p, vec![egui::Event::PointerMoved(pos)]);
            let mut reload = false;
            for pressed in [true, false] {
                reload |= frame(
                    p,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                )
                .1;
            }
            (true, reload)
        };
        let clear = if mode == "clearselection" {
            click(&mut p, "清空", "Clear").0
        } else {
            false
        };
        let old = selected(&p);
        let reload = click(&mut p, "重载", "Reload").1;
        let new = item(mode == "missing");
        let generation = p.reload_generation(&new.path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        p.loading = Some(RunningJob::spawn(move |_, _| {
            rx.recv_timeout(std::time::Duration::from_secs(8)).unwrap();
            Ok(LoadBatchOutcome {
                loaded: vec![new],
                warnings: vec![],
                reload_generation: Some(generation),
            })
        }));
        let pressed = if matches!(mode, "remove" | "stop" | "readd") {
            click(&mut p, "移除", "Remove").0
        } else if mode == "clearfiles" {
            click(&mut p, "清空文件", "Clear Files").0
        } else {
            clear
        };
        if mode == "stop" {
            click(&mut p, "停止", "Stop");
        }

        let pending = selected(&p);
        assert!(reload);
        if matches!(mode, "remove" | "stop" | "readd" | "clearfiles") {
            assert!(pressed && pending.is_empty());
            assert!(p.external_files.is_empty(), "removed before late result");
        }
        if mode == "readd" {
            p.install_loaded_file(item(true));
            assert_eq!(selected(&p), ["Draft"]);
        }
        tx.send(()).unwrap();
        p.settle(&v);
        let after = selected(&p);
        let result = if p.start(&v, "current").is_ok() {
            let output = p.wait_exec().unwrap();
            let rows = |s: &Sheet| {
                (0..4)
                    .map(|r| {
                        (0..6)
                            .map(|c| s.value(r, c).display())
                            .filter(|x| !x.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .filter(|r| !r.is_empty())
                    .collect::<Vec<_>>()
            };
            match output {
                MergeOutput::Sheets { sheets, .. } => rows(&sheets[0]),
                MergeOutput::Workbook { book, .. } => rows(book.sheet(0)),
            }
        } else {
            vec![]
        };

        assert!(p.loading.is_none());
        let values = result
            .iter()
            .flatten()
            .map(String::as_str)
            .collect::<Vec<_>>();
        match mode {
            "kept" => {
                assert_eq!(old, ["Approved"]);
                assert_eq!(after, old);
                assert!(values.contains(&"300") && !values.contains(&"900"));
            }
            "readd" => {
                assert_eq!(after, ["Draft"]);
                assert_eq!(
                    p.external_files[0].book.sheets.len(),
                    1,
                    "re-add is a new source"
                );
                assert!(values.contains(&"900") && !values.contains(&"300"));
            }
            "clearselection" | "missing" => {
                if mode == "clearselection" {
                    assert!(clear && old.is_empty());
                } else {
                    assert_eq!(old, ["Approved"]);
                }
                assert_eq!(p.external_files.len(), 1);
                assert!(after.is_empty() && result.is_empty(), "{mode}");
            }
            _ => {
                assert!(
                    p.external_files.is_empty() && after.is_empty() && result.is_empty(),
                    "{mode}"
                );
            }
        }
        assert_eq!(a.undo.depth(), (0, 0));
    }
}

#[cfg(test)]
#[test]
fn merge_preview_and_output_use_the_same_current_sheet_names() {
    let env = crate::test_env::TestEnv::new("preview-retry");
    let _display_guard = env.chinese_controls();

    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        a.workspace.detached_canvas = false;
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a
    };

    use super::split_tests::fill;
    for filter in ["明细", ""] {
        let mut a = mk();
        a.wb.sheets[0].name = "明细A".into();
        a.wb.sheets.push(Sheet::new("明细B"));
        for i in 0..2 {
            fill(a.wb.sheet_mut(i), 0, &[&["编号", "金额"], &["A", "10"]]);
        }
        a.open_data_tool("MergeTables");
        let mut p = a
            .dialogs
            .data
            .wps_data_dialog
            .take()
            .unwrap()
            .merge
            .unwrap();
        p.options.sheet_name_filter = filter.into();
        p.settle(&a.split_view());
        let before = p.preview_runs();
        let renamed = sheetcore::sheet_ops::rename_sheet(&mut a.wb, 1, "底稿");
        a.doc_gen = a.doc_gen.wrapping_add(1);
        a.sync_coord_epoch_side_effects();
        if !filter.is_empty() {
            assert!(
                p.blocker(&a.split_view()).is_err(),
                "stale filtered merge cannot be submitted"
            );
        }
        p.settle(&a.split_view());
        let prev = p.blocker(&a.split_view()).unwrap();
        p.start(&a.split_view(), "current").unwrap();
        let MergeOutput::Sheets {
            sheets, summary, ..
        } = p.wait_exec().unwrap()
        else {
            panic!()
        };

        assert!(renamed);
        let n = if filter.is_empty() { 2 } else { 1 };
        assert_eq!(prev.source_tables as usize, n);
        assert_eq!(prev.estimated_rows as usize, n);
        assert_eq!(sheets[0].used_bounds().unwrap().2 as usize, n, "{summary}");
        if !filter.is_empty() {
            assert!(p.preview_runs() > before);
        }
        let stable = p.preview_runs();
        p.settle(&a.split_view());
        assert_eq!(p.preview_runs(), stable);
    }
}

// Append to wps_data_tools/merge.rs. Use its private LoadedFileItem and existing
// panel workers. No production visibility change and no external workbook needed.
#[cfg(test)]
mod native_outputs {
    use super::super::{
        PayslipOutput, PayslipPanel, PayslipTarget, SplitOutput, SplitPanel, SplitTarget,
    };
    use super::{Arc, LoadedFileItem, MergeMode, MergePanel};
    use crate::{
        data_reorder::vm05::{self, Seed},
        test_env::TestEnv,
    };
    use sheetcore::{Value, Workbook, xlsx};

    fn merge_case(mode: MergeMode, dedup: bool, same: bool) {
        let env = TestEnv::new("vm05-merge");
        env.sc("SC_AUTO_SHARE", "0");
        let src = env.path("source.xlsx");
        let dst = env.path("dest.xlsx");
        let original = vm05::source(&src, if same { Seed::Repeat } else { Seed::Merge });
        let limit = if same && dedup { 2u32 } else { 3 };
        let content = std::fs::read(&src).unwrap();
        let (_, mut a) = vm05::app(&dst, Seed::Existing);
        let mut p = MergePanel::new("current".into(), None, &[]);
        p.options.mode = mode;
        p.options.include_source_cols = false;
        p.options.deduplicate_rows = dedup;
        p.install_loaded_file(LoadedFileItem {
            path: src.clone(),
            file_name: "source.xlsx".into(),
            file_stem: "source".into(),
            book: Arc::new(original),
            from_open_tab: false,
        });
        p.settle(&a.split_view());
        let projected = p.preview_result().unwrap().unwrap();
        assert_eq!(projected.estimated_rows, limit as usize);
        assert_eq!(projected.skipped_duplicates, usize::from(same && dedup));
        a.start_merge(&mut p).unwrap();
        a.commit_merge(a.doc_uid, p.wait_exec().unwrap()).unwrap();
        let check = |w: &Workbook| {
            assert_eq!(w.sheets.len(), 2);
            assert_eq!(w.sheet(1).used_bounds().unwrap().2, limit, "dedup={dedup}");
            assert_eq!(w.sheet(1).rich_vm.len(), limit as usize);
            for r in 1..=limit {
                assert_eq!(w.sheet(1).value(r, 1), Value::text("A"));
            }
        };
        check(&a.wb);
        xlsx::save_atomic_with_receipt(&dst, &a.wb)
            .unwrap()
            .adopt_document(&mut a.wb, &dst, true);
        let disk = xlsx::load(&dst).unwrap();
        check(&disk);
        let media = |path: &std::path::Path| {
            sheetcore::fixups::parts(path)
                .into_iter()
                .filter(|n| n.starts_with("xl/media/"))
                .count()
        };
        assert_eq!(media(&dst), 3 + limit as usize);
        env.retain_xlsx(&format!("vm-merge-{mode:?}-{dedup}-{same}-initial"), &dst);
        for r in 1..=3 {
            assert_eq!(
                vm05::rgb(&dst, &disk, 0, r, 0),
                [32 * r as u8; 3],
                "overwrote destination image"
            );
        }
        for r in 1..=limit {
            assert_eq!(
                vm05::rgb(&dst, &disk, 1, r, 0),
                vm05::rgb_for(r as usize - 1),
                "aliased vm"
            );
        }
        assert!(a.apply_undo(false));
        assert_eq!(a.wb.sheets.len(), 1);
        assert!(a.apply_undo(true));
        check(&a.wb);
        let redo = env.path("redo.xlsx");
        xlsx::save_atomic(&redo, &a.wb).unwrap();
        env.retain_xlsx(&format!("vm-merge-{mode:?}-{dedup}-{same}-redo"), &redo);
        let again = xlsx::load(&redo).unwrap();
        assert_eq!(
            media(&redo),
            3 + limit as usize,
            "a second save duplicated the media"
        );
        for i in 0..=1 {
            assert_eq!(disk.sheet(i).rich_vm, again.sheet(i).rich_vm);
        }
        for r in 1..=limit {
            assert_eq!(
                vm05::rgb(&redo, &again, 1, r, 0),
                vm05::rgb_for(r as usize - 1)
            );
        }
        assert_eq!(std::fs::read(&src).unwrap(), content);
    }

    #[cfg(test)]
    fn transfer_merged_photo(cut: bool) {
        use sheetcore::CellRef;
        let env = TestEnv::new("vm05-cross-after-merge");
        env.sc("SC_AUTO_SHARE", "0");
        let src = env.path("photo-source.xlsx");
        let input = Arc::new(vm05::source(&src, Seed::Merge));
        let original = std::fs::read(&src).unwrap();
        // D2 is empty, A2 already shows an equal error with a different photograph.
        for col in [3, 0] {
            let dst = env.path(&format!("cross-{cut}-{col}.xlsx"));
            let (ctx, mut a) = vm05::app(&dst, Seed::Existing);
            let mut p = MergePanel::new("current".into(), None, &[]);
            p.options.mode = MergeMode::ByHeaderName;
            p.options.include_source_cols = false;
            p.options.deduplicate_rows = false;
            p.install_loaded_file(LoadedFileItem {
                path: src.clone(),
                file_name: "photo-source.xlsx".into(),
                file_stem: "photo-source".into(),
                book: Arc::clone(&input),
                from_open_tab: false,
            });
            p.settle(&a.split_view());
            assert_eq!(p.preview_result().unwrap().unwrap().estimated_rows, 3);
            a.start_merge(&mut p).unwrap();
            a.commit_merge(a.doc_uid, p.wait_exec().unwrap()).unwrap();
            assert_eq!(a.wb.sheets.len(), 2);
            assert_eq!(a.wb.sheet(1).rich_vm.len(), 3);
            assert_eq!(a.wb.sheet(0).rich_vm.len(), 3);
            assert_eq!(a.wb.sheet(1).value(1, 1), Value::text("A"));
            let mark = a.undo.depth().0;
            assert!(a.switch_sheet_view(1));
            a.sel = (1, 0);
            a.sel_end = (1, 1);
            a.clip_copy(cut, &ctx);
            let stamp = a.clipboard.clip_stamp.clone();
            assert!(a.switch_sheet_view(0));
            a.sel = (1, col);
            a.sel_end = a.sel;
            a.clip_paste(false, stamp);
            assert_eq!(
                a.undo.depth(),
                (mark + 1, 0),
                "cut={cut}, col={col}: {}",
                a.status
            );

            for step in 0..3 {
                if step != 0 {
                    assert!(a.apply_undo(step == 2), "step={step}: {}", a.status);
                }
                let moved = step != 1;
                let cleared = moved && cut;
                let inspect = |w: &Workbook| {
                    assert_eq!(w.sheets.len(), 2);
                    let from = w.sheet(1);
                    let to = w.sheet(0);
                    assert_eq!(from.rich_vm.contains_key(&CellRef::new(1, 0)), !cleared);
                    assert_eq!(from.value(1, 0).is_empty(), cleared);
                    assert_eq!(
                        from.value(1, 1),
                        if cleared {
                            Value::Empty
                        } else {
                            Value::text("A")
                        }
                    );
                    let filled = moved || col == 0;
                    assert_eq!(to.rich_vm.contains_key(&CellRef::new(1, col)), filled);
                    assert_eq!(to.value(1, col).is_empty(), !filled);
                    assert_eq!(
                        to.value(1, col + 1),
                        if filled {
                            Value::text("A")
                        } else {
                            Value::Empty
                        }
                    );
                };
                inspect(&a.wb);
                xlsx::save_atomic_with_receipt(&dst, &a.wb)
                    .unwrap_or_else(|e| panic!("cut={cut}, col={col}, step={step}: {e:#}"))
                    .adopt_document(&mut a.wb, &dst, true);
                inspect(&a.wb);
                let disk = xlsx::load(&dst).unwrap();
                inspect(&disk);
                if moved {
                    assert_eq!(vm05::rgb(&dst, &disk, 0, 1, col), vm05::rgb_for(0));
                }
                if !cleared {
                    assert_eq!(vm05::rgb(&dst, &disk, 1, 1, 0), vm05::rgb_for(0));
                }
                if col != 0 || !moved {
                    assert_eq!(vm05::rgb(&dst, &disk, 0, 1, 0), [32; 3]);
                }
                for row in 2..=3 {
                    assert_eq!(vm05::rgb(&dst, &disk, 0, row, 0), [32 * row as u8; 3]);
                    assert_eq!(
                        vm05::rgb(&dst, &disk, 1, row, 0),
                        vm05::rgb_for(row as usize - 1)
                    );
                }
                env.retain_xlsx(&format!("vm-cross-{cut}-{col}-{step}"), &dst);
            }
        }
        assert_eq!(std::fs::read(src).unwrap(), original);
    }

    #[test]
    fn adopted_merge_keeps_local_handles_off_the_wire_until_reopen() {
        use sheetcore::{
            CellRef,
            cell_shift_patch::{CellShiftOverlay, CellShiftPatch},
            structural::CellShift,
        };
        let env = TestEnv::new("vm05-merge-open-room");
        env.sc("SC_AUTO_SHARE", "0");
        let src = env.path("photo-source.xlsx");
        let input = Arc::new(vm05::source(&src, Seed::Merge));
        let dst = env.path("photo-output.xlsx");
        let (_, mut a) = vm05::app(&dst, Seed::Existing);
        let mut p = MergePanel::new("current".into(), None, &[]);
        p.options.mode = MergeMode::ByHeaderName;
        p.options.include_source_cols = false;
        p.options.deduplicate_rows = false;
        p.install_loaded_file(LoadedFileItem {
            path: src.clone(),
            file_name: "photo-source.xlsx".into(),
            file_stem: "photo-source".into(),
            book: Arc::clone(&input),
            from_open_tab: false,
        });
        p.settle(&a.split_view());
        assert_eq!(p.preview_result().unwrap().unwrap().estimated_rows, 3);
        a.start_merge(&mut p).unwrap();
        a.commit_merge(a.doc_uid, p.wait_exec().unwrap()).unwrap();
        assert_eq!(a.wb.sheets.len(), 2);
        assert_eq!(a.wb.sheet(1).rich_vm.len(), 3);
        assert_eq!(a.wb.sheet(0).rich_vm.len(), 3);
        assert_eq!(a.wb.sheet(1).value(1, 1), Value::text("A"));
        let pos = CellRef::new(1, 0);
        let handle = a.wb.sheet(1).rich_vm[&pos];
        assert!(handle >= 1 << 31);
        xlsx::save_atomic_with_receipt(&dst, &a.wb)
            .unwrap()
            .adopt_document(&mut a.wb, &dst, true);
        let disk = xlsx::load(&dst).unwrap();
        assert!(disk.shared_disk_digest_for_current_path().is_some());
        assert_eq!(a.wb.sheet(1).rich_vm[&pos], handle);
        assert!((1..0x8000_0000u32).contains(&disk.sheet(1).rich_vm[&pos]));
        assert_eq!(vm05::rgb(&dst, &disk, 1, 1, 0), vm05::rgb_for(0));
        assert_eq!(vm05::rgb(&dst, &disk, 0, 1, 0), [32; 3]);
        let high = CellShiftOverlay::capture(&a.wb);
        let low = CellShiftOverlay::capture(&disk);
        assert!(low.wire_valid() && low.allows_native_intro(&disk, Some(&disk.sheets)));
        assert!(!high.wire_valid());
        assert!(!high.allows_native_intro(&disk, Some(&a.wb.sheets)));
        assert!(!low.allows_native_intro(&a.wb, Some(&disk.sheets)));
        let mut peer = disk.clone();
        let old = peer.sheet(1).rich_vm.clone();
        assert!(!high.apply_to(&mut peer));
        assert_eq!(peer.sheet(1).rich_vm, old);
        assert!(!CellShiftOverlay::native_room_ready(&a.wb));
        assert!(CellShiftOverlay::native_room_ready(&disk));
        let op = || CellShift::new((1, 0, 1, 0), sheetcore::cells::Shift::Vertical, true);
        assert!(CellShiftPatch::prepare(&a.wb, 1, op()).is_none());
        assert!(CellShiftPatch::prepare(&disk, 1, op()).unwrap().wire_valid());

        // The exact same edit is legal offline. Use real history, not a portable patch.
        assert!(a.switch_sheet_view(1));
        a.sel = (1, 0);
        a.sel_end = a.sel;
        let depth = a.undo.depth().0;
        a.shift_cells(true, false);
        assert_eq!(a.undo.depth(), (depth + 1, 0), "{}", a.status);
        assert_eq!(a.wb.sheet(1).rich_vm[&CellRef::new(2, 0)], handle);
        assert!(a.apply_undo(false), "{}", a.status);
        assert_eq!(a.wb.sheet(1).rich_vm[&pos], handle);
        xlsx::save_atomic_with_receipt(&dst, &a.wb)
            .unwrap()
            .adopt_document(&mut a.wb, &dst, true);
        let again = xlsx::load(&dst).unwrap();
        for row in 1..=3 {
            assert_eq!(vm05::rgb(&dst, &again, 1, row, 0), vm05::rgb_for(row as usize - 1));
            assert_eq!(vm05::rgb(&dst, &again, 0, row, 0), [32 * row as u8; 3]);
        }
    }

    #[test]
    fn merge_cannot_silently_bind_an_old_gap_to_another_persons_picture() {
        use sheetcore::{CellRef, fixups};
        let env = TestEnv::new("vm05-reuse-gap");
        env.sc("SC_AUTO_SHARE", "0");
        let src = env.path("photo-source.xlsx");
        let input = Arc::new(vm05::source(&src, Seed::Merge));
        let meta = "xl/metadata.xml";
        let values = "xl/richData/rdrichvalue.xml";
        let album = "xl/richData/richValueRel.xml";
        let rels = "xl/richData/_rels/richValueRel.xml.rels";
        let read = |p: &std::path::Path, file| {
            String::from_utf8(xlsx::read_part(p, file).unwrap()).unwrap()
        };
        // Three distinct photos append [3, 6) at each zero-based level.
        // 5 would become the last new entry, 6 must stay an unrelated gap.
        let image = r#"<rv s="0"><v>0</v>"#;
        for (label, part, from, to, refused) in [
            ("slot", values, image, r#"<rv s="0"><v>3</v>"#, true),
            ("last", values, image, r#"<rv s="0"><v>5</v>"#, true),
            ("rv", meta, r#"rvb i="0""#, r#"rvb i="3""#, true),
            ("future", meta, r#"rc t="1" v="0""#, r#"rc t="1" v="3""#, true),
            ("beyond", values, image, r#"<rv s="0"><v>6</v>"#, false),
            ("unbound", album, r#"r:id="rId1""#, r#"r:id="rId4""#, false),
        ] {
            let dst = env.path(&format!("before-{label}.xlsx"));
            let (_, mut a) = vm05::app(&dst, Seed::Existing);
            let original = read(&dst, part);
            assert_eq!(original.matches(from).count(), 1, "{label}");
            let changed = original.replacen(from, to, 1);
            fixups::write_parts(&dst, &[(part.to_owned(), changed.into_bytes())]).unwrap();
            a.wb = xlsx::load(&dst).unwrap();
            assert!(a.wb.shared_disk_digest_for_current_path().is_some());
            let bytes = std::fs::read(&dst).unwrap();
            assert_eq!(a.wb.sheet(0).rich_vm[&CellRef::new(1, 0)], 1);
            let mut p = MergePanel::new("current".into(), None, &[]);
            p.options.mode = MergeMode::ByHeaderName;
            p.options.include_source_cols = false;
            p.options.deduplicate_rows = false;
            p.install_loaded_file(LoadedFileItem {
                path: src.clone(),
                file_name: "photo-source.xlsx".into(),
                file_stem: "photo-source".into(),
                book: Arc::clone(&input),
                from_open_tab: false,
            });
            p.settle(&a.split_view());
            assert_eq!(p.preview_result().unwrap().unwrap().estimated_rows, 3);
            a.start_merge(&mut p).unwrap();
            a.commit_merge(a.doc_uid, p.wait_exec().unwrap()).unwrap();
            assert_eq!(a.wb.sheets.len(), 2);
            assert_eq!(a.wb.sheet(1).rich_vm.len(), 3);
            assert_eq!(a.wb.sheet(0).rich_vm.len(), 3);
            assert_eq!(a.wb.sheet(1).value(1, 1), Value::text("A"));
            let depth = a.undo.depth();
            let result = xlsx::save_atomic_with_receipt(&dst, &a.wb);
            if refused {
                if result.is_ok() {
                    let disk = xlsx::load(&dst).unwrap();
                    panic!("{label}: old A2 now displays {:?}", vm05::rgb(&dst, &disk, 0, 1, 0));
                }
                let message = format!("{:#}", result.err().unwrap());
                assert!(message.contains("已有富值引用"), "{label}: {message}");
                assert_eq!(std::fs::read(&dst).unwrap(), bytes);
                assert!(a.wb.dirty);
                assert_eq!(a.undo.depth(), depth);
                assert_eq!(a.wb.sheet(1).rich_vm.len(), 3);
            } else {
                result.unwrap().adopt_document(&mut a.wb, &dst, true);
                let disk = xlsx::load(&dst).unwrap();
                assert!(read(&dst, part).contains(to));
                if label == "unbound" {
                    assert!(!read(&dst, rels).contains(r#"Id="rId4""#));
                }
                assert_eq!(disk.sheet(0).rich_vm[&CellRef::new(1, 0)], 1);
                assert_eq!(vm05::rgb(&dst, &disk, 0, 2, 0), [64; 3]);
                for row in 1..=3 {
                    assert_eq!(vm05::rgb(&dst, &disk, 1, row, 0), vm05::rgb_for(row as usize - 1));
                }
            }
        }
    }

    #[test]
    fn copied_merged_photo_crosses_sheets_and_reopens_after_each_history_step() {
        transfer_merged_photo(false);
    }

    #[test]
    fn cut_merged_photo_crosses_sheets_and_reopens_after_each_history_step() {
        transfer_merged_photo(true);
    }

    #[test]
    fn merge_by_name_keeps_photos_despite_duplicate_placeholders() {
        for dedup in [true, false] {
            merge_case(MergeMode::ByHeaderName, dedup, false);
        }
    }
    #[test]
    fn merge_by_position_allocates_images_in_the_destination_catalog() {
        for dedup in [false, true] {
            merge_case(MergeMode::ByColumnPosition, dedup, false);
        }
    }

    #[test]
    fn merge_native_duplicate_still_collapses_the_identical_record_only() {
        merge_case(MergeMode::ByHeaderName, true, true);
    }

    fn staff_output(pay: bool) {
        let env = TestEnv::new("vm05-staff");
        env.sc("SC_AUTO_SHARE", "0");
        let src = env.path("people.xlsx");
        let (_, a) = vm05::app(&src, Seed::Staff);
        let content = std::fs::read(&src).unwrap();
        let id = a.wb.sheet(0).identity;
        let book = if pay {
            let mut p = PayslipPanel::new(id, (0, 0), None);
            p.target = PayslipTarget::NewWorkbook;
            p.settle(&a.split_view());
            p.start(&a.split_view()).unwrap();
            let PayslipOutput::Workbook { book, .. } = p.job.take().unwrap().wait().unwrap() else {
                panic!("expected payroll workbook")
            };
            book
        } else {
            let mut p = SplitPanel::new(id, (0, 0), None);
            p.target = SplitTarget::Workbook;
            p.settle(&a.split_view());
            p.start(&a.split_view()).unwrap();
            let SplitOutput::Workbook { book, .. } = p.job.take().unwrap().wait().unwrap() else {
                panic!("expected split workbook")
            };
            book
        };
        let out = env.path("out.xlsx");
        xlsx::save_atomic(&out, &book).unwrap();
        let disk = xlsx::load(&out).unwrap();
        assert_eq!(disk.sheets.len(), if pay { 1 } else { 3 });
        env.retain_xlsx(&format!("vm-staff-{pay}"), &out);
        let mut seen = [0u32; 3];
        for (si, sh) in disk.sheets.iter().enumerate() {
            let count = if pay { 3 } else { 1 };
            let end = sh.used_bounds().unwrap().2;
            assert!(end < 32);
            let mut rows = 0;
            for r in 0..=end {
                let Some(i) = ["A", "B", "C"]
                    .iter()
                    .position(|n| sh.value(r, 0) == Value::text(*n))
                else {
                    continue;
                };
                seen[i] += 1;
                rows += 1;
                assert_eq!(sh.value(r, 2), Value::Number((i + 1) as f64));
                assert_eq!(vm05::rgb(&out, &disk, si, r, 1), vm05::rgb_for(i));
            }
            assert_eq!(rows, count);
            assert_eq!(book.sheet(si).rich_vm.len(), count);
            assert_eq!(sh.rich_vm.len(), count);
        }
        assert_eq!(seen, [1, 1, 1]);
        assert_eq!(std::fs::read(&src).unwrap(), content);
    }
    #[test]
    fn split_projects_each_persons_native_image_to_their_own_sheet() {
        staff_output(false);
    }
    #[test]
    fn payslips_keep_native_images_aligned_with_names_and_amounts() {
        staff_output(true);
    }


    #[test]
    fn merge_preview_and_result_compare_bytes_across_workbooks_not_local_ids() {
        use sheetcore::{merge_tables::*, sheet_split::SplitControl};
        let env = TestEnv::new("vm05-bytes");
        let ctl = SplitControl::default();
        let mut books = Vec::new();
        for (i, kind) in [Seed::Merge, Seed::Existing, Seed::Merge]
            .into_iter()
            .enumerate()
        {
            let p = env.path(&format!("input-{i}.xlsx"));
            drop(vm05::source(&p, kind));
            books.push(load_external_workbook(&p, &ctl).unwrap());
        }
        let sources: Vec<_> = books
            .iter()
            .enumerate()
            .map(|(i, book)| MergeSource {
                book_label: format!("book{i}"),
                book_stem: format!("book{i}"),
                book,
                sheet_index: 0,
                is_current_book: false,
            })
            .collect();
        for mode in [MergeMode::ByHeaderName, MergeMode::ByColumnPosition] {
            let opts = MergeOptions {
                mode,
                header_mode: HeaderMode::ManualRow(1),
                target: MergeTarget::NewWorkbook,
                deduplicate_rows: true,
                include_source_cols: false,
                ..Default::default()
            };
            let epoch = books[0].date_system;
            let preview = preview_sources(&sources, epoch, &opts, &ctl).unwrap();
            assert_eq!((preview.estimated_rows, preview.skipped_duplicates), (6, 3));
            let result = execute_sources(&sources, epoch, &opts, &ctl).unwrap();
            assert_eq!((result.total_rows, result.skipped_duplicates), (6, 3));
            let w = build_detached_workbook(result, epoch, "merged".into());
            let path = env.path(&format!("{mode:?}.xlsx"));
            xlsx::save_atomic(&path, &w).unwrap();
            let back = xlsx::load(&path).unwrap();
            assert_eq!(back.sheet(0).rich_vm.len(), 6);
            env.retain_xlsx(&format!("vm-merge-many-{mode:?}"), &path);
            for i in 0..3 {
                assert_eq!(
                    vm05::rgb(&path, &back, 0, 1 + i, 0),
                    vm05::rgb_for(i as usize)
                );
                assert_eq!(
                    vm05::rgb(&path, &back, 0, 4 + i, 0),
                    [(1 + i) as u8 * 32; 3]
                );
            }
        }
    }

    #[test]
    fn merge_dedup_same_bytes_different_media_ids_collapses_only_equal_records() {
        use sheetcore::{fixups, merge_tables::*, sheet_split::SplitControl};
        let env = TestEnv::new("vm05-equal-media");
        let ctl = SplitControl::default();
        let p = env.path("repeat.xlsx");
        drop(vm05::source(&p, Seed::Merge));
        let red = xlsx::read_part(&p, "xl/media/image1.png").unwrap();
        fixups::write_parts(&p, &[("xl/media/image3.png".into(), red)]).unwrap();
        let book = load_external_workbook(&p, &ctl).unwrap();
        assert_ne!(
            book.sheet(0).rich_vm.get(&sheetcore::CellRef::new(1, 0)),
            book.sheet(0).rich_vm.get(&sheetcore::CellRef::new(3, 0))
        );
        let sources = [MergeSource {
            book_label: "row".into(),
            book_stem: "row".into(),
            book: &book,
            sheet_index: 0,
            is_current_book: false,
        }];
        for mode in [MergeMode::ByColumnPosition, MergeMode::ByHeaderName] {
            let opts = MergeOptions {
                mode,
                header_mode: HeaderMode::ManualRow(1),
                deduplicate_rows: true,
                include_source_cols: false,
                ..Default::default()
            };
            let preview = preview_sources(&sources, book.date_system, &opts, &ctl).unwrap();
            let result = execute_sources(&sources, book.date_system, &opts, &ctl).unwrap();
            assert_eq!((preview.estimated_rows, preview.skipped_duplicates), (2, 1));
            assert_eq!((result.total_rows, result.skipped_duplicates), (2, 1));
        }
    }

    #[test]
    fn merge_refuses_raw_slots_when_the_source_package_is_missing() {
        use sheetcore::{merge_tables::*, sheet_split::SplitControl};
        let env = TestEnv::new("vm05-detached");
        let ctl = SplitControl::default();
        let p = env.path("input.xlsx");
        let original = vm05::source(&p, Seed::Merge);
        let orig = std::fs::read(&p).unwrap();
        let mut w = Workbook::new_blank();
        w.sheets = original.sheets;
        // 有同名磁盘文件和 vm，但这个工作簿缺少经核验的原件。
        w.path = Some(p.clone());
        let source = [MergeSource {
            book_label: "row".into(),
            book_stem: "row".into(),
            book: &w,
            sheet_index: 0,
            is_current_book: false,
        }];
        for mode in [MergeMode::ByColumnPosition, MergeMode::ByHeaderName] {
            let mut opts = MergeOptions {
                mode,
                header_mode: HeaderMode::ManualRow(1),
                deduplicate_rows: true,
                include_source_cols: false,
                ..Default::default()
            };
            assert!(preview_sources(&source, w.date_system, &opts, &ctl).is_err());
            for dedup in [false, true] {
                opts.deduplicate_rows = dedup;
                let e = execute_sources(&source, w.date_system, &opts, &ctl)
                    .err()
                    .expect("no unverified export");
                assert!(format!("{e:#}").contains("图片"), "{e:#}");
            }
        }
        assert_eq!(std::fs::read(&p).unwrap(), orig);
    }

    #[test]
    fn per_person_and_split_files_contain_only_the_selected_native_photo() {
        let env = TestEnv::new("vm05-staff-files");
        env.sc("SC_AUTO_SHARE", "0");
        let src = env.path("people.xlsx");
        let (_, a) = vm05::app(&src, Seed::Staff);
        let original = std::fs::read(&src).unwrap();
        let id = a.wb.sheet(0).identity;
        for person in [true, false] {
            let folder = env.path(if person { "pay" } else { "split" });
            std::fs::create_dir_all(&folder).unwrap();
            let folder = if person {
                let mut p = PayslipPanel::new(id, (0, 0), Some(folder));
                p.target = PayslipTarget::PerPersonFiles;
                p.settle(&a.split_view());
                p.start(&a.split_view()).unwrap();
                let PayslipOutput::Files { count, folder } = p.job.take().unwrap().wait().unwrap()
                else {
                    panic!("expected files")
                };
                assert_eq!(count, 3);
                folder
            } else {
                let mut p = SplitPanel::new(id, (0, 0), Some(folder));
                p.target = SplitTarget::Files;
                p.settle(&a.split_view());
                p.start(&a.split_view()).unwrap();
                let SplitOutput::Files { count, folder } = p.job.take().unwrap().wait().unwrap()
                else {
                    panic!("expected files")
                };
                assert_eq!(count, 3);
                folder
            };
            let mut seen = [0usize; 3];
            for item in std::fs::read_dir(folder).unwrap() {
                let path = item.unwrap().path();
                if path.extension().and_then(|s| s.to_str()) != Some("xlsx") {
                    continue;
                }
                let back = xlsx::load(&path).unwrap();
                assert_eq!(back.sheets.len(), 1);
                assert_eq!(
                    sheetcore::fixups::parts(&path)
                        .into_iter()
                        .filter(|p| p.starts_with("xl/media/") && !p.ends_with('/'))
                        .count(),
                    1
                );
                let sh = back.sheet(0);
                assert_eq!(sh.rich_vm.len(), 1);
                let pos = sh.rich_vm.keys().next().unwrap();
                assert_eq!(pos.col, 1);
                let i = ["A", "B", "C"]
                    .iter()
                    .position(|name| sh.value(pos.row, 0) == Value::text(*name))
                    .unwrap();
                seen[i] += 1;
                assert_eq!(sh.value(pos.row, 2), Value::Number((i + 1) as f64));
                assert_eq!(vm05::rgb(&path, &back, 0, pos.row, 1), vm05::rgb_for(i));
            }
            assert_eq!(seen, [1, 1, 1]);
        }
        assert_eq!(std::fs::read(&src).unwrap(), original);
    }

    #[test]
    fn projected_native_slots_coexist_with_modern_errors_and_survive_a_late_edit() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::{
            Cell, CellRef, formula::ErrKind, merge_tables::*, sheet_split::SplitControl,
        };
        let env = TestEnv::new("vm05-modern");
        let input = env.path("source.xlsx");
        let out = env.path("merged.xlsx");
        let source = vm05::source(&input, Seed::Merge);
        let src = [MergeSource {
            book_label: "src".into(),
            book_stem: "src".into(),
            book: &source,
            sheet_index: 0,
            is_current_book: false,
        }];
        let opts = MergeOptions {
            target: MergeTarget::NewWorkbook,
            mode: MergeMode::ByHeaderName,
            header_mode: HeaderMode::ManualRow(1),
            include_source_cols: false,
            ..Default::default()
        };
        let merged =
            execute_sources(&src, source.date_system, &opts, &SplitControl::default()).unwrap();
        let mut book = build_detached_workbook(merged, source.date_system, "images".into());
        book.fixture_sheet_mut(0).set(
            0,
            3,
            Cell {
                formula: None,
                value: Value::Error(ErrKind::Calc),
            },
        );
        let receipt = xlsx::save_atomic_with_receipt(&out, &book).unwrap();
        let first = xlsx::load(&out).unwrap();
        let check = |db: &Workbook, active: &[u32]| {
            let sh = db.sheet(0);
            assert_eq!(sh.value(0, 3), Value::Error(ErrKind::Calc));
            let err = sh.rich_vm[&CellRef::new(0, 3)];
            assert_eq!(sh.rich_vm.len(), active.len() + 1);
            for &r in active {
                assert_ne!(sh.rich_vm[&CellRef::new(r, 0)], err);
                assert_eq!(vm05::rgb(&out, db, 0, r, 0), vm05::rgb_for(r as usize - 1));
            }
        };
        check(&first, &[1, 2, 3]);
        book.fixture_sheet_mut(0).set(
            2,
            0,
            Cell {
                formula: None,
                value: Value::Number(99.),
            },
        );
        receipt.adopt_document(&mut book, &out, false);
        assert!(!book.sheet(0).rich_vm.contains_key(&CellRef::new(2, 0)));
        assert!(book.dirty);
        xlsx::save_atomic_with_receipt(&out, &book)
            .unwrap()
            .adopt_document(&mut book, &out, true);
        let second = xlsx::load(&out).unwrap();
        check(&second, &[1, 3]);
        assert_eq!(second.sheet(0).value(2, 0), Value::Number(99.));
        assert!(!second.sheet(0).rich_vm.contains_key(&CellRef::new(2, 0)));
        assert_eq!(
            sheetcore::fixups::parts(&out)
                .into_iter()
                .filter(|n| n.starts_with("xl/media/"))
                .count(),
            3
        );
    }

}

// A formula referencing omitted Detail cannot start reading the destination's Detail.
#[cfg(test)]
#[test]
fn combining_only_report_never_uses_the_receivers_detail_in_dynamic_ranges() {
    use crate::test_env::{FixtureSheets, TestEnv};
    use sheetcore::{Cell,Value,formula::recalc_all_force,xlsx};
    let env = TestEnv::new("m3-merge-dynamic");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = crate::SheetApp::new_with_context(&ctx,None);
    a.workspace.detached_canvas = false;
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    let mut original = Workbook::new_blank();
    let num = |n| Cell { value: Value::Number(n), formula: None };
    let expr = |s:&str| Cell { value: Value::Empty, formula: Some(s.into()) };
    let detail = |w:&mut Workbook, n:f64| {
        let sh = w.fixture_sheet_mut(0);
        sh.name = "Detail".into();
        sh.set(0,0,num(n));
        sh.set(1,0,num(2.*n));
        sh.set(0,1,expr(&format!("=SEQUENCE(2,1,{n},{n})")));
        recalc_all_force(w);
    };
    detail(&mut original,1.);
    detail(&mut a.wb,10.);
    let mut report = Sheet::new("Report");
    for (r,formula) in [
        "=SUM(Detail!A1:A2)",
        "=SUM(Detail!A1:INDEX(Detail!A1:A2,2))",
        "=INDIRECT(\"Detail!A1\")",
        "=SUM(Detail!B1#)",
        "=1+2",
    ].iter().enumerate() {
        report.set(r as u32,0,expr(formula));
    }
    original.sheets.push(report);
    recalc_all_force(&mut original);
    let src = env.path("source.xlsx");
    xlsx::save_atomic(&src,&original).unwrap();
    let mut incoming = xlsx::load(&src).unwrap();
    recalc_all_force(&mut incoming);
    let amounts = |w:&Workbook| [0,1,2,3,4].map(|r|w.sheet(1).value(r,0));
    let expected = [3.,3.,1.,3.,3.].map(Value::Number);
    assert_eq!(amounts(&incoming),expected);
    let mut panel = MergePanel::new("current".into(),None,&[]);
    panel.options.mode = MergeMode::CombineAsSheets;
    panel.options.target = MergeTarget::CurrentWorkbook;
    panel.options.sheet_name_prefix = false;
    panel.install_loaded_file(LoadedFileItem {
        path:src, file_name:"source.xlsx".into(), file_stem:"source".into(),
        book:Arc::new(incoming), from_open_tab:false,
    });
    panel.set_external_sheet_enabled("source.xlsx","Detail",false);
    panel.settle(&a.split_view());
    let before = a.undo.depth();
    use super::split_tests::{click, draw, frames_until};
    let sample = panel.preview_result().unwrap().unwrap().snapshot_example.as_ref().unwrap();
    assert!(sample.address.contains("Report!A"));
    assert!(sample.expression.contains("Detail"));
    assert!(matches!(sample.missing.as_deref(), Some("Detail" | "INDIRECT")));
    a.dialogs.data.wps_data_dialog = Some(super::ToolsDialog {
        document: a.doc_uid, merge: Some(Box::new(panel)), ..Default::default()
    });
    click(&mut a, &ctx, "合并为 1 张表");
    assert!(draw(&mut a, &ctx).iter().any(|label| label.contains("Detail")));
    assert_eq!(a.undo.depth(), before);
    assert!(a.dialogs.data.wps_data_dialog.as_ref().unwrap().merge.as_ref()
        .unwrap().exec_job.is_none());
    click(&mut a, &ctx, "按值继续");
    frames_until(&mut a, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());
    assert_eq!(a.wb.sheets.len(),2);
    assert_eq!(a.wb.sheet(1).name,"Report");
    assert_eq!(a.undo.depth().0,before.0+1);
    let immediate = amounts(&a.wb);
    let mut forced = a.wb.clone();
    recalc_all_force(&mut forced);
    let path = env.path("settled.xlsx");
    xlsx::save_atomic(&path,&forced).unwrap();
    let mut disk = xlsx::load(&path).unwrap();
    eprintln!("immediate={immediate:?}, forced={:?}, disk={:?}", amounts(&forced),amounts(&disk));
    let verify = |w:&Workbook| {
        assert_eq!(amounts(w),expected);
        for r in 0..4 { assert!(w.sheet(1).formula_of(r,0).is_none()); }
        assert!(w.sheet(1).formula_of(4,0).is_some());
        assert_eq!(w.sheet(0).value(0,0),Value::Number(10.));
    };
    verify(&a.wb);
    verify(&forced);
    verify(&disk);
    disk.fixture_sheet_mut(0).set(1,0,num(800.));
    recalc_all_force(&mut disk);
    verify(&disk);
    a.do_undo(false);
    assert_eq!(a.wb.sheets.len(),1);
    assert_eq!(a.wb.sheet(0).value(0,0),Value::Number(10.));
    a.do_undo(true);
    verify(&a.wb);
}

#[cfg(test)]
mod m5p2c_o_identity;
