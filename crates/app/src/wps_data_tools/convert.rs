//! WPS 级「批量格式转换（BatchConvert）」现代化工作台弹窗。
//!
//! 职责边界：
//! - 零 `SheetApp` 依赖、零直接工作簿写入；
//! - 文件队列筛选、文件夹扫描与整批转换均在后台线程执行，随时可停止，
//!   丢弃弹窗或切换文档时自动取消后台任务且不残留半成品文件；
//! - PDF 批量导出注入 `crate::print_studio::build_pdf_font_pack()`（按批次只构造一次字体包），
//!   复用出版级多字体回退链与整簿书签目录；
//! - 「生成转换报告表」产出 [`ConvertOutput`]，交由宿主经 `commit_settled_tool_sheets`
//!   （`SheetTabIntent::AppendMany`）一步撤销/协作提交。

use super::split::POLL;
use crate::app_state::StatusLevel;
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::batch_convert::{
    self, BatchResult, BatchSummary, CollisionPolicy, ConvertControl, ConvertFormat, ConvertInput,
    ConvertOptions, CsvDelimiter, CsvEncodingOption, CsvSheetScope, ExtFilter, FileStatus,
    FolderScanResult, MAX_BATCH_FILES, PdfScope,
};
use sheetcore::model::Sheet;
use sheetcore::print::PdfFontPack;
use sheetcore::style::StyleTable;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

fn batch_summary_status_level(summary: &BatchSummary) -> StatusLevel {
    if summary.failed > 0 || summary.cancelled || summary.partial() > 0 {
        StatusLevel::Warn
    } else {
        StatusLevel::Info
    }
}

/// 转换报告表提交载荷，交由宿主经统一事务（单步撤销）插入当前工作簿。
pub(super) struct ConvertOutput {
    pub sheets: Vec<Sheet>,
    pub styles: StyleTable,
    pub summary: String,
    pub status_level: StatusLevel,
}

/// 「批量格式转换」弹窗向宿主发出的事件。
pub(super) enum ConvertEvent {
    None,
    Close,
    PickFiles,
    PickInputFolder,
    PickOutputFolder,
    OpenFolder(PathBuf),
    /// 宿主响应后调用 `panel.start(Some(self.data_tool_asker()))` 启动后台转换
    Start,
    /// 后台批量转换完成（弹窗保持打开便于查看结果、打开目录或生成报告表）
    Finished {
        counts: String,
        cancelled: bool,
        status_level: StatusLevel,
        output_dir: PathBuf,
    },
    /// 用户点击「生成转换报告表」，宿主经 `commit_settled_tool_sheets` 提交
    CommitReport(ConvertOutput),
}

struct QueueEntry {
    input: ConvertInput,
    key: String,
    status: FileStatus,
}

struct ScanJob {
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<FolderScanResult, String>>,
}

impl Drop for ScanJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl ScanJob {
    fn spawn(folder: PathBuf, recursive: bool, filter: ExtFilter) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        crate::bg_gate::spawn_named("cellan-batch-convert-scan", move || {
            let res = batch_convert::scan_convertible_files_with_cancel(
                &folder,
                recursive,
                filter,
                &|| worker_cancel.load(Ordering::Relaxed),
            )
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        Self { cancel, rx }
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn poll(&self) -> Option<Result<FolderScanResult, String>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(pick("后台文件夹扫描意外中断", "Folder scan stopped unexpectedly").into()))
            }
        }
    }
}

struct ConvertJob {
    active_indices: Vec<usize>,
    ctl: Arc<ConvertControl>,
    rx: mpsc::Receiver<Result<BatchResult, String>>,
}

impl Drop for ConvertJob {
    fn drop(&mut self) {
        self.ctl.cancel();
    }
}

impl ConvertJob {
    fn spawn(
        active_indices: Vec<usize>,
        inputs: Vec<ConvertInput>,
        options: ConvertOptions,
        prompt_for_passwords: bool,
        asker: Option<crate::file_password::Asker>,
    ) -> Self {
        let ctl = Arc::new(ConvertControl::new(inputs.len()));
        let worker_ctl = Arc::clone(&ctl);
        let (tx, rx) = mpsc::channel();
        crate::bg_gate::spawn_named("cellan-batch-convert-run", move || {
            let res = run_worker(inputs, options, &worker_ctl, prompt_for_passwords, asker);
            let _ = tx.send(res);
        });
        Self {
            active_indices,
            ctl,
            rx,
        }
    }

    fn cancel(&self) {
        self.ctl.cancel();
    }

    fn poll(&self) -> Option<Result<BatchResult, String>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(pick("后台转换任务意外中断", "Conversion task stopped unexpectedly").into()))
            }
        }
    }
}

fn clone_pdf_font_pack(pack: &PdfFontPack) -> PdfFontPack {
    PdfFontPack {
        regular: pack.regular.clone(),
        bold: pack.bold.clone(),
        fallback: pack.fallback.clone(),
        fallback_bold: pack.fallback_bold.clone(),
    }
}

fn run_worker(
    inputs: Vec<ConvertInput>,
    options: ConvertOptions,
    ctl: &ConvertControl,
    prompt_for_passwords: bool,
    asker: Option<crate::file_password::Asker>,
) -> Result<BatchResult, String> {
    let ask_fn = |path: &Path, wrong: bool| -> Option<String> {
        if !prompt_for_passwords || ctl.is_cancelled() {
            return None;
        }
        asker.as_ref()?.ask(path, wrong)
    };

    if options.format == ConvertFormat::Pdf {
        let font_pack = crate::print_studio::build_pdf_font_pack()
            .map_err(|e| format!("{}{e:#}", pick("PDF 字体初始化失败：", "PDF font init failed: ")))?;
        let renderer = |wb: &sheetcore::model::Workbook,
                        source: Option<&Path>,
                        scope: PdfScope,
                        dest: &Path| {
            batch_convert::render_workbook_pdf_with_pack(
                wb,
                source,
                scope,
                dest,
                clone_pdf_font_pack(&font_pack),
            )
        };
        batch_convert::run_batch(&inputs, &options, ctl, &ask_fn, Some(&renderer))
            .map_err(|e| format!("{e:#}"))
    } else {
        batch_convert::run_batch(&inputs, &options, ctl, &ask_fn, None)
            .map_err(|e| format!("{e:#}"))
    }
}

/// 「批量格式转换」弹窗状态。
pub(super) struct ConvertPanel {
    pub(super) format: ConvertFormat,
    pub(super) include_subfolders: bool,
    pub(super) ext_filter: ExtFilter,
    pub(super) output_dir: Option<PathBuf>,
    pub(super) preserve_subfolders: bool,
    pub(super) collision: CollisionPolicy,
    pub(super) recalc_formulas: bool,
    pub(super) pdf_scope: PdfScope,
    pub(super) csv_scope: CsvSheetScope,
    pub(super) csv_encoding: CsvEncodingOption,
    pub(super) csv_delimiter: CsvDelimiter,
    pub(super) prompt_for_passwords: bool,
    browse_dir: Option<PathBuf>,
    queue: Vec<QueueEntry>,
    scan_notice: String,
    scan_job: Option<ScanJob>,
    run_job: Option<ConvertJob>,
    result: Option<BatchResult>,
    pub(super) error: String,
}

impl ConvertPanel {
    pub(super) fn new(default_dir: Option<PathBuf>) -> Self {
        Self {
            format: ConvertFormat::Xlsx,
            include_subfolders: true,
            ext_filter: ExtFilter::All,
            output_dir: default_dir.clone(),
            preserve_subfolders: false,
            collision: CollisionPolicy::AutoRename,
            recalc_formulas: true,
            pdf_scope: PdfScope::WholeWorkbook,
            csv_scope: CsvSheetScope::FirstVisibleSheet,
            csv_encoding: CsvEncodingOption::Utf8Bom,
            csv_delimiter: CsvDelimiter::Comma,
            prompt_for_passwords: false,
            browse_dir: default_dir,
            queue: Vec::new(),
            scan_notice: String::new(),
            scan_job: None,
            run_job: None,
            result: None,
            error: String::new(),
        }
    }

    pub(super) fn browse_dir(&self) -> Option<&Path> {
        self.browse_dir.as_deref()
    }

    pub(super) fn output_dir(&self) -> Option<&Path> {
        self.output_dir.as_deref()
    }

    pub(super) fn set_output_dir(&mut self, folder: PathBuf) {
        self.browse_dir = Some(folder.clone());
        self.output_dir = Some(folder);
        self.error.clear();
    }

    /// 添加用户选择的单个或多个文件（自动去重并校验单批 500 上限）。
    pub(super) fn add_files(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if let Some(parent) = paths.first().and_then(|p| p.parent()) {
            self.browse_dir = Some(parent.to_path_buf());
        }
        let incoming: Vec<ConvertInput> = paths
            .into_iter()
            .map(|p| ConvertInput::from_path(p, PathBuf::new()))
            .collect();
        self.install_inputs(incoming, Default::default(), 0, false, Vec::new());
    }

    /// 后台扫描整个文件夹并将可转换文件加入队列。
    pub(super) fn scan_folder(&mut self, folder: PathBuf) {
        self.browse_dir = Some(folder.clone());
        self.error.clear();
        self.scan_notice.clear();
        self.scan_job = Some(ScanJob::spawn(
            folder,
            self.include_subfolders,
            self.ext_filter,
        ));
    }

    fn install_inputs(
        &mut self,
        incoming: Vec<ConvertInput>,
        mut keys: std::collections::HashMap<PathBuf, String>,
        skipped_temp: usize,
        scan_truncated: bool,
        warnings: Vec<String>,
    ) {
        // Folder scanning has already resolved the incoming identities.
        // The file picker supplies fresh paths without precomputed keys.
        for input in &incoming {
            keys.entry(input.path.clone()).or_insert_with(|| {
                #[cfg(test)]
                m5p2b_jobs::observe();
                batch_convert::path_dedup_key(&input.path)
            });
        }
        for entry in &self.queue {
            keys.insert(entry.input.path.clone(), entry.key.clone());
        }
        let existing: Vec<ConvertInput> = self.queue.iter().map(|e| e.input.clone()).collect();
        let (added, skipped_dups, cap_truncated) =
            batch_convert::deduplicate_inputs_by(&existing, incoming, |path| keys[path].clone());
        let added_count = added.len();
        for input in added {
            self.queue.push(QueueEntry {
                key: keys[&input.path].clone(),
                input,
                status: FileStatus::Pending,
            });
        }
        if added_count > 0 {
            self.result = None;
            self.error.clear();
        }

        let mut parts = Vec::new();
        if added_count > 0 {
            parts.push(if is_en() {
                format!("Added {added_count} files")
            } else {
                format!("已加入 {added_count} 个文件")
            });
        } else if skipped_dups > 0 {
            parts.push(pick("所选文件均已在队列中", "Selected files are already in queue").to_owned());
        } else if warnings.is_empty() {
            parts.push(pick("未找到符合条件的表格文件", "No matching spreadsheet files found").to_owned());
        }
        if skipped_dups > 0 && added_count > 0 {
            parts.push(if is_en() {
                format!("skipped {skipped_dups} duplicates")
            } else {
                format!("去重跳过 {skipped_dups} 个")
            });
        }
        if skipped_temp > 0 {
            parts.push(if is_en() {
                format!("ignored {skipped_temp} temp/lock files")
            } else {
                format!("自动忽略 {skipped_temp} 个临时/锁文件")
            });
        }
        if scan_truncated || cap_truncated {
            parts.push(if is_en() {
                format!("capped at {MAX_BATCH_FILES} files per batch")
            } else {
                format!("已达单批上限 {MAX_BATCH_FILES} 个文件")
            });
        }
        if let Some(first_warn) = warnings.first() {
            if !parts.iter().any(|p| p.contains(&MAX_BATCH_FILES.to_string())) {
                parts.push(first_warn.clone());
            }
        }
        self.scan_notice = parts.join(pick("，", ", "));
    }

    fn active_indices(&self) -> Vec<usize> {
        self.queue
            .iter()
            .enumerate()
            .filter(|(_, entry)| self.ext_filter.matches_ext(&entry.input.ext))
            .map(|(i, _)| i)
            .collect()
    }

    fn build_options(&self) -> Result<ConvertOptions, String> {
        let output_dir = self
            .output_dir
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| pick("请先选择输出目录", "Choose an output folder first").to_owned())?;
        Ok(ConvertOptions {
            format: self.format,
            output_dir,
            preserve_subfolders: self.preserve_subfolders,
            collision: self.collision,
            recalc_formulas: self.recalc_formulas,
            pdf_scope: self.pdf_scope,
            csv_scope: self.csv_scope,
            csv_encoding: self.csv_encoding,
            csv_delimiter: self.csv_delimiter,
        })
    }

    fn readiness(&self) -> Result<usize, String> {
        if self.scan_job.is_some() {
            return Err(pick("正在扫描文件夹…", "Scanning folder…").into());
        }
        let active = self.active_indices();
        if self.queue.is_empty() {
            return Err(pick("请先添加待转换的文件或文件夹", "Add files or a folder to convert").into());
        }
        if active.is_empty() {
            return Err(pick(
                "当前筛选条件下没有匹配文件，请切换为「全部」",
                "No queued files match the current filter; switch to All",
            )
            .into());
        }
        if self
            .output_dir
            .as_ref()
            .is_none_or(|p| p.as_os_str().is_empty())
        {
            return Err(pick("请选择输出目录", "Choose an output folder").into());
        }
        Ok(active.len())
    }

    pub(super) fn has_uncancelled_external_reader(&self) -> bool {
        self.run_job
            .as_ref()
            .is_some_and(|job| !job.ctl.is_cancelled())
    }

    #[cfg(test)]
    pub(super) fn cancel_run_for_test(&self) {
        if let Some(job) = &self.run_job {
            job.cancel();
        }
    }

    /// 启动后台批量格式转换任务。
    pub(super) fn start(
        &mut self,
        asker: Option<crate::file_password::Asker>,
    ) -> Result<(), String> {
        if self.run_job.is_some() {
            return Err(pick("批量转换正在进行中", "Batch conversion is already running").into());
        }
        self.readiness()?;
        let options = self.build_options()?;
        let active_indices = self.active_indices();
        let inputs: Vec<ConvertInput> = active_indices
            .iter()
            .map(|&i| self.queue[i].input.clone())
            .collect();
        for &idx in &active_indices {
            self.queue[idx].status = FileStatus::Pending;
        }
        self.error.clear();
        self.result = None;
        self.run_job = Some(ConvertJob::spawn(
            active_indices,
            inputs,
            options,
            self.prompt_for_passwords,
            asker,
        ));
        Ok(())
    }

    /// 将最近一次批量转换结果构造成可提交到当前工作簿的报告工作表。
    pub(super) fn build_report_output(&self) -> Result<ConvertOutput, String> {
        let Some(res) = &self.result else {
            return Err(pick("暂无可导出的转换结果", "No conversion result to report").into());
        };
        let (sheet, styles) = batch_convert::build_report_sheet(res);
        let counts = res.summary.outcome_counts(is_en());
        let summary = if is_en() {
            format!("Inserted batch conversion report ({counts})")
        } else {
            format!("已生成批量转换报告表（{counts}）")
        };
        Ok(ConvertOutput {
            sheets: vec![sheet],
            styles,
            summary,
            status_level: batch_summary_status_level(&res.summary),
        })
    }

    fn poll_scan(&mut self) {
        let Some(job) = &self.scan_job else {
            return;
        };
        let Some(res) = job.poll() else {
            return;
        };
        let cancelled = job.is_cancelled();
        self.scan_job = None;
        if cancelled {
            return;
        }
        match res {
            Ok(scan) => {
                self.install_inputs(
                    scan.items,
                    scan.keys,
                    scan.skipped_temp,
                    scan.truncated,
                    scan.warnings,
                );
            }
            Err(e) => {
                self.error = e;
            }
        }
    }

    fn poll_run(&mut self) -> Option<ConvertEvent> {
        let Some(job) = &self.run_job else {
            return None;
        };
        // 先同步实时每行状态到队列展示
        let snap = job.ctl.snapshot();
        for (k, &q_idx) in job.active_indices.iter().enumerate() {
            if let (Some(st), Some(entry)) = (snap.statuses.get(k), self.queue.get_mut(q_idx)) {
                entry.status = st.clone();
            }
        }
        let Some(done) = job.poll() else {
            return None;
        };
        let indices = job.active_indices.clone();
        self.run_job = None;
        match done {
            Ok(res) => {
                for (k, &q_idx) in indices.iter().enumerate() {
                    if let (Some(rec), Some(entry)) =
                        (res.records.get(k), self.queue.get_mut(q_idx))
                    {
                        entry.status = rec.status.clone();
                    }
                }
                let ev = ConvertEvent::Finished {
                    counts: res.summary.outcome_counts(is_en()),
                    cancelled: res.summary.cancelled,
                    status_level: batch_summary_status_level(&res.summary),
                    output_dir: res.output_dir.clone(),
                };
                self.result = Some(res);
                Some(ev)
            }
            Err(e) => {
                self.error = e;
                None
            }
        }
    }

    /// 绘制弹窗并返回宿主事件。
    pub(super) fn show(&mut self, ctx: &egui::Context) -> ConvertEvent {
        self.poll_scan();
        let finished_ev = self.poll_run();
        if self.scan_job.is_some() || self.run_job.is_some() {
            ctx.request_repaint_after(POLL);
        }

        let mut open = true;
        let mut event = ConvertEvent::None;
        let width = (ctx.screen_rect().width() - 32.0_f32).clamp(560.0_f32, 740.0_f32);
        ui_kit::window(ctx, pick("批量格式转换", "Batch Format Converter"), width)
            .id_salt("wps_batch_convert_dialog")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0_f32;
                event = self.body(ui);
            });

        if !open {
            ConvertEvent::Close
        } else if !matches!(event, ConvertEvent::None) {
            event
        } else if let Some(fin) = finished_ev {
            fin
        } else {
            ConvertEvent::None
        }
    }

    fn body(&mut self, ui: &mut egui::Ui) -> ConvertEvent {
        let running = self.run_job.is_some();
        let scanning = self.scan_job.is_some();
        let busy = running || scanning;
        let mut event = ConvertEvent::None;

        // 预留底部固定区（结果横幅、错误提示、进度条、页脚按钮）高度，
        // 保证 1092x614 与 853x480 小屏高缩放时底部操作按钮绝不被裁切。
        let chrome_h = 172.0_f32
            + if !self.error.is_empty() { 82.0_f32 } else { 0.0_f32 }
            + if self.result.is_some() { 112.0_f32 } else { 0.0_f32 }
            + if busy { 34.0_f32 } else { 0.0_f32 };
        let screen_h = ui.ctx().screen_rect().height();
        let body_max_h = (screen_h - chrome_h).clamp(80.0_f32, 600.0_f32);
        let queue_h = if self.queue.is_empty() {
            72.0_f32
        } else if body_max_h < 220.0_f32 {
            88.0_f32
        } else {
            (body_max_h * 0.30_f32).clamp(112.0_f32, 152.0_f32)
        };

        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("convert_dialog_body_scroll")
            .max_height(body_max_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 0,
                        right: 8,
                        top: 0,
                        bottom: 0,
                    })
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 8.0_f32;
                        ui.add_enabled_ui(!busy, |ui| {
                            if let Some(ev) = self.source_toolbar_section(ui) {
                                event = ev;
                            }
                        });
                        self.queue_section(ui, queue_h, busy);
                        ui.add_enabled_ui(!busy, |ui| {
                            self.format_options_section(ui);
                            if let Some(ev) = self.output_options_section(ui) {
                                event = ev;
                            }
                        });
                    });
            });

        // 完成后摘要横幅与快捷动作（打开目录 / 生成转换报告表）
        if let Some(res) = self.result.as_ref() {
            let s = &res.summary;
            let kind = if s.failed > 0 || s.cancelled || s.partial() > 0 {
                ui_kit::StateKind::Warn
            } else {
                ui_kit::StateKind::Info
            };
            let heading = if s.cancelled {
                pick("已停止转换", "Stopped")
            } else {
                pick("批量转换完成", "Done")
            };
            let title = format!("{heading} {}", s.outcome_counts(is_en()));
            let short_dir =
                crate::small_dialogs::elide_middle(&res.output_dir.display().to_string(), 40);
            let detail = if is_en() {
                format!(
                    "{} output files · {} ms · {short_dir}",
                    s.output_files, s.total_elapsed_ms
                )
            } else {
                format!(
                    "共生成 {} 个文件 · 耗时 {} ms · {short_dir}",
                    s.output_files, s.total_elapsed_ms
                )
            };
            ui_kit::state_banner(ui, kind, &title, &detail);
            let out_dir = res.output_dir.clone();
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                if ui_kit::small_action(ui, pick("打开文件夹", "Open Folder")).clicked() {
                    event = ConvertEvent::OpenFolder(out_dir);
                }
                if ui_kit::small_action(ui, pick("生成转换报告表", "Insert Report Sheet")).clicked()
                {
                    self.error.clear();
                    match self.build_report_output() {
                        Ok(output) => event = ConvertEvent::CommitReport(output),
                        Err(e) => self.error = e,
                    }
                }
            });
        }

        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("批量转换提示", "Batch Convert Notice"),
                &self.error,
            );
        }

        // 运行中进度条 + 停止按钮
        if let Some(job) = &self.run_job {
            let snap = job.ctl.snapshot();
            let frac = snap.done as f32 / snap.total.max(1) as f32;
            let label = if snap.cancelled {
                pick("正在停止转换并清理临时文件…", "Stopping and cleaning up…").to_owned()
            } else if snap.current_file.is_empty() {
                format!(
                    "{} {}/{}",
                    pick("正在转换", "Converting"),
                    snap.done,
                    snap.total
                )
            } else {
                let short = crate::small_dialogs::elide_middle(&snap.current_file, 32);
                format!(
                    "{} {}/{} — {short}",
                    pick("正在转换", "Converting"),
                    snap.done,
                    snap.total
                )
            };
            ui_kit::progress_bar(ui, frac, &label);
            let stoppable = !snap.cancelled;
            ui_kit::footer(ui, |ui| {
                let stop = ui.add_enabled_ui(stoppable, |ui| {
                    ui_kit::secondary_button(ui, pick("停止转换", "Stop"))
                });
                if stop.inner.clicked() {
                    job.cancel();
                    ui.ctx().request_repaint();
                }
            });
            return event;
        }

        if let Some(scan) = &self.scan_job {
            ui_kit::progress_bar(
                ui,
                0.0_f32,
                pick("正在扫描文件夹中的表格文件…", "Scanning folder for spreadsheets…"),
            );
            let stoppable = !scan.is_cancelled();
            ui_kit::footer(ui, |ui| {
                let stop = ui.add_enabled_ui(stoppable, |ui| {
                    ui_kit::secondary_button(ui, pick("停止扫描", "Stop Scan"))
                });
                if stop.inner.clicked() {
                    scan.cancel();
                }
            });
            return event;
        }

        let ready = self.readiness();
        if let Err(reason) = &ready {
            ui.label(
                egui::RichText::new(reason)
                    .size(ui_kit::T_SMALL)
                    .color(crate::theme::palette().text_weak),
            );
        }

        let action_label = match (ready.as_ref(), self.result.is_some(), is_en()) {
            (Ok(n), true, false) => format!("重新转换（{n} 个文件）"),
            (Ok(n), true, true) => format!("Convert Again ({n} Files)"),
            (Ok(n), false, false) => format!("开始转换（{n} 个文件）"),
            (Ok(n), false, true) => format!("Convert ({n} Files)"),
            (Err(_), _, false) => "开始转换".to_owned(),
            (Err(_), _, true) => "Convert".to_owned(),
        };
        let dismiss = if self.result.is_some() {
            pick("关闭", "Close")
        } else {
            pick("取消", "Cancel")
        };
        let (ok, cancel) = ui_kit::footer_ok_cancel(ui, &action_label, ready.is_ok(), dismiss);
        if cancel {
            ConvertEvent::Close
        } else if ok {
            self.error.clear();
            ConvertEvent::Start
        } else {
            event
        }
    }

    fn source_toolbar_section(&mut self, ui: &mut egui::Ui) -> Option<ConvertEvent> {
        let pal = crate::theme::palette();
        let mut ev = None;
        ui_kit::dialog_section_title(ui, pick("待转换文件队列", "Source Files Queue"));

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
            if ui_kit::compact_button(ui, pick("添加文件…", "Add Files…")).clicked() {
                ev = Some(ConvertEvent::PickFiles);
            }
            if ui_kit::compact_button(ui, pick("添加文件夹…", "Add Folder…")).clicked() {
                ev = Some(ConvertEvent::PickInputFolder);
            }
            ui_kit::checkbox(
                ui,
                &mut self.include_subfolders,
                pick("含子文件夹", "Subfolders"),
            );
            let can_clear = !self.queue.is_empty();
            if ui
                .add_enabled_ui(can_clear, |ui| {
                    ui_kit::compact_button(ui, pick("清空列表", "Clear"))
                })
                .inner
                .clicked()
            {
                self.queue.clear();
                self.result = None;
                self.scan_notice.clear();
                self.error.clear();
            }
        });

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
            ui.label(
                egui::RichText::new(pick("输入筛选：", "Filter:"))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            for (filter, label) in [
                (ExtFilter::All, pick("全部", "All")),
                (ExtFilter::XlsOnly, pick("仅 .xls", ".xls Only")),
                (ExtFilter::CsvOnly, pick("仅 .csv", ".csv Only")),
            ] {
                if ui_kit::action_chip(ui, label, self.ext_filter == filter).clicked() {
                    self.ext_filter = filter;
                }
            }
            let total = self.queue.len();
            let shown = self.active_indices().len();
            if total > 0 {
                let count_text = if shown == total {
                    if is_en() {
                        format!("{total} files (max {MAX_BATCH_FILES})")
                    } else {
                        format!("共 {total} 个文件（上限 {MAX_BATCH_FILES}）")
                    }
                } else if is_en() {
                    format!("Showing {shown} / {total} files")
                } else {
                    format!("匹配 {shown} / 共 {total} 个文件")
                };
                ui.label(
                    egui::RichText::new(count_text)
                        .size(11.0_f32)
                        .color(pal.text_weak),
                );
            }
        });

        ev
    }

    fn queue_section(&mut self, ui: &mut egui::Ui, list_h: f32, busy: bool) {
        let pal = crate::theme::palette();
        let active_indices = self.active_indices();
        let mut remove_idx: Option<usize> = None;

        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("convert_queue_scroll")
                .max_height(list_h)
                .min_scrolled_height(list_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0_f32;
                    ui.spacing_mut().interact_size.y = 20.0_f32;

                    if active_indices.is_empty() {
                        let empty_msg = if self.queue.is_empty() {
                            pick(
                                "尚未添加文件。支持 .xlsx / .xlsm / .xls / .xlsb / .csv / .tsv，自动跳过 ~$ 锁文件与 .~CELLAN 目录。",
                                "No files added yet. Supports .xlsx/.xlsm/.xls/.xlsb/.csv/.tsv; auto-skips ~$ locks & .~CELLAN.",
                            )
                        } else {
                            pick(
                                "当前筛选条件下没有匹配文件，点击「全部」可查看队列中的全部文件。",
                                "No queued files match this filter. Click All to view all queued files.",
                            )
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(empty_msg)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            )
                            .wrap(),
                        );
                        return;
                    }

                    for idx in active_indices {
                        let entry = &self.queue[idx];
                        let display = entry.input.display_label();
                        let full_path = entry.input.path.display().to_string();
                        let ext_badge = entry.input.ext.to_ascii_uppercase();
                        let (status_label, status_bg, status_fg, status_tip) =
                            status_badge_spec(&entry.status, pal);

                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                if !busy {
                                    let rm = ui_kit::inline_action(
                                        ui,
                                        egui::RichText::new("×")
                                            .size(12.0_f32)
                                            .color(pal.text_weak),
                                    )
                                    .on_hover_text(pick("移出队列", "Remove"));
                                    if rm.clicked() {
                                        remove_idx = Some(idx);
                                    }
                                }

                                let badge_rect = ui
                                    .scope(|ui| {
                                        ui_kit::StatusBadge::new(
                                            ui,
                                            status_label,
                                            status_bg,
                                            egui::Color32::TRANSPARENT,
                                            status_fg,
                                            true,
                                        )
                                        .show(ui);
                                    })
                                    .response
                                    .rect;
                                if !status_tip.is_empty() {
                                    ui.interact(
                                        badge_rect,
                                        ui.id().with(("convert_status_badge", idx)),
                                        egui::Sense::hover(),
                                    )
                                    .on_hover_text(&status_tip);
                                }

                                ui_kit::StatusBadge::new(
                                    ui,
                                    &ext_badge,
                                    pal.surface_subtle(),
                                    pal.card_border,
                                    pal.text_weak,
                                    true,
                                )
                                .show(ui);

                                let name_w = ui.available_width().max(40.0_f32);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(name_w, 18.0_f32),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let hover = if status_tip.is_empty() {
                                            full_path.clone()
                                        } else {
                                            format!("{full_path}\n{status_tip}")
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&display)
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(hover);
                                    },
                                );
                            },
                        );
                    }
                });
        });

        if let Some(idx) = remove_idx {
            self.queue.remove(idx);
            self.result = None;
        }

        if !self.scan_notice.is_empty() {
            ui.label(
                egui::RichText::new(&self.scan_notice)
                    .size(11.0_f32)
                    .color(pal.text_weak),
            );
        }
    }

    fn format_options_section(&mut self, ui: &mut egui::Ui) {
        let pal = crate::theme::palette();
        ui_kit::dialog_section_title(ui, pick("目标格式与转换参数", "Target Format & Options"));

        let selected_fmt = if self.format == ConvertFormat::Tsv {
            ConvertFormat::Csv
        } else {
            self.format
        };
        ui_kit::field(ui, pick("目标格式", "Format"), |ui| {
            if let Some(fmt) = ui_kit::dialog_segmented_pills(
                ui,
                Some(selected_fmt),
                &[
                    (ConvertFormat::Xlsx, pick("转为 .xlsx", "To .xlsx")),
                    (ConvertFormat::Pdf, pick("转为 .pdf", "To .pdf")),
                    (ConvertFormat::Csv, pick("转为 .csv", "To .csv")),
                ],
            ) && fmt != selected_fmt
            {
                self.format = fmt;
                self.error.clear();
            }
        });

        match self.format {
            ConvertFormat::Xlsx => {
                ui_kit::field(ui, pick("公式处理", "Formulas"), |ui| {
                    ui_kit::checkbox(
                        ui,
                        &mut self.recalc_formulas,
                        pick("重算公式缓存", "Recalculate cached formulas"),
                    );
                });
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(pick(
                            "统一转为标准 .xlsx；CSV/TSV 自动识别中文编码并保留 001 类前导零编号。",
                            "Converts to clean standard .xlsx; CSV/TSV preserves CJK encodings and leading-zero IDs.",
                        ))
                        .size(11.0_f32)
                        .color(pal.text_weak),
                    )
                    .wrap(),
                );
            }
            ConvertFormat::Pdf => {
                ui_kit::field(ui, pick("导出范围", "PDF Scope"), |ui| {
                    if let Some(scope) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.pdf_scope),
                        &[
                            (
                                PdfScope::WholeWorkbook,
                                pick("整本工作簿（含书签目录）", "Whole Workbook (Bookmarks)"),
                            ),
                            (
                                PdfScope::FirstVisibleSheet,
                                pick("仅首张可见表", "First Visible Sheet"),
                            ),
                        ],
                    ) {
                        self.pdf_scope = scope;
                    }
                });
            }
            ConvertFormat::Csv | ConvertFormat::Tsv => {
                ui_kit::field(ui, pick("工作表", "Sheets"), |ui| {
                    if let Some(scope) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.csv_scope),
                        &[
                            (
                                CsvSheetScope::FirstVisibleSheet,
                                pick("仅首张可见表", "First Visible Sheet"),
                            ),
                            (
                                CsvSheetScope::AllVisibleSheets,
                                pick("全部可见表（文件名_表名）", "All Visible ({file}_{sheet})"),
                            ),
                        ],
                    ) {
                        self.csv_scope = scope;
                    }
                });
                ui_kit::field(ui, pick("文件编码", "Encoding"), |ui| {
                    if let Some(enc) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.csv_encoding),
                        &[
                            (CsvEncodingOption::Utf8Bom, "UTF-8 BOM"),
                            (CsvEncodingOption::Utf8, "UTF-8"),
                            (CsvEncodingOption::Gb18030, "GB18030"),
                        ],
                    ) {
                        self.csv_encoding = enc;
                    }
                });
                ui_kit::field(ui, pick("分隔符", "Delimiter"), |ui| {
                    if let Some(delim) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.csv_delimiter),
                        &[
                            (CsvDelimiter::Comma, pick("逗号 (,)", "Comma (,)")),
                            (CsvDelimiter::Tab, pick("制表符 (.tsv)", "Tab (.tsv)")),
                            (CsvDelimiter::Semicolon, pick("分号 (;)", "Semicolon (;)")),
                        ],
                    ) {
                        self.csv_delimiter = delim;
                    }
                });
            }
        }
    }

    fn output_options_section(&mut self, ui: &mut egui::Ui) -> Option<ConvertEvent> {
        let pal = crate::theme::palette();
        let mut ev = None;
        ui_kit::dialog_section_title(ui, pick("输出目录与安全策略", "Output & Safety"));

        ui_kit::field(ui, pick("输出目录", "Folder"), |ui| {
            if ui_kit::compact_button(ui, pick("选择输出目录…", "Choose Folder…")).clicked() {
                ev = Some(ConvertEvent::PickOutputFolder);
            }
            if let Some(folder) = &self.output_dir {
                let full = folder.display().to_string();
                let short = crate::small_dialogs::elide_middle(&full, 44);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(short)
                            .size(ui_kit::T_SMALL)
                            .color(pal.text),
                    )
                    .truncate(),
                )
                .on_hover_text(&full);
            } else {
                ui.label(
                    egui::RichText::new(pick("尚未选择输出目录", "No output folder chosen"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
            }
        });

        ui_kit::field(ui, pick("同名策略", "Collision"), |ui| {
            if let Some(policy) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.collision),
                &[
                    (
                        CollisionPolicy::AutoRename,
                        pick("自动编号防覆盖", "Auto-Rename (Safe)"),
                    ),
                    (
                        CollisionPolicy::SkipExisting,
                        pick("跳过已有文件", "Skip Existing"),
                    ),
                ],
            ) {
                self.collision = policy;
            }
        });

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(14.0_f32, 4.0_f32);
            ui_kit::checkbox(
                ui,
                &mut self.preserve_subfolders,
                pick("保持子目录结构", "Keep Subfolder Structure"),
            );
            ui_kit::checkbox(
                ui,
                &mut self.prompt_for_passwords,
                pick("遇加密文件询问密码", "Prompt for Passwords"),
            );
        });

        ev
    }
}

fn status_badge_spec(
    status: &FileStatus,
    pal: crate::theme::ThemePalette,
) -> (&'static str, egui::Color32, egui::Color32, String) {
    match status {
        FileStatus::Pending => (
            pick("待转换", "Pending"),
            pal.surface_subtle(),
            pal.text_weak,
            String::new(),
        ),
        FileStatus::Running => (
            pick("转换中", "Running"),
            pal.info_bg,
            pal.info_fg,
            pick("正在转换此文件…", "Converting this file…").to_owned(),
        ),
        FileStatus::Done {
            outputs,
            elapsed_ms,
        } => {
            let paths = outputs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            let tip = if is_en() {
                format!("Done in {elapsed_ms} ms\n{paths}")
            } else {
                format!("已完成（耗时 {elapsed_ms} ms）\n{paths}")
            };
            (pick("完成", "Done"), pal.accent_tint, pal.accent, tip)
        }
        FileStatus::Partial { outputs, elapsed_ms, note } => {
            let paths = outputs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            (pick("部分完成", "Partial"), pal.warn_bg, pal.warn_fg, format!("{elapsed_ms} ms\n{paths}\n{note}"))
        }
        FileStatus::Skipped(reason) => (
            pick("跳过", "Skipped"),
            pal.warn_bg,
            pal.warn_fg,
            reason.clone(),
        ),
        FileStatus::Failed(reason) => (
            pick("失败", "Failed"),
            pal.err_bg,
            pal.err_fg,
            reason.clone(),
        ),
    }
}

#[cfg(test)]
impl ConvertPanel {
    pub(super) fn queue_len(&self) -> usize {
        self.queue.len()
    }

    pub(super) fn is_running(&self) -> bool {
        self.run_job.is_some()
    }

    pub(super) fn is_scanning(&self) -> bool {
        self.scan_job.is_some()
    }

    pub(super) fn result(&self) -> Option<&BatchResult> {
        self.result.as_ref()
    }

    pub(super) fn set_status_for_test(&mut self, idx: usize, status: FileStatus) {
        if let Some(entry) = self.queue.get_mut(idx) {
            entry.status = status;
        }
    }

    pub(super) fn set_result_for_test(&mut self, result: BatchResult) {
        self.result = Some(result);
    }
}

#[cfg(test)]
mod m5p2b_jobs;
