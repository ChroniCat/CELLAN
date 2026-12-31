//! 「拆分工作表」弹窗：选项、后台预览和后台执行。
//!
//! 这里只读工作簿快照。扫描、建表、写文件都在工作线程，界面线程只轮询结果；
//! 往当前工作簿加表由宿主通过统一事务提交。

use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::model::{Sheet, Workbook, col_label};
use sheetcore::sheet_split::{
    self, BlankKeys, DatePart, SplitBy, SplitColumn, SplitControl, SplitKey, SplitLayout,
    SplitPlan, SplitRequest,
};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

pub(super) const POLL: Duration = Duration::from_millis(50);
/// 预览很快就出来时不闪「正在统计」。
const BUSY_HINT_AFTER: Duration = Duration::from_millis(250);
const MAX_PART_ROWS: f64 = 1_048_576.0;

/// 弹窗每帧看到的工作簿状态。
pub(super) struct SplitView<'a> {
    pub book: &'a Workbook,
    /// 有未完成的重算，执行前要先在快照上算完
    pub recalc: bool,
    pub room: bool,
}

impl SplitView<'_> {
    pub(super) fn sheet(&self, identity: u64) -> Option<(usize, &Sheet)> {
        self.book
            .sheets
            .iter()
            .enumerate()
            .find(|(_, s)| s.identity == identity && !s.hidden)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SplitTarget {
    #[default]
    Sheets,
    Workbook,
    Files,
}

pub(super) enum SplitOutput {
    Sheets {
        sheets: Vec<Sheet>,
        styles: sheetcore::style::StyleTable,
        images: sheetcore::cell_images::Assets,
        rows: usize,
    },
    Workbook { book: Box<Workbook>, rows: usize },
    Files { count: usize, folder: PathBuf },
}

/// 宿主要做的事。
pub(super) enum SplitEvent {
    None,
    Close,
    Start,
    PickFolder,
    OpenFolder(PathBuf),
    Commit(SplitOutput),
}

/// 后台任务。丢弃即取消，关弹窗、切文档都不会留下空跑的线程。
pub(super) struct SplitJob<T> {
    ctl: Arc<SplitControl>,
    rx: mpsc::Receiver<Result<T, String>>,
    since: Instant,
}

impl<T> Drop for SplitJob<T> {
    fn drop(&mut self) {
        self.ctl.cancel();
    }
}

impl<T: Send + 'static> SplitJob<T> {
    pub(super) fn spawn(work: impl FnOnce(&SplitControl) -> anyhow::Result<T> + Send + 'static) -> Self {
        let ctl = Arc::new(SplitControl::default());
        let (tx, rx) = mpsc::channel();
        let worker = ctl.clone();
        crate::bg_gate::spawn_named("cellan-wps-data-tools-split", move || {
            let _ = tx.send(work(&worker).map_err(|e| format!("{e:#}")));
        });
        Self { ctl, rx, since: Instant::now() }
    }

    pub(super) fn cancel(&self) {
        self.ctl.cancel();
    }

    /// The job itself is the ticket. Once cancelled it can never satisfy a
    /// later request, even if the options have since gone back to their old value.
    /// Keep polling the old channel before starting another worker.
    pub(super) fn take_preview<K: PartialEq>(
        slot: &mut Option<(K, Self)>,
        wanted: Option<&K>,
    ) -> Option<(K, Result<T, String>)> {
        let (key, job) = slot.as_ref()?;
        if Some(key) != wanted {
            job.cancel();
        }
        let result = job.poll()?;
        let (key, job) = slot.take()?;
        (!job.ctl.is_cancelled()).then_some((key, result))
    }

    /// 已经跑了一会儿，值得提示「正在统计」。
    pub(super) fn slow(&self) -> bool {
        self.since.elapsed() > BUSY_HINT_AFTER
    }

    pub(super) fn poll(&self) -> Option<Result<T, String>> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("后台任务意外中断".into())),
        }
    }

    #[cfg(test)]
    pub(super) fn wait(self) -> Result<T, String> {
        self.rx
            .recv_timeout(Duration::from_secs(120))
            .unwrap_or_else(|e| Err(e.to_string()))
    }
}

/// 源表的表头、列名等，内容没变就不重新识别。
struct Source {
    layout: SplitLayout,
    auto: SplitLayout,
    columns: Vec<SplitColumn>,
    titles: u32,
    hidden_rows: bool,
    formulas: bool,
    /// 数据下方有合计、落款等表尾
    footer: bool,
    left_behind: Vec<&'static str>,
}

/// Source material used to resolve headings, display values and covered cells.
/// Each lookup reads only the selected sheets' counters.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct SourceStamp {
    sheet: u64,
    revision: u64,
    style: u64,
    merges: u64,
    hidden_rows: u64,
    hidden_user: u64,
    date_system: sheetcore::model::DateSystem,
}

impl SourceStamp {
    pub(super) fn capture(book: &Workbook, sh: &Sheet) -> Self {
        Self {
            sheet: sh.identity,
            revision: sh.cell_revision(),
            style: sh.display_style_revision(),
            merges: sh.merges_revision(),
            hidden_rows: sh.hidden_rows.revision(),
            hidden_user: sh.hidden_rows_user.revision(),
            date_system: book.date_system,
        }
    }
}

#[derive(Clone, PartialEq)]
struct PlanKey {
    stamp: SourceStamp,
    recalc: bool,
    request: SplitRequest,
}

struct GroupRow {
    key: String,
    caption: String,
    search: String,
}

struct Preview {
    key: PlanKey,
    plan: Result<Arc<SplitPlan>, String>,
    rows: Vec<GroupRow>,
}

type OutputKey = (PlanKey, HashSet<String>, SplitTarget, Option<PathBuf>, String, bool, bool);

pub(super) struct SplitPanel {
    question: super::snapshot::SnapshotQuestion<OutputKey>,
    pub source: u64,
    active: (u32, u32),
    info: Option<((SourceStamp, Option<Option<u32>>), Option<Source>)>,
    /// `None` 自动识别；`Some(None)` 没有表头
    pub header: Option<Option<u32>>,
    pub by_rows: bool,
    pub keys: Vec<SplitKey>,
    pub part_rows: u32,
    pub blanks: BlankKeys,
    pub skip_totals: bool,
    pub visible_only: bool,
    pub keep_titles: bool,
    pub keep_formulas: bool,
    pub keep_footer: bool,
    pub target: SplitTarget,
    pub folder: Option<PathBuf>,
    pub confirm_plaintext_export: bool,
    pub template: String,
    search: String,
    pub selected: HashSet<String>,
    /// Exclusions outlive filters which temporarily remove a group.
    excluded: HashSet<String>,
    preview: Option<Preview>,
    planning: Option<(PlanKey, SplitJob<SplitPlan>)>,
    pub job: Option<SplitJob<SplitOutput>>,
    finished: Option<(usize, PathBuf)>,
    pub error: String,
    /// 识别表头与启动统计的次数，供工作量回归检查
    #[cfg(test)]
    work: (usize, usize),
}

/// 协作副本没有主持人的打开密码，直接导出的文件只能是明文。
pub(super) fn host_password_unavailable(book: &Workbook) -> bool {
    book.host_has_open_password && !book.has_open_password()
}

/// 直接导出多个文件前说明是否加密；只能导出明文时要求勾选确认。
pub(super) fn export_password_notice(ui: &mut egui::Ui, book: &Workbook, confirmed: &mut bool) {
    if book.has_open_password() {
        ui_kit::state_banner(
            ui,
            ui_kit::StateKind::Info,
            pick(
                "导出文件将沿用当前打开密码加密",
                "Exported files will keep the open password",
            ),
            pick(
                "每个导出的 .xlsx 文件都会自动使用当前工作簿的打开密码加密保存。",
                "Each exported .xlsx file will be encrypted with this workbook's open password.",
            ),
        );
    } else if host_password_unavailable(book) {
        ui_kit::state_banner(
            ui,
            ui_kit::StateKind::Warn,
            pick(
                "直接导出文件将以明文保存（不含打开密码）",
                "Exported files will be saved without an open password",
            ),
            pick(
                "主持人的原工作簿设有打开密码，但协作副本不含该密码，导出的独立文件无法加密。",
                "The host workbook has an open password that guest copies do not hold, so exported files will be unencrypted.",
            ),
        );
        ui_kit::checkbox(
            ui,
            confirmed,
            pick(
                "我已知晓导出的独立文件不含打开密码，仍要继续导出",
                "I understand exported files will be unencrypted and want to continue",
            ),
        );
    }
}

impl SplitPanel {
    pub(super) fn new(source: u64, active: (u32, u32), folder: Option<PathBuf>) -> Self {
        Self {
            source,
            active,
            info: None,
            header: None,
            by_rows: false,
            keys: vec![SplitKey { col: active.1, part: DatePart::Value }],
            part_rows: 500,
            blanks: BlankKeys::Separate,
            skip_totals: true,
            visible_only: false,
            keep_titles: true,
            keep_formulas: false,
            keep_footer: true,
            target: SplitTarget::Sheets,
            folder,
            confirm_plaintext_export: false,
            template: "{组名}".into(),
            search: String::new(),
            selected: HashSet::new(),
            excluded: HashSet::new(),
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

    /// 导出完成后弹窗留着，方便打开文件夹或接着换一列再导。
    pub(super) fn stays_open(&self) -> bool {
        self.finished.is_some()
    }

    fn source_info(&self) -> Option<&Source> {
        self.info.as_ref()?.1.as_ref()
    }

    /// 识别表头和列。列名缓存在弹窗里，不逐帧扫描。
    pub(super) fn refresh_source(&mut self, view: &SplitView<'_>) {
        let Some((_, sh)) = view.sheet(self.source) else {
            self.info = None;
            return;
        };
        let stamp = (SourceStamp::capture(view.book, sh), self.header);
        if self.info.as_ref().is_some_and(|(old, _)| *old == stamp) {
            return;
        }
        #[cfg(test)]
        {
            self.work.0 += 1;
        }
        let source = sheet_split::detect_layout(sh, self.active).map(|auto| {
            let layout = self.header.map_or(auto, |h| auto.with_header(h));
            let book = view.book;
            Source {
                layout,
                auto,
                columns: sheet_split::columns(sh, &book.styles, book.date_system, &layout),
                titles: sheet_split::title_rows(sh, &layout),
                hidden_rows: !sh.hidden_rows.is_empty() || !sh.hidden_rows_user.is_empty(),
                formulas: sh.has_formulas(),
                footer: sheet_split::detect_footer(sh, &layout).is_some(),
                left_behind: sheet_split::left_behind(sh),
            }
        });
        if let Some(source) = &source {
            let columns = &source.columns;
            let fresh = self.info.as_ref().is_none_or(|((old, _), _)| old.sheet != sh.identity);
            self.keys.retain(|k| columns.iter().any(|c| c.col == k.col));
            if let (true, Some(first)) = (self.keys.is_empty(), columns.first()) {
                self.keys.push(key_for(first));
            }
            for key in &mut self.keys {
                match columns.iter().find(|c| c.col == key.col) {
                    Some(c) if c.date && !fresh => {}
                    Some(c) => *key = key_for(c),
                    None => {}
                }
            }
        }
        self.info = Some((stamp, source));
    }

    fn plan_key(&self, view: &SplitView<'_>) -> Option<PlanKey> {
        let source = self.source_info()?;
        let (_, sh) = view.sheet(self.source)?;
        Some(PlanKey {
            stamp: SourceStamp::capture(view.book, sh),
            recalc: view.recalc,
            request: SplitRequest {
                layout: source.layout,
                by: if self.by_rows {
                    SplitBy::Rows(self.part_rows)
                } else {
                    SplitBy::Columns(self.keys.clone())
                },
                blanks: self.blanks,
                skip_totals: self.skip_totals,
                visible_only: self.visible_only && source.hidden_rows,
                keep_titles: self.keep_titles,
                keep_formulas: self.keep_formulas && source.formulas,
                keep_footer: self.keep_footer && source.footer,
            },
        })
    }

    /// 选项变了就在后台重新分组。同一时间只留一个统计线程，旧的先取消。
    pub(super) fn refresh_preview(&mut self, view: &SplitView<'_>) {
        let wanted = self.plan_key(view);
        if let Some((key, result)) = SplitJob::take_preview(&mut self.planning, wanted.as_ref()) {
            self.install_preview(key, result);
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
        let Some((index, _)) = view.sheet(self.source) else { return };
        let (book, recalc) = (view.book.clone(), view.recalc);
        let request = key.request.clone();
        #[cfg(test)]
        {
            self.work.1 += 1;
        }
        let job = SplitJob::spawn(move |ctl| {
            let (book, sheet) = sheet_split::prepare_source(book, index, recalc);
            sheet_split::plan_split(&sheet, &book.styles, book.date_system, &request, ctl)
        });
        self.planning = Some((key, job));
    }

    fn install_preview(&mut self, key: PlanKey, result: Result<SplitPlan, String>) {
        let rows = result.as_ref().map(group_rows).unwrap_or_default();
        // 只是数据或附加选项变化时，保留用户取消勾选的组。
        if let Some(old) = self.preview.take()
            && old.key.stamp.sheet == key.stamp.sheet
            && old.key.request.by == key.request.by
        {
            // Release retired labels when the underlying data is replaced.
            // Changing only visibility or blank handling does not retire a key.
            if old.key.stamp.revision != key.stamp.revision
                || old.key.stamp.style != key.stamp.style
            {
                self.excluded.clear();
            }
            for row in old.rows {
                if self.selected.contains(&row.key) {
                    self.excluded.remove(&row.key);
                } else {
                    self.excluded.insert(row.key);
                }
            }
        } else {
            self.excluded.clear();
        }
        self.selected = rows.iter().map(|row| &row.key)
            .filter(|key| !self.excluded.contains(*key)).cloned().collect();
        self.preview = Some(Preview { key, plan: result.map(Arc::new), rows });
    }

    /// 阻塞到预览完成，只给测试用。
    #[cfg(test)]
    pub(super) fn settle(&mut self, view: &SplitView<'_>) {
        let deadline = Instant::now() + Duration::from_secs(60);
        self.refresh_source(view);
        loop {
            self.refresh_preview(view);
            if self.planning.is_none() || Instant::now() > deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[cfg(test)]
    pub(super) fn work_counts(&self) -> (usize, usize) {
        self.work
    }

    #[cfg(test)]
    pub(super) fn group_keys(&self) -> Vec<String> {
        self.preview.iter().flat_map(|p| &p.rows).map(|r| r.key.clone()).collect()
    }

    #[cfg(test)]
    pub(super) fn column_titles(&self) -> Vec<String> {
        self.source_info().map(|s| s.columns.iter().map(column_caption).collect()).unwrap_or_default()
    }

    fn needs_plaintext_export_confirm(&self, view: &SplitView<'_>) -> bool {
        self.target == SplitTarget::Files && host_password_unavailable(view.book)
    }

    /// 选中的组数，以及为什么现在不能执行。
    fn blocker(&self, view: &SplitView<'_>) -> Result<usize, String> {
        let waiting = || pick("正在统计分组…", "Counting groups…").to_owned();
        let Some(preview) = &self.preview else { return Err(waiting()) };
        let plan = preview.plan.as_ref().map_err(Clone::clone)?;
        if self.planning.is_some() || Some(&preview.key) != self.plan_key(view).as_ref() {
            return Err(waiting());
        }
        let count = self.selected.len().min(plan.groups.len());
        if count == 0 {
            return Err(pick("请至少勾选一组", "Select at least one group").into());
        }
        let cap = match self.target {
            SplitTarget::Files => sheet_split::MAX_FILES,
            SplitTarget::Sheets if view.room => sheetcore::room_tx::MAX_SHEET_TAB_OPS,
            _ => sheet_split::MAX_SHEETS,
        };
        if count > cap {
            return Err(match (self.target, is_en()) {
                (SplitTarget::Files, false) => {
                    format!("一次最多导出 {cap} 个文件，当前勾选 {count} 组")
                }
                (SplitTarget::Files, true) => {
                    format!("{count} groups selected; at most {cap} files can be exported at once")
                }
                (_, false) => format!(
                    "一次最多生成 {cap} 张表，当前勾选 {count} 组；可以减少勾选，或改为每组一个文件"
                ),
                (_, true) => format!(
                    "{count} groups selected; at most {cap} sheets can be added. Select fewer, or export files"
                ),
            });
        }
        if self.target == SplitTarget::Files && self.folder.is_none() {
            return Err(pick("请选择输出文件夹", "Choose an output folder").into());
        }
        if self.needs_plaintext_export_confirm(view) && !self.confirm_plaintext_export {
            return Err(pick(
                "请先勾选确认明文导出，或改为输出到「新工作簿」后再加密保存",
                "Confirm unencrypted export first, or switch to New Workbook to encrypt on save",
            )
            .into());
        }
        Ok(count)
    }

    /// 在快照上执行。工作簿内容按页共享，快照本身不复制单元格。
    pub(super) fn start(&mut self, view: &SplitView<'_>) -> Result<(), String> {
        self.blocker(view)?;
        let (index, sheet) = view.sheet(self.source).ok_or("所选工作表已被删除或隐藏")?;
        let preview = self.preview.as_ref().ok_or("请等待分组统计完成")?;
        let work = SplitWork {
            book: view.book.clone(),
            index,
            source: sheet.name.clone(),
            recalc: view.recalc,
            room: view.room,
            plan: preview.plan.clone()?,
            selected: self.selected.clone(),
            target: self.target,
            folder: self.folder.clone(),
            template: self.template.clone(),
        };
        self.error.clear();
        self.finished = None;
        self.job = Some(SplitJob::spawn(move |ctl| work.run(ctl)));
        Ok(())
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, view: &SplitView<'_>) -> SplitEvent {
        self.refresh_source(view);
        if self.job.is_none() {
            self.refresh_preview(view);
        }
        if self.planning.is_some() {
            ctx.request_repaint_after(POLL);
        }

        let mut open = true;
        let mut event = SplitEvent::None;
        ui_kit::window(ctx, pick("拆分工作表", "Split Worksheet"), 560.0)
            .id_salt("sheet_split")
            .scrollable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                event = self.body(ui, view);
            });
        // Stop and Esc in this frame precede adoption of the worker's result.
        let mut landed = None;
        if let Some(job) = &self.job {
            match job.poll() {
                None => ctx.request_repaint_after(POLL),
                Some(result) => {
                    let cancelled = job.ctl.is_cancelled();
                    self.job = None;
                    match result {
                        // 文件已经写好就如实告知；还没进工作簿的结果按取消处理。
                        Ok(output @ SplitOutput::Files { .. }) => landed = Some(output),
                        Ok(output) if !cancelled => landed = Some(output),
                        Ok(_) => {}
                        Err(e) if !cancelled => self.error = e,
                        Err(_) => {}
                    }
                }
            }
        }
        if let Some(SplitOutput::Files { count, folder }) = &landed {
            self.finished = Some((*count, folder.clone()));
        }
        match landed {
            // Completed file I/O cannot be undone by closing the progress window.
            Some(output @ SplitOutput::Files { .. }) => SplitEvent::Commit(output),
            _ if !open || matches!(event, SplitEvent::Close) => SplitEvent::Close,
            Some(output) => SplitEvent::Commit(output),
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
        let example = preview.plan.as_ref().ok().and_then(|plan| {
            let (_, sheet) = view.sheet(self.source)?;
            plan.snapshot_example(sheet, &self.selected)
        });
        self.question.check(owner, example, || (
            preview.key.clone(), self.selected.clone(), self.target, self.folder.clone(),
            self.template.clone(), view.room, self.confirm_plaintext_export,
        ))
    }

    fn body(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) -> SplitEvent {
        if let Some(accept) = self.question.render(ui) {
            self.error.clear();
            return if accept { SplitEvent::Start } else { SplitEvent::None };
        }
        let running = self.job.is_some();
        let mut event = SplitEvent::None;
        ui_kit::body_above_footer(ui, |ui| {
            ui.add_enabled_ui(!running, |ui| {
                self.source_rows(ui, view);
                if self.source_info().is_none() {
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Empty,
                        pick("这张表没有数据", "This sheet is empty"),
                        pick("请选择有数据的源表。", "Choose a sheet with data."),
                    );
                    return;
                }
                self.rule_rows(ui);
                self.group_list(ui);
                if self.output_rows(ui, view) {
                    event = SplitEvent::PickFolder;
                }
            });
            if let Some((count, folder)) = &self.finished {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Info,
                    &if is_en() {
                        format!("{count} files exported")
                    } else {
                        format!("已导出 {count} 个文件")
                    },
                    &folder.display().to_string(),
                );
                if ui_kit::small_action(ui, pick("打开文件夹", "Open Folder")).clicked() {
                    event = SplitEvent::OpenFolder(folder.clone());
                }
            }
            if !self.error.is_empty() {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Error,
                    pick("没有完成拆分", "Split did not finish"),
                    &self.error,
                );
            }
        });
        if let Some(job) = &self.job {
            let (done, total) = job.ctl.progress();
            let label = if job.ctl.is_cancelled() {
                pick("正在取消…", "Cancelling…").to_owned()
            } else if total == 0 {
                pick("正在准备数据…", "Preparing…").to_owned()
            } else {
                format!("{} {done}/{total}", pick("正在拆分", "Splitting"))
            };
            ui_kit::progress_bar(ui, done as f32 / total.max(1) as f32, &label);
            let stoppable = !job.ctl.is_cancelled();
            ui_kit::footer(ui, |ui| {
                let stop = ui.add_enabled_ui(stoppable, |ui| {
                    ui_kit::secondary_button(ui, pick("停止拆分", "Stop"))
                });
                if stop.inner.clicked() {
                    job.ctl.cancel();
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
            (_, 0, false) => "开始拆分".into(),
            (_, 0, true) => "Split".into(),
            (SplitTarget::Files, n, false) => format!("导出 {n} 个文件"),
            (SplitTarget::Files, n, true) => format!("Export {n} Files"),
            (_, n, false) => format!("拆成 {n} 张表"),
            (_, n, true) => format!("Split into {n} Sheets"),
        };
        let dismiss = if self.finished.is_some() {
            pick("关闭", "Close")
        } else {
            pick("取消", "Cancel")
        };
        let (ok, cancel) = ui_kit::footer_ok_cancel(ui, &action, ready.is_ok(), dismiss);
        if cancel {
            SplitEvent::Close
        } else if ok {
            SplitEvent::Start
        } else {
            event
        }
    }

    fn source_rows(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) {
        let name = view.sheet(self.source).map_or("", |(_, s)| s.name.as_str());
        let mut picked = None;
        ui_kit::field(ui, pick("源表", "Source"), |ui| {
            let _ = ui_kit::combo_box_custom(ui, "split_source", name, 300.0, |ui, close| {
                for s in view.book.sheets.iter().filter(|s| !s.hidden) {
                    if ui_kit::combo_option_row(ui, &s.name, s.identity == self.source, 288.0)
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
            self.error.clear();
            self.finished = None;
            self.refresh_source(view);
        }
        let Some((layout, auto, titles)) = self.source_info().map(|s| {
            (s.layout, s.auto, s.columns.iter().map(column_name).collect::<Vec<_>>())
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
                None => pick("没有表头，所有行都是数据", "No header; every row is data").to_owned(),
                Some(_) if self.header.is_none() => {
                    format!("{}{names}", pick("已识别：", "Detected: "))
                }
                Some(_) => names,
            };
            ui.add(egui::Label::new(egui::RichText::new(&note).color(weak)).truncate())
                .on_hover_text(&note);
        });
    }

    fn rule_rows(&mut self, ui: &mut egui::Ui) {
        ui_kit::field(ui, pick("拆分方式", "Split By"), |ui| {
            if let Some(v) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.by_rows),
                &[(false, pick("按列内容", "Column Values")), (true, pick("按行数", "Row Count"))],
            ) {
                self.by_rows = v;
            }
        });
        if self.by_rows {
            ui_kit::field(ui, pick("每份行数", "Rows Each"), |ui| {
                let mut n = f64::from(self.part_rows);
                if ui_kit::spin(ui, &mut n, 1.0, MAX_PART_ROWS, 100.0, 110.0) {
                    self.part_rows = n as u32;
                }
                ui.label(
                    egui::RichText::new(pick("每份都带表头", "Each part keeps the header"))
                        .color(crate::theme::palette().text_weak),
                );
            });
        } else {
            self.key_rows(ui);
        }
        let Some((titles, hidden_rows, formulas, footer)) =
            self.source_info().map(|s| (s.titles, s.hidden_rows, s.formulas, s.footer))
        else {
            return;
        };
        ui_kit::field(ui, pick("选项", "Options"), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut self.skip_totals, pick("跳过合计、小计行", "Skip total rows"));
                if footer {
                    ui.checkbox(
                        &mut self.keep_footer,
                        pick("每份带上表尾，合计按本组重算", "Add the footer to every part"),
                    )
                    .on_hover_text(pick(
                        "表尾指数据下方的合计行，以及制表人、审核人等落款。合计公式改为只算本组，手填的合计数改为本组求和。",
                        "The total row and sign-off lines below the data. Totals are recalculated for each part.",
                    ));
                }
                if titles > 0 {
                    ui.checkbox(
                        &mut self.keep_titles,
                        pick("保留表头上方的标题", "Keep titles above the header"),
                    );
                }
                if hidden_rows {
                    ui.checkbox(
                        &mut self.visible_only,
                        pick("只拆分可见行", "Visible rows only"),
                    )
                    .on_hover_text(pick(
                        "仅拆可见行时，普通空白沿用上一可见行的值；合并单元格仍沿用原合并格左上角锚点的值。",
                        "With visible rows only, plain blanks inherit the previous visible row; merged cells still use their original anchor value.",
                    ));
                }
                if formulas {
                    ui.checkbox(
                        &mut self.keep_formulas,
                        pick("保留只引用本行的公式", "Keep same-row formulas"),
                    )
                    .on_hover_text(pick(
                        "例如 =B2*C2。引用其他行或其他表的公式会转成结果，避免拆开后算错。",
                        "For example =B2*C2. Formulas that use other rows or sheets become values.",
                    ));
                }
            });
        });
    }

    fn key_rows(&mut self, ui: &mut egui::Ui) {
        let Some(source) = self.info.as_ref().and_then(|(_, s)| s.as_ref()) else { return };
        let columns = &source.columns;
        let mut remove = None;
        let count = self.keys.len();
        for i in 0..count {
            let label = match i {
                0 => pick("拆分列", "Column"),
                _ => pick("再按", "Then By"),
            };
            ui_kit::field(ui, label, |ui| {
                let key = self.keys[i];
                let current = columns.iter().find(|c| c.col == key.col);
                let caption = current.map(column_caption).unwrap_or_default();
                let _ = ui_kit::combo_box_custom(ui, ("split_col", i), &caption, 220.0, |ui, close| {
                    for c in columns {
                        if self.keys.iter().enumerate().any(|(n, k)| n != i && k.col == c.col) {
                            continue;
                        }
                        if ui_kit::combo_option_row(ui, &column_caption(c), c.col == key.col, 208.0)
                            .clicked()
                        {
                            self.keys[i] = key_for(c);
                            *close = true;
                        }
                    }
                });
                if current.is_some_and(|c| c.date) {
                    let parts = [
                        (DatePart::Value, pick("按原值", "As Shown")),
                        (DatePart::Year, pick("按年", "By Year")),
                        (DatePart::Quarter, pick("按季度", "By Quarter")),
                        (DatePart::Month, pick("按月", "By Month")),
                        (DatePart::Day, pick("按日", "By Day")),
                    ];
                    let _ = ui_kit::combo_box(
                        ui,
                        ("split_part", i),
                        &mut self.keys[i].part,
                        &parts,
                        100.0,
                    );
                }
                if count > 1 && ui_kit::small_action(ui, pick("移除", "Remove")).clicked() {
                    remove = Some(i);
                }
            });
        }
        if let Some(i) = remove {
            self.keys.remove(i);
        }
        let hidden_rows = source.hidden_rows;
        let spare = columns.iter().find(|c| self.keys.iter().all(|k| k.col != c.col));
        ui_kit::field(ui, pick("空白单元格", "Blanks"), |ui| {
            let _ = ui_kit::combo_box(
                ui,
                "split_blanks",
                &mut self.blanks,
                &[
                    (BlankKeys::Separate, pick("单独成一组", "Own Group")),
                    (BlankKeys::FillDown, pick("沿用上一行的值", "Use Value Above")),
                    (BlankKeys::Skip, pick("不输出", "Leave Out")),
                ],
                150.0,
            );
            if let Some(next) = spare
                && self.keys.len() < sheet_split::MAX_KEYS
                && ui_kit::small_action(ui, pick("+ 再加一列", "+ Add Column")).clicked()
            {
                self.keys.push(key_for(next));
            }
        });
        if self.keys.len() > 1 && self.blanks == BlankKeys::Skip {
            ui.label(
                egui::RichText::new(pick(
                    "多列拆分时，仅当所有分组列均为空白才不输出；部分列为空的行仍保留。",
                    "With multiple columns, a row is omitted only when all grouping columns are blank; partially blank rows are kept.",
                ))
                .color(crate::theme::palette().text_weak),
            );
        }
        if self.visible_only && hidden_rows && self.blanks == BlankKeys::FillDown {
            ui.label(
                egui::RichText::new(pick(
                    "仅拆可见行时，普通空白沿用上一可见行的值；合并单元格仍沿用原合并格左上角锚点的值。",
                    "With visible rows only, plain blanks inherit the previous visible row; merged cells still use their original anchor value.",
                ))
                .color(crate::theme::palette().text_weak),
            );
        }
    }

    fn group_list(&mut self, ui: &mut egui::Ui) {
        let weak = crate::theme::palette().text_weak;
        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, pick("拆分预览", "Preview"));
            let slow = self.planning.as_ref().is_some_and(|(_, j)| j.slow());
            if slow {
                ui.spinner();
            }
            if let Some(Preview { plan: Ok(plan), .. }) = &self.preview {
                ui.label(egui::RichText::new(summary(plan)).color(weak));
            }
        });
        // 小屏上先压缩列表，保证底部按钮不用滚动就能看到。
        let extra = self.keys.len().saturating_sub(1)
            + usize::from(self.target == SplitTarget::Files)
            + usize::from(self.source_info().is_some_and(|s| !s.left_behind.is_empty()))
            + 3 * usize::from(self.finished.is_some() || !self.error.is_empty());
        let room = ui.ctx().screen_rect().height() - 640.0 - 34.0 * extra as f32;
        let list_height = room.clamp(70.0, 220.0);
        let Some(preview) = &self.preview else {
            // 第一次统计还没出来，先占好位置，弹窗不会忽高忽低。
            ui.add_space(list_height + 84.0);
            return;
        };
        match &preview.plan {
            Err(e) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("按当前设置无法拆分", "Cannot split with these settings"),
                    e,
                );
            }
            Ok(_) => {
                let _ = ui_kit::filter_list_box(
                    ui,
                    ui_kit::FilterListConfig {
                        scroll_salt: "split_groups",
                        width: ui.available_width(),
                        list_height,
                        search_hint: pick("搜索组名…", "Search groups…"),
                        empty_text: pick("没有匹配的组", "No matching groups"),
                        row_height: 22.0,
                    },
                    &mut self.search,
                    &preview.rows,
                    |r| r.key.as_str(),
                    |r| r.caption.as_str(),
                    |r, q| r.search.contains(&q.trim().to_lowercase()),
                    &mut self.selected,
                );
            }
        }
    }

    /// 返回是否点了「选择文件夹」。
    fn output_rows(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) -> bool {
        let mut pick_folder = false;
        ui_kit::field(ui, pick("输出到", "Output"), |ui| {
            if let Some(t) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.target),
                &[
                    (SplitTarget::Sheets, pick("本工作簿", "This Workbook")),
                    (SplitTarget::Workbook, pick("新工作簿", "New Workbook")),
                    (SplitTarget::Files, pick("每组一个文件", "One File per Group")),
                ],
            ) {
                self.target = t;
                self.confirm_plaintext_export = false;
                self.finished = None;
                self.error.clear();
            }
        });
        if self.target == SplitTarget::Files {
            ui_kit::field(ui, pick("文件夹", "Folder"), |ui| {
                if ui_kit::compact_button(ui, pick("选择…", "Choose…")).clicked() {
                    pick_folder = true;
                }
                if let Some(folder) = &self.folder {
                    let path = folder.display().to_string();
                    ui.label(crate::small_dialogs::elide_middle(&path, 48)).on_hover_text(&path);
                }
            });
            export_password_notice(ui, view.book, &mut self.confirm_plaintext_export);
        } else if self.target == SplitTarget::Workbook
            && view.book.host_has_open_password
            && !view.book.has_open_password()
        {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Info,
                pick(
                    "新工作簿保存前将提示设置打开密码",
                    "You will be prompted to encrypt when saving",
                ),
                pick(
                    "主持人原工作簿设有打开密码，保存拆分出的新工作簿时会提醒您选择是否加密。",
                    "Because the host workbook has an open password, saving the new workbook will ask whether to encrypt it.",
                ),
            );
        }
        ui_kit::field(ui, pick("命名", "Name"), |ui| {
            let _ = ui_kit::text_input_sized(
                ui,
                None,
                &mut self.template,
                "{组名}",
                egui::vec2(170.0, 26.0),
            );
            for (token, label) in [
                ("{组名}", pick("组名", "Group")),
                ("{源表}", pick("源表", "Source")),
                ("{序号}", pick("序号", "No.")),
            ] {
                if ui_kit::action_chip(ui, label, false).clicked() {
                    self.template.push_str(token);
                }
            }
            if let Some(example) = self.example(view) {
                let text = format!("{}{example}", pick("示例：", "Example: "));
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&text).color(crate::theme::palette().text_weak),
                    )
                    .truncate(),
                )
                .on_hover_text(&text);
            }
        });
        let mut lost = self.source_info().map(|s| s.left_behind.clone()).unwrap_or_default();
        if view.room && self.target == SplitTarget::Sheets {
            lost.retain(|name| !name.starts_with("引用其他行"));
            lost.extend(["条件格式", "数据验证", "打印设置"]);
        }
        if !lost.is_empty() {
            ui.label(
                egui::RichText::new(if is_en() {
                    let names: Vec<_> = lost.into_iter().map(loss_en).collect();
                    format!("Not copied to the results: {}", names.join(", "))
                } else {
                    format!("拆分结果不含：{}", lost.join("、"))
                })
                .color(crate::theme::palette().text_weak),
            );
        }
        pick_folder
    }

    fn example(&self, view: &SplitView<'_>) -> Option<String> {
        let preview = self.preview.as_ref()?;
        let plan = preview.plan.as_ref().ok()?;
        let first = preview.rows.iter().position(|r| self.selected.contains(&r.key))?;
        let (_, sheet) = view.sheet(self.source)?;
        let raw = sheet_split::render_name(
            &self.template,
            &plan.groups[first].label,
            &sheet.name,
            0,
            self.selected.len(),
        );
        let mut taken = HashSet::new();
        Some(if self.target == SplitTarget::Files {
            format!("{}.xlsx", sheet_split::unique_file_stem(&raw, &mut taken))
        } else {
            sheetcore::wps_data::unique_sheet_name(&raw, &mut taken)
        })
    }
}

/// 表头行的调节框，0 表示没有表头。调回自动识别的结果时清掉手动设置。
pub(super) fn header_spin(
    ui: &mut egui::Ui,
    layout: &SplitLayout,
    auto: &SplitLayout,
    manual: &mut Option<Option<u32>>,
) {
    let mut row = layout.header.map_or(0.0, |h| f64::from(h + 1));
    let top = f64::from(layout.rows.1 + 1);
    if ui_kit::spin(ui, &mut row, 0.0, top, 1.0, 84.0) {
        let row = row as u32;
        let first = layout.rows.0 + 1;
        // 内容从第 3 行才开始时，从「没有表头」往上调应直接到第 3 行，反之亦然。
        let header = match (row, layout.header) {
            (0, _) => None,
            (r, None) => Some(r.max(first) - 1),
            (r, Some(_)) if r < first => None,
            (r, Some(_)) => Some(r - 1),
        };
        *manual = (header != auto.header).then_some(header);
    }
}

fn loss_en(name: &'static str) -> &'static str {
    match name {
        "图表" => "charts",
        "浮动图片" => "floating pictures",
        "形状" => "shapes",
        "迷你图" => "sparklines",
        "会话批注" => "threaded comments",
        "分级显示" => "outline groups",
        "工作表保护" => "sheet protection",
        "引用其他行的条件格式" => "conditional formats that use other rows",
        "引用其他行的数据验证" => "validation that uses other rows",
        "条件格式" => "conditional formats",
        "数据验证" => "data validation",
        "打印设置" => "print setup",
        other => other,
    }
}

/// 日期列先按月：逐日拆往往得到几百张表，很少是本意。
fn key_for(c: &SplitColumn) -> SplitKey {
    SplitKey { col: c.col, part: if c.date { DatePart::Month } else { DatePart::Value } }
}

fn column_name(c: &SplitColumn) -> String {
    if c.title.is_empty() {
        if is_en() { format!("Column {}", col_label(c.col)) } else { format!("{} 列", col_label(c.col)) }
    } else {
        c.title.clone()
    }
}

pub(super) fn column_caption(c: &SplitColumn) -> String {
    if c.title.is_empty() {
        column_name(c)
    } else {
        format!("{} · {}", col_label(c.col), c.title)
    }
}

/// 每组一个不重复的键。文字完全相同的两组（如真正的「空白」和空单元格）也能分别勾选。
fn group_rows(plan: &SplitPlan) -> Vec<GroupRow> {
    let by_rows = matches!(plan.request.by, SplitBy::Rows(_));
    plan.groups
        .iter()
        .map(|g| {
            let key = g.selection_key().to_owned();
            let caption = match (by_rows, is_en()) {
                (true, false) => format!("第 {} 份（{} 行）", g.label, g.rows()),
                (true, true) => format!("Part {} ({} rows)", g.label, g.rows()),
                (false, false) => format!("{}（{} 行）", g.label, g.rows()),
                (false, true) => format!("{} ({} rows)", g.label, g.rows()),
            };
            GroupRow { key, search: g.label.to_lowercase(), caption }
        })
        .collect()
}

fn summary(plan: &SplitPlan) -> String {
    let (groups, rows) = (plan.groups.len(), plan.data_rows);
    let skipped = [
        (plan.skipped_totals, pick("合计行", "total")),
        (
            if plan.carries_footer() { 0 } else { plan.footer_rows },
            pick("表尾行", "footer"),
        ),
        (plan.skipped_hidden, pick("隐藏行", "hidden")),
        (plan.skipped_blank, pick("空白行", "blank")),
    ];
    let skipped: Vec<_> = skipped
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {}{what}", pick("个", "")))
        .collect();
    let mut text = if is_en() {
        format!("{groups} groups, {rows} rows")
    } else {
        format!("共 {groups} 组，{rows} 行")
    };
    if plan.carries_footer() {
        text.push_str(&if is_en() {
            format!("; each part ends with the {}-row footer", plan.footer_rows)
        } else {
            format!("；每份末尾带上表尾 {} 行，合计按本组重算", plan.footer_rows)
        });
    }
    if !skipped.is_empty() {
        text.push_str(pick("；跳过 ", "; skipped "));
        text.push_str(&skipped.join(pick("、", ", ")));
    }
    text
}

struct SplitWork {
    book: Workbook,
    index: usize,
    source: String,
    recalc: bool,
    room: bool,
    plan: Arc<SplitPlan>,
    selected: HashSet<String>,
    target: SplitTarget,
    folder: Option<PathBuf>,
    template: String,
}

impl SplitWork {
    fn run(self, ctl: &SplitControl) -> anyhow::Result<SplitOutput> {
        let mut plan = self.plan;
        let (book, source) = sheet_split::prepare_source(self.book, self.index, self.recalc);
        if self.recalc {
            plan = Arc::new(sheet_split::plan_split(
                &source,
                &book.styles,
                book.date_system,
                &plan.request,
                ctl,
            )?);
        }
        let chosen: Vec<usize> = group_rows(&plan)
            .iter()
            .enumerate()
            .filter(|(_, r)| self.selected.contains(&r.key))
            .map(|(i, _)| i)
            .collect();
        anyhow::ensure!(!chosen.is_empty(), "请至少勾选一组");
        let rows = chosen.iter().map(|&g| plan.groups[g].rows()).sum();
        match self.target {
            SplitTarget::Files => {
                let folder = self.folder.ok_or_else(|| anyhow::anyhow!("请选择输出文件夹"))?;
                let parts = sheet_split::name_parts(
                    &plan,
                    &chosen,
                    "{组名}",
                    &self.source,
                    &mut HashSet::new(),
                );
                let stems = sheet_split::name_files(&plan, &chosen, &self.template, &self.source);
                let folder = sheetcore::xlsx::export_folder(&folder, "拆分结果", 1, |stage| {
                    sheet_split::export_files(&book, &source, &plan, &parts, &stems, stage, ctl)
                })?;
                Ok(SplitOutput::Files { count: parts.len(), folder })
            }
            SplitTarget::Workbook => {
                let parts = sheet_split::name_parts(
                    &plan,
                    &chosen,
                    &self.template,
                    &self.source,
                    &mut HashSet::new(),
                );
                let sheets = sheet_split::build_sheets(&source, &plan, &parts, ctl)?;
                let mut out = sheet_split::detached_split_workbook(&book, &source, sheets, ctl)?;
                out.draft_title = Some(format!("{} 拆分结果", self.source));
                Ok(SplitOutput::Workbook { book: Box::new(out), rows })
            }
            SplitTarget::Sheets => {
                let mut taken: HashSet<_> =
                    book.sheets.iter().map(|s| s.name.to_lowercase()).collect();
                let parts = sheet_split::name_parts(
                    &plan,
                    &chosen,
                    &self.template,
                    &self.source,
                    &mut taken,
                );
                let mut sheets = sheet_split::build_sheets(&source, &plan, &parts, ctl)?;
                if self.room {
                    sheets = sheet_split::prepare_for_room(sheets)?;
                }
                Ok(SplitOutput::Sheets {
                    sheets,
                    styles: book.styles,
                    images: book.cell_images,
                    rows,
                })
            }
        }
    }
}

#[cfg(test)]
#[test]
fn preview_aba_retries_cancelled_split_once() {
    let _env = crate::test_env::TestEnv::new("qvsplit");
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
    a.wb.sheet_mut(0).hidden_rows.insert(1);
    let v = a.split_view();
    let mut p = SplitPanel::new(a.wb.sheet(0).identity, (0, 0), None);
    p.refresh_source(&v);
    let key = p.plan_key(&v).unwrap();
    let req = key.request.clone();
    let book = v.book.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let job = SplitJob::spawn(move |ctl| {
        rx.recv_timeout(std::time::Duration::from_secs(8)).unwrap();
        let (book, sheet) = sheet_split::prepare_source(book, 0, false);
        sheet_split::plan_split(&sheet, &book.styles, book.date_system, &req, ctl)
    });
    p.planning = Some((key, job));
    p.visible_only = true;
    p.refresh_preview(&v);
    p.visible_only = false;
    p.refresh_preview(&v);
    tx.send(()).unwrap();
    p.settle(&v);
    for _ in 0..12 {
        p.refresh_preview(&v);
    }

    assert!(p.preview.as_ref().unwrap().plan.is_ok());
    assert!(p.planning.is_none());
    assert_eq!(p.group_keys().len(), 2);
    let stable = p.work_counts();
    for _ in 0..12 {
        p.refresh_preview(&v);
    }
    assert_eq!(
        p.work_counts(),
        stable,
        "repaint must not start the same plan twice"
    );
    assert!(p.planning.is_none());
    p.visible_only = true;
    p.settle(&v);
    assert_eq!(p.group_keys().len(), 1);
    p.visible_only = false;
    p.settle(&v);
    assert_eq!(p.group_keys().len(), 2);
}

#[cfg(test)]
#[test]
fn split_user_exclusion_survives_visible_only_roundtrip() {
    let _env = crate::test_env::TestEnv::new("qvsplit");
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
    a.wb.sheet_mut(0).hidden_rows.insert(1);
    let v = a.split_view();
    for mode in ["nochange", "toggle"] {
        let mut p = SplitPanel::new(a.wb.sheet(0).identity, (0, 0), None);
        p.settle(&v);
        let keys = p.group_keys();
        let off = keys[0].clone();
        p.selected.remove(&off);
        println!("{mode} keys={keys:?} off={off} selected={:?}", p.selected);
        if mode == "toggle" {
            p.visible_only = true;
            p.settle(&v);
            println!(
                "{mode} only visible keys={:?} selected={:?}",
                p.group_keys(),
                p.selected
            );
            p.visible_only = false;
            p.settle(&v);
        }
        let active = p.selected.contains(&off);
        p.start(&v).unwrap();
        let SplitOutput::Sheets { sheets, .. } = p.job.take().unwrap().wait().unwrap() else {
            panic!()
        };

        assert!(!active);
        assert_eq!(sheets.len(), 1);
        assert_eq!(sheets[0].name, "乙");
        assert_eq!(sheets[0].value(1, 1), sheetcore::Value::Number(20.));
    }
}

#[cfg(test)]
#[test]
fn split_excluded_literal_blank_is_distinct_from_missing_cell() {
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
    use sheetcore::Value;

    use super::split_tests::fill;
    for literal in ["空白", "乙"] {
        let mut a = mk();
        fill(
            a.wb.sheet_mut(0),
            0,
            &[
                &["部门", "金额"],
                &["", "10"],
                &[literal, "20"],
                &["甲", "30"],
            ],
        );
        let mut p = SplitPanel::new(a.wb.sheet(0).identity, (0, 0), None);
        p.settle(&a.split_view());
        let keys = p.group_keys();
        let off = keys[1].clone();
        p.selected.remove(&off);
        p.blanks = BlankKeys::Skip;
        p.settle(&a.split_view());
        p.start(&a.split_view()).unwrap();
        let SplitOutput::Sheets { sheets, .. } = p.job.take().unwrap().wait().unwrap() else {
            panic!()
        };
        assert_eq!(sheets.len(), 1, "{literal}");
        assert_eq!(sheets[0].name, "甲");
        assert_eq!(sheets[0].value(1, 1), Value::Number(30.));
        assert_eq!(sheets[0].value(2, 1), Value::Empty);
    }
}

#[cfg(test)]
#[test]
fn split_rechecks_unmerge_without_rescanning_an_unrelated_tab() {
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
    use sheetcore::{Cell, Value};

    use super::split_tests::fill;
    for change in ["unchanged", "unmerge", "unrelated"] {
        let mut a = mk();
        fill(
            a.wb.sheet_mut(0),
            0,
            &[&["部门", "金额"], &["甲", "1"], &["", "2"], &["乙", "3"]],
        );
        a.wb.sheet_mut(0).merge_range(1, 0, 2, 0);
        a.wb.sheets.push(sheetcore::Sheet::new("Unrelated"));
        let mut p = SplitPanel::new(a.wb.sheet(0).identity, (0, 0), None);
        p.settle(&a.split_view());
        assert_eq!(p.blocker(&a.split_view()).unwrap(), 2);
        let old = p.work_counts();
        if change == "unmerge" {
            a.wb.sheet_mut(0).unmerge_range(1, 0, 2, 0);
            let initial = (a.undo.depth(), a.wb.dirty, a.wb.sheets.len());
            assert!(
                a.start_split(&mut p).is_err(),
                "must not generate a stale group"
            );
            assert!(p.job.is_none());
            assert_eq!((a.undo.depth(), a.wb.dirty, a.wb.sheets.len()), initial);
        }
        if change == "unrelated" {
            a.wb.sheet_mut(1).set(
                1,
                1,
                Cell {
                    value: Value::Number(45.),
                    formula: None,
                },
            );
        }
        p.settle(&a.split_view());
        let current = p.work_counts();
        if change == "unmerge" {
            assert_eq!(current.1, old.1 + 1);
        } else {
            assert_eq!(current, old);
        }
        let expect = if change == "unmerge" { 3 } else { 2 };
        assert_eq!(p.blocker(&a.split_view()).unwrap(), expect);
        let history = a.undo.depth();
        a.start_split(&mut p).unwrap();
        let result = p.job.take().unwrap().wait().unwrap();
        a.commit_split(a.doc_uid, result).unwrap();
        assert_eq!(a.undo.depth().0, history.0 + 1);
        assert_eq!(a.wb.sheets.len(), 2 + expect);
        let amounts = |w: &sheetcore::Workbook| {
            let mut out = w
                .sheets
                .iter()
                .skip(2)
                .map(|s| (s.name.clone(), s.value(1, 1), s.value(2, 1)))
                .collect::<Vec<_>>();
            out.sort_by(|a, b| a.0.cmp(&b.0));
            out
        };
        let rows = amounts(&a.wb);
        let find = |name: &str| rows.iter().find(|r| r.0 == name).unwrap().clone();
        assert_eq!(find("甲").1, Value::Number(1.));
        assert_eq!(find("乙").1, Value::Number(3.));
        if change == "unmerge" {
            assert_eq!(find("甲").2, Value::Empty);
            assert_eq!(find("空白").1, Value::Number(2.));
        } else {
            assert_eq!(find("甲").2, Value::Number(2.));
        }
        a.do_undo(false);
        assert_eq!(a.wb.sheets.len(), 2);
        a.do_undo(true);
        assert_eq!(amounts(&a.wb), rows);
        let path = env.path(&format!("{change}.xlsx"));
        sheetcore::xlsx::save(&path, &a.wb).unwrap();
        assert_eq!(amounts(&sheetcore::xlsx::load(&path).unwrap()), rows);
    }
}

#[cfg(test)]
#[test]
fn split_escape_has_priority_over_a_simultaneously_delivered_plan() {
    let _e = crate::test_env::TestEnv::new("qhesc");
    let _display_guard = _e.chinese_controls();

    _e.sc("SC_AUTO_SHARE", "0");
    for mode in ["early", "completed", "same_frame", "post_commit"] {
        let ready = mode != "early";
        let escape = matches!(mode, "early" | "same_frame");
        let ctx = eframe::egui::Context::default();
        crate::install_fonts(&ctx);
        let mk = || {
            let mut p = crate::ui_prefs::UiPrefs::default();
            p.user_name = "synthetic".into();
            let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
            app.workspace.detached_canvas = false;
            app
        };

        let mut a = mk();
        let mut p = SplitPanel::new(a.wb.sheet(0).identity, (0, 0), None);
        let (tx, rx) = mpsc::channel();
        p.job = Some(SplitJob {
            ctl: Arc::new(SplitControl::default()),
            rx,
            since: Instant::now(),
        });
        let mut result = "none";
        let baseline = a.undo.depth();
        let initial_dirty = a.wb.dirty;
        let mut clicks = 0;
        for frame in 0..4 {
            if frame == 3 && ready {
                tx.send(Ok(SplitOutput::Sheets {
                    sheets: vec![Sheet::new("Output")],
                    styles: a.wb.styles.clone(),
                    images: Default::default(),
                    rows: 1,
                }))
                .ok()
                .unwrap();
            }
            let events = if frame == 3 && escape {
                vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                }]
            } else {
                Vec::new()
            };
            let mut seen = false;
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    time: Some(frame as f64 * 0.1),
                    ..Default::default()
                },
                |ctx| {
                    if seen {
                        return;
                    }
                    seen = true;
                    match p.show(ctx, &a.split_view()) {
                        SplitEvent::Close => result = "close",
                        SplitEvent::Commit(out) => {
                            clicks += 1;
                            result = if a.commit_split(a.doc_uid, out).is_ok() {
                                "commit"
                            } else {
                                "rejected"
                            }
                        }
                        _ => {}
                    }
                },
            );
        }

        if mode == "post_commit" {
            // A later close cannot retroactively roll back last frame's commit.
            let ev = egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            };
            let mut frame = eframe::Frame::_new_kittest();
            let _ = ctx.run(
                egui::RawInput {
                    events: vec![ev],
                    time: Some(0.4),
                    ..Default::default()
                },
                |ctx| eframe::App::update(&mut *a, ctx, &mut frame),
            );
        }
        if escape {
            assert_eq!((result, clicks), ("close", 0));
            assert_eq!(
                (a.wb.sheets.len(), a.undo.depth(), a.wb.dirty),
                (1, baseline, initial_dirty)
            );
        } else {
            assert_eq!((result, clicks), ("commit", 1));
            assert_eq!(
                (a.wb.sheets.len(), a.undo.depth()),
                (2, (baseline.0 + 1, 0))
            );
            assert_eq!(a.wb.sheet(1).name, "Output");
            let path = _e.path(&format!("split-{mode}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            assert_eq!(
                sheetcore::xlsx::load(&path).unwrap().sheet(1).name,
                "Output"
            );
            a.do_undo(false);
            assert_eq!(a.wb.sheets.len(), 1);
            a.do_undo(true);
            assert_eq!(a.wb.sheets.len(), 2);
        }
    }
}
