//! Cohesive 3-tab `ui_kit` dialog for Batch Cell Image Companion Tools:
//! 1. 按列批量匹配插图 (Match & Insert from folder by key column)
//! 2. 浮动图片 ↔ 单元格内嵌图片一键互转 (Atomic Floating <-> Embedded converter)
//! 3. 一键批量导出表内图片并按指定列命名 (Batch Export named by column(s))
//!
//! Narrow-interface module: strictly zero references to `SheetApp`, `&mut Workbook`,
//! `&mut Sheet`, `&mut UndoStack`, or `&mut Net`.

use std::path::PathBuf;

use eframe::egui;
use sheetcore::image_batch::{
    AnchorPolicy, BatchInsertMode, ConflictPolicy, ConvertDirection, ConvertItemStatus,
    ConvertOptions, ConvertPlan, EmbeddedConvertScope, ExportFormat, ExportImageSource,
    ExportOptions, ExportPlan, ExportScope, ExportSourceFilter, FloatingConvertScope,
    MAX_ROW_HEIGHT_PX, MAX_SCAN_FILES, MIN_ROW_HEIGHT_PX, MatchInsertOptions, MatchMode, MatchPlan,
    MatchRowStatus, detect_sheet_columns, plan_embedded_to_floating, plan_floating_to_embedded,
};
use sheetcore::model::{Workbook, cell_name, col_label};
use sheetcore::sheet_split::{SplitColumn, SplitLayout};

use super::worker::{
    BgJob, ExportReport, PreparedConvertCommit, PreparedMatchCommit, SheetCommitStamp, WORKER_POLL,
    spawn_convert_prepare_job, spawn_export_preview_job, spawn_export_run_job,
    spawn_match_decode_job, spawn_match_preview_job,
};
use crate::i18n::{is_en, pick};
use crate::ui_kit;

/// Active tool tab inside [`BatchImageToolsDialog`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum BatchImageTab {
    #[default]
    MatchInsert = 0,
    Convert = 1,
    Export = 2,
}

impl BatchImageTab {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Convert,
            2 => Self::Export,
            _ => Self::MatchInsert,
        }
    }
}

/// Read-only snapshot passed by the host each frame.
pub(crate) struct BatchImageView<'a> {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) book: &'a Workbook,
    pub(crate) sheet: usize,
    pub(crate) active: (u32, u32),
    pub(crate) sel_rects: &'a [(u32, u32, u32, u32)],
    pub(crate) selected_pics: &'a [usize],
    pub(crate) finish_pending_calc: bool,
    pub(crate) in_collab: bool,
    /// Whether cells can give up their pictures: not while the room has an older client.
    pub(crate) can_float_cells: bool,
    pub(crate) room_lost: bool,
}

/// Actions emitted by [`BatchImageToolsDialog::show`] for the host to execute.
pub(crate) enum BatchImageEvent {
    None,
    Close,
    PickMatchFolder,
    PickExportFolder,
    OpenFolder(PathBuf),
    CommitMatch(PreparedMatchCommit),
    CommitConvert(PreparedConvertCommit),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MatchPreviewFilter {
    #[default]
    All,
    Matched,
    Missing,
    Ambiguous,
    Skipped,
}

#[derive(Clone, PartialEq)]
struct MatchPreviewKey {
    sheet_id: u64,
    cell_rev: u64,
    style_rev: u64,
    date_system: sheetcore::model::DateSystem,
    finish_pending_calc: bool,
    hidden_rev: u64,
    hidden_user_rev: u64,
    opts: MatchInsertOptions,
}

/// Cheap enough for every frame: image bytes are identified by address, not content.
fn picture_placement_hash(pics: &[sheetcore::pic::Picture]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    pics.len().hash(&mut h);
    for p in pics {
        p.rect.hash(&mut h);
        p.off.hash(&mut h);
        p.placement.hash(&mut h);
        p.part.hash(&mut h);
        p.ext.hash(&mut h);
        p.name.hash(&mut h);
        p.rot_deg.to_bits().hash(&mut h);
        p.flip_h.hash(&mut h);
        p.flip_v.hash(&mut h);
        p.crop.map(f32::to_bits).hash(&mut h);
        p.data
            .as_ref()
            .map(|bytes| (bytes.as_ptr() as usize, bytes.len()))
            .hash(&mut h);
    }
    h.finish()
}

#[derive(Clone, PartialEq, Eq)]
struct ConvertCacheKey {
    sheet_id: u64,
    cell_rev: u64,
    /// 行列位置、合并和隐藏状态决定图片落在哪个单元格。
    layout_revs: [u64; 7],
    /// 每张图片的位置和身份。协作成员移动图片后，旧计划必须作废。
    pics: u64,
    sel_rects: Vec<(u32, u32, u32, u32)>,
    selected_pics: Vec<usize>,
    opts: ConvertOptions,
}

#[derive(Clone, PartialEq, Eq)]
struct ExportSheetKey {
    index: usize,
    sheet_id: u64,
    name: String,
    cell_rev: u64,
    style_rev: u64,
    layout_revs: [u64; 7],
    pictures: u64,
}

fn image_layout_key(sh: &sheetcore::Sheet) -> [u64; 7] {
    [
        sh.coordinate_revision(),
        sh.merges_revision(),
        sh.rows.revision(),
        sh.cols.revision(),
        sh.hidden_rows.revision(),
        sh.hidden_rows_user.revision(),
        sh.hidden_cols.revision(),
    ]
}

#[derive(Clone, PartialEq, Eq)]
struct ExportPreviewKey {
    sheets: Vec<ExportSheetKey>,
    date_system: sheetcore::model::DateSystem,
    finish_pending_calc: bool,
    sel_rects: Vec<(u32, u32, u32, u32)>,
    opts: ExportOptions,
}

struct CachedSheetCols {
    stamp: (u64, u64, u64, Option<Option<u32>>),
    layout: Option<SplitLayout>,
    cols: Vec<SplitColumn>,
}

/// Self-contained modal dialog state for all 3 Batch Cell Image Companion Tools.
/// Dropping cancels any running background scan/decode/export thread immediately.
pub(crate) struct BatchImageToolsDialog {
    pub(crate) tab: u8,
    pub(crate) doc_uid: u64,
    sheet_cols: Option<CachedSheetCols>,

    // --- Tab 0: Match & Insert ---
    pub(crate) match_opts: MatchInsertOptions,
    header_override: Option<Option<u32>>,
    match_filter: MatchPreviewFilter,
    match_preview: Option<(MatchPreviewKey, Result<MatchPlan, String>)>,
    match_preview_job: Option<(MatchPreviewKey, BgJob<MatchPlan>)>,
    match_decode_job: Option<BgJob<PreparedMatchCommit>>,
    match_error: String,
    match_notice: String,

    // --- Tab 1: Floating <-> Embedded Convert ---
    pub(crate) convert_opts: ConvertOptions,
    convert_cache: Option<(ConvertCacheKey, ConvertPlan)>,
    convert_job: Option<BgJob<PreparedConvertCommit>>,
    convert_error: String,
    convert_notice: String,
    convert_notice_is_warn: bool,

    // --- Tab 2: Batch Export ---
    pub(crate) export_opts: ExportOptions,
    export_preview: Option<(ExportPreviewKey, Result<ExportPlan, String>)>,
    export_preview_job: Option<(ExportPreviewKey, BgJob<ExportPlan>)>,
    export_run_job: Option<BgJob<ExportReport>>,
    export_report: Option<ExportReport>,
    export_error: String,
}

impl BatchImageToolsDialog {
    pub(crate) fn new(tab: BatchImageTab, view: &BatchImageView<'_>) -> Self {
        let mut match_opts = MatchInsertOptions::default();
        let mut convert_opts = ConvertOptions::default();
        let mut export_opts = ExportOptions::default();

        if let Some(dir) = view.book.path.as_deref().and_then(|p| p.parent()) {
            export_opts.output_dir = dir.join("导出图片");
        }
        if !view.selected_pics.is_empty() {
            convert_opts.direction = ConvertDirection::FloatingToEmbedded;
            convert_opts.floating_scope = FloatingConvertScope::SelectedPictures;
        }
        if let Some((layout, cols)) =
            detect_sheet_columns(view.book, view.sheet, view.active, None)
        {
            match_opts.header_row = layout.header;
            match_opts.skip_header = layout.header.is_some();
            if let Some(first_col) = cols.first() {
                match_opts.key_col = first_col.col;
                match_opts.target_col = suggest_target_col(&cols, first_col.col);
                export_opts.naming_cols = vec![first_col.col];
            }
        } else {
            match_opts.key_col = view.active.1;
            match_opts.target_col = view.active.1.saturating_add(1).min(16_383);
        }

        let mut dlg = Self {
            tab: tab as u8,
            doc_uid: view.doc_uid,
            sheet_cols: None,
            match_opts,
            header_override: None,
            match_filter: MatchPreviewFilter::All,
            match_preview: None,
            match_preview_job: None,
            match_decode_job: None,
            match_error: String::new(),
            match_notice: String::new(),
            convert_opts,
            convert_cache: None,
            convert_job: None,
            convert_error: String::new(),
            convert_notice: String::new(),
            convert_notice_is_warn: false,
            export_opts,
            export_preview: None,
            export_preview_job: None,
            export_run_job: None,
            export_report: None,
            export_error: String::new(),
        };
        dlg.refresh_sheet_cols(view);
        dlg
    }

    pub(crate) fn switch_tab(&mut self, tab: BatchImageTab, view: &BatchImageView<'_>) {
        self.tab = tab as u8;
        if tab == BatchImageTab::Convert && !view.selected_pics.is_empty() {
            self.convert_opts.direction = ConvertDirection::FloatingToEmbedded;
            self.convert_opts.floating_scope = FloatingConvertScope::SelectedPictures;
        }
        self.refresh_sheet_cols(view);
    }

    pub(crate) fn set_match_folder(&mut self, folder: PathBuf) {
        self.match_opts.folder = folder;
        self.match_preview = None;
        self.match_preview_job = None;
        self.match_error.clear();
        self.match_notice.clear();
    }

    pub(crate) fn set_export_folder(&mut self, folder: PathBuf) {
        self.export_opts.output_dir = folder;
        self.export_preview = None;
        self.export_preview_job = None;
        self.export_report = None;
        self.export_error.clear();
    }

    pub(crate) fn set_commit_error(&mut self, origin: BatchImageTab, msg: String) {
        match origin {
            BatchImageTab::MatchInsert => {
                self.match_error = msg;
                self.match_notice.clear();
            }
            BatchImageTab::Convert => {
                self.convert_error = msg;
                self.convert_notice.clear();
                self.convert_notice_is_warn = false;
            }
            BatchImageTab::Export => {
                self.export_error = msg;
            }
        }
    }

    pub(crate) fn set_commit_success(&mut self, origin: BatchImageTab, msg: String) {
        self.set_commit_success_with_warning(origin, msg, false);
    }

    pub(crate) fn set_commit_success_with_warning(
        &mut self,
        origin: BatchImageTab,
        msg: String,
        warn: bool,
    ) {
        match origin {
            BatchImageTab::MatchInsert => {
                self.match_error.clear();
                self.match_notice = msg;
                self.match_preview = None;
            }
            BatchImageTab::Convert => {
                self.convert_error.clear();
                self.convert_notice = msg;
                self.convert_notice_is_warn = warn;
                self.convert_cache = None;
            }
            BatchImageTab::Export => {
                self.export_error.clear();
            }
        }
    }

    fn has_active_worker(&self) -> bool {
        self.match_preview_job.is_some()
            || self.match_decode_job.is_some()
            || self.convert_job.is_some()
            || self.export_preview_job.is_some()
            || self.export_run_job.is_some()
    }

    fn refresh_sheet_cols(&mut self, view: &BatchImageView<'_>) {
        let Some(sh) = view.book.sheets.get(view.sheet) else {
            self.sheet_cols = None;
            return;
        };
        let stamp = (sh.identity, sh.cell_revision(), sh.display_style_revision(), self.header_override);
        if self.sheet_cols.as_ref().is_some_and(|c| c.stamp == stamp) {
            return;
        }
        let detected = detect_sheet_columns(view.book, view.sheet, view.active, self.header_override);
        let (layout, cols) = match detected {
            Some((l, c)) => (Some(l), c),
            None => (None, Vec::new()),
        };
        if self.header_override.is_none()
            && let Some(l) = layout
        {
            self.match_opts.header_row = l.header;
        }
        self.sheet_cols = Some(CachedSheetCols { stamp, layout, cols });
    }

    fn poll_commits(&mut self) -> BatchImageEvent {
        // 1. Match decode job
        if let Some(job) = &self.match_decode_job
            && let Some(res) = job.poll_edit()
        {
            self.match_decode_job = None;
            match res {
                Ok(prepared) => return BatchImageEvent::CommitMatch(prepared),
                Err(err) => {
                    self.match_error = err;
                    self.match_notice.clear();
                }
            }
        }

        // 2. Convert prepare job
        if let Some(job) = &self.convert_job
            && let Some(res) = job.poll_edit()
        {
            self.convert_job = None;
            match res {
                Ok(prepared) => return BatchImageEvent::CommitConvert(prepared),
                Err(err) => {
                    self.convert_error = err;
                    self.convert_notice.clear();
                }
            }
        }

        BatchImageEvent::None
    }

    fn poll_export(&mut self) {
        if let Some(job) = &self.export_run_job
            && let Some(res) = job.poll()
        {
            self.export_run_job = None;
            match res {
                Ok(report) => {
                    self.export_error.clear();
                    self.export_report = Some(report);
                    self.export_preview = None;
                }
                Err(err) => {
                    self.export_error = err;
                }
            }
        }

    }

    fn match_preview_key(&self, view: &BatchImageView<'_>) -> Option<MatchPreviewKey> {
        let sh = view.book.sheets.get(view.sheet)?;
        if self.match_opts.folder.as_os_str().is_empty() {
            return None;
        }
        Some(MatchPreviewKey {
            sheet_id: sh.identity,
            cell_rev: sh.cell_revision(),
            style_rev: sh.display_style_revision(),
            date_system: view.book.date_system,
            finish_pending_calc: view.finish_pending_calc,
            hidden_rev: sh.hidden_rows.revision(),
            hidden_user_rev: sh.hidden_rows_user.revision(),
            opts: self.match_opts.clone(),
        })
    }

    fn refresh_match_preview(&mut self, view: &BatchImageView<'_>) {
        let wanted = self.match_preview_key(view);
        if self.match_preview.as_ref().is_some_and(|(k, _)| Some(k) != wanted.as_ref()) {
            self.match_preview = None;
        }
        if let Some((key, job)) = &self.match_preview_job {
            if let Some(res) = job.poll() {
                let accept = !job.is_cancelled() && Some(key) == wanted.as_ref();
                let done_key = key.clone();
                self.match_preview_job = None;
                if accept {
                    self.match_preview = Some((done_key, res));
                }
            } else {
                if Some(key) != wanted.as_ref() {
                    job.cancel();
                }
                return;
            }
        }
        let Some(key) = wanted else {
            self.match_preview = None;
            return;
        };
        if self.match_preview.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        let job = spawn_match_preview_job(
            view.book,
            view.finish_pending_calc,
            view.sheet,
            key.opts.clone(),
        );
        self.match_preview_job = Some((key, job));
    }

    #[cfg(test)]
    pub(crate) fn convert_plan_signature(&mut self, view: &BatchImageView<'_>) -> u64 {
        self.refresh_convert_plan(view);
        self.convert_cache.as_ref().map_or(0, |(key, _)| key.pics)
    }

    fn refresh_convert_plan(&mut self, view: &BatchImageView<'_>) {
        let Some(sh) = view.book.sheets.get(view.sheet) else {
            self.convert_cache = None;
            return;
        };
        let key = ConvertCacheKey {
            sheet_id: sh.identity,
            cell_rev: sh.cell_revision(),
            layout_revs: image_layout_key(sh),
            pics: picture_placement_hash(&sh.pictures),
            sel_rects: view.sel_rects.to_vec(),
            selected_pics: view.selected_pics.to_vec(),
            opts: self.convert_opts.clone(),
        };
        if self.convert_cache.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        let plan = match self.convert_opts.direction {
            ConvertDirection::FloatingToEmbedded => plan_floating_to_embedded(
                view.book,
                view.sheet,
                view.selected_pics,
                view.sel_rects,
                &self.convert_opts,
            ),
            ConvertDirection::EmbeddedToFloating => {
                plan_embedded_to_floating(view.book, view.sheet, view.sel_rects, &self.convert_opts)
            }
        };
        self.convert_cache = Some((key, plan));
    }

    fn export_preview_key(&self, view: &BatchImageView<'_>) -> Option<ExportPreviewKey> {
        let current = view.book.sheets.get(view.sheet)?;
        let key = |(index, sh): (usize, &sheetcore::Sheet)| ExportSheetKey {
            index,
            sheet_id: sh.identity,
            name: sh.name.clone(),
            cell_rev: sh.cell_revision(),
            style_rev: sh.display_style_revision(),
            layout_revs: image_layout_key(sh),
            pictures: picture_placement_hash(&sh.pictures),
        };
        let sheets = match self.export_opts.scope {
            ExportScope::EntireWorkbook => view.book.sheets.iter().enumerate()
                .filter(|(_, sh)| !sh.hidden)
                .map(key)
                .collect(),
            _ => vec![key((view.sheet, current))],
        };
        Some(ExportPreviewKey {
            sheets,
            date_system: view.book.date_system,
            finish_pending_calc: view.finish_pending_calc,
            sel_rects: view.sel_rects.to_vec(),
            opts: self.export_opts.clone(),
        })
    }

    fn refresh_export_preview(&mut self, view: &BatchImageView<'_>) {
        let wanted = self.export_preview_key(view);
        if self.export_preview.as_ref().is_some_and(|(k, _)| Some(k) != wanted.as_ref()) {
            self.export_preview = None;
        }
        if let Some((key, job)) = &self.export_preview_job {
            if let Some(res) = job.poll() {
                let accept = !job.is_cancelled() && Some(key) == wanted.as_ref();
                let done_key = key.clone();
                self.export_preview_job = None;
                if accept {
                    self.export_preview = Some((done_key, res));
                }
            } else {
                if Some(key) != wanted.as_ref() {
                    job.cancel();
                }
                return;
            }
        }
        let Some(key) = wanted else {
            self.export_preview = None;
            return;
        };
        if self.export_preview.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        let job = spawn_export_preview_job(
            view.book,
            view.finish_pending_calc,
            view.sheet,
            view.sel_rects.to_vec(),
            key.opts.clone(),
        );
        self.export_preview_job = Some((key, job));
    }

    /// Render the modal dialog and return any host event triggered this frame.
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        view: &BatchImageView<'_>,
    ) -> BatchImageEvent {
        self.refresh_sheet_cols(view);
        self.poll_export();
        let preparing = self.match_decode_job.is_some() || self.convert_job.is_some();
        if BatchImageTab::from_u8(self.tab) == BatchImageTab::Convert {
            self.refresh_convert_plan(view);
        }
        let mut open = true;
        let mut event = BatchImageEvent::None;
        let title = pick("单元格图片批处理工具", "Batch Cell Image Tools");

        ui_kit::window(ctx, title, 700.0)
            .id_salt("batch_cell_image_tools")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_tabs(
                    ui,
                    &mut self.tab,
                    &[
                        pick("按列匹配插图", "Match & Insert"),
                        pick("浮图/嵌图互转", "Floating ↔ Cell"),
                        pick("批量导出图片", "Batch Export"),
                    ],
                );
                ui.add_space(4.0);
                event = match BatchImageTab::from_u8(self.tab) {
                    BatchImageTab::MatchInsert => self.draw_match_tab(ui, view),
                    BatchImageTab::Convert => self.draw_convert_tab(ui, view),
                    BatchImageTab::Export => self.draw_export_tab(ui, view),
                };
            });

        if !open {
            return BatchImageEvent::Close;
        }
        if self.has_active_worker() {
            ctx.request_repaint_after(WORKER_POLL);
        }
        // Process a cancellation in this frame before accepting an edit already in the inbox.
        if preparing && matches!(event, BatchImageEvent::None) {
            return self.poll_commits();
        }
        event
    }

    // ------------------------------------------------------------------------
    // Tab 0: Batch Match & Insert
    // ------------------------------------------------------------------------

    fn draw_match_tab(
        &mut self,
        ui: &mut egui::Ui,
        view: &BatchImageView<'_>,
    ) -> BatchImageEvent {
        let mut event = BatchImageEvent::None;
        let pal = crate::theme::palette();
        let busy = self.match_decode_job.is_some();

        ui.add_enabled_ui(!busy, |ui| {
            // 1. Folder selection
            ui_kit::field(ui, pick("图片文件夹", "Image Folder"), |ui| {
                let path_text = if self.match_opts.folder.as_os_str().is_empty() {
                    pick("尚未选择图片文件夹…", "No folder selected…").to_owned()
                } else {
                    self.match_opts.folder.display().to_string()
                };
                ui.horizontal(|ui| {
                    if ui_kit::secondary_button(ui, pick("选择文件夹…", "Browse…")).clicked() {
                        event = BatchImageEvent::PickMatchFolder;
                    }
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&path_text)
                                .size(ui_kit::T_SMALL)
                                .color(if self.match_opts.folder.as_os_str().is_empty() {
                                    pal.text_weak
                                } else {
                                    pal.text
                                }),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&path_text);
                });
            });

            ui_kit::field(ui, "", |ui| {
                ui.horizontal(|ui| {
                    ui_kit::checkbox(
                        ui,
                        &mut self.match_opts.recursive,
                        pick("包含子文件夹（递归扫描）", "Include subfolders"),
                    );
                    ui.add_space(12.0);
                    ui_kit::checkbox(
                        ui,
                        &mut self.match_opts.case_insensitive,
                        pick("忽略大小写", "Case-insensitive"),
                    );
                });
            });

            // 2. Column & header config
            let cols = self
                .sheet_cols
                .as_ref()
                .map(|c| c.cols.as_slice())
                .unwrap_or(&[]);
            ui_kit::field(ui, pick("匹配依据列", "Key Column"), |ui| {
                ui.horizontal(|ui| {
                    col_selector_combo(
                        ui,
                        "img_match_key_col",
                        &mut self.match_opts.key_col,
                        cols,
                        180.0,
                    );
                    ui.add_space(10.0);
                    ui.label(pick("目标插图列", "Target Col"));
                    col_selector_combo(
                        ui,
                        "img_match_target_col",
                        &mut self.match_opts.target_col,
                        cols,
                        180.0,
                    );
                });
            });

            ui_kit::field(ui, pick("表头与行过滤", "Rows"), |ui| {
                ui.horizontal_wrapped(|ui| {
                    let mut header_on = self.match_opts.header_row.is_some();
                    if ui_kit::checkbox(ui, &mut header_on, pick("跳过表头行", "Skip header"))
                        .changed()
                    {
                        self.match_opts.skip_header = header_on;
                        if header_on {
                            let auto_row = self
                                .sheet_cols
                                .as_ref()
                                .and_then(|c| c.layout)
                                .and_then(|l| l.header)
                                .unwrap_or(0);
                            self.match_opts.header_row = Some(auto_row);
                            self.header_override = Some(Some(auto_row));
                        } else {
                            self.match_opts.header_row = None;
                            self.header_override = Some(None);
                        }
                    }
                    if let Some(h) = self.match_opts.header_row {
                        let mut row_1based = (h + 1) as f64;
                        ui.label(pick("第", "Row"));
                        if ui_kit::spin(ui, &mut row_1based, 1.0, 200.0, 1.0, 62.0) {
                            let next = (row_1based as u32).saturating_sub(1);
                            self.match_opts.header_row = Some(next);
                            self.header_override = Some(Some(next));
                        }
                        ui.label(pick("行", ""));
                    }
                    ui.add_space(8.0);
                    ui_kit::checkbox(
                        ui,
                        &mut self.match_opts.skip_hidden,
                        pick("跳过隐藏/筛选行", "Skip hidden rows"),
                    );
                    ui_kit::checkbox(
                        ui,
                        &mut self.match_opts.skip_totals,
                        pick("跳过合计行", "Skip totals"),
                    );
                });
            });

            // 3. Matching rule & overwrite policy
            ui_kit::field(ui, pick("匹配规则", "Match Rule"), |ui| {
                ui.horizontal(|ui| {
                    if let Some(m) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.match_opts.match_mode),
                        &[
                            (MatchMode::ExactStem, pick("精确文件名", "Exact Stem")),
                            (MatchMode::Prefix, pick("前缀匹配", "Prefix")),
                            (MatchMode::Contains, pick("包含匹配", "Contains")),
                        ],
                    ) {
                        self.match_opts.match_mode = m;
                    }
                    ui.add_space(10.0);
                    if let Some(ov) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.match_opts.overwrite),
                        &[
                            (false, pick("仅填空白", "Blanks only")),
                            (true, pick("覆盖已有", "Overwrite")),
                        ],
                    ) {
                        self.match_opts.overwrite = ov;
                    }
                });
            });

            // 4. Insert mode, row height & downscale cap
            ui_kit::field(ui, pick("插入方式", "Insert Mode"), |ui| {
                ui.horizontal_wrapped(|ui| {
                    if let Some(im) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.match_opts.insert_mode),
                        &[
                            (
                                BatchInsertMode::Embedded,
                                pick("嵌入单元格（推荐）", "In-Cell (DISPIMG)"),
                            ),
                            (BatchInsertMode::Floating, pick("浮动图片", "Floating")),
                        ],
                    ) {
                        self.match_opts.insert_mode = im;
                    }
                    ui.add_space(8.0);
                    ui.label(pick("像素上限", "Max px"));
                    let mut cap_choice = self.match_opts.max_dim_px.unwrap_or(0);
                    if ui_kit::combo_box(
                        ui,
                        "img_match_max_dim",
                        &mut cap_choice,
                        &[
                            (0, pick("保持原图", "Original")),
                            (1600, "1600 px"),
                            (1200, "1200 px"),
                            (800, "800 px"),
                        ],
                        104.0,
                    ) {
                        self.match_opts.max_dim_px = (cap_choice > 0).then_some(cap_choice);
                    }
                });
            });

            if self.match_opts.insert_mode == BatchInsertMode::Embedded {
                ui_kit::field(ui, pick("行高适配", "Row Height"), |ui| {
                    ui.horizontal(|ui| {
                        let allow_rh = !view.in_collab;
                        if !allow_rh && self.match_opts.auto_fit_row_height {
                            self.match_opts.auto_fit_row_height = false;
                        }
                        ui.add_enabled_ui(allow_rh, |ui| {
                            ui_kit::checkbox(
                                ui,
                                &mut self.match_opts.auto_fit_row_height,
                                pick("自动增高匹配行", "Auto-fit row height"),
                            );
                            if self.match_opts.auto_fit_row_height {
                                let mut h = self.match_opts.target_row_height_px as f64;
                                if ui_kit::spin(
                                    ui,
                                    &mut h,
                                    MIN_ROW_HEIGHT_PX as f64,
                                    MAX_ROW_HEIGHT_PX as f64,
                                    8.0,
                                    72.0,
                                ) {
                                    self.match_opts.target_row_height_px = h as f32;
                                }
                                ui.label("px");
                            }
                        });
                        if !allow_rh {
                            ui.label(
                                egui::RichText::new(pick(
                                    "（协作模式下插图不联动改行高）",
                                    "(Disabled in collab rooms)",
                                ))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                            );
                        }
                    });
                });
            }
        });

        self.refresh_match_preview(view);
        // 5. Decode progress bar OR preview summary + table
        if let Some(job) = &self.match_decode_job {
            let (done, total) = job.progress();
            let frac = if total > 0 {
                done as f32 / total as f32
            } else {
                0.0
            };
            let lbl = if is_en() {
                format!("Preparing images {done} / {total}…")
            } else {
                format!("正在解码与缩放图片 {done} / {total}…")
            };
            ui_kit::progress_bar(ui, frac, &lbl);
        } else {
            self.draw_match_preview_section(ui, pal);
        }

        if !self.match_error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("操作未执行", "Not Applied"),
                &self.match_error,
            );
        } else if !self.match_notice.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Info,
                pick("操作完成", "Completed"),
                &self.match_notice,
            );
        }

        // 6. Footer
        let ready_count = self
            .match_preview
            .as_ref()
            .and_then(|(_, r)| r.as_ref().ok())
            .map_or(0, |p| p.matched_count);
        let can_commit = !busy
            && self.match_preview_job.is_none()
            && ready_count > 0
            && !view.room_lost;

        if busy {
            ui_kit::footer_split(
                ui,
                |ui| {
                    ui.label(
                        egui::RichText::new(pick("支持随时取消，取消前不会修改工作表", "Cancel anytime before commit"))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                },
                |ui| {
                    if ui_kit::secondary_button(ui, pick("取消解码", "Cancel")).clicked()
                        && let Some(job) = &self.match_decode_job
                    {
                        job.cancel();
                    }
                },
            );
        } else {
            let ok_label = if ready_count > 0 {
                if is_en() {
                    format!("Insert {ready_count} Images")
                } else {
                    format!("插入 {ready_count} 张图片")
                }
            } else {
                pick("开始插图", "Insert").to_owned()
            };
            let (ok, cancel) =
                ui_kit::footer_ok_cancel(ui, &ok_label, can_commit, pick("关闭", "Close"));
            if cancel {
                return BatchImageEvent::Close;
            }
            if ok && can_commit
                && let Some((_, Ok(plan))) = &self.match_preview
                && let Some(stamp) =
                    SheetCommitStamp::capture(view.doc_uid, view.wb_epoch, view.book, view.sheet)
            {
                self.match_error.clear();
                self.match_notice.clear();
                self.match_decode_job = Some(spawn_match_decode_job(
                    view.book,
                    stamp,
                    plan,
                    self.match_opts.clone(),
                    view.in_collab,
                ));
            }
        }

        event
    }

    fn draw_match_preview_section(&mut self, ui: &mut egui::Ui, pal: crate::theme::ThemePalette) {
        if self.match_opts.folder.as_os_str().is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Empty,
                pick("请选择图片文件夹", "Choose an Image Folder"),
                pick(
                    "将按所选列的值匹配文件夹内图片（保留 001 前导零，歧义冲突绝不静默猜测），预览确认后再单步写入。",
                    "Matches files against the key column (preserving leading zeros like 001; ambiguous items are flagged, never guessed).",
                ),
            );
            return;
        }
        if let Some((_, job)) = &self.match_preview_job {
            if job.slow() {
                ui_kit::progress_bar(ui, 0.35, pick("正在扫描目录并匹配预览…", "Scanning folder…"));
            } else {
                ui.label(
                    egui::RichText::new(pick("正在匹配预览…", "Matching…"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
            }
            return;
        }
        let Some((_, result)) = &self.match_preview else {
            return;
        };
        let plan = match result {
            Ok(p) => p,
            Err(e) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Error,
                    pick("预览扫描失败", "Scan Failed"),
                    e,
                );
                return;
            }
        };

        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let summary = format!(
                    "{} {} · {} {} · {} {} · {} {} ({} {})",
                    pick("已扫描图片", "Files"),
                    plan.files.len(),
                    pick("匹配成功", "Matched"),
                    plan.matched_count,
                    pick("未找到", "Missing"),
                    plan.missing_count,
                    pick("歧义冲突", "Ambiguous"),
                    plan.ambiguous_count,
                    pick("跳过", "Skipped"),
                    plan.skipped_non_empty
                        + plan.skipped_blocked
                        + plan.skipped_hidden
                        + plan.skipped_totals,
                );
                ui.label(egui::RichText::new(summary).size(ui_kit::T_SMALL).color(pal.text));
            });
            if plan.folder_truncated {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("图片没有扫描完，暂不能插入", "Folder Not Fully Scanned"),
                    &if crate::i18n::is_en() {
                        format!(
                            "The folder has more than {MAX_SCAN_FILES} images, so {} matches may not be unique. Choose a smaller folder or turn off subfolders.",
                            plan.unconfirmed_count
                        )
                    } else {
                        format!(
                            "文件夹里的图片超过 {MAX_SCAN_FILES} 张，后面的没有读取，{} 行匹配无法确认是否唯一。请选择更小的文件夹，或取消「包含子文件夹」。",
                            plan.unconfirmed_count
                        )
                    },
                );
            }
            if let Some((row, left)) = plan.rows_left {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("一次最多插入 10000 张", "Batch Limit Reached"),
                    &if crate::i18n::is_en() {
                        format!("This batch stops before row {}. {left} rows are left. Insert this batch, then run it again.", row + 1)
                    } else {
                        format!("本批处理到第 {row} 行，从第 {} 行起还有 {left} 行没有处理。插入本批后请再执行一次。", row + 1)
                    },
                );
            }
            if plan.ambiguous_count > 0 {
                ui.label(
                    egui::RichText::new(pick(
                        "存在多个同名/模糊候选的图片已标为「歧义冲突」，不会自动猜配，请检查后重命名文件或改用精确匹配。",
                        "Ambiguous matches with multiple candidate files are excluded automatically.",
                    ))
                    .size(ui_kit::T_SMALL)
                    .color(pal.warn_fg),
                );
            }
            ui.add_space(4.0);
            if let Some(f) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.match_filter),
                &[
                    (MatchPreviewFilter::All, pick("全部", "All")),
                    (MatchPreviewFilter::Matched, pick("匹配成功", "Matched")),
                    (MatchPreviewFilter::Missing, pick("未找到", "Missing")),
                    (MatchPreviewFilter::Ambiguous, pick("歧义冲突", "Ambiguous")),
                    (MatchPreviewFilter::Skipped, pick("跳过/受阻", "Skipped")),
                ],
            ) {
                self.match_filter = f;
            }
            ui.add_space(4.0);
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("img_match_preview_scroll")
                .max_height(185.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let mut shown = 0usize;
                    for row in &plan.rows {
                        let visible = match self.match_filter {
                            MatchPreviewFilter::All => true,
                            MatchPreviewFilter::Matched => {
                                matches!(row.status, MatchRowStatus::Matched { .. })
                            }
                            MatchPreviewFilter::Missing => matches!(row.status, MatchRowStatus::Missing),
                            MatchPreviewFilter::Ambiguous => {
                                matches!(
                                    row.status,
                                    MatchRowStatus::Ambiguous { .. } | MatchRowStatus::Unconfirmed { .. }
                                )
                            }
                            MatchPreviewFilter::Skipped => matches!(
                                row.status,
                                MatchRowStatus::SkippedNonEmpty
                                    | MatchRowStatus::SkippedBlocked { .. }
                                    | MatchRowStatus::SkippedDuplicateTarget { .. }
                            ),
                        };
                        if !visible {
                            continue;
                        }
                        if shown >= 200 {
                            ui.label(
                                egui::RichText::new(pick(
                                    "仅展示前 200 条预览记录，提交按上方的匹配成功数处理。",
                                    "Showing first 200 preview rows; commit processes the matched count above.",
                                ))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                            );
                            break;
                        }
                        shown += 1;
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "#{} → {}",
                                    row.row + 1,
                                    cell_name(row.target_coord.0, row.target_coord.1)
                                ))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                            );
                            ui.label(
                                egui::RichText::new(&row.key_text)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text),
                            );
                            match &row.status {
                                MatchRowStatus::Matched { file_idx }
                                | MatchRowStatus::Unconfirmed { file_idx } => {
                                    let (label, fill, ink) =
                                        if matches!(row.status, MatchRowStatus::Matched { .. }) {
                                            (pick("匹配", "OK"), pal.accent_tint, pal.accent)
                                        } else {
                                            (pick("待确认", "Unconfirmed"), pal.warn_bg, pal.warn_fg)
                                        };
                                    ui_kit::StatusBadge::new(ui, label, fill, ink, ink, true).show(ui);
                                    if let Some(f) = plan.files.get(*file_idx) {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&f.file_name)
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text),
                                            )
                                            .truncate(),
                                        );
                                    }
                                }
                                MatchRowStatus::Missing => {
                                    ui_kit::StatusBadge::new(
                                        ui,
                                        pick("未找到", "Missing"),
                                        pal.surface_subtle(),
                                        pal.card_border,
                                        pal.text_weak,
                                        true,
                                    )
                                    .show(ui);
                                }
                                MatchRowStatus::Ambiguous { candidate_names } => {
                                    ui_kit::StatusBadge::new(
                                        ui,
                                        pick("歧义", "Ambiguous"),
                                        pal.warn_bg,
                                        pal.warn_fg,
                                        pal.warn_fg,
                                        true,
                                    )
                                    .show(ui);
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(candidate_names.join(" / "))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.warn_fg),
                                        )
                                        .truncate(),
                                    );
                                }
                                MatchRowStatus::SkippedNonEmpty => {
                                    ui_kit::StatusBadge::new(
                                        ui,
                                        pick("已有内容跳过", "Non-empty"),
                                        pal.surface_subtle(),
                                        pal.card_border,
                                        pal.text_weak,
                                        true,
                                    )
                                    .show(ui);
                                }
                                MatchRowStatus::SkippedBlocked { reason } => {
                                    ui_kit::StatusBadge::new(
                                        ui,
                                        pick("受阻", "Blocked"),
                                        pal.err_bg,
                                        pal.err_fg,
                                        pal.err_fg,
                                        true,
                                    )
                                    .show(ui);
                                    ui.label(
                                        egui::RichText::new(*reason)
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.err_fg),
                                    );
                                }
                                MatchRowStatus::SkippedDuplicateTarget { first_row } => {
                                    ui_kit::StatusBadge::new(
                                        ui,
                                        pick("合并重复", "Dup merge"),
                                        pal.warn_bg,
                                        pal.warn_fg,
                                        pal.warn_fg,
                                        true,
                                    )
                                    .show(ui);
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} #{}",
                                            pick("同目标已在行", "Same target at row"),
                                            first_row + 1
                                        ))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                    );
                                }
                                MatchRowStatus::SkippedBlankKey => {}
                            }
                        });
                    }
                    if shown == 0 {
                        ui.label(
                            egui::RichText::new(pick("当前筛选下无记录", "No rows in this filter"))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                    }
                });
        });
    }

    // ------------------------------------------------------------------------
    // Tab 1: Floating <-> Embedded Converter
    // ------------------------------------------------------------------------

    fn draw_convert_tab(
        &mut self,
        ui: &mut egui::Ui,
        view: &BatchImageView<'_>,
    ) -> BatchImageEvent {
        let pal = crate::theme::palette();
        let busy = self.convert_job.is_some();

        ui.add_enabled_ui(!busy, |ui| {
            ui_kit::field(ui, pick("转换方向", "Direction"), |ui| {
                if let Some(dir) = ui_kit::dialog_segmented_pills(
                    ui,
                    Some(self.convert_opts.direction),
                    &[
                        (
                            ConvertDirection::FloatingToEmbedded,
                            pick("浮动图片 → 嵌入单元格", "Floating → In-Cell"),
                        ),
                        (
                            ConvertDirection::EmbeddedToFloating,
                            pick("嵌入单元格 → 浮动图片", "In-Cell → Floating"),
                        ),
                    ],
                ) {
                    self.convert_opts.direction = dir;
                    self.convert_error.clear();
                    self.convert_notice.clear();
                }
            });

            match self.convert_opts.direction {
                ConvertDirection::FloatingToEmbedded => {
                    ui_kit::field(ui, pick("处理范围", "Scope"), |ui| {
                        if let Some(sc) = ui_kit::dialog_segmented_pills(
                            ui,
                            Some(self.convert_opts.floating_scope),
                            &[
                                (
                                    FloatingConvertScope::SelectedPictures,
                                    pick("当前选中浮图", "Selected Pics"),
                                ),
                                (
                                    FloatingConvertScope::SelectionRects,
                                    pick("当前单元格选区", "Selection"),
                                ),
                                (
                                    FloatingConvertScope::EntireSheet,
                                    pick("整个当前工作表", "Entire Sheet"),
                                ),
                            ],
                        ) {
                            self.convert_opts.floating_scope = sc;
                        }
                    });
                    ui_kit::field(ui, pick("归属定位", "Anchor"), |ui| {
                        ui.horizontal(|ui| {
                            if let Some(a) = ui_kit::dialog_segmented_pills(
                                ui,
                                Some(self.convert_opts.anchor_policy),
                                &[
                                    (AnchorPolicy::TopLeft, pick("按左上角单元格", "Top-Left Cell")),
                                    (AnchorPolicy::Center, pick("按中心点单元格", "Center Cell")),
                                ],
                            ) {
                                self.convert_opts.anchor_policy = a;
                            }
                            ui.add_space(10.0);
                            if let Some(c) = ui_kit::dialog_segmented_pills(
                                ui,
                                Some(self.convert_opts.conflict_policy),
                                &[
                                    (ConflictPolicy::SkipNonEmpty, pick("非空跳过", "Skip Non-Empty")),
                                    (ConflictPolicy::Overwrite, pick("覆盖目标格", "Overwrite")),
                                ],
                            ) {
                                self.convert_opts.conflict_policy = c;
                            }
                        });
                    });
                    ui_kit::field(ui, "", |ui| {
                        ui_kit::checkbox(
                            ui,
                            &mut self.convert_opts.bake_transform,
                            pick("保留原浮图的裁剪、旋转与翻转效果", "Keep crop, rotation and flips"),
                        );
                    });
                }
                ConvertDirection::EmbeddedToFloating => {
                    ui_kit::field(ui, pick("处理范围", "Scope"), |ui| {
                        if let Some(sc) = ui_kit::dialog_segmented_pills(
                            ui,
                            Some(self.convert_opts.embedded_scope),
                            &[
                                (
                                    EmbeddedConvertScope::SelectionRects,
                                    pick("当前选区", "Selection"),
                                ),
                                (
                                    EmbeddedConvertScope::EntireSheet,
                                    pick("整个当前工作表", "Entire Sheet"),
                                ),
                            ],
                        ) {
                            self.convert_opts.embedded_scope = sc;
                        }
                    });
                    ui_kit::field(ui, pick("原单元格", "Source Cell"), |ui| {
                        ui.horizontal(|ui| {
                            if let Some(clear) = ui_kit::dialog_segmented_pills(
                                ui,
                                Some(self.convert_opts.clear_source_cell),
                                &[
                                    (true, pick("清除原格内嵌图", "Clear Source Cell")),
                                    (false, pick("保留原格内嵌图", "Keep Source Cell")),
                                ],
                            ) {
                                self.convert_opts.clear_source_cell = clear;
                            }
                            ui.add_space(10.0);
                            ui_kit::checkbox(
                                ui,
                                &mut self.convert_opts.fit_to_cell_bounds,
                                pick("等比贴合单元格边界（不用原来的大小）", "Fit to cell bounds, not the original size"),
                            );
                        });
                    });
                }
            }
        });

        let ready_count = self
            .convert_cache
            .as_ref()
            .map_or(0, |(_, p)| p.ready_count);

        // Collab M10 explicit guidance (Choice B):
        let collab_blocked_reason: Option<&'static str> = if view.in_collab {
            match self.convert_opts.direction {
                ConvertDirection::FloatingToEmbedded if ready_count > 1 => Some(pick(
                    "协作模式下暂仅支持单张浮图嵌入单元格；批量互转请先退出协作后再执行，以确保协作成员一致。",
                    "Batch multi-picture Floating→Cell conversion is disabled in live collaboration; convert 1 picture or leave the room first.",
                )),
                ConvertDirection::EmbeddedToFloating
                    if self.convert_opts.clear_source_cell && !view.can_float_cells =>
                {
                    Some(pick(
                        "房间中有旧版本客户端，请选「保留原格内嵌图」，或等所有成员升级后再转换。",
                        "The room has an older client. Choose 'Keep Source Cell', or convert after everyone has updated.",
                    ))
                }
                _ => None,
            }
        } else {
            None
        };

        if let Some(job) = &self.convert_job {
            let (done, total) = job.progress();
            let frac = if total > 0 {
                done as f32 / total as f32
            } else {
                0.0
            };
            ui_kit::progress_bar(
                ui,
                frac,
                &format!("{} {done} / {total}…", pick("正在准备图片转换", "Preparing")),
            );
        } else if let Some((_, plan)) = &self.convert_cache {
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "{} {} · {} {} · {} {}",
                        pick("可转换", "Ready"),
                        plan.ready_count,
                        pick("跳过", "Skipped"),
                        plan.skipped_count,
                        pick("受阻", "Blocked"),
                        plan.blocked_count
                    ))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text),
                );
                ui.add_space(4.0);
                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("img_convert_preview_scroll")
                    .max_height(190.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if plan.items.is_empty() {
                            ui.label(
                                egui::RichText::new(pick(
                                    "当前范围内未检测到可转换的图片",
                                    "No convertible images found in the selected scope",
                                ))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                            );
                        }
                        for item in plan.items.iter().take(200) {
                            ui.horizontal(|ui| {
                                let target_lbl = cell_name(item.cell_coord.0, item.cell_coord.1);
                                let arrow = match plan.direction {
                                    ConvertDirection::FloatingToEmbedded => {
                                        format!("{} ({}) → {}", item.label, item.orig_span, target_lbl)
                                    }
                                    ConvertDirection::EmbeddedToFloating => {
                                        format!("{} ({}) → {}", item.orig_span, item.label, pick("浮图", "Floating"))
                                    }
                                };
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(arrow)
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.text),
                                    )
                                    .truncate(),
                                );
                                match &item.status {
                                    ConvertItemStatus::Ready => {
                                        ui_kit::StatusBadge::new(
                                            ui,
                                            pick("可转换", "Ready"),
                                            pal.accent_tint,
                                            pal.accent,
                                            pal.accent,
                                            true,
                                        )
                                        .show(ui);
                                    }
                                    ConvertItemStatus::SkippedNonEmpty => {
                                        ui_kit::StatusBadge::new(
                                            ui,
                                            pick("非空跳过", "Non-empty"),
                                            pal.surface_subtle(),
                                            pal.card_border,
                                            pal.text_weak,
                                            true,
                                        )
                                        .show(ui);
                                    }
                                    ConvertItemStatus::SkippedSameCellCollision { first_source } => {
                                        ui_kit::StatusBadge::new(
                                            ui,
                                            pick("同格冲突", "Collision"),
                                            pal.warn_bg,
                                            pal.warn_fg,
                                            pal.warn_fg,
                                            true,
                                        )
                                        .show(ui);
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{} {first_source}",
                                                pick("与以下图同格:", "Same cell as")
                                            ))
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.warn_fg),
                                        );
                                    }
                                    ConvertItemStatus::SkippedBlocked { reason } => {
                                        ui_kit::StatusBadge::new(
                                            ui,
                                            pick("受阻", "Blocked"),
                                            pal.err_bg,
                                            pal.err_fg,
                                            pal.err_fg,
                                            true,
                                        )
                                        .show(ui);
                                        ui.label(
                                            egui::RichText::new(*reason)
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.err_fg),
                                        );
                                    }
                                    ConvertItemStatus::SkippedRemoteOrMissing => {
                                        ui_kit::StatusBadge::new(
                                            ui,
                                            pick("远程/缺失跳过", "Remote/Missing"),
                                            pal.surface_subtle(),
                                            pal.card_border,
                                            pal.text_weak,
                                            true,
                                        )
                                        .show(ui);
                                    }
                                }
                            });
                        }
                    });
            });
        }

        if let Some(reason) = collab_blocked_reason {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                pick("协作一致性提示", "Collaboration Limit"),
                reason,
            );
        }
        if !self.convert_error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("未执行转换", "Conversion Not Applied"),
                &self.convert_error,
            );
        } else if !self.convert_notice.is_empty() {
            let (kind, title) = if self.convert_notice_is_warn {
                (
                    ui_kit::StateKind::Warn,
                    pick("部分转换完成", "Partially Converted"),
                )
            } else {
                (ui_kit::StateKind::Info, pick("转换完成", "Converted"))
            };
            ui_kit::state_banner(ui, kind, title, &self.convert_notice);
        }

        let can_commit =
            !busy && ready_count > 0 && collab_blocked_reason.is_none() && !view.room_lost;
        if busy {
            ui_kit::footer_split(
                ui,
                |_| {},
                |ui| {
                    if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked()
                        && let Some(job) = &self.convert_job
                    {
                        job.cancel();
                    }
                },
            );
        } else {
            let ok_lbl = if ready_count > 0 {
                if is_en() {
                    format!("Convert {ready_count} Images")
                } else {
                    format!("一键转换 {ready_count} 张图片")
                }
            } else {
                pick("一键转换", "Convert").to_owned()
            };
            let (ok, cancel) =
                ui_kit::footer_ok_cancel(ui, &ok_lbl, can_commit, pick("关闭", "Close"));
            if cancel {
                return BatchImageEvent::Close;
            }
            if ok
                && let Some((_, plan)) = &self.convert_cache
                && let Some(stamp) =
                    SheetCommitStamp::capture(view.doc_uid, view.wb_epoch, view.book, view.sheet)
            {
                self.convert_error.clear();
                self.convert_notice.clear();
                self.convert_notice_is_warn = false;
                self.convert_job = Some(spawn_convert_prepare_job(
                    view.book,
                    stamp,
                    plan,
                    self.convert_opts.clone(),
                    view.in_collab,
                ));
            }
        }

        BatchImageEvent::None
    }

    // ------------------------------------------------------------------------
    // Tab 2: Batch Export Images & Name by Column
    // ------------------------------------------------------------------------

    fn draw_export_tab(
        &mut self,
        ui: &mut egui::Ui,
        view: &BatchImageView<'_>,
    ) -> BatchImageEvent {
        let mut event = BatchImageEvent::None;
        let pal = crate::theme::palette();
        let busy = self.export_run_job.is_some();

        ui.add_enabled_ui(!busy, |ui| {
            ui_kit::field(ui, pick("导出范围", "Scope"), |ui| {
                ui.horizontal_wrapped(|ui| {
                    if let Some(sc) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.export_opts.scope),
                        &[
                            (ExportScope::Selection, pick("当前选区", "Selection")),
                            (ExportScope::CurrentSheet, pick("当前工作表", "Current Sheet")),
                            (ExportScope::EntireWorkbook, pick("整个工作簿", "Whole Workbook")),
                        ],
                    ) {
                        self.export_opts.scope = sc;
                        self.export_report = None;
                    }
                    ui.add_space(8.0);
                    if let Some(sf) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.export_opts.source_filter),
                        &[
                            (ExportSourceFilter::Both, pick("全部图片", "Both")),
                            (ExportSourceFilter::EmbeddedOnly, pick("仅内嵌图", "In-Cell")),
                            (ExportSourceFilter::FloatingOnly, pick("仅浮图", "Floating")),
                        ],
                    ) {
                        self.export_opts.source_filter = sf;
                        self.export_report = None;
                    }
                });
            });

            let cols = self
                .sheet_cols
                .as_ref()
                .map(|c| c.cols.as_slice())
                .unwrap_or(&[]);
            ui_kit::field(ui, pick("按列命名", "Naming Cols"), |ui| {
                ui.horizontal_wrapped(|ui| {
                    let mut col1: Option<u32> = self.export_opts.naming_cols.first().copied();
                    let mut col2: Option<u32> = self.export_opts.naming_cols.get(1).copied();
                    let mut col3: Option<u32> = self.export_opts.naming_cols.get(2).copied();
                    let c1_chg = opt_col_selector_combo(
                        ui,
                        "img_exp_col1",
                        &mut col1,
                        cols,
                        pick("无（用表名_坐标）", "None (Sheet_Coord)"),
                        150.0,
                    );
                    let mut c2_chg = false;
                    let mut c3_chg = false;
                    if col1.is_some() {
                        ui.label("+");
                        c2_chg = opt_col_selector_combo(
                            ui,
                            "img_exp_col2",
                            &mut col2,
                            cols,
                            pick("可选第二列", "Optional 2nd"),
                            130.0,
                        );
                    } else {
                        col2 = None;
                        col3 = None;
                    }
                    if col2.is_some() {
                        ui.label("+");
                        c3_chg = opt_col_selector_combo(
                            ui,
                            "img_exp_col3",
                            &mut col3,
                            cols,
                            pick("可选第三列", "Optional 3rd"),
                            130.0,
                        );
                    } else {
                        col3 = None;
                    }
                    if c1_chg || c2_chg || c3_chg {
                        let mut next = Vec::new();
                        if let Some(a) = col1 {
                            next.push(a);
                        }
                        if let Some(b) = col2 {
                            next.push(b);
                        }
                        if let Some(c) = col3 {
                            next.push(c);
                        }
                        self.export_opts.naming_cols = next;
                        self.export_report = None;
                    }
                });
            });

            ui_kit::field(ui, pick("格式与连接", "Format"), |ui| {
                ui.horizontal_wrapped(|ui| {
                    if let Some(fmt) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(self.export_opts.format),
                        &[
                            (ExportFormat::Original, pick("保留原格式", "Original")),
                            (ExportFormat::Png, "PNG"),
                            (ExportFormat::Jpeg, "JPG"),
                        ],
                    ) {
                        self.export_opts.format = fmt;
                        self.export_report = None;
                    }
                    if self.export_opts.format == ExportFormat::Jpeg {
                        ui.add_space(6.0);
                        ui.label(pick("质量", "Quality"));
                        let mut q = self.export_opts.jpeg_quality as f64;
                        if ui_kit::spin(ui, &mut q, 60.0, 100.0, 5.0, 62.0) {
                            self.export_opts.jpeg_quality = q as u8;
                        }
                    }
                    ui.add_space(8.0);
                    ui.label(pick("分隔符", "Sep"));
                    let mut sep_idx: u8 = if self.export_opts.separator == "-" { 1 } else { 0 };
                    if ui_kit::combo_box(
                        ui,
                        "img_exp_sep",
                        &mut sep_idx,
                        &[(0, "_"), (1, "-")],
                        54.0,
                    ) {
                        self.export_opts.separator =
                            if sep_idx == 1 { "-".into() } else { "_".into() };
                    }
                    ui.add_space(6.0);
                    ui_kit::checkbox(
                        ui,
                        &mut self.export_opts.avoid_existing_overwrite,
                        pick("重名自动追加序号", "Auto-suffix collisions"),
                    );
                });
            });

            ui_kit::field(ui, pick("导出文件夹", "Output Folder"), |ui| {
                let path_text = if self.export_opts.output_dir.as_os_str().is_empty() {
                    pick("尚未选择导出文件夹…", "No output folder selected…").to_owned()
                } else {
                    self.export_opts.output_dir.display().to_string()
                };
                ui.horizontal(|ui| {
                    if ui_kit::secondary_button(ui, pick("选择文件夹…", "Browse…")).clicked() {
                        event = BatchImageEvent::PickExportFolder;
                    }
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&path_text)
                                .size(ui_kit::T_SMALL)
                                .color(if self.export_opts.output_dir.as_os_str().is_empty() {
                                    pal.text_weak
                                } else {
                                    pal.text
                                }),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&path_text);
                });
            });
        });

        self.refresh_export_preview(view);
        // Progress or Preview
        if let Some(job) = &self.export_run_job {
            let (done, total) = job.progress();
            let frac = if total > 0 {
                done as f32 / total as f32
            } else {
                0.0
            };
            ui_kit::progress_bar(
                ui,
                frac,
                &format!("{} {done} / {total}…", pick("正在原子导出图片", "Exporting")),
            );
        } else if let Some(report) = &self.export_report {
            let issue_count = report.skipped_count + report.failed_items.len();
            let kind = if report.cancelled || issue_count > 0 {
                ui_kit::StateKind::Warn
            } else {
                ui_kit::StateKind::Info
            };
            let title = if report.cancelled {
                pick("导出已取消", "Export Cancelled")
            } else {
                pick("导出完成", "Export Complete")
            };
            let detail = format!(
                "{} {} 张，{} {} 张，目录：{}",
                pick("成功导出", "Exported"),
                report.exported_count,
                pick("跳过/失败", "Skipped/Failed"),
                issue_count,
                report.output_dir.display()
            );
            ui_kit::state_banner(ui, kind, title, &detail);
            ui.horizontal(|ui| {
                if ui_kit::secondary_button(ui, pick("打开导出文件夹", "Open Output Folder"))
                    .clicked()
                {
                    event = BatchImageEvent::OpenFolder(report.output_dir.clone());
                }
            });
        } else if let Some((_, Ok(plan))) = &self.export_preview {
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "{} {}（{} {} · {} {}）· {} {} · {} {}",
                        pick("共检测到图片", "Found"),
                        plan.items.len(),
                        pick("内嵌", "In-Cell"),
                        plan.embedded_count,
                        pick("浮图", "Floating"),
                        plan.floating_count,
                        pick("重名去重", "Deduped"),
                        plan.dedup_count,
                        pick("默认坐标名", "Fallback"),
                        plan.fallback_count
                    ))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text),
                );
                ui.add_space(4.0);
                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("img_export_preview_scroll")
                    .max_height(185.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if plan.items.is_empty() {
                            ui.label(
                                egui::RichText::new(pick(
                                    "当前范围内未检测到可导出的图片",
                                    "No exportable images found in scope",
                                ))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                            );
                        }
                        for item in plan.items.iter().take(200) {
                            ui.horizontal(|ui| {
                                let kind_lbl = match item.source {
                                    ExportImageSource::Embedded { .. } => pick("内嵌", "Cell"),
                                    ExportImageSource::Floating { .. } => pick("浮图", "Float"),
                                };
                                ui_kit::StatusBadge::new(
                                    ui,
                                    kind_lbl,
                                    pal.accent_tint,
                                    pal.accent,
                                    pal.accent,
                                    true,
                                )
                                .show(ui);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}!{}",
                                        item.sheet_name,
                                        cell_name(item.coord.0, item.coord.1)
                                    ))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                                );
                                ui.label("→");
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&item.file_name)
                                            .size(ui_kit::T_SMALL)
                                            .color(if item.media_missing {
                                                pal.err_fg
                                            } else {
                                                pal.text
                                            }),
                                    )
                                    .truncate(),
                                );
                                if item.deduplicated {
                                    ui_kit::StatusBadge::new(
                                        ui,
                                        pick("去重", "Dedup"),
                                        pal.warn_bg,
                                        pal.warn_fg,
                                        pal.warn_fg,
                                        true,
                                    )
                                    .show(ui);
                                }
                                if item.media_missing {
                                    ui_kit::StatusBadge::new(
                                        ui,
                                        pick("资源缺失", "Missing"),
                                        pal.err_bg,
                                        pal.err_fg,
                                        pal.err_fg,
                                        true,
                                    )
                                    .show(ui);
                                }
                            });
                        }
                    });
            });
        } else if self.export_preview_job.is_some() {
            ui.label(
                egui::RichText::new(pick("正在扫描表内图片…", "Scanning workbook images…"))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
        }

        if !self.export_error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("导出失败", "Export Failed"),
                &self.export_error,
            );
        }

        let export_count = self
            .export_preview
            .as_ref()
            .and_then(|(_, r)| r.as_ref().ok())
            .map_or(0, |p| p.items.len());
        let can_export = !busy
            && self.export_preview_job.is_none()
            && export_count > 0
            && !self.export_opts.output_dir.as_os_str().is_empty();

        if busy {
            ui_kit::footer_split(
                ui,
                |ui| {
                    ui.label(
                        egui::RichText::new(pick(
                            "采用原子写入，取消不会残留损坏文件",
                            "Atomic file writes; cancelling leaves no partial files",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                },
                |ui| {
                    if ui_kit::secondary_button(ui, pick("取消导出", "Cancel Export")).clicked()
                        && let Some(job) = &self.export_run_job
                    {
                        job.cancel();
                    }
                },
            );
        } else {
            let ok_lbl = if export_count > 0 {
                if is_en() {
                    format!("Export {export_count} Images")
                } else {
                    format!("导出 {export_count} 张图片")
                }
            } else {
                pick("开始导出", "Export").to_owned()
            };
            let (ok, cancel) =
                ui_kit::footer_ok_cancel(ui, &ok_lbl, can_export, pick("关闭", "Close"));
            if cancel {
                return BatchImageEvent::Close;
            }
            if ok && can_export
                && let Some((_, Ok(plan))) = &self.export_preview
            {
                self.export_error.clear();
                self.export_report = None;
                self.export_run_job = Some(spawn_export_run_job(
                    view.book,
                    plan.clone(),
                    self.export_opts.clone(),
                ));
            }
        }

        event
    }
}

// ============================================================================
// Pure UI Helpers
// ============================================================================

fn suggest_target_col(cols: &[SplitColumn], key_col: u32) -> u32 {
    if let Some(photo) = cols.iter().find(|c| {
        c.col != key_col
            && (c.title.contains("图")
                || c.title.contains("照")
                || c.title.to_ascii_lowercase().contains("img")
                || c.title.to_ascii_lowercase().contains("photo"))
    }) {
        return photo.col;
    }
    cols.iter()
        .find(|c| c.col > key_col)
        .map_or_else(|| key_col.saturating_add(1).min(16_383), |c| c.col)
}

fn format_col_caption(col: u32, cols: &[SplitColumn]) -> String {
    let letter = col_label(col);
    if let Some(found) = cols.iter().find(|c| c.col == col)
        && !found.title.is_empty()
    {
        return format!("{letter} · {}", found.title);
    }
    if is_en() {
        format!("Col {letter}")
    } else {
        format!("{letter} 列")
    }
}

fn col_selector_combo(
    ui: &mut egui::Ui,
    salt: &str,
    selected: &mut u32,
    cols: &[SplitColumn],
    width: f32,
) {
    let text = format_col_caption(*selected, cols);
    let max_col = cols
        .iter()
        .map(|c| c.col)
        .max()
        .unwrap_or(0)
        .max(*selected)
        .saturating_add(2)
        .min(255);
    let _ = ui_kit::combo_box_custom(ui, salt, &text, width, |ui, close| {
        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt((salt, "scroll"))
            .max_height(240.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for c in 0..=max_col {
                    let cap = format_col_caption(c, cols);
                    if ui_kit::combo_option_row(ui, &cap, *selected == c, width - 16.0).clicked() {
                        *selected = c;
                        *close = true;
                    }
                }
            });
    });
}

fn opt_col_selector_combo(
    ui: &mut egui::Ui,
    salt: &str,
    selected: &mut Option<u32>,
    cols: &[SplitColumn],
    none_label: &str,
    width: f32,
) -> bool {
    let mut changed = false;
    let text = match *selected {
        Some(c) => format_col_caption(c, cols),
        None => none_label.to_owned(),
    };
    let max_col = cols
        .iter()
        .map(|c| c.col)
        .max()
        .unwrap_or(0)
        .max(selected.unwrap_or(0))
        .saturating_add(1)
        .min(255);
    let _ = ui_kit::combo_box_custom(ui, salt, &text, width, |ui, close| {
        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt((salt, "scroll"))
            .max_height(240.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if ui_kit::combo_option_row(ui, none_label, selected.is_none(), width - 16.0)
                    .clicked()
                {
                    if selected.is_some() {
                        *selected = None;
                        changed = true;
                    }
                    *close = true;
                }
                for c in 0..=max_col {
                    let cap = format_col_caption(c, cols);
                    if ui_kit::combo_option_row(ui, &cap, *selected == Some(c), width - 16.0)
                        .clicked()
                    {
                        if *selected != Some(c) {
                            *selected = Some(c);
                            changed = true;
                        }
                        *close = true;
                    }
                }
            });
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_commit_feedback_belongs_to_original_image_tool() {
        let _env = crate::test_env::TestEnv::new("image-tool-result-owner");
        let app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
        let view = BatchImageView {
            doc_uid: app.doc_uid,
            wb_epoch: app.workspace.wb_epoch,
            book: &app.wb,
            sheet: 0,
            active: (0, 0),
            sel_rects: &[],
            selected_pics: &[],
            finish_pending_calc: false,
            in_collab: false,
            can_float_cells: true,
            room_lost: false,
        };
        let mut dialog = BatchImageToolsDialog::new(BatchImageTab::MatchInsert, &view);
        dialog.switch_tab(BatchImageTab::Export, &view);
        dialog.set_commit_error(BatchImageTab::Convert, "stale".into());
        dialog.set_commit_success(BatchImageTab::MatchInsert, "done".into());
        assert_eq!(dialog.convert_error, "stale");
        assert_eq!(dialog.match_notice, "done");
        assert!(dialog.export_error.is_empty());
        assert_eq!(dialog.tab, BatchImageTab::Export as u8);
    }
}

#[cfg(test)]
mod preview_version_tests {
    use super::*;
    use crate::{SheetApp, test_env::TestEnv};
    use egui::{Event, PointerButton, Pos2, Rect};
    use sheetcore::{Cell, Value, cell_images::CellImage, xlsx};
    use std::{
        path::Path,
        sync::Arc,
        time::{Duration, Instant},
    };

    mod m5p1;

    fn png(red: u8) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(40, 40, image::Rgba([red, 92, 23, 255]))
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn text(s: &str) -> Cell {
        Cell {
            value: Value::text(s),
            formula: None,
        }
    }

    fn embed(w: &mut Workbook, r: u32, c: u32, id: &str, red: u8) {
        w.cell_images.insert(
            id.into(),
            CellImage {
                data: Arc::new(png(red)),
                ext: "png".into(),
                alt: id.into(),
                width: 40,
                height: 40,
            },
        );
        w.sheet_mut(0).set(
            r,
            c,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=DISPIMG(\"{id}\",1)").into()),
            },
        );
    }

    fn embedded_red(w: &Workbook, r: u32, c: u32) -> u8 {
        let f = w.sheet(0).formula_of(r, c).unwrap();
        let src = sheetcore::cell_images::resolve(w, 0, r, c, f).unwrap();
        image::load_from_memory(&w.cell_images[&src.source].data)
            .unwrap()
            .to_rgb8()
            .get_pixel(0, 0)[0]
    }

    struct Frames {
        a: Box<SheetApp>,
        ctx: egui::Context,
        labels: Vec<(String, Pos2)>,
        t: f64,
    }

    impl Frames {
        fn new() -> Self {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut a = SheetApp::new_with_context(&ctx, None);
            crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.local_history = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            Self {
                a,
                ctx,
                labels: vec![],
                t: 1.,
            }
        }

        fn d(&mut self) -> &mut BatchImageToolsDialog {
            self.a.dialogs.data.batch_image_tools.as_mut().unwrap()
        }

        fn frame(&mut self, events: Vec<Event>) {
            self.t += 0.04;
            let input = egui::RawInput {
                time: Some(self.t),
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1780., 1460.))),
                ..Default::default()
            };
            let output = self
                .ctx
                .run(input, |c| self.a.draw_batch_image_tools_dialog(c));
            self.labels.clear();
            for sh in output.shapes {
                if let egui::Shape::Text(t) = sh.shape {
                    let p = t.pos + t.galley.size() * 0.5;
                    if sh.clip_rect.contains(p) {
                        self.labels.push((t.galley.text().into(), p));
                    }
                }
            }
        }

        fn wait(&mut self, name: &str, ok: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                self.frame(vec![]);
                if ok(self) {
                    return;
                }
                assert!(Instant::now() < deadline, "{name}: {:?}", self.labels);
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn pos(&self, label: &str) -> Option<Pos2> {
            self.labels
                .iter()
                .rev()
                .find(|(s, _)| s == label)
                .map(|(_, p)| *p)
        }

        fn click(&mut self, label: &str) {
            self.wait(label, |v| v.pos(label).is_some());
            self.t += 0.6;
            self.frame(vec![]);
            let pos = self.pos(label).unwrap();
            for pressed in [true, false] {
                self.frame(vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        pressed,
                        button: PointerButton::Primary,
                        modifiers: Default::default(),
                    },
                ]);
            }
        }

        fn idle(&self) -> bool {
            let d = self.a.dialogs.data.batch_image_tools.as_ref().unwrap();
            d.match_decode_job.is_none() && d.convert_job.is_none()
        }

        fn defer(&mut self, total: usize) -> Box<dyn FnOnce()> {
            let d = self.d();
            if let Some(job) = d.match_decode_job.take() {
                let (next, finish) = job.defer_receipt(total);
                d.match_decode_job = Some(next);
                Box::new(finish)
            } else {
                let (next, finish) = d.convert_job.take().unwrap().defer_receipt(total);
                d.convert_job = Some(next);
                Box::new(finish)
            }
        }

        fn start_match(&mut self, dir: &Path, target: u32) {
            self.a.ribbon_action("BatchInsertCellImages", &self.ctx);
            let d = self.d();
            d.set_match_folder(dir.to_owned());
            d.match_opts.overwrite = true;
            d.match_opts.key_col = 0;
            d.match_opts.target_col = target;
            d.match_opts.skip_header = true;
            d.match_opts.auto_fit_row_height = false;
        }
    }

    #[test]
    fn export_click_cannot_publish_an_obsolete_scope_or_extension() {
        let env = TestEnv::new("image-export-obsolete");
        let _display_guard = env.chinese_controls();

        env.sc("SC_AUTO_SHARE", "0");
        for delayed in [false, true] {
            let mut v = Frames::new();
            embed(&mut v.a.wb, 0, 0, "first", 252);
            embed(&mut v.a.wb, 1, 0, "second", 51);
            v.a.wb.sheet_mut(0).set(0, 1, text("Tea"));
            v.a.wb.sheet_mut(0).set(1, 1, text("Coffee"));
            v.a.sel = (0, 0);
            v.a.sel_end = v.a.sel;
            let dir = env.path(&format!("export-{delayed}"));
            std::fs::create_dir(&dir).unwrap();
            let old = dir.join("Tea.png");
            let sentinel = png(11);
            std::fs::write(&old, &sentinel).unwrap();
            v.a.ribbon_action("ExportSheetImages", &v.ctx);
            let d = v.d();
            d.set_export_folder(dir.clone());
            d.export_opts.naming_cols = vec![1];
            d.export_opts.scope = ExportScope::EntireWorkbook;
            d.export_opts.format = ExportFormat::Png;
            d.export_opts.avoid_existing_overwrite = false;
            v.wait("both images", |v| v.pos("导出 2 张图片").is_some());
            let d = v.d();
            let old_plan = d.export_preview.as_ref().unwrap().1.as_ref().unwrap();
            assert!(old_plan.items.iter().any(|i| i.file_name == "Tea.png"));
            d.export_opts.scope = ExportScope::Selection;
            d.export_opts.format = ExportFormat::Jpeg;
            if delayed {
                v.frame(vec![]);
                let (key, job) = v.d().export_preview_job.take().unwrap();
                let (job, send) = job.defer_receipt(1);
                v.d().export_preview_job = Some((key, job));
                v.frame(vec![]);
                if v.pos("导出 2 张图片").is_some() {
                    v.click("导出 2 张图片");
                }
                if let Some(run) = v.d().export_run_job.take() {
                    let _ = run.wait();
                    assert_eq!(std::fs::read(&old).unwrap(), sentinel);
                    panic!("使用旧预览启动导出");
                }
                assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
                send();
            }
            v.wait("selection", |v| v.pos("导出 1 张图片").is_some());
            assert_eq!(
                v.d()
                    .export_preview
                    .as_ref()
                    .unwrap()
                    .1
                    .as_ref()
                    .unwrap()
                    .items[0]
                    .file_name,
                "Tea.jpg"
            );
            v.click("导出 1 张图片");
            v.wait("export completed", |v| {
                v.labels.iter().any(|(s, _)| s.contains("成功导出 1 张"))
            });
            let jpg = std::fs::read(dir.join("Tea.jpg")).unwrap();
            assert_eq!(image::guess_format(&jpg).unwrap(), image::ImageFormat::Jpeg);
            assert!(
                image::load_from_memory(&jpg)
                    .unwrap()
                    .to_rgb8()
                    .get_pixel(0, 0)[0]
                    > 220
            );
            assert_eq!(std::fs::read(old).unwrap(), sentinel);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        }
    }

    fn check_state(w: &Workbook, action: &str, committed: bool) {
        let sh = w.sheet(0);
        if action == "match" || action == "pair" {
            if committed {
                assert_eq!(embedded_red(w, 1, 1), 120);
                if action == "pair" {
                    assert_eq!(embedded_red(w, 2, 1), 170);
                }
                return;
            }
            assert!(sh.formula_of(2, 1).is_none());
            assert!(sh.pictures.is_empty());
        } else {
            let floating = (action == "embed") != committed;
            assert_eq!(sh.pictures.len(), usize::from(floating));
            if floating {
                assert!(sh.formula_of(12, 2).is_none());
                let pic = &sh.pictures[0];
                assert_eq!((pic.rect.0, pic.rect.1), (12, 2));
                let bytes = w.read_picture_bytes(pic).unwrap();
                assert_eq!(
                    image::load_from_memory(&bytes)
                        .unwrap()
                        .to_rgb8()
                        .get_pixel(0, 0)[0],
                    120
                );
            } else {
                assert_eq!(embedded_red(w, 12, 2), 120);
            }
        }
        assert_eq!(sh.formula_of(1, 1), Some("=198*11"));
        assert_eq!(sh.get(1, 1).unwrap().value, Value::Number(2178.));
    }

    #[test]
    fn cancellation_before_commit_wins_over_completed_image_work_in_both_directions() {
        let env = TestEnv::new("image-commit-cancel");
        let _display_guard = env.chinese_controls();

        env.sc("SC_AUTO_SHARE", "0");
        let dir = env.path("images");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("L.png"), png(120)).unwrap();
        std::fs::write(dir.join("7.png"), png(170)).unwrap();
        for action in ["match", "pair", "embed", "float"] {
            for phase in ["working", "ready", "normal"] {
                let mut v = Frames::new();
                let sh = v.a.wb.sheet_mut(0);
                sh.set(0, 0, text("编号"));
                sh.set(0, 1, text("图片"));
                sh.set(1, 0, text("L"));
                sh.set(
                    1,
                    1,
                    Cell {
                        value: Value::Number(2178.),
                        formula: Some("=198*11".into()),
                    },
                );
                if action == "pair" {
                    sh.set(2, 0, text("7"));
                }
                if action == "embed" {
                    let raw = png(120);
                    sh.pictures.push(sheetcore::pic::Picture {
                        rect: (12, 2, 20, 3),
                        ext: "png".into(),
                        name: "banner".into(),
                        part: sheetcore::pic_write::memory_part(&raw, "png"),
                        data: Some(Arc::new(raw)),
                        ..Default::default()
                    });
                    sh.pictures_dirty = true;
                } else if action == "float" {
                    embed(&mut v.a.wb, 12, 2, "banner", 120);
                }
                let depth = v.a.undo.depth();
                let dirty = v.a.wb.dirty;
                let media_count = v.a.wb.cell_images.len();
                let convert = matches!(action, "embed" | "float");
                let n = if action == "pair" { 2 } else { 1 };
                if convert {
                    v.a.ribbon_action("ConvertSheetImages", &v.ctx);
                    let d = v.d();
                    d.convert_opts.direction = if action == "float" {
                        ConvertDirection::EmbeddedToFloating
                    } else {
                        ConvertDirection::FloatingToEmbedded
                    };
                    d.convert_opts.floating_scope = FloatingConvertScope::EntireSheet;
                    d.convert_opts.embedded_scope = EmbeddedConvertScope::EntireSheet;
                    d.convert_opts.clear_source_cell = true;
                    v.click("一键转换 1 张图片");
                } else {
                    v.start_match(&dir, 1);
                    v.click(&format!("插入 {n} 张图片"));
                }
                assert!(!v.idle());
                if phase != "normal" {
                    let release = v.defer(n);
                    if phase == "working" {
                        let d = v.d();
                        let progress = if convert {
                            d.convert_job.as_ref().unwrap().progress()
                        } else {
                            d.match_decode_job.as_ref().unwrap().progress()
                        };
                        assert_eq!(progress, (0, n));
                        v.click(if convert { "取消" } else { "取消解码" });
                        let d = v.d();
                        assert!(d.match_decode_job.as_ref().is_none_or(BgJob::is_cancelled));
                        assert!(d.convert_job.as_ref().is_none_or(BgJob::is_cancelled));
                        release();
                    } else {
                        // 已在接收箱，下一帧开头会先领取。此处直接置同一取消位。
                        release();
                        if convert {
                            let job = v.d().convert_job.as_ref().unwrap();
                            assert_eq!(job.progress(), (n, n));
                            job.cancel();
                        } else {
                            let job = v.d().match_decode_job.as_ref().unwrap();
                            assert_eq!(job.progress(), (n, n));
                            job.cancel();
                        }
                    }
                }
                v.wait("commit or discard", Frames::idle);
                for _ in 0..3 {
                    v.frame(vec![]);
                }
                let committed = phase == "normal";
                check_state(&v.a.wb, action, committed);
                if committed {
                    assert_eq!(v.a.undo.depth(), (depth.0 + 1, 0));
                    v.a.do_undo_now(false);
                    check_state(&v.a.wb, action, false);
                    v.a.do_undo_now(true);
                    check_state(&v.a.wb, action, true);
                } else {
                    assert_eq!(v.a.wb.dirty, dirty);
                    assert_eq!(v.a.wb.cell_images.len(), media_count);
                    assert_eq!(v.a.undo.depth(), depth);
                }
                let path = env.path(&format!("{action}-{phase}.xlsx"));
                xlsx::save_atomic(&path, &v.a.wb).unwrap();
                check_state(&xlsx::load(&path).unwrap(), action, committed);
            }
        }
    }

    #[test]
    fn changing_match_column_display_during_decode_cannot_install_the_previous_file() {
        let env = TestEnv::new("image-commit-format");
        let _display_guard = env.chinese_controls();

        env.sc("SC_AUTO_SHARE", "0");
        let dir = env.path("images");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("7.png"), png(170)).unwrap();
        std::fs::write(dir.join("007.png"), png(80)).unwrap();
        for changed in [false, true] {
            let mut v = Frames::new();
            let sh = v.a.wb.sheet_mut(0);
            sh.set(0, 0, text("编号"));
            sh.set(0, 2, text("图片"));
            sh.set(
                1,
                0,
                Cell {
                    value: Value::Number(7.),
                    formula: None,
                },
            );
            let depth = v.a.undo.depth();
            v.start_match(&dir, 2);
            v.wait("before", |v| v.pos("7.png").is_some());
            v.click("插入 1 张图片");
            let release = v.defer(1);
            if changed {
                let content_rev = v.a.wb.sheet(0).cell_revision();
                let mut style = v.a.wb.styles.get(0).clone();
                style.format = "000".into();
                let id = v.a.wb.styles.intern(style);
                v.a.wb.sheet_mut(0).set_style(1, 0, id);
                assert_eq!(v.a.wb.sheet(0).cell_revision(), content_rev);
                assert_eq!(v.a.wb.display_cell(0, 1, 0), "007");
            }
            release();
            v.wait("settle", Frames::idle);
            if changed && v.a.wb.sheet(0).formula_of(1, 2).is_none() {
                assert_eq!(v.a.undo.depth(), depth);
                assert!(v.a.wb.cell_images.is_empty());
                v.wait("new preview", |v| v.pos("007.png").is_some());
                v.click("插入 1 张图片");
                v.wait("new image", Frames::idle);
            }
            assert_eq!(v.a.undo.depth().0, depth.0 + 1);
            assert_eq!(embedded_red(&v.a.wb, 1, 2), if changed { 80 } else { 170 });
            let path = env.path(&format!("style-{changed}.xlsx"));
            xlsx::save_atomic(&path, &v.a.wb).unwrap();
            let fresh = xlsx::load(&path).unwrap();
            assert_eq!(embedded_red(&fresh, 1, 2), if changed { 80 } else { 170 });
            assert_eq!(
                fresh.display_cell(0, 1, 0),
                if changed { "007" } else { "7" }
            );
        }
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use super::*;
    use std::sync::Arc;

    fn collect_texts(out: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, acc: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => acc.push(t.galley.text().to_string()),
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, acc)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for cs in &out.shapes {
            walk(&cs.shape, &mut texts);
        }
        texts
    }

    fn make_png_bytes() -> Vec<u8> {
        let mut cur = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(32, 24, image::Rgba([40, 128, 15, 255]))
            .write_to(&mut cur, image::ImageFormat::Png)
            .unwrap();
        cur.into_inner()
    }

    #[test]
    fn m5p3b_1550_batch_image_export_missing_source_counted_once_in_report_and_banner() {
        let env = crate::test_env::TestEnv::new("m5p3b-1550-export-missing-count");
        let _zh = env.chinese_controls();
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let png_bytes = make_png_bytes();

        // 1. 1 valid image + 1 missing-source image across Original / PNG / JPEG.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            data: Some(Arc::new(png_bytes.clone())),
            part: "xl/media/pic1.png".into(),
            ext: "png".into(),
            name: "pic1".into(),
            rect: (1, 1, 3, 2),
            ..Default::default()
        });
        wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            data: None,
            part: "xl/media/absent.png".into(),
            ext: "png".into(),
            name: "pic2".into(),
            rect: (6, 1, 8, 2),
            ..Default::default()
        });

        for fmt in [ExportFormat::Original, ExportFormat::Png, ExportFormat::Jpeg] {
            let opts = ExportOptions {
                output_dir: env.path(&format!("out_{fmt:?}")),
                format: fmt,
                ..Default::default()
            };
            let plan = sheetcore::image_batch::plan_image_export(
                &wb,
                0,
                &[],
                &Default::default(),
                &opts,
            );
            assert_eq!(plan.items.len(), 2);
            let report = spawn_export_run_job(&wb, plan, opts).wait().unwrap();
            assert_eq!(report.exported_count, 1, "fmt={fmt:?}");
            assert_eq!(
                report.failed_items.len(),
                1,
                "fmt={fmt:?} missing image reason must be retained in failed_items"
            );
            assert!(
                report.failed_items[0].1.contains("缺失")
                    || report.failed_items[0].1.contains("下载"),
                "fmt={fmt:?} missing reason unexpected: {:?}",
                report.failed_items
            );
            assert_eq!(
                report.exported_count + report.skipped_count + report.failed_items.len(),
                2,
                "fmt={fmt:?} single missing image must not be counted in both skipped_count ({}) and failed_items ({})",
                report.skipped_count,
                report.failed_items.len()
            );

            let view = BatchImageView {
                doc_uid: 1,
                wb_epoch: 1,
                book: &wb,
                sheet: 0,
                active: (0, 0),
                sel_rects: &[],
                selected_pics: &[],
                finish_pending_calc: false,
                in_collab: false,
                can_float_cells: true,
                room_lost: false,
            };
            let mut dialog = BatchImageToolsDialog::new(BatchImageTab::Export, &view);
            dialog.export_report = Some(report);
            let mut out = egui::FullOutput::default();
            for _ in 0..2 {
                out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1400.0_f32, 900.0_f32),
                        )),
                        ..Default::default()
                    },
                    |c| {
                        egui::CentralPanel::default().show(c, |ui| {
                            let _ = dialog.draw_export_tab(ui, &view);
                        });
                    },
                );
            }
            let banner = collect_texts(&out)
                .into_iter()
                .find(|t| t.contains("跳过/失败"))
                .expect("export summary banner must render");
            assert!(
                banner.contains("成功导出 1 张") && banner.contains("跳过/失败 1 张"),
                "fmt={fmt:?} banner must show 1 exported and 1 skipped/failed (not 2), got: {banner}"
            );
        }

        // 2. General transcode failure (1 valid PNG + 1 SVG exported as PNG) -> total = 2.
        let mut wb_fail = Workbook::new_blank();
        wb_fail.sheets[0].pictures.push(sheetcore::pic::Picture {
            data: Some(Arc::new(png_bytes.clone())),
            part: "xl/media/good.png".into(),
            ext: "png".into(),
            name: "good".into(),
            rect: (1, 1, 3, 2),
            ..Default::default()
        });
        wb_fail.sheets[0].pictures.push(sheetcore::pic::Picture {
            data: Some(Arc::new(
                br#"<svg width="20" height="20" xmlns="http://www.w3.org/2000/svg"></svg>"#
                    .to_vec(),
            )),
            part: "xl/media/bad.svg".into(),
            ext: "svg".into(),
            name: "bad".into(),
            rect: (5, 1, 7, 2),
            ..Default::default()
        });
        let opts_fail = ExportOptions {
            output_dir: env.path("out_general_fail"),
            format: ExportFormat::Png,
            ..Default::default()
        };
        let plan_fail = sheetcore::image_batch::plan_image_export(
            &wb_fail,
            0,
            &[],
            &Default::default(),
            &opts_fail,
        );
        let rep_fail = spawn_export_run_job(&wb_fail, plan_fail, opts_fail)
            .wait()
            .unwrap();
        assert_eq!(rep_fail.exported_count, 1);
        assert_eq!(rep_fail.skipped_count, 0);
        assert_eq!(rep_fail.failed_items.len(), 1);

        // 3. Cancelled export never exceeds planned total.
        let mut wb_cancel = Workbook::new_blank();
        for idx in 0..2u32 {
            wb_cancel.sheets[0].pictures.push(sheetcore::pic::Picture {
                data: Some(Arc::new(png_bytes.clone())),
                part: format!("xl/media/c{idx}.png"),
                ext: "png".into(),
                name: format!("c{idx}"),
                rect: (1 + idx * 4, 1, 3 + idx * 4, 2),
                ..Default::default()
            });
        }
        let opts_cancel = ExportOptions {
            output_dir: env.path("out_cancel"),
            format: ExportFormat::Original,
            ..Default::default()
        };
        let plan_cancel = sheetcore::image_batch::plan_image_export(
            &wb_cancel,
            0,
            &[],
            &Default::default(),
            &opts_cancel,
        );
        let job = spawn_export_run_job(&wb_cancel, plan_cancel, opts_cancel);
        job.cancel();
        let rep_cancel = job.wait().unwrap();
        assert!(
            rep_cancel.exported_count + rep_cancel.skipped_count + rep_cancel.failed_items.len()
                <= 2
        );
    }
}
