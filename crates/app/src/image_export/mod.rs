//! 导出高清图片工作台 UI 与多标签后台任务状态管理（零 `SheetApp` 耦合）。
//!
//! 严格遵循 `ui_kit` 统一组件规范与 M7/M9 文档身份隔离：
//! - 所有按钮、下拉框、输入框、滑杆、进度条、提示横幅、分段胶囊均复用 `crate::ui_kit`；
//! - 所有 `egui::ScrollArea` 均显式 `.auto_shrink([false, false])`；
//! - 支持三模式切换（整表高清长图 / 选区高清图 + 剪贴板 / 全部页批量导出 PNG & JPG）、
//!   实时像素与内存安全预估、网格线/行号列标/水印快速切换、后台非阻塞进度条与取消、
//!   以及切标签/关文档的严格 `doc_uid` 隔离。

pub(crate) mod engine;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::PathBuf;

use eframe::egui::{self, Vec2};
use sheetcore::Workbook;
use sheetcore::xlsx::SaveTarget;

use crate::i18n::{is_en, pick};
use crate::ui_kit;

pub(crate) use engine::{
    BatchScope, ClarityTier, ExportDestination, ExportEstimate, ImageExportConfig, ImageExportJob,
    ImageExportMode, ImageExportOutcome, ImageExportRequest, ImageFormat, PaddingPreset,
    POLL_INTERVAL, compute_export_estimate, default_single_filename, open_file_in_shell,
    reveal_in_explorer, spawn_image_export,
};

/// 宿主每帧传入弹窗的只读文档视图（零 `SheetApp` 依赖）。
pub(crate) struct ImageExportView<'a> {
    pub doc_uid: u64,
    pub doc_gen: u64,
    pub wb_epoch: u64,
    pub wb: &'a Workbook,
    pub sheet_idx: usize,
    pub sel_rects: Vec<(u32, u32, u32, u32)>,
    pub needs_formula_refresh: bool,
    pub default_folder: Option<PathBuf>,
}

/// 弹窗向宿主（`print_studio.rs`）回传的交互意图。
pub(crate) enum ImageExportEvent {
    None,
    Close,
    RunInBackground,
    PickBatchFolder,
    StartSingleSave,
    StartClipboardCopy,
    StartBatchFolder,
    OpenFile(PathBuf),
    RevealPath(PathBuf),
}

#[derive(Clone, PartialEq)]
struct EstimateCacheKey {
    doc_uid: u64,
    workbook_generation: Option<(u64, bool)>,
    wb_epoch: u64,
    sheet_id: u64,
    sheet_count: usize,
    cell_rev: u64,
    rows_rev: u64,
    cols_rev: u64,
    hidden_rows_rev: u64,
    hidden_rows_user_rev: u64,
    hidden_cols_rev: u64,
    merges_rev: u64,
    sel_rects: Vec<(u32, u32, u32, u32)>,
    batch_folder: Option<PathBuf>,
    config: ImageExportConfig,
}

/// 每个文档允许同时在后台运行的图片导出任务上限，防止无限并发占用内存。
pub(crate) const MAX_BG_JOBS_PER_DOC: usize = 4;

/// 驻留在 `PrintStudioState`（仅占 1 个 `Option<Box<...>>` 指针，8 字节）的图片导出状态容器：
/// - `panel` 为当前活动文档打开的弹窗；
/// - `bg_jobs` 按 `doc_uid` 隔离各标签页的后台导出任务队列（同文档并发转入后台不覆盖/静默取消前序任务，
///   切标签不中断、不跨页串扰，关标签 `Drop` 自动取消）。
#[derive(Default)]
pub(crate) struct ImageExportState {
    pub(crate) panel: Option<ImageExportPanel>,
    pub(crate) bg_jobs: HashMap<u64, Vec<ImageExportJob>>,
}

impl ImageExportState {
    #[inline]
    pub(crate) fn has_open_dialog(&self) -> bool {
        self.panel.is_some()
    }

    #[inline]
    pub(crate) fn bg_job_count_for(&self, doc_uid: u64) -> usize {
        self.bg_jobs.get(&doc_uid).map_or(0, Vec::len)
    }

    #[inline]
    pub(crate) fn has_active_job_for(&self, doc_uid: u64) -> bool {
        self.bg_job_count_for(doc_uid) > 0
            || self
                .panel
                .as_ref()
                .is_some_and(|p| p.doc_uid == doc_uid && p.job.is_some())
    }

    /// 追加托管一个后台导出任务，绝不覆盖或静默取消同一 `doc_uid` 已在运行的任务。
    pub(crate) fn push_bg_job(&mut self, job: ImageExportJob) {
        self.bg_jobs.entry(job.doc_uid).or_default().push(job);
    }

    /// 切换文档标签时关闭当前模态弹窗；若存在正在运行的导出任务，将其无缝托管至 `bg_jobs[doc_uid]`，
    /// 保证原文档导出不中断且绝不把提示/错误泄漏到新文档标签。
    pub(crate) fn on_doc_switch_reset(&mut self) {
        if let Some(mut panel) = self.panel.take()
            && let Some(job) = panel.job.take()
        {
            self.push_bg_job(job);
        }
    }

    /// 关闭文档标签时立即取消并清理归属 `doc_uid` 的弹窗与后台任务（`Drop` 触发取消与临时文件回收）。
    pub(crate) fn forget_document(&mut self, doc_uid: u64) {
        self.bg_jobs.remove(&doc_uid);
        if self.panel.as_ref().is_some_and(|p| p.doc_uid == doc_uid) {
            self.panel = None;
        }
    }

    /// 轮询全部后台托管的图片导出任务，返回已完成的 `(doc_uid, Result<ImageExportOutcome, String>)`。
    pub(crate) fn poll_bg_jobs(
        &mut self,
        ctx: &egui::Context,
    ) -> Vec<(u64, Result<ImageExportOutcome, String>)> {
        if self.bg_jobs.is_empty() {
            return Vec::new();
        }
        let mut finished = Vec::new();
        for (&uid, jobs) in &mut self.bg_jobs {
            jobs.retain(|job| {
                if let Some(res) = job.poll() {
                    finished.push((uid, res));
                    false
                } else {
                    true
                }
            });
        }
        self.bg_jobs.retain(|_, jobs| !jobs.is_empty());
        if !self.bg_jobs.is_empty() {
            ctx.request_repaint_after(POLL_INTERVAL);
        }
        if !finished.is_empty() {
            ctx.request_repaint();
        }
        finished
    }
}

/// 高清图片导出弹窗面板
pub(crate) struct ImageExportPanel {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) config: ImageExportConfig,
    pub(crate) batch_folder: Option<PathBuf>,
    pub(crate) watermark_expanded: bool,
    estimate_cache: Option<(EstimateCacheKey, ExportEstimate)>,
    pub(crate) job: Option<ImageExportJob>,
    pub(crate) last_result: Option<ImageExportOutcome>,
    pub(crate) error: String,
}

impl ImageExportPanel {
    pub(crate) fn new(view: &ImageExportView<'_>, mode: ImageExportMode) -> Self {
        let sheet = view.wb.sheet(view.sheet_idx);
        let config = ImageExportConfig::from_sheet(sheet, mode);
        let watermark_expanded = config.enable_watermark;
        Self {
            doc_uid: view.doc_uid,
            wb_epoch: view.wb_epoch,
            config,
            batch_folder: view.default_folder.clone(),
            watermark_expanded,
            estimate_cache: None,
            job: None,
            last_result: None,
            error: String::new(),
        }
    }

    #[inline]
    pub(crate) fn matches_doc(&self, doc_uid: u64, wb_epoch: u64) -> bool {
        self.doc_uid == doc_uid && self.wb_epoch == wb_epoch
    }

    fn make_estimate_key(&self, view: &ImageExportView<'_>) -> EstimateCacheKey {
        let sh = view.wb.sheet(view.sheet_idx);
        // Batch pagination reads every visible sheet. A change elsewhere in the
        // document invalidates the estimate without walking all sheets every frame.
        let whole_book = self.config.mode == ImageExportMode::BatchPages
            && self.config.batch_scope == BatchScope::WholeWorkbook;
        EstimateCacheKey {
            doc_uid: view.doc_uid,
            workbook_generation: whole_book.then_some((view.doc_gen, view.needs_formula_refresh)),
            wb_epoch: view.wb_epoch,
            sheet_id: sh.identity,
            sheet_count: view.wb.sheets.len(),
            cell_rev: sh.cell_revision(),
            rows_rev: sh.rows.revision(),
            cols_rev: sh.cols.revision(),
            hidden_rows_rev: sh.hidden_rows.revision(),
            hidden_rows_user_rev: sh.hidden_rows_user.revision(),
            hidden_cols_rev: sh.hidden_cols.revision(),
            merges_rev: sh.merges_revision(),
            sel_rects: view.sel_rects.clone(),
            batch_folder: self.batch_folder.clone(),
            config: self.config.clone(),
        }
    }

    fn current_estimate(&mut self, view: &ImageExportView<'_>) -> ExportEstimate {
        let key = self.make_estimate_key(view);
        if let Some((cached_key, cached_est)) = &self.estimate_cache
            && *cached_key == key
        {
            return cached_est.clone();
        }
        let est = compute_export_estimate(
            view.wb,
            view.sheet_idx,
            &view.sel_rects,
            &self.config,
            self.batch_folder.as_deref(),
        );
        self.estimate_cache = Some((key, est.clone()));
        est
    }

    pub(crate) fn start_single_file(&mut self, view: &ImageExportView<'_>, target: SaveTarget) {
        self.error.clear();
        self.last_result = None;
        self.job = Some(spawn_image_export(ImageExportRequest {
            doc_uid: view.doc_uid,
            book: view.wb.clone(),
            sheet_idx: view.sheet_idx,
            sel_rects: view.sel_rects.clone(),
            needs_formula_refresh: view.needs_formula_refresh,
            config: self.config.clone(),
            dest: ExportDestination::SingleFile(target),
            #[cfg(test)]
            test_on_step: None,
        }));
    }

    pub(crate) fn start_clipboard(&mut self, view: &ImageExportView<'_>) {
        self.error.clear();
        self.last_result = None;
        self.job = Some(spawn_image_export(ImageExportRequest {
            doc_uid: view.doc_uid,
            book: view.wb.clone(),
            sheet_idx: view.sheet_idx,
            sel_rects: view.sel_rects.clone(),
            needs_formula_refresh: view.needs_formula_refresh,
            config: self.config.clone(),
            dest: ExportDestination::Clipboard,
            #[cfg(test)]
            test_on_step: None,
        }));
    }

    pub(crate) fn start_batch_folder(&mut self, view: &ImageExportView<'_>) {
        let Some(folder) = self.batch_folder.clone() else {
            self.error = pick("请选择输出文件夹", "Please choose an output folder").into();
            return;
        };
        self.error.clear();
        self.last_result = None;
        self.job = Some(spawn_image_export(ImageExportRequest {
            doc_uid: view.doc_uid,
            book: view.wb.clone(),
            sheet_idx: view.sheet_idx,
            sel_rects: view.sel_rects.clone(),
            needs_formula_refresh: view.needs_formula_refresh,
            config: self.config.clone(),
            dest: ExportDestination::BatchFolder(folder),
            #[cfg(test)]
            test_on_step: None,
        }));
    }

    /// 轮询弹窗内任务进度并渲染窗口，返回需要宿主响应的事件和刚完成的导出摘要。
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        view: &ImageExportView<'_>,
    ) -> (ImageExportEvent, Option<String>) {
        let mut finished_status: Option<String> = None;
        if let Some(job) = &self.job {
            match job.poll() {
                None => ctx.request_repaint_after(POLL_INTERVAL),
                Some(Ok(ImageExportOutcome::Cancelled)) => {
                    self.job = None;
                    finished_status = Some(ImageExportOutcome::Cancelled.summary_message());
                }
                Some(Ok(outcome)) => {
                    self.job = None;
                    finished_status = Some(outcome.summary_message());
                    self.last_result = Some(outcome);
                    self.error.clear();
                }
                Some(Err(err)) => {
                    let cancelled = job.ctl.is_cancelled();
                    self.job = None;
                    if cancelled {
                        finished_status = Some(ImageExportOutcome::Cancelled.summary_message());
                    } else {
                        self.error = err;
                    }
                }
            }
        }

        let est = self.current_estimate(view);
        let en = is_en();
        let tr = pick;
        let win_w = if en { 610.0_f32 } else { 580.0_f32 };
        let mut open = true;
        let mut event = ImageExportEvent::None;

        ui_kit::window(ctx, tr("导出高清图片", "Export HD Image"), win_w)
            .id_salt("image_export_dialog")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .scrollable(false)
            .show(ctx, |ui| {
                event = self.render_body(ui, view, &est);
            });

        if !open && matches!(event, ImageExportEvent::None) {
            if let Some(job) = &self.job {
                job.ctl.cancel();
            }
            event = ImageExportEvent::Close;
        }
        (event, finished_status)
    }

    fn render_body(
        &mut self,
        ui: &mut egui::Ui,
        view: &ImageExportView<'_>,
        est: &ExportEstimate,
    ) -> ImageExportEvent {
        let pal = crate::theme::palette();
        let en = is_en();
        let tr = pick;
        let running = self.job.is_some();
        let mut event = ImageExportEvent::None;

        ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);

        // 顶部三大导出模式切换
        ui.add_enabled_ui(!running, |ui| {
            if let Some(mode) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.config.mode),
                &[
                    (
                        ImageExportMode::SheetLongImage,
                        tr("整表高清长图", "Sheet Long Image"),
                    ),
                    (
                        ImageExportMode::SelectionImage,
                        tr("当前选区高清图", "Selection Image"),
                    ),
                    (
                        ImageExportMode::BatchPages,
                        tr("全部页批量导出", "Batch Export Pages"),
                    ),
                ],
            ) {
                self.config.mode = mode;
                self.error.clear();
                self.last_result = None;
            }
        });

        // 模式栏可能换行。按剩余空间分配表单，运行时还需放下进度条及其行间距。
        let progress_h = if running { 17.0 + ui.spacing().item_spacing.y } else { 0.0 };
        let body_max_h = (ui_kit::body_height_above_footer(ui) - progress_h).max(1.0);
        ui.scope(|ui| {
            let orig_widgets = ui.visuals().widgets.clone();
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("image_export_body")
                .max_height(body_max_h)
                .min_scrolled_height(0.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.visuals_mut().widgets = orig_widgets;
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);

                    ui.add_enabled_ui(!running, |ui| {
                        // 卡片 1：范围与命名
                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                            if self.render_scope_card(ui, view, est) {
                                event = ImageExportEvent::PickBatchFolder;
                            }
                        });

                        // 卡片 2：格式、清晰度与尺寸预估
                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                            self.render_quality_card(ui, est);
                        });

                        // 卡片 3：显示元素与水印
                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                            self.render_visual_and_watermark_card(ui);
                        });
                    });

                    // 完成结果与快捷打开动作
                    if let Some(res) = self.last_result.clone() {
                        self.render_completed_banner(ui, &res, &mut event);
                    }

                    // 错误横幅
                    if !self.error.is_empty() {
                        ui_kit::state_banner(
                            ui,
                            ui_kit::StateKind::Error,
                            tr("图片导出失败", "Image export failed"),
                            &self.error,
                        );
                    }
                    ui_kit::scroll_to_focused_control(ui);
                });
        });

        // 运行中进度条与取消 / 后台运行底栏
        if let Some(job) = &self.job {
            let (done, total, stage) = job.ctl.progress();
            let cancelled = job.ctl.is_cancelled();
            let fraction = if total == 0 {
                0.0
            } else {
                done as f32 / total as f32
            };
            let label = if cancelled {
                tr("正在取消并清理临时文件…", "Cancelling and cleaning up…").to_owned()
            } else if !stage.is_empty() {
                stage
            } else if total > 0 {
                format!("{} {done}/{total}", tr("正在导出", "Exporting"))
            } else {
                tr("正在准备导出…", "Preparing export…").to_owned()
            };
            ui_kit::progress_bar(ui, fraction, &label);
            let can_cancel = !cancelled;
            ui_kit::footer_split(
                ui,
                |ui| {
                    if ui
                        .add_enabled_ui(can_cancel, |ui| {
                            ui_kit::secondary_button(ui, tr("转入后台", "Run in Background"))
                        })
                        .inner
                        .clicked()
                    {
                        event = ImageExportEvent::RunInBackground;
                    }
                },
                |ui| {
                    if ui
                        .add_enabled_ui(can_cancel, |ui| {
                            ui_kit::secondary_button(ui, tr("取消导出", "Cancel Export"))
                        })
                        .inner
                        .clicked()
                    {
                        job.ctl.cancel();
                    }
                },
            );
            return event;
        }

        // 底部确认/取消动作栏
        let ready = est.blocker.is_none();
        let dismiss_lbl = if self.last_result.is_some() {
            tr("关闭", "Close")
        } else {
            tr("取消", "Cancel")
        };

        if self.config.mode == ImageExportMode::SelectionImage {
            let can_clip = ready && !est.over_clipboard_cap;
            let mut left_ev = ImageExportEvent::None;
            let mut right_ev = ImageExportEvent::None;
            ui_kit::footer_split(
                ui,
                |ui| {
                    let clip_btn = ui
                        .add_enabled_ui(can_clip, |ui| {
                            ui_kit::secondary_button(
                                ui,
                                tr("复制到剪贴板", "Copy to Clipboard"),
                            )
                        })
                        .inner;
                    if can_clip && clip_btn.clicked() {
                        left_ev = ImageExportEvent::StartClipboardCopy;
                    } else if !can_clip && est.over_clipboard_cap {
                        clip_btn.on_disabled_hover_text(tr(
                            "选区像素超过剪贴板安全上限，请降低清晰度或导出为图片文件",
                            "Selection pixels exceed clipboard safety cap; lower clarity or save to file",
                        ));
                    }
                },
                |ui| {
                    if ui_kit::secondary_button(ui, dismiss_lbl).clicked() {
                        right_ev = ImageExportEvent::Close;
                    }
                    let save_btn = ui
                        .add_enabled_ui(ready, |ui| {
                            ui_kit::primary_button(
                                ui,
                                tr("导出选区图片…", "Export Selection…"),
                            )
                        })
                        .inner;
                    if ready && save_btn.clicked() {
                        right_ev = ImageExportEvent::StartSingleSave;
                    }
                },
            );
            if !matches!(right_ev, ImageExportEvent::None) {
                return right_ev;
            }
            if !matches!(left_ev, ImageExportEvent::None) {
                return left_ev;
            }
            return event;
        }

        let primary_label = match self.config.mode {
            ImageExportMode::SheetLongImage => tr("导出高清长图…", "Export Long Image…").to_owned(),
            ImageExportMode::SelectionImage => tr("导出选区图片…", "Export Selection…").to_owned(),
            ImageExportMode::BatchPages => {
                if est.batch_page_count > 0 {
                    if en {
                        format!("Batch Export {} Pages", est.batch_page_count)
                    } else {
                        format!("批量导出 {} 页", est.batch_page_count)
                    }
                } else {
                    tr("开始批量导出", "Start Batch Export").to_owned()
                }
            }
        };
        let (ok, cancel) = ui_kit::footer_ok_cancel(ui, &primary_label, ready, dismiss_lbl);
        if cancel {
            ImageExportEvent::Close
        } else if ok {
            match self.config.mode {
                ImageExportMode::BatchPages => ImageExportEvent::StartBatchFolder,
                ImageExportMode::SheetLongImage | ImageExportMode::SelectionImage => {
                    ImageExportEvent::StartSingleSave
                }
            }
        } else {
            event
        }
    }

    /// 返回是否点击了「选择文件夹」。
    fn render_scope_card(
        &mut self,
        ui: &mut egui::Ui,
        view: &ImageExportView<'_>,
        est: &ExportEstimate,
    ) -> bool {
        let pal = crate::theme::palette();
        let en = is_en();
        let tr = pick;
        let mut pick_folder = false;

        match self.config.mode {
            ImageExportMode::SheetLongImage => {
                ui_kit::dialog_section_title(ui, tr("导出范围（无缝高清长图）", "Scope (Seamless Long Image)"));
                let sheet_name = view.wb.sheet(view.sheet_idx).name.as_str();
                ui_kit::field(ui, tr("当前工作表", "Active Sheet"), |ui| {
                    ui.label(
                        egui::RichText::new(format!("{sheet_name}  ·  {}", est.bounds_label))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text),
                    );
                });
                self.render_padding_row(ui);
            }
            ImageExportMode::SelectionImage => {
                ui_kit::dialog_section_title(ui, tr("导出范围（当前选区）", "Scope (Current Selection)"));
                ui_kit::field(ui, tr("选区范围", "Selection"), |ui| {
                    let desc = if est.merged_sel_count > 1 {
                        if en {
                            format!(
                                "Merged {} selections → {}",
                                est.merged_sel_count, est.bounds_label
                            )
                        } else {
                            format!(
                                "已合并 {} 个选区包围盒 → {}",
                                est.merged_sel_count, est.bounds_label
                            )
                        }
                    } else {
                        est.bounds_label.clone()
                    };
                    ui.label(egui::RichText::new(desc).size(ui_kit::T_SMALL).color(pal.text));
                });
                if est.trimmed_empty_tail || est.expanded_for_merges {
                    let mut notes = Vec::new();
                    if est.trimmed_empty_tail {
                        notes.push(tr("已自动裁剪整行/整列空白尾部", "Trimmed empty full-axis tail"));
                    }
                    if est.expanded_for_merges {
                        notes.push(tr("已自动扩展以完整覆盖跨界合并格", "Expanded for boundary merges"));
                    }
                    ui.label(
                        egui::RichText::new(notes.join(" · "))
                            .size(11.0)
                            .color(pal.text_weak),
                    );
                }
                self.render_padding_row(ui);
            }
            ImageExportMode::BatchPages => {
                ui_kit::dialog_section_title(ui, tr("批量分页与输出目录", "Batch Paging & Output Folder"));
                let visible_sheets = view.wb.sheets.iter().filter(|s| !s.hidden).count().max(1);
                let wb_lbl = if en {
                    format!("Whole Workbook ({visible_sheets})")
                } else {
                    format!("整个工作簿（{visible_sheets} 张可见表）")
                };
                ui_kit::field(ui, tr("导出范围", "Scope"), |ui| {
                    if let Some(scope) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.config.batch_scope),
                        &[
                            (BatchScope::ActiveSheet, tr("当前工作表", "Active Sheet")),
                            (BatchScope::WholeWorkbook, wb_lbl.as_str()),
                        ],
                    ) {
                        self.config.batch_scope = scope;
                        self.error.clear();
                    }
                });
                if self.config.batch_scope == BatchScope::ActiveSheet {
                    ui_kit::field(ui, tr("页码范围", "Page Range"), |ui| {
                        let _ = ui_kit::singleline_input(
                            ui,
                            &mut self.config.batch_page_range,
                            220.0,
                            tr("留空导出全部页，如 1, 3-5", "Blank = all pages, e.g. 1, 3-5"),
                        );
                        if est.batch_page_count > 0 {
                            ui.label(
                                egui::RichText::new(if en {
                                    format!("{} pages", est.batch_page_count)
                                } else {
                                    format!("共 {} 页", est.batch_page_count)
                                })
                                .size(11.0)
                                .color(pal.text_weak),
                            );
                        }
                    });
                }
                ui_kit::field(ui, tr("输出文件夹", "Output Folder"), |ui| {
                    if ui_kit::compact_button(ui, tr("选择…", "Browse…")).clicked() {
                        pick_folder = true;
                    }
                    if let Some(folder) = &self.batch_folder {
                        let path_s = folder.display().to_string();
                        ui.label(crate::small_dialogs::elide_middle(&path_s, 44))
                            .on_hover_text(&path_s);
                    } else {
                        ui.label(
                            egui::RichText::new(tr("未选择（自动新建子目录，不覆盖已有目录）", "Not selected (creates a new subfolder safely)"))
                                .size(11.0)
                                .color(pal.text_weak),
                        );
                    }
                });
                ui_kit::field(ui, tr("命名模板", "Name Template"), |ui| {
                    let _ = ui_kit::text_input_sized(
                        ui,
                        None,
                        &mut self.config.batch_name_template,
                        if en { "{sheet}_Page{page}" } else { "{表名}_第{页码}页" },
                        Vec2::new(200.0, 26.0),
                    );
                    for (tok, lbl) in [
                        (tr("{表名}", "{sheet}"), tr("表名", "Sheet")),
                        (tr("{页码}", "{page}"), tr("页码", "Page")),
                        (tr("{工作簿}", "{workbook}"), tr("工作簿", "Book")),
                        (tr("{序号}", "{index}"), tr("序号", "No.")),
                    ] {
                        if ui_kit::action_chip(ui, lbl, false).clicked() {
                            self.config.batch_name_template.push_str(tok);
                        }
                    }
                });
                if let Some(sample) = &est.sample_filename {
                    ui.label(
                        egui::RichText::new(if en {
                            format!("Sample file: {sample}  ·  Creates subfolder automatically (never overwrites)")
                        } else {
                            format!("命名示例：{sample}  ·  自动新建子目录落盘，防覆盖已有文件")
                        })
                        .size(11.0)
                        .color(pal.text_weak),
                    );
                }
            }
        }

        if est.skipped_hidden_rows > 0 {
            ui.label(
                egui::RichText::new(if en {
                    format!("Automatically skipping {} hidden / filtered rows", est.skipped_hidden_rows)
                } else {
                    format!("已自动跳过 {} 行隐藏 / 筛选行", est.skipped_hidden_rows)
                })
                .size(11.0)
                .color(pal.text_weak),
            );
        }
        pick_folder
    }

    fn render_padding_row(&mut self, ui: &mut egui::Ui) {
        let tr = pick;
        ui_kit::field(ui, tr("图片边距", "Padding"), |ui| {
            if let Some(pad) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.config.padding),
                &[
                    (PaddingPreset::None, tr("无", "None")),
                    (PaddingPreset::Compact, tr("紧凑", "Compact")),
                    (PaddingPreset::Standard, tr("标准", "Standard")),
                    (PaddingPreset::Wide, tr("宽", "Wide")),
                ],
            ) {
                self.config.padding = pad;
            }
        });
    }

    fn render_quality_card(&mut self, ui: &mut egui::Ui, est: &ExportEstimate) {
        let pal = crate::theme::palette();
        let en = is_en();
        let tr = pick;
        ui_kit::dialog_section_title(ui, tr("格式与清晰度", "Format & Clarity"));

        ui_kit::field(ui, tr("图片格式", "Format"), |ui| {
            if let Some(fmt) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.config.format),
                &[
                    (ImageFormat::Png, tr("PNG（无损高清）", "PNG (Lossless)")),
                    (ImageFormat::Jpeg, tr("JPEG（小体积）", "JPEG (Compact)")),
                ],
            ) {
                self.config.format = fmt;
                self.error.clear();
            }
        });

        match self.config.format {
            ImageFormat::Png => {
                ui_kit::field(ui, tr("背景底色", "Background"), |ui| {
                    if let Some(trans) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.config.transparent_bg),
                        &[
                            (false, tr("纯白底色", "White")),
                            (true, tr("透明背景", "Transparent")),
                        ],
                    ) {
                        self.config.transparent_bg = trans;
                    }
                });
            }
            ImageFormat::Jpeg => {
                ui_kit::field(ui, tr("JPEG 质量", "JPEG Quality"), |ui| {
                    let mut q = f32::from(self.config.jpeg_quality);
                    let sl = ui.add(
                        ui_kit::VectorSlider::new(&mut q, 60.0..=100.0)
                            .a11y_label(tr("JPEG 质量", "JPEG Quality"))
                            .suffix("%"),
                    );
                    if sl.changed() {
                        self.config.jpeg_quality = q.round().clamp(60.0, 100.0) as u8;
                    }
                    ui.label(
                        egui::RichText::new(tr("白底", "White bg"))
                            .size(11.0)
                            .color(pal.text_weak),
                    );
                });
            }
        }

        ui_kit::field(ui, tr("清晰度", "Clarity"), |ui| {
            if let Some(cl) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.config.clarity),
                &[
                    (ClarityTier::X1, ClarityTier::X1.label()),
                    (ClarityTier::X2, ClarityTier::X2.label()),
                    (ClarityTier::X3, ClarityTier::X3.label()),
                ],
            ) {
                self.config.clarity = cl;
                self.error.clear();
            }
        });

        // 实时像素与内存安全预估条
        if let Some((ew, eh)) = est.effective_px {
            let summary = match self.config.mode {
                ImageExportMode::BatchPages => {
                    if en {
                        format!(
                            "Estimated: {} pages ({} sheets) · peak page {ew}×{eh} px · ~{:.1} MiB of pixel buffers",
                            est.batch_page_count, est.batch_sheet_count, est.estimated_mem_mb
                        )
                    } else {
                        format!(
                            "预估输出：共 {} 页（{} 张表）· 峰值页 {ew}×{eh} px · 像素缓冲约 {:.1} MiB",
                            est.batch_page_count, est.batch_sheet_count, est.estimated_mem_mb
                        )
                    }
                }
                ImageExportMode::SheetLongImage | ImageExportMode::SelectionImage => {
                    let dpi_note = if (est.effective_dpi - self.config.clarity.dpi()).abs() > 1.0 {
                        if en {
                            format!(" (auto-fitted to {:.0} DPI)", est.effective_dpi)
                        } else {
                            format!("（已自动适配至 {:.0} DPI）", est.effective_dpi)
                        }
                    } else {
                        String::new()
                    };
                    if en {
                        format!(
                            "Estimated size: {ew}×{eh} px{dpi_note} · peak memory ~{:.1} MiB",
                            est.estimated_mem_mb
                        )
                    } else {
                        format!(
                            "预估尺寸：{ew}×{eh} px{dpi_note} · 预计内存占用约 {:.1} MiB",
                            est.estimated_mem_mb
                        )
                    }
                }
            };
            ui.label(
                egui::RichText::new(summary)
                    .size(11.0)
                    .color(pal.text_weak),
            );
        }

        if est.over_single_cap && self.config.mode != ImageExportMode::BatchPages {
            ui.checkbox(
                &mut self.config.auto_fit_to_cap,
                tr(
                    "超出单图尺寸上限时自动缩放倍率以适配安全上限",
                    "Auto-scale DPI to fit safety cap when oversized",
                ),
            );
            if let Some(reason) = &est.blocker {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    tr("图片尺寸超出安全上限", "Image dimensions exceed safety limit"),
                    reason,
                );
                ui.horizontal_wrapped(|ui| {
                    if self.config.clarity != ClarityTier::X1
                        && ui_kit::compact_button(ui, tr("降至 1x (96 DPI)", "Lower to 1x")).clicked()
                    {
                        self.config.clarity = ClarityTier::X1;
                    }
                    if ui_kit::compact_button(ui, tr("改为全部页批量导出", "Switch to Batch Pages"))
                        .clicked()
                    {
                        self.config.mode = ImageExportMode::BatchPages;
                    }
                });
            }
        } else if let Some(reason) = &est.blocker {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                tr("请完善导出设置", "Complete export settings"),
                reason,
            );
        }
    }

    fn render_visual_and_watermark_card(&mut self, ui: &mut egui::Ui) {
        let pal = crate::theme::palette();
        let en = is_en();
        let tr = pick;
        ui_kit::dialog_section_title(ui, tr("画面元素与水印", "Grid Elements & Watermark"));

        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.config.show_gridlines, tr("显示网格线", "Show Gridlines"));
            ui.checkbox(&mut self.config.show_headings, tr("显示行号列标", "Row & Col Headings"));
            ui.checkbox(&mut self.config.black_and_white, tr("黑白单色", "Black & White"));
        });

        ui.horizontal_wrapped(|ui| {
            let wm_cb = ui.checkbox(&mut self.config.enable_watermark, tr("叠加水印", "Watermark"));
            if wm_cb.changed() && self.config.enable_watermark {
                self.watermark_expanded = true;
                if self.config.watermark.text.trim().is_empty() {
                    self.config.watermark.text = tr("内部资料", "INTERNAL").into();
                }
            }
            if self.config.enable_watermark {
                let toggle_lbl = if self.watermark_expanded {
                    tr("收起水印设置", "Hide Watermark Settings")
                } else {
                    tr("展开水印设置", "Watermark Settings")
                };
                if ui_kit::small_action(ui, toggle_lbl).clicked() {
                    self.watermark_expanded = !self.watermark_expanded;
                }
            }
        });

        if self.config.enable_watermark && self.watermark_expanded {
            let wm = &mut self.config.watermark;
            ui.horizontal_wrapped(|ui| {
                let presets: &[&str] = if en {
                    &["CONFIDENTIAL", "DRAFT", "INTERNAL", "REVIEWED"]
                } else {
                    &["机密", "草稿", "内部审阅", "已复核"]
                };
                for &preset in presets {
                    if ui_kit::dialog_chip(ui, wm.text == preset, preset, false, 22.0, "").clicked()
                    {
                        wm.text = preset.into();
                    }
                }
            });
            ui_kit::field(ui, tr("水印文字", "Text"), |ui| {
                let _ = ui_kit::singleline_input(
                    ui,
                    &mut wm.text,
                    280.0,
                    tr("输入自定义水印文字…", "Custom watermark text…"),
                );
            });
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(tr("字号", "Size"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                ui.add(
                    ui_kit::VectorSlider::new(&mut wm.font_size, 20.0..=92.0)
                        .a11y_label(tr("字号", "Size")),
                );
                ui.label(
                    egui::RichText::new(tr("角度", "Angle"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                ui.add(
                    ui_kit::VectorSlider::new(&mut wm.angle_deg, -60.0..=60.0)
                        .a11y_label(tr("角度", "Angle"))
                        .suffix("°"),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(tr("透明", "Opacity"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                let mut pct = wm.opacity * 100.0;
                if ui
                    .add(
                        ui_kit::VectorSlider::new(&mut pct, 5.0..=55.0)
                            .a11y_label(tr("透明", "Opacity"))
                            .suffix("%"),
                    )
                    .changed()
                {
                    wm.opacity = pct / 100.0;
                }
                ui.checkbox(&mut wm.tiled, tr("平铺满页", "Tile"));
                if let Some(c) = ui_kit::dialog_segmented_pills(
                    ui,
                    Some(wm.color),
                    &[
                        ([148u8, 163, 184], tr("灰", "Gray")),
                        ([220, 38, 38], tr("红", "Red")),
                        ([37, 99, 235], tr("蓝", "Blue")),
                    ],
                ) {
                    wm.color = c;
                }
            });
        }
    }

    fn render_completed_banner(
        &self,
        ui: &mut egui::Ui,
        res: &ImageExportOutcome,
        event: &mut ImageExportEvent,
    ) {
        let tr = pick;
        let summary = res.summary_message();
        ui_kit::state_banner(
            ui,
            ui_kit::StateKind::Info,
            tr("导出已完成", "Export completed"),
            &summary,
        );
        match res {
            ImageExportOutcome::SingleFile { path, .. } => {
                ui.horizontal_wrapped(|ui| {
                    if ui_kit::small_action(ui, tr("打开图片", "Open Image")).clicked() {
                        *event = ImageExportEvent::OpenFile(path.clone());
                    }
                    if ui_kit::small_action(ui, tr("打开所在文件夹", "Open Folder")).clicked() {
                        *event = ImageExportEvent::RevealPath(path.clone());
                    }
                });
            }
            ImageExportOutcome::BatchFolder { folder, .. } => {
                if ui_kit::small_action(ui, tr("打开输出文件夹", "Open Output Folder")).clicked() {
                    *event = ImageExportEvent::RevealPath(folder.clone());
                }
            }
            ImageExportOutcome::Clipboard { .. } | ImageExportOutcome::Cancelled => {}
        }
    }
}


#[cfg(test)]
mod m5p2c_q;
