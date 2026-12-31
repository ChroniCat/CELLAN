//! 工作簿瘦身（Workbook Slimmer / Optimizer）UI 对话框与窄状态机（零 `SheetApp` 耦合）。
//!
//! 架构守卫与交互规范：
//! - 严禁在本模块（除 `#[cfg(test)] mod tests;`）引用 `SheetApp` 或持有任何 `&mut Workbook` /
//!   `&mut Sheet` / `&mut UndoStack` / `&mut Net`；
//! - 所有交互控件均复用 `crate::ui_kit`（窗口、卡片、复选框、分段胶囊、滑杆、进度条、提示横幅、按钮），
//!   所有 `egui::ScrollArea` 均显式 `.auto_shrink([false, false])`；
//! - 所有变更仅通过向宿主回传 `WbSlimmerEvent::CommitSlim` 经 `tx_exec::execute_workbook_slim_tx`
//!   单步原子提交，支持 `Ctrl+Z` 单步撤销，受保护工作表安全跳过，局域网协作房间只读扫描并禁止执行。

pub(crate) mod worker;

#[cfg(test)]
mod tests;

use eframe::egui::{self, RichText};
use sheetcore::workbook_slim::{
    ImageQualityPreset, SlimAnalysis, SlimExecutionSummary, SlimOptions, WorkbookSlimIntent,
};
use sheetcore::Workbook;

use crate::backup_center::{PreSlimBackupReceipt, PreSlimPermit, RestoreVersion};
use crate::i18n::is_en;
use crate::tokens;
use crate::ui_kit;

#[inline]
fn pick<'a>(en: bool, zh: &'a str, en_str: &'a str) -> &'a str {
    if en {
        en_str
    } else {
        zh
    }
}

fn preset_label(en: bool, preset: ImageQualityPreset) -> &'static str {
    if !en {
        return preset.label();
    }
    match preset {
        ImageQualityPreset::Screen960 => "Screen (960px)",
        ImageQualityPreset::Office1440 => "Office (1440px)",
        ImageQualityPreset::HighDef2048 => "HD (2048px)",
        ImageQualityPreset::DedupOnly => "Dedup only",
    }
}

fn name_scope_label<'a>(
    en: bool,
    item: &'a sheetcore::workbook_slim::SlimNameItem,
) -> std::borrow::Cow<'a, str> {
    if !en {
        return std::borrow::Cow::Borrowed(item.scope_label.as_str());
    }
    match item.scope {
        None => std::borrow::Cow::Borrowed("Workbook"),
        Some(si) if item.scope_label.starts_with("已失效工作表 #") => {
            std::borrow::Cow::Owned(format!("Invalid sheet #{si}"))
        }
        Some(_) => std::borrow::Cow::Borrowed(item.scope_label.as_str()),
    }
}

pub(crate) use worker::{
    build_apply_plan_sync, compress_single_image_bytes, spawn_apply_job, spawn_scan_job,
    SlimApplyHandle, SlimApplyPlan, SlimScanHandle, POLL_INTERVAL,
};

/// 宿主每帧传入弹窗的只读上下文视图（零 `SheetApp` / `&mut Workbook` 依赖）。
#[derive(Clone, Debug)]
pub(crate) struct WbSlimmerView {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) coord_epoch: u64,
    pub(crate) title: String,
    pub(crate) is_collab: bool,
    pub(crate) load_incomplete: bool,
}

/// 瘦身弹窗向宿主（`main.rs` 极薄胶水）发出的显式意图事件。
pub(crate) enum WbSlimmerEvent {
    StartScan,
    StartApply {
        analysis: Box<SlimAnalysis>,
        opts: SlimOptions,
    },
    RequestPreSlimBackup,
    CancelPreSlimBackup,
    CommitSlim {
        intent: Box<WorkbookSlimIntent>,
        expected_doc_uid: u64,
        expected_wb_epoch: u64,
        before_bytes_ref: u64,
        before_is_exact_disk: bool,
        images_skipped_not_smaller: usize,
        backup_receipt: Option<PreSlimPermit>,
    },
    OpenBackupCenter,
    Close,
}

/// 瘦身执行完成后的结果对比报告。
#[derive(Clone, Debug)]
pub(crate) struct SlimCompletionReport {
    pub(crate) summary: SlimExecutionSummary,
    pub(crate) before_bytes_ref: u64,
    pub(crate) before_is_exact_disk: bool,
    pub(crate) images_skipped_not_smaller: usize,
    pub(crate) backup_receipt: Option<PreSlimBackupReceipt>,
}

enum DialogPhase {
    PendingScan,
    Scanning(SlimScanHandle),
    Ready {
        analysis: Box<SlimAnalysis>,
    },
    BackingUp {
        analysis: Box<SlimAnalysis>,
        opts: SlimOptions,
    },
    Applying {
        analysis: Box<SlimAnalysis>,
        handle: SlimApplyHandle,
        backup_receipt: Option<PreSlimPermit>,
    },
    Done {
        report: Box<SlimCompletionReport>,
    },
    Failed {
        message: String,
        last_analysis: Option<Box<SlimAnalysis>>,
    },
}

/// 工作簿瘦身模态对话框状态（驻留于 `DataDialogsState::wb_slimmer_dlg: Option<Box<...>>`）。
pub(crate) struct WbSlimmerDialog {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) opts: SlimOptions,
    pub(crate) unref_names_expanded: bool,
    pub(crate) ref_broken_names_expanded: bool,
    pub(crate) ghost_sheets_expanded: bool,
    // A valid receipt is for the version we captured, not a later edit of the same tab.
    protected_source: Option<(RestoreVersion, Option<std::path::PathBuf>)>,
    last_disk_file_bytes: Option<u64>,
    phase: DialogPhase,
}

impl WbSlimmerDialog {
    /// 打开对话框并在首帧绘制时自动触发后台只读深度扫描（适配无 `egui::Context` 的 Ribbon 入口）。
    pub(crate) fn new_pending_scan(doc_uid: u64, wb_epoch: u64) -> Self {
        Self {
            doc_uid,
            wb_epoch,
            opts: SlimOptions::default(),
            unref_names_expanded: false,
            ref_broken_names_expanded: false,
            ghost_sheets_expanded: false,
            protected_source: None,
            last_disk_file_bytes: None,
            phase: DialogPhase::PendingScan,
        }
    }

    /// 打开对话框并立刻开始后台只读深度扫描。
    pub(crate) fn open_with_scan(
        doc_uid: u64,
        wb_epoch: u64,
        book_snapshot: Workbook,
        ctx: &egui::Context,
    ) -> Self {
        let handle = spawn_scan_job(doc_uid, wb_epoch, book_snapshot, ctx.clone());
        Self {
            doc_uid,
            wb_epoch,
            opts: SlimOptions::default(),
            unref_names_expanded: false,
            ref_broken_names_expanded: false,
            ghost_sheets_expanded: false,
            protected_source: None,
            last_disk_file_bytes: None,
            phase: DialogPhase::Scanning(handle),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_ready_for_test(
        doc_uid: u64,
        wb_epoch: u64,
        analysis: SlimAnalysis,
    ) -> Self {
        let last_disk_file_bytes = analysis.disk_file_bytes;
        Self {
            doc_uid,
            wb_epoch,
            opts: SlimOptions::default(),
            unref_names_expanded: false,
            ref_broken_names_expanded: false,
            ghost_sheets_expanded: false,
            protected_source: None,
            last_disk_file_bytes,
            phase: DialogPhase::Ready {
                analysis: Box::new(analysis),
            },
        }
    }

    /// 宿主响应 `WbSlimmerEvent::StartScan` 启动新一轮后台扫描。
    pub(crate) fn begin_scan(
        &mut self,
        doc_uid: u64,
        wb_epoch: u64,
        book_snapshot: Workbook,
        ctx: &egui::Context,
    ) {
        self.doc_uid = doc_uid;
        self.wb_epoch = wb_epoch;
        let handle = spawn_scan_job(doc_uid, wb_epoch, book_snapshot, ctx.clone());
        self.phase = DialogPhase::Scanning(handle);
    }

    /// 宿主响应 `WbSlimmerEvent::StartApply` 或预备份完成后启动后台图片压缩与意图构建。
    pub(crate) fn begin_apply(
        &mut self,
        doc_uid: u64,
        wb_epoch: u64,
        book_snapshot: Workbook,
        analysis: SlimAnalysis,
        opts: SlimOptions,
        backup_receipt: Option<PreSlimPermit>,
        ctx: &egui::Context,
    ) {
        self.doc_uid = doc_uid;
        self.wb_epoch = wb_epoch;
        let handle = spawn_apply_job(
            doc_uid,
            wb_epoch,
            book_snapshot,
            analysis.clone(),
            opts,
            ctx.clone(),
        );
        self.phase = DialogPhase::Applying {
            analysis: Box::new(analysis),
            handle,
            backup_receipt,
        };
    }

    /// 宿主在轮询到瘦身前自动备份结果后回传给对话框。
    /// 若备份失败则立即中止瘦身并展示明确错误，绝不跳过备份强行修改工作簿。
    pub(crate) fn on_pre_slim_backup_outcome(
        &mut self,
        outcome: Result<PreSlimPermit, String>,
        doc_uid: u64,
        wb_epoch: u64,
        book_snapshot: Option<Workbook>,
        ctx: &egui::Context,
    ) {
        let prev = std::mem::replace(
            &mut self.phase,
            DialogPhase::Failed {
                message: String::new(),
                last_analysis: None,
            },
        );
        match prev {
            DialogPhase::BackingUp { analysis, opts } => match outcome {
                Ok(receipt) => {
                    if let Some(book) = book_snapshot
                        && self.doc_uid == doc_uid
                        && self.wb_epoch == wb_epoch
                        && analysis.coord_epoch == book.coord_epoch()
                    {
                        self.begin_apply(
                            doc_uid,
                            wb_epoch,
                            book,
                            *analysis,
                            opts,
                            Some(receipt),
                            ctx,
                        );
                    } else {
                        self.phase = DialogPhase::Failed {
                            message: crate::i18n::pick(
                                "备份期间工作簿已切换或修改，请重新扫描后再瘦身",
                                "The workbook changed during backup. Scan again before optimizing.",
                            ).into(),
                            last_analysis: Some(analysis),
                        };
                    }
                }
                Err(err) => {
                    self.phase = DialogPhase::Failed {
                        message: if is_en() {
                            format!(
                                "Pre-slim auto-backup failed; slimming aborted for safety: {err}"
                            )
                        } else {
                            format!(
                                "瘦身前自动备份失败，为保护数据安全已中止瘦身：{err}"
                            )
                        },
                        last_analysis: Some(analysis),
                    };
                }
            },
            other => {
                self.phase = other;
            }
        }
    }

    /// 宿主成功提交 `execute_workbook_slim_tx` 后调用，展示结果对比报告。
    pub(crate) fn on_commit_succeeded(&mut self, report: SlimCompletionReport) {
        if let DialogPhase::Ready { analysis }
        | DialogPhase::BackingUp { analysis, .. }
        | DialogPhase::Applying { analysis, .. } = &self.phase
        {
            self.last_disk_file_bytes = analysis.disk_file_bytes;
        }
        self.phase = DialogPhase::Done {
            report: Box::new(report),
        };
    }

    /// 宿主提交事务被拒（如协作冲突、工作簿状态已变更、保护校验失败等）后调用。
    pub(crate) fn on_commit_failed(&mut self, message: String) {
        let last_analysis = match &mut self.phase {
            DialogPhase::Ready { analysis }
            | DialogPhase::BackingUp { analysis, .. }
            | DialogPhase::Applying { analysis, .. } => Some(analysis.clone()),
            DialogPhase::Failed { last_analysis, .. } => last_analysis.clone(),
            _ => None,
        };
        self.phase = DialogPhase::Failed {
            message,
            last_analysis,
        };
    }

    pub(crate) fn bind_pre_slim_source(&mut self, version: RestoreVersion, path: Option<&std::path::Path>) {
        self.protected_source = Some((version, path.map(std::path::Path::to_path_buf)));
    }

    pub(crate) fn protects(&self, version: RestoreVersion, path: Option<&std::path::Path>) -> bool {
        self.protected_source
            .as_ref()
            .is_some_and(|(source, file)| *source == version && file.as_deref() == path)
    }

    pub(crate) fn is_backing_up(&self) -> bool {
        matches!(self.phase, DialogPhase::BackingUp { .. })
    }

    /// 每帧轮询后台线程状态并绘制模态对话框，返回需要宿主响应的事件列表。
    pub(crate) fn poll_and_draw(
        &mut self,
        ctx: &egui::Context,
        view: &WbSlimmerView,
    ) -> Vec<WbSlimmerEvent> {
        let mut events = Vec::new();

        // Draw the running state first. A stop, Esc or close gesture observed
        // in this frame must retire the operation before accepting a result.
        // 绘制统一 `ui_kit` 模态弹窗
        let en = is_en();
        let mut open = true;
        let title = pick(en, "工作簿瘦身", "Workbook Slimmer");

        ui_kit::window(ctx, title, 680.0)
            .id_salt("cellan_wb_slimmer_dialog")
            .min_width(560.0)
            .open(&mut open)
            .resizable(true)
            .show(ctx, |ui| {
                self.draw_body(ui, view, en, &mut events);
            });

        if !open {
            if self.is_backing_up() {
                events.push(WbSlimmerEvent::CancelPreSlimBackup);
            }
            events.push(WbSlimmerEvent::Close);
        } else if events.is_empty() {
            self.poll_background(ctx, view, &mut events);
        }

        events
    }

    fn poll_background(
        &mut self,
        ctx: &egui::Context,
        view: &WbSlimmerView,
        events: &mut Vec<WbSlimmerEvent>,
    ) {
        match &self.phase {
            DialogPhase::PendingScan => {
                events.push(WbSlimmerEvent::StartScan);
                ctx.request_repaint();
            }
            DialogPhase::Scanning(handle) => {
                if let Some(res) = handle.poll() {
                    match res {
                        Ok(analysis) => {
                            self.opts.excluded_unreferenced_names.clear();
                            self.last_disk_file_bytes = analysis.disk_file_bytes;
                            self.phase = DialogPhase::Ready {
                                analysis: Box::new(analysis),
                            };
                        }
                        Err(err) => {
                            self.phase = DialogPhase::Failed {
                                message: err,
                                last_analysis: None,
                            };
                        }
                    }
                    ctx.request_repaint();
                } else {
                    ctx.request_repaint_after(POLL_INTERVAL);
                }
            }
            DialogPhase::BackingUp { .. } => {
                ctx.request_repaint_after(POLL_INTERVAL);
            }
            DialogPhase::Applying { handle, .. } => {
                if let Some(res) = handle.poll() {
                    let prev = std::mem::replace(
                        &mut self.phase,
                        DialogPhase::Failed {
                            message: String::new(),
                            last_analysis: None,
                        },
                    );
                    if let DialogPhase::Applying {
                        analysis,
                        handle,
                        backup_receipt,
                    } = prev
                    {
                        match res {
                            Ok(plan) => {
                                if view.doc_uid != handle.doc_uid
                                    || view.wb_epoch != handle.wb_epoch
                                {
                                    self.phase = DialogPhase::Failed {
                                        message: crate::i18n::pick(
                                            "文档已切换或已重载，请重新扫描后再瘦身",
                                            "The workbook was switched or reloaded. Scan again before optimizing.",
                                        )
                                        .into(),
                                        last_analysis: Some(analysis),
                                    };
                                } else {
                                    self.phase = DialogPhase::Ready { analysis };
                                    events.push(WbSlimmerEvent::CommitSlim {
                                        intent: Box::new(plan.intent),
                                        expected_doc_uid: handle.doc_uid,
                                        expected_wb_epoch: handle.wb_epoch,
                                        before_bytes_ref: plan.before_bytes_ref,
                                        before_is_exact_disk: plan.before_is_exact_disk,
                                        images_skipped_not_smaller: plan
                                            .images_skipped_not_smaller,
                                        backup_receipt,
                                    });
                                }
                            }
                            Err(err) => {
                                self.phase = DialogPhase::Failed {
                                    message: err,
                                    last_analysis: Some(analysis),
                                };
                            }
                        }
                    }
                    ctx.request_repaint();
                } else {
                    ctx.request_repaint_after(POLL_INTERVAL);
                }
            }
            _ => {}
        }
    }

    fn draw_body(
        &mut self,
        ui: &mut egui::Ui,
        view: &WbSlimmerView,
        en: bool,
        events: &mut Vec<WbSlimmerEvent>,
    ) {
        let pal = crate::theme::palette();

        // 顶部工作簿标题与协作/保护提示
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(pick(en, "当前工作簿：", "Workbook: "))
                    .size(tokens::text::SMALL)
                    .color(pal.text_muted),
            );
            ui.label(
                RichText::new(&view.title)
                    .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                    .color(pal.text),
            );
        });
        ui.add_space(tokens::space::M);

        if view.is_collab {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                pick(en, "局域网协作房间仅支持只读诊断", "Read-only scan in collaboration room"),
                pick(
                    en,
                    "工作簿瘦身会批量重写图片、定义名称与样式紧缩标记；为确保多人协作一致性，请先退出或结束协作后再执行瘦身。",
                    "Workbook slimming rewrites media, defined names, and save compaction flags. Exit collaboration before applying.",
                ),
            );
            ui.add_space(tokens::space::L);
        }

        if view.load_incomplete {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick(en, "工作簿尚未完整加载", "Workbook load incomplete"),
                pick(
                    en,
                    "当前工作簿仍在后台加载或存在缺失部分，暂禁止执行瘦身以防数据丢失。",
                    "Wait until the workbook finishes loading before slimming.",
                ),
            );
            ui.add_space(tokens::space::L);
        }

        // 阶段分支
        enum PhaseAction {
            None,
            CancelScan,
            CancelBackup,
            CancelApply,
            StartExecute,
            RestoreLastAnalysis,
        }
        let mut phase_action = PhaseAction::None;

        match &mut self.phase {
            DialogPhase::PendingScan | DialogPhase::Scanning(_) => {
                ui_kit::dialog_card_frame(pal).inner_margin(16.0).show(ui, |ui| {
                    ui.label(
                        RichText::new(pick(
                            en,
                            "正在后台深度检测工作簿结构、样式、定义名称与图片资源…",
                            "Analyzing sheets, styles, defined names, and media in background…",
                        ))
                        .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                        .color(pal.text),
                    );
                    ui.add_space(tokens::space::L);
                    ui_kit::progress_bar(ui, 0.35, pick(en, "深度扫描中…", "Scanning…"));
                    ui.add_space(tokens::space::M);
                    ui.label(
                        RichText::new(pick(
                            en,
                            "分析过程完全只读，不会修改任何单元格或影响当前编辑。",
                            "Read-only background scan; your workbook will not be modified.",
                        ))
                        .size(tokens::text::SMALL)
                        .color(pal.text_muted),
                    );
                });
                ui.add_space(tokens::space::XL);
                ui_kit::footer_split(
                    ui,
                    |_| {},
                    |ui| {
                        if ui_kit::secondary_button(ui, pick(en, "取消扫描", "Cancel")).clicked() {
                            phase_action = PhaseAction::CancelScan;
                        }
                    },
                );
            }

            DialogPhase::BackingUp { .. } => {
                ui_kit::dialog_card_frame(pal).inner_margin(16.0).show(ui, |ui| {
                    ui.label(
                        RichText::new(pick(
                            en,
                            "正在为当前工作簿创建瘦身前安全备份…",
                            "Creating pre-slim safety backup…",
                        ))
                        .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                        .color(pal.text),
                    );
                    ui.add_space(tokens::space::L);
                    ui_kit::progress_bar(ui, 0.45, pick(en, "备份中…", "Backing up…"));
                    ui.add_space(tokens::space::M);
                    ui.label(
                        RichText::new(pick(
                            en,
                            "备份完成后将自动开始瘦身；若备份失败将自动中止瘦身以保护原文件。",
                            "Slimming begins once the backup succeeds; any backup failure aborts safely.",
                        ))
                        .size(tokens::text::SMALL)
                        .color(pal.text_muted),
                    );
                });
                ui.add_space(tokens::space::XL);
                ui_kit::footer_split(
                    ui,
                    |_| {},
                    |ui| {
                        if ui_kit::secondary_button(ui, pick(en, "取消", "Cancel")).clicked() {
                            phase_action = PhaseAction::CancelBackup;
                        }
                    },
                );
            }

            DialogPhase::Applying { handle, .. } => {
                let (done, total) = handle.progress.counts();
                let frac = handle.progress.fraction();
                let prog_label = if total > 0 {
                    format!(
                        "{} {done} / {total}",
                        pick(en, "正在优化图片与构建瘦身事务", "Optimizing media")
                    )
                } else {
                    pick(en, "正在构建瘦身事务…", "Preparing cleanup…").to_owned()
                };
                ui_kit::dialog_card_frame(pal).inner_margin(16.0).show(ui, |ui| {
                    ui.label(
                        RichText::new(pick(
                            en,
                            "正在后台执行图片压缩、重复媒体去重与事务打包…",
                            "Compressing images, deduplicating media, and preparing transaction…",
                        ))
                        .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                        .color(pal.text),
                    );
                    ui.add_space(tokens::space::L);
                    ui_kit::progress_bar(ui, frac, &prog_label);
                    ui.add_space(tokens::space::M);
                    ui.label(
                        RichText::new(pick(
                            en,
                            "处理完成后将通过单步原子事务提交，随时支持 Ctrl+Z 一键撤销。",
                            "Changes will be committed atomically and can be undone with Ctrl+Z.",
                        ))
                        .size(tokens::text::SMALL)
                        .color(pal.text_muted),
                    );
                });
                ui.add_space(tokens::space::XL);
                ui_kit::footer_split(
                    ui,
                    |_| {},
                    |ui| {
                        if ui_kit::secondary_button(ui, pick(en, "中止瘦身", "Abort")).clicked() {
                            phase_action = PhaseAction::CancelApply;
                        }
                    },
                );
            }

            DialogPhase::Ready { analysis } => {
                let analysis_ref = analysis.as_ref();
                let est = analysis_ref.estimate_savings(&self.opts);
                let stale = view.doc_uid != self.doc_uid
                    || view.wb_epoch != self.wb_epoch
                    || view.coord_epoch != analysis_ref.coord_epoch;

                if stale {
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Warn,
                        pick(en, "工作簿结构已发生变化", "Workbook structure changed"),
                        pick(
                            en,
                            "检测结果已过期，请点击左下角「重新扫描」获取最新诊断后再执行瘦身。",
                            "Rescan the workbook to refresh diagnostics before slimming.",
                        ),
                    );
                    ui.add_space(tokens::space::L);
                }

                if !analysis_ref.protected_sheets.is_empty() {
                    let list = analysis_ref
                        .protected_sheets
                        .join(if en { ", " } else { "、" });
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Info,
                        pick(en, "受保护工作表将自动跳过", "Protected sheets will be skipped"),
                        &format!(
                            "{}{list}",
                            pick(
                                en,
                                "以下工作表已开启保护，瘦身过程不会对其进行任何修改：",
                                "The following protected sheets will remain untouched: "
                            )
                        ),
                    );
                    ui.add_space(tokens::space::L);
                }

                if analysis_ref.is_legacy_binary_source || analysis_ref.has_vba {
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Info,
                        pick(en, "保存格式说明", "Save format note"),
                        pick(
                            en,
                            "当前工作簿源自旧版二进制格式或包含 VBA 宏；瘦身后的样式表与媒体紧缩将在保存为 .xlsx/.xlsm 时完整生效。",
                            "Style and media compaction takes full effect when saved as .xlsx/.xlsm.",
                        ),
                    );
                    ui.add_space(tokens::space::L);
                }

                // 体积预估对比卡片
                draw_size_summary_strip(
                    ui,
                    pal,
                    en,
                    est.before_bytes,
                    est.before_is_exact_disk,
                    analysis_ref.disk_file_bytes,
                    est.total_estimated_savings,
                    est.estimated_after_bytes,
                    false,
                );

                // 诊断卡片之间沿用对话框行距，不再叠加额外空白。
                draw_ghost_card(
                    ui,
                    pal,
                    en,
                    analysis_ref,
                    &mut self.opts,
                    &mut self.ghost_sheets_expanded,
                    est.estimated_ghost_bytes,
                );

                draw_names_card(
                    ui,
                    pal,
                    en,
                    analysis_ref,
                    &mut self.opts,
                    &mut self.unref_names_expanded,
                    &mut self.ref_broken_names_expanded,
                    est.estimated_name_bytes,
                );

                draw_styles_card(
                    ui,
                    pal,
                    en,
                    analysis_ref,
                    &mut self.opts,
                    est.estimated_style_bytes,
                );

                draw_media_card(
                    ui,
                    pal,
                    en,
                    analysis_ref,
                    &mut self.opts,
                    est.estimated_compress_bytes,
                    est.estimated_dedup_bytes,
                    est.estimated_orphan_media_bytes,
                );

                // 安全保障区：瘦身前自动备份（默认开启）
                ui_kit::dialog_card_frame(pal).inner_margin(10.0).show(ui, |ui| {
                    ui_kit::checkbox(
                        ui,
                        &mut self.opts.auto_backup,
                        pick(
                            en,
                            "瘦身前自动备份当前工作簿至备份中心（推荐，备份失败则中止）",
                            "Auto-backup workbook before slimming (recommended; aborts on failure)",
                        ),
                    );
                });
                let has_selected_work = has_actionable_selection(&self.opts, analysis_ref);
                let can_apply = !view.is_collab
                    && !view.load_incomplete
                    && !stale
                    && has_selected_work;

                let mut rescan_clicked = false;
                let mut cancel_clicked = false;
                ui_kit::footer_split(
                    ui,
                    |ui| {
                        if ui_kit::secondary_button(ui, pick(en, "重新扫描", "Rescan")).clicked() {
                            rescan_clicked = true;
                        }
                    },
                    |ui| {
                        if ui_kit::secondary_button(ui, pick(en, "取消", "Cancel")).clicked() {
                            cancel_clicked = true;
                        }
                        ui.add_space(tokens::space::M);
                        ui.add_enabled_ui(can_apply, |ui| {
                            let btn = ui_kit::primary_button(
                                ui,
                                pick(en, "一键瘦身", "Slim Workbook"),
                            );
                            if btn.clicked() {
                                phase_action = PhaseAction::StartExecute;
                            }
                        });
                    },
                );
                if rescan_clicked {
                    events.push(WbSlimmerEvent::StartScan);
                }
                if cancel_clicked {
                    events.push(WbSlimmerEvent::Close);
                }
            }

            DialogPhase::Done { report } => {
                let rep = report.as_ref();
                let sum = &rep.summary;
                let total_saved = sum.total_estimated_saved();
                let after_est = rep.before_bytes_ref.saturating_sub(total_saved);

                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Info,
                    pick(en, "工作簿瘦身已完成", "Workbook slimming complete"),
                    pick(
                        en,
                        "所有修改已通过单步原子事务提交（支持 Ctrl+Z 撤销）；保存工作簿后磁盘体积将正式缩小。",
                        "Applied atomically (Ctrl+Z to undo). Save the workbook to realize full disk size reduction.",
                    ),
                );
                ui.add_space(tokens::space::L);

                draw_size_summary_strip(
                    ui,
                    pal,
                    en,
                    rep.before_bytes_ref,
                    rep.before_is_exact_disk,
                    self.last_disk_file_bytes,
                    total_saved,
                    after_est,
                    true,
                );
                ui.add_space(tokens::space::L);

                ui_kit::dialog_card_frame(pal).inner_margin(12.0).show(ui, |ui| {
                    ui_kit::dialog_section_title(
                        ui,
                        pick(en, "本次实际清理与优化明细", "Cleanup & optimization summary"),
                    );
                    ui.add_space(tokens::space::M);

                    let rows = [
                        (
                            pick(en, "清理幽灵空样式单元格", "Ghost empty styled cells cleared"),
                            format!("{}", sum.ghost_style_cells_removed),
                        ),
                        (
                            pick(en, "清理多余行/列样式与尺寸", "Residual row/col styles & sizes reset"),
                            format!(
                                "{} / {}",
                                sum.ghost_row_style_rows_removed + sum.ghost_col_style_cols_removed,
                                sum.ghost_row_heights_reset + sum.ghost_col_widths_reset
                            ),
                        ),
                        (
                            pick(en, "清理冗余定义名称", "Redundant defined names removed"),
                            format!("{}", sum.names_removed),
                        ),
                        (
                            pick(en, "去重样式引用 / 落盘样式紧缩", "Style refs remapped / XML compaction"),
                            format!(
                                "{} / {}",
                                sum.style_refs_remapped,
                                if sum.styles_compacted_on_save {
                                    pick(en, "已就绪", "Armed")
                                } else {
                                    pick(en, "无需", "N/A")
                                }
                            ),
                        ),
                        (
                            pick(en, "压缩图片 / 合并重复图片", "Images compressed / deduplicated"),
                            format!("{} / {}", sum.images_compressed, sum.images_deduplicated),
                        ),
                        (
                            pick(en, "清理孤立内嵌单元格图片", "Orphan embedded cell images removed"),
                            format!("{}", sum.orphan_cell_images_removed),
                        ),
                        (
                            pick(en, "媒体净节省字节", "Net media bytes saved"),
                            format_bytes(sum.media_bytes_saved()),
                        ),
                    ];
                    for (k, v) in rows {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(k)
                                    .size(tokens::text::BODY)
                                    .color(pal.text_muted),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(v)
                                            .font(ui_kit::medium_in(ui.ctx(), tokens::text::BODY))
                                            .color(pal.text),
                                    );
                                },
                            );
                        });
                    }

                    if rep.images_skipped_not_smaller > 0 {
                        ui.add_space(tokens::space::XS);
                        let skipped_txt = if en {
                            format!(
                                "{} image(s) did not shrink after compression and were kept as-is.",
                                rep.images_skipped_not_smaller
                            )
                        } else {
                            format!(
                                "另有 {} 张图片压缩后体积未缩小，已智能保留原图。",
                                rep.images_skipped_not_smaller
                            )
                        };
                        ui.label(
                            RichText::new(skipped_txt)
                                .size(tokens::text::SMALL)
                                .color(pal.text_muted),
                        );
                    }
                    if !sum.skipped_protected_sheets.is_empty() {
                        ui.add_space(tokens::space::XS);
                        let prot_txt = if en {
                            format!(
                                "Protected sheets safely skipped: {}",
                                sum.skipped_protected_sheets.join(", ")
                            )
                        } else {
                            format!(
                                "已安全跳过受保护工作表：{}",
                                sum.skipped_protected_sheets.join("、")
                            )
                        };
                        ui.label(
                            RichText::new(prot_txt)
                                .size(tokens::text::SMALL)
                                .color(pal.text_muted),
                        );
                    }
                });

                if let Some(bk) = &rep.backup_receipt {
                    ui.add_space(tokens::space::M);
                    ui_kit::dialog_card_frame(pal).inner_margin(10.0).show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{}{}",
                                    pick(en, "已自动创建瘦身前备份：", "Pre-slim backup saved: "),
                                    bk.display_name
                                ))
                                .size(tokens::text::SMALL)
                                .color(pal.text),
                            );
                            if ui_kit::compact_button(
                                ui,
                                pick(en, "打开备份中心", "Backup Center"),
                            )
                            .clicked()
                            {
                                events.push(WbSlimmerEvent::OpenBackupCenter);
                            }
                        });
                    });
                }

                ui.add_space(tokens::space::XL);
                let mut scan_again_clicked = false;
                let mut done_clicked = false;
                ui_kit::footer_split(
                    ui,
                    |ui| {
                        if ui_kit::secondary_button(ui, pick(en, "再次扫描", "Scan Again"))
                            .clicked()
                        {
                            scan_again_clicked = true;
                        }
                    },
                    |ui| {
                        if ui_kit::primary_button(ui, pick(en, "完成", "Done")).clicked() {
                            done_clicked = true;
                        }
                    },
                );
                if scan_again_clicked {
                    events.push(WbSlimmerEvent::StartScan);
                }
                if done_clicked {
                    events.push(WbSlimmerEvent::Close);
                }
            }

            DialogPhase::Failed {
                message,
                last_analysis,
            } => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Error,
                    pick(en, "瘦身未完成", "Slimming did not complete"),
                    message,
                );
                ui.add_space(tokens::space::XL);
                let has_prev = last_analysis.is_some();
                let mut rescan_clicked = false;
                let mut close_clicked = false;
                ui_kit::footer_split(
                    ui,
                    |ui| {
                        if has_prev
                            && ui_kit::secondary_button(ui, pick(en, "返回选项", "Back")).clicked()
                        {
                            phase_action = PhaseAction::RestoreLastAnalysis;
                        }
                        if ui_kit::secondary_button(ui, pick(en, "重新扫描", "Rescan")).clicked() {
                            rescan_clicked = true;
                        }
                    },
                    |ui| {
                        if ui_kit::primary_button(ui, pick(en, "关闭", "Close")).clicked() {
                            close_clicked = true;
                        }
                    },
                );
                if rescan_clicked {
                    events.push(WbSlimmerEvent::StartScan);
                }
                if close_clicked {
                    events.push(WbSlimmerEvent::Close);
                }
            }
        }

        // 执行状态机切换
        match phase_action {
            PhaseAction::None => {}
            PhaseAction::CancelScan => {
                if let DialogPhase::Scanning(h) = &self.phase {
                    h.request_cancel();
                }
                events.push(WbSlimmerEvent::Close);
            }
            PhaseAction::CancelBackup => {
                events.push(WbSlimmerEvent::CancelPreSlimBackup);
                let prev = std::mem::replace(
                    &mut self.phase,
                    DialogPhase::Failed {
                        message: String::new(),
                        last_analysis: None,
                    },
                );
                if let DialogPhase::BackingUp { analysis, .. } = prev {
                    self.phase = DialogPhase::Ready { analysis };
                }
            }
            PhaseAction::CancelApply => {
                let prev = std::mem::replace(
                    &mut self.phase,
                    DialogPhase::Failed {
                        message: String::new(),
                        last_analysis: None,
                    },
                );
                if let DialogPhase::Applying {
                    analysis, handle, ..
                } = prev
                {
                    handle.request_cancel();
                    self.phase = DialogPhase::Ready { analysis };
                }
            }
            PhaseAction::StartExecute => {
                let prev = std::mem::replace(
                    &mut self.phase,
                    DialogPhase::Failed {
                        message: String::new(),
                        last_analysis: None,
                    },
                );
                if let DialogPhase::Ready { analysis } = prev {
                    let opts = self.opts.clone();
                    if opts.auto_backup {
                        self.phase = DialogPhase::BackingUp { analysis, opts };
                        events.push(WbSlimmerEvent::RequestPreSlimBackup);
                    } else {
                        self.phase = DialogPhase::Ready {
                            analysis: analysis.clone(),
                        };
                        events.push(WbSlimmerEvent::StartApply { analysis, opts });
                    }
                }
            }
            PhaseAction::RestoreLastAnalysis => {
                let prev = std::mem::replace(
                    &mut self.phase,
                    DialogPhase::Failed {
                        message: String::new(),
                        last_analysis: None,
                    },
                );
                if let DialogPhase::Failed {
                    last_analysis: Some(analysis),
                    ..
                } = prev
                {
                    self.phase = DialogPhase::Ready { analysis };
                }
            }
        }
    }
}

fn has_actionable_selection(opts: &SlimOptions, a: &SlimAnalysis) -> bool {
    let ghost = opts.clean_ghost_ranges && a.total_ghost_items() > 0;
    let names = !a.removable_names(opts).is_empty();
    let styles = opts.clean_styles && a.total_redundant_styles() > 0;
    let compress = opts.compress_images
        && opts.image_preset != ImageQualityPreset::DedupOnly
        && a.compressible_image_count > 0;
    let dedup = opts.dedup_media && a.duplicate_media_items > 0;
    let orphans = opts.clean_orphan_cell_images && !a.orphan_cell_image_ids.is_empty();
    ghost || names || styles || compress || dedup || orphans
}

fn draw_size_summary_strip(
    ui: &mut egui::Ui,
    pal: crate::theme::ThemePalette,
    en: bool,
    before_bytes: u64,
    before_is_exact_disk: bool,
    disk_file_bytes: Option<u64>,
    saved_bytes: u64,
    after_bytes: u64,
    is_final: bool,
) {
    let pct = if before_bytes > 0 {
        ((saved_bytes as f64 / before_bytes as f64) * 100.0).clamp(0.0, 99.9)
    } else {
        0.0
    };
    let col_w = ((ui.available_width() - ui.spacing().item_spacing.x * 2.0) / 3.0).floor().max(120.0);

    ui.horizontal(|ui| {
        ui_kit::dialog_card_frame(pal).inner_margin(10.0).show(ui, |ui| {
            ui.set_min_width(col_w - 22.0);
            let lbl = if before_is_exact_disk {
                pick(en, "当前文件体积", "Current file size")
            } else {
                pick(en, "当前估算体积", "Estimated size")
            };
            ui.label(RichText::new(lbl).size(tokens::text::SMALL).color(pal.text_muted));
            ui.label(
                RichText::new(format_bytes(before_bytes))
                    .font(ui_kit::medium_in(ui.ctx(), tokens::text::H2))
                    .color(pal.text),
            );
            if !before_is_exact_disk
                && let Some(disk_bytes) = disk_file_bytes
                && disk_bytes != before_bytes
            {
                let disk_note = if en {
                    format!("On disk: {}", format_bytes(disk_bytes))
                } else {
                    format!("磁盘文件：{}", format_bytes(disk_bytes))
                };
                ui.label(
                    RichText::new(disk_note)
                        .size(tokens::text::SMALL)
                        .color(pal.text_muted),
                );
            }
        });
        ui_kit::dialog_card_frame(pal).inner_margin(10.0).show(ui, |ui| {
            ui.set_min_width(col_w - 22.0);
            let lbl = if is_final {
                pick(en, "预计释放空间", "Estimated freed")
            } else {
                pick(en, "预估可省空间", "Estimated savings")
            };
            ui.label(RichText::new(lbl).size(tokens::text::SMALL).color(pal.text_muted));
            let val_text = if saved_bytes > 0 {
                format!("-{} ({pct:.1}%)", format_bytes(saved_bytes))
            } else {
                "0 B".to_owned()
            };
            ui.label(
                RichText::new(val_text)
                    .font(ui_kit::medium_in(ui.ctx(), tokens::text::H2))
                    .color(if saved_bytes > 0 {
                        pal.accent
                    } else {
                        pal.text_muted
                    }),
            );
        });
        ui_kit::dialog_card_frame(pal).inner_margin(10.0).show(ui, |ui| {
            ui.set_min_width(col_w - 22.0);
            let lbl = if is_final {
                pick(en, "保存后预计体积", "Projected saved size")
            } else {
                pick(en, "预估瘦身后体积", "Estimated after")
            };
            ui.label(RichText::new(lbl).size(tokens::text::SMALL).color(pal.text_muted));
            ui.label(
                RichText::new(format_bytes(after_bytes))
                    .font(ui_kit::medium_in(ui.ctx(), tokens::text::H2))
                    .color(pal.text),
            );
        });
    });
}

fn draw_ghost_card(
    ui: &mut egui::Ui,
    pal: crate::theme::ThemePalette,
    en: bool,
    a: &SlimAnalysis,
    opts: &mut SlimOptions,
    expanded: &mut bool,
    est_bytes: u64,
) {
    let total = a.total_ghost_items();
    let sheet_cnt = a.ghost_sheet_count();
    ui_kit::dialog_card_frame(pal).inner_margin(10.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui_kit::checkbox_enabled(
                ui,
                total > 0,
                &mut opts.clean_ghost_ranges,
                pick(
                    en,
                    "幽灵空行/空列与尾部残留样式",
                    "Ghost empty rows/cols & trailing styles",
                ),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let badge = if total > 0 {
                    if en {
                        format!("{sheet_cnt} sheet(s) · ~{} saved", format_bytes(est_bytes))
                    } else {
                        format!("{sheet_cnt} 张表 · 约省 {}", format_bytes(est_bytes))
                    }
                } else {
                    pick(en, "未发现冗余", "Clean").to_owned()
                };
                ui.label(
                    RichText::new(badge)
                        .size(tokens::text::SMALL)
                        .color(if total > 0 { pal.accent } else { pal.text_muted }),
                );
            });
        });

        ui.add_space(tokens::space::XS);
        let ghost_summary = if en {
            format!(
                "Trailing empty styled cells {} · residual row/col styles {} · extra row heights/col widths {} (data, objects, formula targets, hidden rows/cols, and bordered templates are protected)",
                a.total_ghost_style_cells,
                a.total_ghost_row_style_rows + a.total_ghost_col_style_cols,
                a.total_ghost_row_heights + a.total_ghost_col_widths,
            )
        } else {
            format!(
                "尾部空样式格 {} · 行/列残留样式 {} · 多余行高/列宽 {}（自动保护数据、对象、公式目标、手动隐藏行列与连续模板边框）",
                a.total_ghost_style_cells,
                a.total_ghost_row_style_rows + a.total_ghost_col_style_cols,
                a.total_ghost_row_heights + a.total_ghost_col_widths,
            )
        };
        ui.label(
            RichText::new(ghost_summary)
                .size(tokens::text::SMALL)
                .color(pal.text_muted),
        );

        if sheet_cnt > 0 {
            ui.add_space(tokens::space::XS);
            let toggle_txt = if *expanded {
                pick(en, "收起受影响工作表范围", "Hide affected sheets")
            } else {
                pick(en, "查看受影响工作表范围…", "Inspect affected sheets…")
            };
            if ui_kit::link_button(ui, toggle_txt).clicked() {
                *expanded = !*expanded;
            }
            if *expanded {
                ui.add_space(tokens::space::XS);
                ui_kit::dialog_list_frame(pal).inner_margin(6.0).show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("wb_slim_ghost_sheets_scroll")
                        .max_height(120.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for rep in &a.sheet_reports {
                                if !rep.has_ghost_bloat() {
                                    continue;
                                }
                                let content_str = match rep.content_bounds {
                                    Some((r, c)) => format!("R{}C{}", r + 1, c + 1),
                                    None => pick(en, "空白", "Empty").to_owned(),
                                };
                                let tail_str = match rep.tail_extent {
                                    Some((r, c)) => format!("R{}C{}", r + 1, c + 1),
                                    None => "-".to_owned(),
                                };
                                let tpl_note = if rep.preserved_template_rows > 0
                                    || rep.preserved_template_cols > 0
                                {
                                    if en {
                                        format!(
                                            " · protected template {}r/{}c",
                                            rep.preserved_template_rows, rep.preserved_template_cols
                                        )
                                    } else {
                                        format!(
                                            " · 已保护模板 {}行/{}列",
                                            rep.preserved_template_rows, rep.preserved_template_cols
                                        )
                                    }
                                } else {
                                    String::new()
                                };
                                let row_txt = if en {
                                    format!(
                                        "• {}: content {} → tail {} (clear {} items{})",
                                        rep.sheet_name,
                                        content_str,
                                        tail_str,
                                        rep.total_ghost_items(),
                                        tpl_note
                                    )
                                } else {
                                    format!(
                                        "• {}：真实边界 {} → 尾部延伸 {}（清理 {} 项{}）",
                                        rep.sheet_name,
                                        content_str,
                                        tail_str,
                                        rep.total_ghost_items(),
                                        tpl_note
                                    )
                                };
                                ui.label(
                                    RichText::new(row_txt)
                                        .size(tokens::text::SMALL)
                                        .color(pal.text),
                                );
                            }
                        });
                });
            }
        }
    });
}

fn draw_names_card(
    ui: &mut egui::Ui,
    pal: crate::theme::ThemePalette,
    en: bool,
    a: &SlimAnalysis,
    opts: &mut SlimOptions,
    expanded: &mut bool,
    ref_broken_expanded: &mut bool,
    est_bytes: u64,
) {
    let broken_cnt = a.broken_names.len();
    let ref_broken_cnt = a.referenced_broken_names.len();
    let unref_cnt = a.unreferenced_names.len();
    ui_kit::dialog_card_frame(pal).inner_margin(10.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, pick(en, "冗余定义名称", "Redundant defined names"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let badge = if broken_cnt + unref_cnt > 0 {
                    if en {
                        format!(
                            "Broken {broken_cnt} · Unreferenced {unref_cnt} · ~{} saved",
                            format_bytes(est_bytes)
                        )
                    } else {
                        format!(
                            "失效 {broken_cnt} · 未引用 {unref_cnt} · 约省 {}",
                            format_bytes(est_bytes)
                        )
                    }
                } else {
                    pick(en, "未发现冗余", "Clean").to_owned()
                };
                ui.label(
                    RichText::new(badge)
                        .size(tokens::text::SMALL)
                        .color(if broken_cnt + unref_cnt > 0 {
                            pal.accent
                        } else {
                            pal.text_muted
                        }),
                );
            });
        });
        ui.add_space(tokens::space::XS);

        let broken_lbl = if en {
            format!(
                "Remove unreferenced broken names (#REF!) ({broken_cnt}, high safety, checked by default)"
            )
        } else {
            format!(
                "清理未被引用的失效定义名称 (#REF! / 无效作用域)（{broken_cnt} 个，高安全级，默认勾选）"
            )
        };
        ui_kit::checkbox_enabled(
            ui,
            broken_cnt > 0,
            &mut opts.clean_broken_names,
            &broken_lbl,
        );

        if ref_broken_cnt > 0 {
            ui.add_space(tokens::space::XS);
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                &format!(
                    "{}{ref_broken_cnt}{}",
                    pick(en, "已自动保护 ", "Protected "),
                    pick(
                        en,
                        " 个仍被引用的含 #REF! 定义名称",
                        " still-referenced #REF! defined name(s)"
                    )
                ),
                pick(
                    en,
                    "这些名称定义中包含 #REF!（例如 IFERROR/IF 分支），但仍被活公式或对象引用；默认跳过不删，防止引用公式变为 #NAME?。",
                    "These names contain #REF! (e.g. inside IFERROR/IF) but are still referenced; skipped to avoid #NAME? errors.",
                ),
            );
            let txt = if *ref_broken_expanded {
                pick(en, "收起受保护含 #REF! 名称", "Hide protected #REF! names")
            } else {
                pick(en, "查看受保护含 #REF! 名称…", "Inspect protected #REF! names…")
            };
            if ui_kit::link_button(ui, txt).clicked() {
                *ref_broken_expanded = !*ref_broken_expanded;
            }
            if *ref_broken_expanded {
                ui.add_space(tokens::space::XS);
                ui_kit::dialog_list_frame(pal).inner_margin(6.0).show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("wb_slim_ref_broken_names_scroll")
                        .max_height(120.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for item in &a.referenced_broken_names {
                                ui.label(
                                    RichText::new(format!(
                                        "• {} [{}] = {}",
                                        item.name,
                                        name_scope_label(en, item),
                                        item.formula
                                    ))
                                    .size(tokens::text::SMALL)
                                    .color(pal.text),
                                );
                            }
                        });
                });
            }
        }

        ui.horizontal(|ui| {
            let unref_lbl = if en {
                format!(
                    "Remove unreferenced defined names ({unref_cnt}, optional, unchecked by default)"
                )
            } else {
                format!("清理未引用孤立定义名称（{unref_cnt} 个，可选，默认不勾选）")
            };
            ui_kit::checkbox_enabled(
                ui,
                unref_cnt > 0,
                &mut opts.clean_unreferenced_names,
                &unref_lbl,
            );
            if unref_cnt > 0 {
                let txt = if *expanded {
                    pick(en, "收起清单", "Hide list")
                } else {
                    pick(en, "预览名称清单…", "Preview names…")
                };
                if ui_kit::link_button(ui, txt).clicked() {
                    *expanded = !*expanded;
                }
            }
        });

        if a.has_indirect_formulas && unref_cnt > 0 {
            ui.add_space(tokens::space::XS);
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                pick(en, "检测到 INDIRECT 动态引用", "INDIRECT dynamic references detected"),
                pick(
                    en,
                    "工作簿包含 INDIRECT 公式（如多级联动下拉列表），部分名称可能通过字符串动态引用，清理未引用名称前请展开清单核对。",
                    "Workbook uses INDIRECT (e.g. cascading dropdowns). Review the unreferenced names list carefully before deleting.",
                ),
            );
        }

        if *expanded && unref_cnt > 0 {
            ui.add_space(tokens::space::XS);
            ui_kit::dialog_list_frame(pal).inner_margin(6.0).show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("wb_slim_unref_names_scroll")
                    .max_height(140.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for item in &a.unreferenced_names {
                            let mut include =
                                !opts.excluded_unreferenced_names.contains(&item.index);
                            let label = format!(
                                "{} [{}] = {}",
                                item.name,
                                name_scope_label(en, item),
                                item.formula
                            );
                            if ui_kit::checkbox_enabled(
                                ui,
                                opts.clean_unreferenced_names,
                                &mut include,
                                &label,
                            )
                            .changed()
                            {
                                if include {
                                    opts.excluded_unreferenced_names.remove(&item.index);
                                } else {
                                    opts.excluded_unreferenced_names.insert(item.index);
                                }
                            }
                        }
                    });
            });
        }
    });
}

fn draw_styles_card(
    ui: &mut egui::Ui,
    pal: crate::theme::ThemePalette,
    en: bool,
    a: &SlimAnalysis,
    opts: &mut SlimOptions,
    est_bytes: u64,
) {
    let redundant = a.total_redundant_styles();
    ui_kit::dialog_card_frame(pal).inner_margin(10.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui_kit::checkbox_enabled(
                ui,
                redundant > 0,
                &mut opts.clean_styles,
                pick(en, "冗余样式清理与重复样式去重", "Clean unused & duplicate styles"),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let badge = if redundant > 0 {
                    if en {
                        format!("{redundant} redundant · ~{} saved", format_bytes(est_bytes))
                    } else {
                        format!("可精简 {redundant} 项 · 约省 {}", format_bytes(est_bytes))
                    }
                } else {
                    pick(en, "已最简", "Optimal").to_owned()
                };
                ui.label(
                    RichText::new(badge)
                        .size(tokens::text::SMALL)
                        .color(if redundant > 0 { pal.accent } else { pal.text_muted }),
                );
            });
        });
        ui.add_space(tokens::space::XS);
        let disk_note = match a.disk_xf_count {
            Some(xf) if a.disk_xf_bloat > 0 => {
                if en {
                    format!(" · {xf} XF entries in disk styles")
                } else {
                    format!(" · 磁盘样式表膨胀 {xf} 条 XF")
                }
            }
            _ => String::new(),
        };
        let style_summary = if en {
            format!(
                "Unused styles {} · duplicate styles {} ({} groups){disk_note}. Historical style slots stay in memory for lossless undo; styles.xml is compacted on save.",
                a.unused_style_entries, a.duplicate_style_entries, a.duplicate_style_groups
            )
        } else {
            format!(
                "未使用样式 {} · 完全重复样式 {}（{} 组）{disk_note}。内存中保留历史样式槽以保障撤销栈无损，保存时重建精简 styles.xml。",
                a.unused_style_entries, a.duplicate_style_entries, a.duplicate_style_groups
            )
        };
        ui.label(
            RichText::new(style_summary)
                .size(tokens::text::SMALL)
                .color(pal.text_muted),
        );
    });
}

fn draw_media_card(
    ui: &mut egui::Ui,
    pal: crate::theme::ThemePalette,
    en: bool,
    a: &SlimAnalysis,
    opts: &mut SlimOptions,
    est_compress: u64,
    est_dedup: u64,
    est_orphan: u64,
) {
    let total_imgs = a.floating_image_count + a.cell_image_count;
    let est_media = est_compress
        .saturating_add(est_dedup)
        .saturating_add(est_orphan);

    ui_kit::dialog_card_frame(pal).inner_margin(10.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(
                ui,
                pick(en, "图片批量压缩与媒体去重", "Batch image compression & deduplication"),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let badge = if total_imgs > 0 || !a.orphan_cell_image_ids.is_empty() {
                    if en {
                        format!(
                            "{total_imgs} image(s) ({}) · ~{} saved",
                            format_bytes(a.total_media_bytes),
                            format_bytes(est_media)
                        )
                    } else {
                        format!(
                            "{total_imgs} 张（共 {}）· 预估省 {}",
                            format_bytes(a.total_media_bytes),
                            format_bytes(est_media)
                        )
                    }
                } else {
                    pick(en, "无图片资源", "No images").to_owned()
                };
                ui.label(
                    RichText::new(badge)
                        .size(tokens::text::SMALL)
                        .color(if est_media > 0 { pal.accent } else { pal.text_muted }),
                );
            });
        });

        ui.add_space(tokens::space::XS);
        let media_summary = if en {
            format!(
                "Floating {} · embedded {} · lazy-loaded {} · compressible {} (preserves transparent PNG & APNG; replaces only if smaller)",
                a.floating_image_count,
                a.cell_image_count,
                a.lazy_image_count,
                a.compressible_image_count
            )
        } else {
            format!(
                "浮动图片 {} · 内嵌图片 {} · 延迟加载 {} · 可压缩 {}（保留透明 PNG 和动态 PNG，仅在文件变小时替换）",
                a.floating_image_count,
                a.cell_image_count,
                a.lazy_image_count,
                a.compressible_image_count
            )
        };
        ui.label(
            RichText::new(media_summary)
                .size(tokens::text::SMALL)
                .color(pal.text_muted),
        );

        ui.add_space(tokens::space::M);
        ui_kit::checkbox_enabled(
            ui,
            a.compressible_image_count > 0,
            &mut opts.compress_images,
            pick(en, "批量压缩图片分辨率与体积", "Compress workbook images"),
        );

        if opts.compress_images && a.compressible_image_count > 0 {
            ui.add_space(tokens::space::XS);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(pick(en, "清晰度档位：", "Preset:"))
                        .size(tokens::text::SMALL)
                        .color(pal.text_muted),
                );
                let items: Vec<(ImageQualityPreset, &str)> = ImageQualityPreset::ALL
                    .iter()
                    .map(|&p| (p, preset_label(en, p)))
                    .collect();
                if let Some(picked) =
                    ui_kit::dialog_segmented_pills(ui, Some(opts.image_preset), &items)
                {
                    opts.image_preset = picked;
                    opts.jpeg_quality = picked.default_jpeg_quality();
                }
            });

            if opts.image_preset != ImageQualityPreset::DedupOnly {
                ui.add_space(tokens::space::XS);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(pick(en, "JPEG 压缩质量：", "JPEG quality:"))
                            .size(tokens::text::SMALL)
                            .color(pal.text_muted),
                    );
                    let mut q = opts.jpeg_quality as f32;
                    let resp = ui.add(
                        ui_kit::VectorSlider::new(&mut q, 50.0..=95.0)
                            .integer()
                            .suffix("%")
                            .a11y_label(pick(en, "JPEG 压缩质量", "JPEG quality")),
                    );
                    if resp.changed() {
                        opts.jpeg_quality = (q.round() as u8).clamp(50, 95);
                    }
                });
            }
        }

        ui.add_space(tokens::space::XS);
        let dedup_lbl = if en {
            format!(
                "Deduplicate identical media blobs ({} duplicate(s), saves {})",
                a.duplicate_media_items,
                format_bytes(a.duplicate_media_bytes),
            )
        } else {
            format!(
                "合并内容哈希相同的重复图片资源（发现 {} 处重复，可省 {}）",
                a.duplicate_media_items,
                format_bytes(a.duplicate_media_bytes),
            )
        };
        ui_kit::checkbox_enabled(
            ui,
            a.duplicate_media_items > 0,
            &mut opts.dedup_media,
            &dedup_lbl,
        );

        let orphan_lbl = if en {
            format!(
                "Remove orphan embedded cell images ({} found, saves {})",
                a.orphan_cell_image_ids.len(),
                format_bytes(a.orphan_cell_image_bytes),
            )
        } else {
            format!(
                "清理未被公式引用的孤立内嵌图片（发现 {} 项，可省 {}）",
                a.orphan_cell_image_ids.len(),
                format_bytes(a.orphan_cell_image_bytes),
            )
        };
        ui_kit::checkbox_enabled(
            ui,
            !a.orphan_cell_image_ids.is_empty(),
            &mut opts.clean_orphan_cell_images,
            &orphan_lbl,
        );
    });
}

/// 面向用户的可读字节格式化（B / KB / MB / GB）。
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}
