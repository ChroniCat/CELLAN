//! 「导入 PDF 表格」弹窗：纯 Rust 零依赖矢量 PDF 解析、后台实时预览、扫描页一键转交多模态 AI、
//! 以及通过统一事务原子导入当前工作簿或新建工作簿。
//!
//! 架构约束：
//! - 严格只读 `SplitView`，绝不引用 `SheetApp`；
//! - 文件读取、PDF 预览解析、光栅图提取和最终建表全部在后台线程完成，丢弃弹窗即自动取消；
//! - 全部控件走 `ui_kit`，所有 `ScrollArea` 显式声明 `.auto_shrink(...)`，适配 `1092x614` 与 `853x480` 小屏。

use super::split::{POLL, SplitJob, SplitView};
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::model::{Sheet, Workbook, col_label};
use sheetcore::pdf_import::{
    self, MAX_PDF_BYTES, PdfDocumentPreview, PdfImportError, PdfImportOptions, PdfImportResult,
    PdfMultiPageMode, PdfProgress, PdfTableMode,
};
use sheetcore::sheet_split::{self, SplitControl};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// PDF 表格导入的输出目标。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum PdfImportTarget {
    #[default]
    CurrentWorkbook,
    NewWorkbook,
}

/// 后台导入产出的结果，交由宿主统一事务提交或在新标签页打开。
pub(super) enum PdfImportOutput {
    Sheets {
        sheets: Vec<Sheet>,
        styles: sheetcore::style::StyleTable,
        summary: String,
    },
    Workbook {
        book: Box<Workbook>,
        summary: String,
    },
}

/// 弹窗向宿主发出的事件。
pub(super) enum PdfImportEvent {
    None,
    Close,
    PickFile,
    Start,
    Commit(PdfImportOutput),
    /// 检测到扫描图片页且用户点击一键转交多模态 AI 时触发。
    HandoffScannedImage {
        png_or_jpeg: Vec<u8>,
        label: String,
    },
}

struct LoadedPdfFile {
    path: PathBuf,
    file_name: String,
    file_stem: String,
    bytes: Arc<Vec<u8>>,
    generation: u64,
}

struct RunningPdfJob<T> {
    job: SplitJob<T>,
    progress: Arc<PdfProgress>,
    cancelled_flag: Arc<AtomicBool>,
}

impl<T: Send + 'static> RunningPdfJob<T> {
    fn spawn(
        work: impl FnOnce(&SplitControl, &PdfProgress) -> anyhow::Result<T> + Send + 'static,
    ) -> Self {
        let progress = Arc::new(PdfProgress::new());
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
    generation: u64,
    options: PdfImportOptions,
    room: bool,
}

struct PreviewState {
    key: PlanKey,
    result: Result<Arc<PdfDocumentPreview>, PdfImportError>,
}

pub(super) struct PdfImportPanel {
    pub folder: Option<PathBuf>,
    pub options: PdfImportOptions,
    pub target: PdfImportTarget,
    file: Option<LoadedPdfFile>,
    next_generation: u64,
    loading_file: Option<SplitJob<LoadedPdfFile>>,
    planning: Option<(PlanKey, SplitJob<Result<PdfDocumentPreview, PdfImportError>>)>,
    preview: Option<PreviewState>,
    handoff_job: Option<SplitJob<PdfImportEvent>>,
    exec_job: Option<RunningPdfJob<PdfImportOutput>>,
    password_draft: String,
    password_required: bool,
    password_wrong: bool,
    selected_scanned_idx: usize,
    pub error: String,
    #[cfg(test)]
    preview_runs: usize,
}

impl PdfImportPanel {
    pub(super) fn new(folder: Option<PathBuf>) -> Self {
        Self {
            folder,
            options: PdfImportOptions::default(),
            target: PdfImportTarget::CurrentWorkbook,
            file: None,
            next_generation: 1,
            loading_file: None,
            planning: None,
            preview: None,
            handoff_job: None,
            exec_job: None,
            password_draft: String::new(),
            password_required: false,
            password_wrong: false,
            selected_scanned_idx: 0,
            error: String::new(),
            #[cfg(test)]
            preview_runs: 0,
        }
    }

    /// 选中本地 PDF 文件后在后台读取字节，避免大文件阻塞界面帧。
    pub(super) fn set_file(&mut self, path: PathBuf) {
        if let Some(parent) = path.parent() {
            self.folder = Some(parent.to_path_buf());
        }
        self.error.clear();
        self.password_draft.clear();
        self.password_required = false;
        self.password_wrong = false;
        self.options.password = None;
        self.selected_scanned_idx = 0;
        self.preview = None;
        self.planning = None;
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);

        self.loading_file = Some(SplitJob::spawn(move |ctl| {
            if ctl.is_cancelled() {
                anyhow::bail!("已取消读取 PDF 文件");
            }
            let meta = std::fs::metadata(&path)
                .map_err(|e| anyhow::anyhow!("无法访问 PDF 文件：{e}"))?;
            if meta.len() as usize > MAX_PDF_BYTES {
                return Err(anyhow::anyhow!(
                    "{}",
                    PdfImportError::FileTooLarge {
                        size: meta.len() as usize,
                        max: MAX_PDF_BYTES,
                    }
                ));
            }
            let bytes = std::fs::read(&path)
                .map_err(|e| anyhow::anyhow!("读取 PDF 文件失败：{e}"))?;
            if ctl.is_cancelled() {
                anyhow::bail!("已取消读取 PDF 文件");
            }
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("document.pdf")
                .to_owned();
            let file_stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("PDF表格")
                .to_owned();
            Ok(LoadedPdfFile {
                path,
                file_name,
                file_stem,
                bytes: Arc::new(bytes),
                generation,
            })
        }));
    }

    fn install_loaded_file(&mut self, loaded: LoadedPdfFile) {
        self.options.base_sheet_name = loaded.file_stem.clone();
        self.file = Some(loaded);
        self.preview = None;
        self.planning = None;
        self.error.clear();
    }

    fn poll_loading(&mut self) {
        let Some(job) = &self.loading_file else {
            return;
        };
        let Some(res) = job.poll() else {
            return;
        };
        self.loading_file = None;
        match res {
            Ok(loaded) => self.install_loaded_file(loaded),
            Err(e) => self.error = e,
        }
    }

    fn plan_key(&self, view: &SplitView<'_>) -> Option<PlanKey> {
        let file = self.file.as_ref()?;
        Some(PlanKey {
            generation: file.generation,
            options: self.options.clone(),
            room: view.room,
        })
    }

    fn refresh_preview(&mut self, view: &SplitView<'_>) {
        let wanted = self.plan_key(view);
        if let Some((key, job)) = &self.planning {
            let current = Some(key) == wanted.as_ref();
            let res = job.poll();
            if res.is_none() && current {
                return;
            }
            if !current {
                // 选项已改，不必等旧任务停下来。
                job.cancel();
            }
            let key = key.clone();
            self.planning = None;
            if current && let Some(res) = res {
                let inner = match res {
                    Ok(r) => r,
                    Err(msg) => Err(PdfImportError::CorruptStructure(msg)),
                };
                match &inner {
                    Ok(prev) => {
                        self.password_required = false;
                        self.password_wrong = false;
                        if !prev.scanned_pages.is_empty()
                            && !prev.scanned_pages.contains(&self.selected_scanned_idx)
                        {
                            self.selected_scanned_idx = prev.scanned_pages[0];
                        }
                    }
                    Err(PdfImportError::PasswordRequired) => {
                        self.password_required = true;
                        self.password_wrong = false;
                    }
                    Err(PdfImportError::WrongPassword) => {
                        self.password_required = true;
                        self.password_wrong = true;
                    }
                    Err(_) => {}
                }
                self.preview = Some(PreviewState {
                    key,
                    result: inner.map(Arc::new),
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
        let Some(file) = &self.file else {
            return;
        };
        let bytes = Arc::clone(&file.bytes);
        let opts = key.options.clone();
        #[cfg(test)]
        {
            self.preview_runs += 1;
        }
        let job = SplitJob::spawn(move |ctl| Ok(pdf_import::inspect_pdf(&bytes, &opts, ctl)));
        self.planning = Some((key, job));
    }

    fn blocker(&self, view: &SplitView<'_>) -> Result<Arc<PdfDocumentPreview>, String> {
        if self.loading_file.is_some() {
            return Err(pick("正在读取 PDF 文件…", "Loading PDF file…").to_owned());
        }
        if self.file.is_none() {
            return Err(pick("请先选择一个 PDF 文件", "Choose a PDF file first").to_owned());
        }
        if self.handoff_job.is_some() {
            return Err(
                pick("正在提取扫描页图片…", "Extracting scanned page image…").to_owned(),
            );
        }
        let waiting = || pick("正在解析 PDF 表格预览…", "Analyzing PDF tables…").to_owned();
        let Some(key) = self.plan_key(view) else {
            return Err(waiting());
        };
        if self.planning.is_some() {
            return Err(waiting());
        }
        let Some(state) = self.preview.as_ref().filter(|p| p.key == key) else {
            return Err(waiting());
        };
        let preview = state.result.as_ref().map_err(|e| e.to_string())?;
        if preview.total_output_rows == 0 || preview.output_sheet_count == 0 {
            if !preview.scanned_pages.is_empty() {
                return Err(pick(
                    "检测到扫描图片页，请点击上方「一键转交多模态 AI 识别」",
                    "Scanned image page detected; click Send to Multimodal AI above",
                )
                .to_owned());
            }
            return Err(pick(
                "未在所选页面中识别到可导入的表格内容",
                "No importable table content detected in selected pages",
            )
            .to_owned());
        }
        if self.target == PdfImportTarget::CurrentWorkbook && view.room {
            let max_s = sheetcore::room_tx::MAX_SHEET_TAB_OPS;
            let max_c = sheetcore::room_tx::MAX_SHEET_TAB_CELLS;
            let est_cells = preview
                .total_output_rows
                .saturating_mul(preview.total_output_cols.max(1));
            if preview.output_sheet_count > max_s || est_cells > max_c {
                return Err(if is_en() {
                    format!(
                        "Collaboration rooms allow at most {max_s} sheets and {max_c} cells per import. Narrow the page range or choose New Workbook"
                    )
                } else {
                    format!(
                        "协作房间单次最多新增 {max_s} 张表、{max_c} 个单元格；请缩小页码范围，或改为输出到新建工作簿"
                    )
                });
            }
        }
        Ok(Arc::clone(preview))
    }

    /// 启动后台导入任务，生成带样式的工作表或独立工作簿。
    pub(super) fn start(&mut self, view: &SplitView<'_>) -> Result<(), String> {
        self.blocker(view)?;
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| pick("请先选择 PDF 文件", "Choose a PDF file first").to_owned())?;
        let bytes = Arc::clone(&file.bytes);
        let options = self.options.clone();
        let target = self.target;
        let date_system = view.book.date_system;
        let room = view.room;
        self.error.clear();

        self.exec_job = Some(RunningPdfJob::spawn(move |ctl, progress| {
            let mut result = pdf_import::import_pdf_to_sheets(
                &bytes,
                &options,
                date_system,
                ctl,
                Some(progress),
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let summary = done_message(target, &result);
            match target {
                PdfImportTarget::NewWorkbook => {
                    let book = pdf_import::build_detached_workbook(result, date_system);
                    Ok(PdfImportOutput::Workbook {
                        book: Box::new(book),
                        summary,
                    })
                }
                PdfImportTarget::CurrentWorkbook => {
                    if room {
                        result.sheets = sheet_split::prepare_for_room(result.sheets)?;
                    }
                    Ok(PdfImportOutput::Sheets {
                        sheets: result.sheets,
                        styles: result.styles,
                        summary,
                    })
                }
            }
        }));
        Ok(())
    }

    fn start_scanned_handoff(&mut self, page_index: usize) {
        let Some(file) = &self.file else {
            return;
        };
        let bytes = Arc::clone(&file.bytes);
        let password = self.options.password.clone();
        let label = format!("{} · 第 {} 页", file.file_name, page_index + 1);
        self.error.clear();
        self.handoff_job = Some(SplitJob::spawn(move |ctl| {
            if ctl.is_cancelled() {
                anyhow::bail!("已取消提取扫描页图片");
            }
            let img = pdf_import::extract_page_raster_image(&bytes, page_index, password.as_deref())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(PdfImportEvent::HandoffScannedImage {
                png_or_jpeg: img.bytes,
                label,
            })
        }));
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, view: &SplitView<'_>) -> PdfImportEvent {
        let mut landed: Option<PdfImportOutput> = None;
        if let Some(job) = &self.exec_job {
            match job.poll() {
                None => ctx.request_repaint_after(POLL),
                Some(res) => {
                    let cancelled = job.is_cancelled();
                    self.exec_job = None;
                    match res {
                        Ok(out) if !cancelled => landed = Some(out),
                        Ok(_) => {}
                        Err(e) if !cancelled => self.error = e,
                        Err(_) => {}
                    }
                }
            }
        }

        let mut handoff_ev: Option<PdfImportEvent> = None;
        if let Some(job) = &self.handoff_job {
            match job.poll() {
                None => ctx.request_repaint_after(POLL),
                Some(res) => {
                    self.handoff_job = None;
                    match res {
                        Ok(ev) => handoff_ev = Some(ev),
                        Err(e) => self.error = e,
                    }
                }
            }
        }

        self.poll_loading();
        if landed.is_none()
            && handoff_ev.is_none()
            && self.exec_job.is_none()
            && self.loading_file.is_none()
        {
            self.refresh_preview(view);
        }
        if self.loading_file.is_some()
            || self.planning.is_some()
            || self.handoff_job.is_some()
        {
            ctx.request_repaint_after(POLL);
        }

        let mut open = true;
        let mut event = PdfImportEvent::None;
        let win_w = 704.0_f32.min((ctx.screen_rect().width() - 24.0_f32).max(360.0_f32));
        ui_kit::window(ctx, pick("导入 PDF 表格", "Import PDF Tables"), win_w)
            .id_salt("wps_pdf_import")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0_f32;
                event = self.body(ui, view);
            });

        if let Some(ev) = handoff_ev {
            return ev;
        }
        match landed {
            Some(output) => PdfImportEvent::Commit(output),
            None if !open => PdfImportEvent::Close,
            None => event,
        }
    }

    fn body(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) -> PdfImportEvent {
        let running = self.exec_job.is_some() || self.handoff_job.is_some();
        let mut event = PdfImportEvent::None;
        // 留出进度或提示行，预览可使用其余高度。
        let status_h = 34.0 + if self.error.is_empty() { 0.0 } else { 72.0 };
        let body_max_h = (ui_kit::body_height_above_footer(ui) - status_h).max(1.0);

        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("pdf_import_body_scroll")
            .max_height(body_max_h)
            .min_scrolled_height(0.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0_f32;
                ui.add_enabled_ui(!running, |ui| {
                    if self.file_section(ui) {
                        event = PdfImportEvent::PickFile;
                    }
                    if self.password_required {
                        self.password_section(ui);
                    }
                    self.options_section(ui);
                    self.output_section(ui);
                });
                self.preview_section(ui, view, running);
            });

        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("PDF 导入提示", "PDF Import Notice"),
                &self.error,
            );
        }

        if let Some(job) = &self.exec_job {
            let (done, total) = job.progress();
            let label = if job.is_cancelled() {
                pick("正在取消导入…", "Cancelling…").to_owned()
            } else if total == 0 {
                pick("正在解析 PDF 页面…", "Parsing PDF pages…").to_owned()
            } else {
                format!("{} {done}/{total}", pick("正在导入页面", "Importing pages"))
            };
            ui_kit::progress_bar(ui, done as f32 / total.max(1) as f32, &label);
            let stoppable = !job.is_cancelled();
            ui_kit::footer(ui, |ui| {
                let stop = ui.add_enabled_ui(stoppable, |ui| {
                    ui_kit::secondary_button(ui, pick("停止导入", "Stop"))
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
        let ok_label = match (&ready, is_en()) {
            (Ok(prev), false) if prev.output_sheet_count > 1 => {
                format!("导入表格（{} 张表）", prev.output_sheet_count)
            }
            (Ok(prev), true) if prev.output_sheet_count > 1 => {
                format!("Import ({} Sheets)", prev.output_sheet_count)
            }
            (Ok(prev), false) => format!("导入表格（{} 行）", prev.total_output_rows),
            (Ok(prev), true) => format!("Import ({} Rows)", prev.total_output_rows),
            (Err(_), false) => "导入表格".into(),
            (Err(_), true) => "Import Table".into(),
        };
        let (ok, cancel) =
            ui_kit::footer_ok_cancel(ui, &ok_label, ready.is_ok(), pick("取消", "Cancel"));
        if cancel {
            PdfImportEvent::Close
        } else if ok {
            self.error.clear();
            PdfImportEvent::Start
        } else {
            event
        }
    }

    fn file_section(&mut self, ui: &mut egui::Ui) -> bool {
        let mut pick_clicked = false;
        let pal = crate::theme::palette();
        ui_kit::field(ui, pick("PDF 文件", "PDF File"), |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui_kit::compact_button(ui, pick("选择 PDF 文件…", "Choose PDF File…"))
                    .clicked()
                {
                    pick_clicked = true;
                }
                if self.loading_file.is_some() {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(pick("正在读取文件…", "Loading file…"))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                } else if let Some(file) = &self.file {
                    let kb = (file.bytes.len() / 1024).max(1);
                    let total_pages = self
                        .preview
                        .as_ref()
                        .and_then(|p| p.result.as_ref().ok())
                        .map(|p| p.total_pages);
                    let meta = match (total_pages, is_en()) {
                        (Some(n), false) => format!("{} · {kb} KB · 共 {n} 页", file.file_name),
                        (Some(n), true) => format!("{} · {kb} KB · {n} pages", file.file_name),
                        (None, _) => format!("{} · {kb} KB", file.file_name),
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&meta)
                                .size(ui_kit::T_SMALL)
                                .color(pal.text),
                        )
                        .truncate(),
                    )
                    .on_hover_text(file.path.display().to_string());
                } else {
                    ui.label(
                        egui::RichText::new(pick(
                            "支持 PDF 1.4–1.7+ 矢量表格（含中文、合并单元格与跨页续表）",
                            "Supports PDF 1.4–1.7+ vector tables (CJK, merged cells & multi-page)",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                }
            });
        });
        pick_clicked
    }

    fn password_section(&mut self, ui: &mut egui::Ui) {
        let kind = if self.password_wrong {
            ui_kit::StateKind::Error
        } else {
            ui_kit::StateKind::Warn
        };
        let title = if self.password_wrong {
            pick("打开密码不正确", "Incorrect PDF Password")
        } else {
            pick("此 PDF 需要打开密码", "PDF Password Required")
        };
        let detail = if self.password_wrong {
            pick("请核对打开密码后重新点击解锁。", "Check the password and try again.")
        } else {
            pick(
                "请输入该 PDF 的打开口令以解密内容并预览表格。",
                "Enter the PDF open password to decrypt and preview tables.",
            )
        };
        ui_kit::state_banner(ui, kind, title, detail);
        ui_kit::field(ui, pick("打开密码", "Password"), |ui| {
            let input_w = (ui.available_width() - 110.0_f32).clamp(140.0_f32, 320.0_f32);
            ui.allocate_ui(egui::vec2(input_w, 34.0_f32), |ui| {
                let _ = ui_kit::password_input(
                    ui,
                    "pdf_import_password",
                    &mut self.password_draft,
                    pick("输入 PDF 打开密码…", "Enter PDF password…"),
                );
            });
            if ui_kit::compact_primary_button(ui, pick("解锁并解析", "Unlock"))
                .clicked()
            {
                self.options.password = Some(self.password_draft.clone());
                self.error.clear();
            }
        });
    }

    fn options_section(&mut self, ui: &mut egui::Ui) {
        ui_kit::field(ui, pick("页码范围", "Page Range"), |ui| {
            let _ = ui_kit::text_input_sized(
                ui,
                Some(egui::Id::new("pdf_import_page_range")),
                &mut self.options.page_range,
                pick("全部（留空表示全部页，如 1-3, 5）", "All (leave blank, or e.g. 1-3, 5)"),
                egui::vec2(260.0_f32, 26.0_f32),
            );
            if !self.options.page_range.is_empty()
                && ui_kit::small_action(ui, pick("全部", "All")).clicked()
            {
                self.options.page_range.clear();
            }
        });

        ui_kit::field(ui, pick("识别模式", "Table Mode"), |ui| {
            if let Some(m) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.options.mode),
                &[
                    (PdfTableMode::Auto, pick("自动识别", "Auto")),
                    (PdfTableMode::GridLines, pick("按框线", "Grid Lines")),
                    (PdfTableMode::TextLayout, pick("按文字排版", "Text Layout")),
                ],
            ) {
                self.options.mode = m;
                self.error.clear();
            }
        });

        ui_kit::field(ui, pick("多页合并", "Multi-Page"), |ui| {
            if let Some(mp) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.options.multi_page),
                &[
                    (
                        PdfMultiPageMode::MergeIntoOneSheet,
                        pick("合并到一张工作表", "Merge into One Sheet"),
                    ),
                    (
                        PdfMultiPageMode::SeparateSheetPerPage,
                        pick("每页生成独立工作表", "Separate Sheet per Page"),
                    ),
                ],
            ) {
                self.options.multi_page = mp;
                self.error.clear();
            }
        });

        ui_kit::field(ui, pick("解析选项", "Options"), |ui| {
            ui.horizontal_wrapped(|ui| {
                if self.options.multi_page == PdfMultiPageMode::MergeIntoOneSheet {
                    ui_kit::checkbox(
                        ui,
                        &mut self.options.dedup_repeated_headers,
                        pick("自动跳过第 2 页起的重复表头", "Skip repeated headers from page 2"),
                    );
                }
                ui_kit::checkbox(
                    ui,
                    &mut self.options.smart_typing,
                    pick(
                        "智能识别数字、金额与日期（保留前导零与长编号）",
                        "Smart parse numbers, currency & dates (keep leading zeros & long IDs)",
                    ),
                );
            });
        });
    }

    fn output_section(&mut self, ui: &mut egui::Ui) {
        ui_kit::field(ui, pick("输出到", "Output"), |ui| {
            if let Some(t) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.target),
                &[
                    (
                        PdfImportTarget::CurrentWorkbook,
                        pick("导入到当前工作簿", "Current Workbook"),
                    ),
                    (
                        PdfImportTarget::NewWorkbook,
                        pick("新建工作簿", "New Workbook"),
                    ),
                ],
            ) {
                self.target = t;
                self.error.clear();
            }
        });
    }

    fn preview_section(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>, running: bool) {
        let pal = crate::theme::palette();
        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, pick("结构化预览", "Structured Preview"));
            if self.planning.is_some() {
                ui.spinner();
                ui.label(
                    egui::RichText::new(pick("正在解析…", "Parsing…"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
            }
        });

        // Options can change above in this very frame. A handoff must target
        // the same settled scan as a normal import.
        let Some(state) = &self.preview else { return };
        if self.loading_file.is_some() || self.planning.is_some()
            || self.plan_key(view).as_ref() != Some(&state.key)
        {
            return;
        }

        let preview = match &state.result {
            Ok(p) => Arc::clone(p),
            Err(PdfImportError::PasswordRequired | PdfImportError::WrongPassword) => {
                // Already displayed by `password_section` above.
                return;
            }
            Err(e) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("预览未生成", "Preview Unavailable"),
                    &e.to_string(),
                );
                return;
            }
        };

        // 扫描图片页醒目横幅 + 一键转交多模态 AI
        if !preview.scanned_pages.is_empty() {
            let page_labels: Vec<String> = preview
                .scanned_pages
                .iter()
                .take(6)
                .map(|p| format!("{}", p + 1))
                .collect();
            let suffix = if preview.scanned_pages.len() > 6 { "…" } else { "" };
            let detail = if is_en() {
                format!(
                    "Page(s) {}{suffix} appear to be scanned images without vector text. Click below to send directly to Multimodal AI Image-to-Table.",
                    page_labels.join(", ")
                )
            } else {
                format!(
                    "检测到第 {}{suffix} 页为扫描图片页（缺少可提取矢量文字），可一键提取原图并转交多模态 AI 识别表格。",
                    page_labels.join("、")
                )
            };
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                pick(
                    "检测到扫描图片页，点击一键转交多模态 AI 识别…",
                    "Scanned image page detected — send to Multimodal AI…",
                ),
                &detail,
            );
            let mut trigger_page: Option<usize> = None;
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(!running, |ui| {
                    let target_page = self.selected_scanned_idx;
                    let btn_label = if preview.scanned_pages.len() > 1 {
                        if is_en() {
                            format!("Send Page {} to Multimodal AI…", target_page + 1)
                        } else {
                            format!("一键转交第 {} 页至多模态 AI 识别…", target_page + 1)
                        }
                    } else {
                        pick(
                            "一键转交多模态 AI 识别…",
                            "Send to Multimodal AI…",
                        )
                        .to_owned()
                    };
                    if ui_kit::compact_primary_button(ui, &btn_label).clicked() {
                        trigger_page = Some(target_page);
                    }
                    if preview.scanned_pages.len() > 1 {
                        for &sp in preview.scanned_pages.iter().take(8) {
                            let lbl = if is_en() {
                                format!("P{}", sp + 1)
                            } else {
                                format!("第{}页", sp + 1)
                            };
                            if ui_kit::compact_toggle_button(
                                ui,
                                &lbl,
                                sp == self.selected_scanned_idx,
                            )
                            .clicked()
                            {
                                self.selected_scanned_idx = sp;
                            }
                        }
                    }
                });
            });
            if let Some(pi) = trigger_page {
                self.start_scanned_handoff(pi);
            }
        }

        // 页面汇总卡片
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let grid_pages = preview
                .pages
                .iter()
                .filter(|p| !p.rows.is_empty() && p.strategy_used == PdfTableMode::GridLines)
                .count();
            let text_pages = preview
                .pages
                .iter()
                .filter(|p| !p.rows.is_empty() && p.strategy_used == PdfTableMode::TextLayout)
                .count();
            let headline = if is_en() {
                format!(
                    "{}/{} pages selected · {} rows × {} cols · {} sheet(s)",
                    preview.selected_pages.len(),
                    preview.total_pages,
                    preview.total_output_rows,
                    preview.total_output_cols,
                    preview.output_sheet_count
                )
            } else {
                format!(
                    "已选 {}/{} 页 · 预计 {} 行 × {} 列 · 生成 {} 张工作表",
                    preview.selected_pages.len(),
                    preview.total_pages,
                    preview.total_output_rows,
                    preview.total_output_cols,
                    preview.output_sheet_count
                )
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(headline).size(ui_kit::T_BODY));
                if grid_pages > 0 {
                    ui_kit::StatusBadge::new(
                        ui,
                        &if is_en() {
                            format!("Grid: {grid_pages}")
                        } else {
                            format!("框线 {grid_pages} 页")
                        },
                        pal.accent_tint,
                        pal.accent,
                        pal.brand_ink(),
                        true,
                    )
                    .show(ui);
                }
                if text_pages > 0 {
                    ui_kit::StatusBadge::new(
                        ui,
                        &if is_en() {
                            format!("Layout: {text_pages}")
                        } else {
                            format!("排版 {text_pages} 页")
                        },
                        pal.surface_subtle(),
                        pal.card_border,
                        pal.text,
                        true,
                    )
                    .show(ui);
                }
            });
            if preview.skipped_repeated_header_rows > 0 {
                let note = if is_en() {
                    format!(
                        "Automatically skipped {} repeated header row(s) across pages",
                        preview.skipped_repeated_header_rows
                    )
                } else {
                    format!(
                        "已自动跳过 {} 行跨页重复表头",
                        preview.skipped_repeated_header_rows
                    )
                };
                ui.label(
                    egui::RichText::new(note)
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
            }
            for w in preview.warnings.iter().take(2) {
                ui.label(
                    egui::RichText::new(w)
                        .size(ui_kit::T_SMALL)
                        .color(pal.warn_fg),
                );
            }
        });

        // 前 8 行 × 8 列结构化预览表
        if !preview.preview_rows.is_empty() {
            let n_cols = preview
                .preview_rows
                .iter()
                .map(Vec::len)
                .max()
                .unwrap_or(0)
                .min(8);
            if n_cols > 0 {
                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::style_list_scrollbar(ui);
                    let row_h = 22.0;
                    let row_label_w = 26.0;
                    let gap = 2.0;
                    egui::ScrollArea::both()
                        .id_salt("pdf_preview_grid_scroll")
                        .max_height(9.0 * (row_h + gap))
                        .min_scrolled_height(96.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().interact_size.y = row_h;
                            ui.spacing_mut().item_spacing = egui::Vec2::splat(gap);
                            let col_w = ui_kit::preview_column_width(
                                ui, n_cols, row_label_w, gap, 74.0, 160.0,
                            );
                            // 列字母头
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(row_label_w, row_h),
                                    egui::Layout::centered_and_justified(
                                        egui::Direction::LeftToRight,
                                    ),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new("#")
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                    },
                                );
                                for c in 0..n_cols {
                                    let lbl = col_label(c as u32);
                                    let (rect, _) = ui.allocate_exact_size(
                                        egui::vec2(col_w, row_h),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().rect_filled(rect, 2.0_f32, pal.surface_subtle());
                                    ui.painter().text(
                                        rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        lbl,
                                        egui::FontId::proportional(ui_kit::T_SMALL),
                                        pal.text_weak,
                                    );
                                }
                            });
                            // 数据预览行（最多 8 行）
                            for (r_idx, row) in preview.preview_rows.iter().take(8).enumerate() {
                                let row_bg = if r_idx == 0 {
                                    pal.accent_tint
                                } else if r_idx % 2 == 1 {
                                    pal.card_bg
                                } else {
                                    pal.surface_subtle()
                                };
                                ui.horizontal(|ui| {
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(row_label_w, row_h),
                                        egui::Layout::centered_and_justified(
                                            egui::Direction::LeftToRight,
                                        ),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(format!("{}", r_idx + 1))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                        },
                                    );
                                    for c in 0..n_cols {
                                        let cell_text = row
                                            .get(c)
                                            .map(|s| s.replace('\n', " ↵ "))
                                            .unwrap_or_default();
                                        let (rect, resp) = ui.allocate_exact_size(
                                            egui::vec2(col_w, row_h),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().rect_filled(rect, 2.0_f32, row_bg);
                                        let mut child = ui.new_child(
                                            egui::UiBuilder::new()
                                                .max_rect(rect.shrink2(egui::vec2(4.0_f32, 0.0_f32)))
                                                .layout(egui::Layout::left_to_right(
                                                    egui::Align::Center,
                                                )),
                                        );
                                        let rt = egui::RichText::new(&cell_text)
                                            .size(ui_kit::T_SMALL)
                                            .color(if r_idx == 0 {
                                                pal.brand_ink()
                                            } else {
                                                pal.text
                                            });
                                        child.add(egui::Label::new(rt).truncate());
                                        if !cell_text.is_empty() {
                                            resp.on_hover_text(&cell_text);
                                        }
                                    }
                                });
                            }
                        });
                });
            }
        }
    }

    #[cfg(test)]
    pub(super) fn settle(&mut self, view: &SplitView<'_>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            self.poll_loading();
            if self.loading_file.is_none() {
                self.refresh_preview(view);
            }
            if (self.loading_file.is_none() && self.planning.is_none())
                || std::time::Instant::now() > deadline
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[cfg(test)]
    pub(super) fn wait_exec(&mut self) -> Result<PdfImportOutput, String> {
        let job = self.exec_job.take().ok_or("no active pdf import job")?;
        job.job.wait()
    }

    #[cfg(test)]
    pub(super) fn preview_result(
        &self,
    ) -> Option<&Result<Arc<PdfDocumentPreview>, PdfImportError>> {
        self.preview.as_ref().map(|p| &p.result)
    }

    #[cfg(test)]
    pub(super) fn has_exec_job(&self) -> bool {
        self.exec_job.is_some()
    }

    #[cfg(test)]
    pub(super) fn preview_runs(&self) -> usize {
        self.preview_runs
    }

    #[cfg(test)]
    pub(super) fn trigger_scanned_handoff_for_test(&mut self, page_index: usize) -> PdfImportEvent {
        self.start_scanned_handoff(page_index);
        self.handoff_job.take().unwrap().wait().unwrap()
    }
}

fn done_message(target: PdfImportTarget, res: &PdfImportResult) -> String {
    let n_sheets = res.sheets.len();
    match (target, is_en()) {
        (PdfImportTarget::NewWorkbook, false) => format!(
            "已在新工作簿导入 PDF 表格（{n_sheets} 张表，共 {} 行）",
            res.total_rows
        ),
        (PdfImportTarget::NewWorkbook, true) => format!(
            "Imported PDF into new workbook ({n_sheets} sheet(s), {} rows)",
            res.total_rows
        ),
        (PdfImportTarget::CurrentWorkbook, false) => format!(
            "已导入 PDF 表格（{n_sheets} 张表，共 {} 行）",
            res.total_rows
        ),
        (PdfImportTarget::CurrentWorkbook, true) => format!(
            "Imported PDF table ({n_sheets} sheet(s), {} rows)",
            res.total_rows
        ),
    }
}

#[cfg(test)]
mod scan_handoff {
    #[cfg(test)]
    mod m5p2a_k;
    use super::*;
    use std::time::{Duration, Instant};

    fn objvec(objs: Vec<Vec<u8>>) -> Vec<u8> {
        use std::io::Write;
        let mut bytes = b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let mut offsets = Vec::new();
        for (i, b) in objs.iter().enumerate() {
            offsets.push(bytes.len());
            writeln!(bytes, "{} 0 obj", i + 1).unwrap();
            bytes.extend(b);
            bytes.extend(b"\nendobj\n");
        }
        let at = bytes.len();
        writeln!(bytes, "xref\n0 {}\n0000000000 65535 f ", objs.len() + 1).unwrap();
        for off in offsets {
            writeln!(bytes, "{off:010} 00000 n ").unwrap();
        }
        writeln!(
            bytes,
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{at}\n%%EOF",
            objs.len() + 1
        )
        .unwrap();
        bytes
    }
    fn stream(extra: &str, bytes: &[u8]) -> Vec<u8> {
        let mut v = format!("<< {extra} /Length {} >>\nstream\n", bytes.len()).into_bytes();
        v.extend(bytes);
        v.extend(b"\nendstream");
        v
    }
    fn scan(extra: &str, rows: Vec<Vec<u8>>) -> Vec<u8> {
        let pg = rows.len();
        let ids = (0..pg)
            .map(|i| format!("{} 0 R", 3 + 3 * i))
            .collect::<Vec<_>>()
            .join(" ");
        let mut objs = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            format!("<< /Type /Pages /Kids [{ids}] /Count {pg} >>").into_bytes(),
        ];
        for (i, data) in rows.into_iter().enumerate() {
            objs.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 512 128] /Resources << /XObject << /PagePic {} 0 R >> >> /Contents {} 0 R >>",5+3*i,4+3*i).into_bytes());
            objs.push(stream("", b"q 512 0 0 128 0 0 cm /PagePic Do Q"));
            objs.push(stream(&format!("/Type /XObject /Subtype /Image /Width 128 /Height 32 /ColorSpace /DeviceGray /BitsPerComponent 1 {extra}"),&data));
        }
        objvec(objs)
    }
    fn button(o: &egui::FullOutput, n: &str) -> Option<egui::Pos2> {
        fn walk(s: &egui::Shape, n: &str) -> Option<egui::Pos2> {
            match s {
                egui::Shape::Text(t) if t.galley.text() == n => Some(t.pos + t.galley.size() * 0.5),
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, n)),
                _ => None,
            }
        }
        o.shapes.iter().find_map(|s| walk(&s.shape, n))
    }

    fn frame(
        ctx: &egui::Context,
        p: &mut PdfImportPanel,
        v: &SplitView<'_>,
        ev: Vec<egui::Event>,
    ) -> (egui::FullOutput, PdfImportEvent) {
        let mut event = PdfImportEvent::None;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1800., 1500.),
                )),
                events: ev,
                ..Default::default()
            },
            |ctx| {
                event = p.show(ctx, v);
            },
        );
        (out, event)
    }
    fn panel(data: Vec<u8>) -> PdfImportPanel {
        let mut p = PdfImportPanel::new(None);
        p.install_loaded_file(LoadedPdfFile {
            path: "synthetic.pdf".into(),
            file_name: "synthetic.pdf".into(),
            file_stem: "synthetic".into(),
            bytes: Arc::new(data),
            generation: 1,
        });
        p
    }

    fn attempt(
        ctx: &egui::Context,
        p: &mut PdfImportPanel,
        v: &SplitView<'_>,
        expected: Option<u8>,
    ) {
        for _ in 0..5 {
            let _ = frame(ctx, p, v, vec![]);
        }
        let (o, _) = frame(ctx, p, v, vec![]);
        let pos =
            button(&o, "一键转交多模态 AI 识别…").or_else(|| button(&o, "Send to Multimodal AI…"));
        let Some(pos) = pos else {
            assert!(expected.is_none());
            return;
        };
        let mouse = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = frame(ctx, p, v, vec![egui::Event::PointerMoved(pos)]);
        let _ = frame(ctx, p, v, vec![mouse(true)]);
        let (_, mut result) = frame(ctx, p, v, vec![mouse(false)]);
        let Some(expected) = expected else {
            assert!(
                p.handoff_job.is_none(),
                "page 1 raster must not start while page 2 is pending"
            );
            assert!(!matches!(
                result,
                PdfImportEvent::HandoffScannedImage { .. }
            ));
            return;
        };
        let end = Instant::now() + Duration::from_secs(4);
        while p.handoff_job.is_some() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(4));
            result = frame(ctx, p, v, vec![]).1;
        }
        let PdfImportEvent::HandoffScannedImage { png_or_jpeg, label } = result else {
            panic!("no raster")
        };
        assert!(label.contains(if expected == 0 {
            "第 1 页"
        } else {
            "第 2 页"
        }));
        let pix = image::load_from_memory(&png_or_jpeg)
            .unwrap()
            .to_luma8()
            .get_pixel(0, 0)
            .0[0];
        assert_eq!(pix, expected);
    }
    #[test]
    fn page_range_and_handoff_share_one_settled_scan() {
        let _iso = crate::test_env::TestEnv::new("pdf-handoff-owner");
        let _display_guard = _iso.chinese_controls();

        let w = Workbook::new_blank();
        let v = SplitView {
            book: &w,
            room: false,
            recalc: false,
        };
        for mode in ["first", "changed", "delayed"] {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::font_defs());
            let mut p = panel(scan("", vec![vec![0; 512], vec![255; 512]]));
            p.options.page_range = "1".into();
            p.settle(&v);
            if mode == "first" {
                attempt(&ctx, &mut p, &v, Some(0));
                continue;
            }
            p.options.page_range = "2".into();
            if mode == "delayed" {
                let (tx, rx) = std::sync::mpsc::channel::<()>();
                let k = p.plan_key(&v).unwrap();
                let opts = k.options.clone();
                let bytes = p.file.as_ref().unwrap().bytes.clone();
                p.planning = Some((
                    k,
                    SplitJob::spawn(move |ctl| {
                        rx.recv_timeout(Duration::from_secs(10)).unwrap();
                        Ok(pdf_import::inspect_pdf(&bytes, &opts, ctl))
                    }),
                ));
                attempt(&ctx, &mut p, &v, None);
                assert!(p.planning.is_some() && p.blocker(&v).is_err());
                tx.send(()).unwrap();
            }
            p.settle(&v);
            attempt(&ctx, &mut p, &v, Some(255));
        }
    }
}
