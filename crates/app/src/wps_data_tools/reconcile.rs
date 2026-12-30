//! 「两表核对」弹窗：选两张表、匹配列和要核对的列，后台算出差异。
//!
//! 这里只读工作簿快照，标色和加结果表由宿主通过统一事务提交。

use super::pair::{FileRequest, Refresh, SheetPair, SheetStamps, column_combo, listed};
use super::split::{POLL, SplitJob, SplitView, column_caption};
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::lookup_fill;
use sheetcore::reconcile::{self, Issue, ReconcilePlan, ReconcileRequest};
use std::sync::Arc;

const LEFT: usize = 0;
const RIGHT: usize = 1;
const NO_COLUMN: u32 = u32::MAX;

pub(super) enum ReconcileEvent {
    None,
    Close,
    File(FileRequest),
    Commit,
}

/// 左表里的一列，和它在右表里的对应列。
struct Choice {
    left: u32,
    on: bool,
    right: Option<u32>,
}

#[derive(Clone, PartialEq)]
struct PlanKey {
    sheets: SheetStamps,
    recalc: bool,
    room: bool,
    mark: bool,
    request: ReconcileRequest,
}

struct Preview {
    skipped: (Vec<String>, usize),
    key: PlanKey,
    plan: Result<Arc<ReconcilePlan>, String>,
}

/// 可以提交的结果。
pub(super) struct ReconcileWork {
    pub plan: Arc<ReconcilePlan>,
    pub sheets: [usize; 2],
    pub report: bool,
    pub mark: bool,
}

pub(super) struct ReconcilePanel {
    /// 左表和右表
    pub pair: SheetPair,
    choices: Vec<Choice>,
    list_keys: Vec<(u32, u32)>,
    list_indices: Option<Vec<usize>>,
    pub tolerance: f64,
    /// 生成结果表
    pub report: bool,
    /// 在两张原表上标色
    pub mark: bool,
    preview: Option<Preview>,
    planning: Option<(PlanKey, SplitJob<ReconcilePlan>)>,
    pub error: String,
}

impl ReconcilePanel {
    pub(super) fn new(left: u64, active: (u32, u32), view: &SplitView<'_>) -> Self {
        Self {
            pair: SheetPair::new("reconcile", left, active, view),
            choices: Vec::new(),
            list_keys: Vec::new(),
            list_indices: None,
            tolerance: 0.0,
            report: true,
            mark: false,
            preview: None,
            planning: None,
            error: String::new(),
        }
    }

    fn same_sheet(&self) -> bool {
        self.pair.ids[LEFT] == self.pair.ids[RIGHT]
    }

    /// 换了表就重新给默认值；只是内容或表头变化时保留用户的选择。
    fn refresh_tables(&mut self, view: &SplitView<'_>) {
        let change = self.pair.refresh(view);
        if change == Refresh::Same || self.pair.layouts().is_none() {
            return;
        }
        let fresh = change == Refresh::Fresh;
        self.list_indices = None;
        let old: std::collections::HashMap<_, _> = std::mem::take(&mut self.choices)
            .into_iter().map(|c| (c.left, c)).collect();
        let right_cols = self.pair.columns(RIGHT);
        let mut titles = std::collections::HashMap::new();
        for column in right_cols {
            let key = lookup_fill::title_key(&column.title);
            if !key.is_empty() {
                titles.entry(key).or_insert(column.col);
            }
        }
        self.choices = self
            .pair
            .columns(LEFT)
            .iter()
            .map(|c| {
                let same = titles.get(&lookup_fill::title_key(&c.title)).copied();
                match old.get(&c.col).filter(|_| !fresh) {
                    Some(o) => {
                        let right = o.right.filter(|r| right_cols.binary_search_by_key(r, |c| c.col).is_ok());
                        Choice { left: c.col, on: o.on, right }
                    }
                    None => Choice {
                        left: c.col,
                        on: fresh && same.is_some() && !reconcile::is_serial_title(&c.title),
                        right: same,
                    },
                }
            })
            .collect();
    }

    /// 勾选了、但还没指定右表对应列的那一列。
    fn unpaired(&self) -> Option<u32> {
        self.choices
            .iter()
            .find(|c| c.on && c.right.is_none() && !self.pair.is_key(LEFT, c.left))
            .map(|c| c.left)
    }

    fn request(&self) -> Option<ReconcileRequest> {
        Some(ReconcileRequest {
            layouts: self.pair.layouts()?,
            keys: self.pair.keys.clone(),
            columns: self
                .choices
                .iter()
                .filter(|c| c.on && !self.pair.is_key(LEFT, c.left))
                .filter_map(|c| Some((c.left, c.right?)))
                .collect(),
            tolerance: self.tolerance,
        })
    }

    fn plan_key(&self, view: &SplitView<'_>) -> Option<PlanKey> {
        Some(PlanKey {
            request: self.request()?,
            sheets: self.pair.stamps(view)?,
            recalc: view.recalc,
            room: view.room,
            mark: self.mark,
        })
    }

    /// 选项或数据变了就在后台重新核对。同一时间只留一个线程，旧的先取消。
    fn refresh_preview(&mut self, view: &SplitView<'_>) {
        let wanted = self.plan_key(view).filter(|_| !self.same_sheet() && self.unpaired().is_none());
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
                let mut skipped = reconcile::uncompared_titles(self.pair.columns(RIGHT), &key.request);
                let total = skipped.len();
                skipped.truncate(5);
                skipped.shrink_to_fit();
                self.preview = Some(Preview { key, plan: result.map(Arc::new), skipped: (skipped, total) });
            }
        }
        let Some(key) = wanted else {
            self.preview = None;
            return;
        };
        if self.preview.as_ref().is_some_and(|p| p.key == key) {
            return;
        }
        let Some((snapshot, sheets)) = self.pair.snapshot(view) else { return };
        let (request, room, mark) = (key.request.clone(), key.room, key.mark);
        let job = SplitJob::spawn(move |ctl| {
            reconcile::plan_on_snapshot_with_marks(snapshot, room, sheets, &request, mark, &|| {
                ctl.is_cancelled()
            })
        });
        self.planning = Some((key, job));
    }

    /// 可以提交的结果，或者现在不能提交的原因。
    pub(super) fn ready(&self, view: &SplitView<'_>) -> Result<ReconcileWork, String> {
        let text = |zh: &str, en: &str| Err(pick_owned(zh, en));
        if self.pair.loading() {
            return text("正在读取文件…", "Reading the file…");
        }
        let Some(sheets) = self.pair.indices(view) else {
            return text("所选工作表已被删除或隐藏", "A selected sheet was deleted or hidden");
        };
        if self.same_sheet() {
            return text("请选择两张不同的工作表", "Choose two different sheets");
        }
        let Some(key) = self.plan_key(view) else {
            return text("表里没有数据", "The sheet has no data");
        };
        if let Some(col) = self.unpaired() {
            let columns = self.pair.columns(LEFT);
            let name = columns.iter().find(|c| c.col == col).map(column_caption).unwrap_or_default();
            return Err(if is_en() {
                format!("Choose the matching right column for \"{name}\"")
            } else {
                format!("请为「{name}」选择右表的对应列")
            });
        }
        let current = self.preview.as_ref().filter(|p| p.key == key);
        let Some(preview) = current else {
            return text("正在核对…", "Comparing…");
        };
        let plan = preview.plan.clone()?;
        if !self.report && !self.mark {
            return text("请选择输出方式", "Choose an output");
        }
        if self.report && let Some(e) = &plan.reports_error {
            return Err(e.clone());
        }
        if self.mark && plan.marks_overflow {
            return text(
                "要标色的单元格太多，请检查匹配列是否选对，或只生成结果表",
                "Too many cells to highlight. Check the match columns, or only create the result sheets",
            );
        }
        let report = self.report && !plan.reports.is_empty();
        let mark = self.mark && plan.mark_count() > 0;
        if !report && !mark {
            return if plan.issues() == 0 {
                // 一致的结论已经写在上面的摘要里。
                Err(String::new())
            } else {
                text("原表已经标好颜色，没有变化", "The sheets are already highlighted")
            };
        }
        Ok(ReconcileWork { plan, sheets, report, mark })
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, view: &SplitView<'_>) -> ReconcileEvent {
        self.refresh_tables(view);
        self.refresh_preview(view);
        if self.planning.is_some() || self.pair.loading() {
            ctx.request_repaint_after(POLL);
        }
        let mut open = true;
        let mut event = ReconcileEvent::None;
        ui_kit::window(ctx, pick("两表核对", "Compare Two Sheets"), 600.0)
            .id_salt("reconcile")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                event = self.body(ui, view);
            });
        if open { event } else { ReconcileEvent::Close }
    }

    fn body(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) -> ReconcileEvent {
        for (side, label) in [(LEFT, pick("左表", "Left")), (RIGHT, pick("右表", "Right"))] {
            ui_kit::field(ui, label, |ui| {
                let except = if side == RIGHT { self.pair.ids[LEFT] } else { 0 };
                if self.pair.sheet_combo(ui, view, side, except) {
                    self.error.clear();
                }
                self.pair.header_row(ui, side);
            });
        }
        let request = self.pair.file_row(ui);
        self.refresh_tables(view);
        if self.same_sheet() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Empty,
                pick("请选择右表", "Choose the right sheet"),
                pick(
                    "可以选本工作簿的另一张表，也可以从其他文件选。",
                    "Pick another sheet of this workbook, or one from another file.",
                ),
            );
        } else if self.pair.layouts().is_none() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Empty,
                pick("表里没有数据", "The sheet has no data"),
                pick("两张表都要有表头和数据。", "Both sheets need headers and data."),
            );
        } else {
            self.pair.key_rows(
                ui,
                pick(
                    "一列有重复时，可以再加日期等一起匹配",
                    "Add another column, such as date, when one column has duplicates",
                ),
            );
            self.choice_list(ui);
            self.option_rows(ui);
            self.summary(ui);
        }
        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("没有写入", "Nothing was written"),
                &self.error,
            );
        }
        let ready = self.ready(view);
        if let Err(reason) = &ready
            && !reason.is_empty()
        {
            ui.label(egui::RichText::new(reason).color(crate::theme::palette().text_weak));
        }
        let action = match (self.report, self.mark) {
            (true, true) => pick("生成结果并标色", "Create and Highlight"),
            (false, true) => pick("在原表标色", "Highlight"),
            _ => pick("生成结果表", "Create Results"),
        };
        let (ok, cancel) = ui_kit::footer_ok_cancel(ui, action, ready.is_ok(), pick("取消", "Cancel"));
        if let Some(request) = request {
            ReconcileEvent::File(request)
        } else if cancel {
            ReconcileEvent::Close
        } else if ok {
            self.error.clear();
            ReconcileEvent::Commit
        } else {
            ReconcileEvent::None
        }
    }

    fn choice_list(&mut self, ui: &mut egui::Ui) {
        ui_kit::dialog_section_title(ui, pick("要核对的列", "Columns to Compare"));
        let keys = &self.pair.keys;
        if self.list_indices.is_none() || self.list_keys != *keys {
            self.list_keys.clone_from(keys);
            self.list_indices = Some(self.choices.iter().enumerate()
                .filter(|(_, c)| !keys.iter().any(|k| k.0 == c.left))
                .map(|(i, _)| i).collect());
        }
        let indices = self.list_indices.as_deref().unwrap_or_default();
        let height = ui.spacing().interact_size.y.max(26.0);
        let (left, right) = (self.pair.columns(LEFT), self.pair.columns(RIGHT));
        // 小屏上先压缩列表，保证底部按钮不用滚动就能看到。
        let extra = keys.len().saturating_sub(1)
            + 3 * usize::from(!self.error.is_empty())
            + usize::from(self.mark);
        let room = ui.ctx().screen_rect().height() - 624.0 - 34.0 * extra as f32;
        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("reconcile_columns")
            .max_height(room.clamp(90.0, 210.0))
            .auto_shrink([false, true])
            .show_rows(ui, height, indices.len(), |ui, rows| {
                for &index in &indices[rows] {
                    let choice = &mut self.choices[index];
                    #[cfg(test)]
                    crate::m5p2b_s_work::add(1);
                    let Some(column) = left.get(index).filter(|c| c.col == choice.left) else {
                        continue;
                    };
                    ui.horizontal(|ui| {
                        ui.set_min_height(height);
                        let caption = column_caption(column);
                        if ui_kit::check_row(ui, &caption, choice.on, true, 230.0).clicked() {
                            choice.on = !choice.on;
                        }
                        if !choice.on {
                            return;
                        }
                        ui.label(pick("对应", "with"));
                        let salt = ("reconcile_with", choice.left);
                        let current = choice.right.unwrap_or(NO_COLUMN);
                        if let Some(c) = column_combo(ui, salt, right, current, 200.0) {
                            choice.right = Some(c);
                        }
                    });
                }
            });
    }

    fn option_rows(&mut self, ui: &mut egui::Ui) {
        let weak = crate::theme::palette().text_weak;
        ui_kit::field(ui, pick("允许误差", "Tolerance"), |ui| {
            if ui_kit::spin(ui, &mut self.tolerance, 0.0, 1e9, 0.01, 96.0) {
                // 连续点步进按钮不累积浮点误差。
                self.tolerance = (self.tolerance * 1e6).round() / 1e6;
            }
            let hint = pick(
                "数值相差不超过它就算一致，日期必须相同",
                "Numbers this close count as equal; dates must match",
            );
            ui.label(egui::RichText::new(hint).color(weak));
        });
        ui_kit::field(ui, pick("输出", "Output"), |ui| {
            ui_kit::checkbox(ui, &mut self.report, pick("生成结果表", "Result sheets"));
            let (label, hint) = if self.pair.on_file() {
                (
                    pick("在左表标色", "Highlight the left sheet"),
                    pick(
                        "只改左表的单元格底色，会替换原来的底色。另一个文件不会改动",
                        "Replaces the cell fill of the left sheet only. The other file is not changed",
                    ),
                )
            } else {
                (
                    pick("在两张原表上标色", "Highlight both sheets"),
                    pick(
                        "只改单元格底色，会替换原来的底色。再次核对时，已经一致的会清掉上次的颜色",
                        "Replaces the cell fill only. Comparing again clears highlights that no longer apply",
                    ),
                )
            };
            ui_kit::checkbox(ui, &mut self.mark, label).on_hover_text(hint);
        });
        if self.mark {
            ui_kit::field(ui, "", |ui| {
                for (issue, name) in [
                    (Issue::Differ, pick("内容不同", "Different")),
                    (Issue::Single, pick("只在一张表里", "In one sheet")),
                    (Issue::Duplicate, pick("重复", "Duplicate")),
                    (Issue::NoKey, pick("匹配列为空", "Blank key")),
                ] {
                    let [r, g, b] = issue.fill();
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                    ui.painter().rect_filled(rect, 2.0, egui::Color32::from_rgb(r, g, b));
                    ui.label(egui::RichText::new(name).color(weak));
                }
            });
        }
    }

    fn summary(&self, ui: &mut egui::Ui) {
        let slow = self.planning.as_ref().is_some_and(|(_, j)| j.slow());
        if slow {
            ui.spinner();
        }
        let Some(preview) = &self.preview else { return };
        let plan = match &preview.plan {
            Ok(plan) => plan,
            Err(e) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("按当前设置无法核对", "Cannot compare with these settings"),
                    e,
                );
                return;
            }
        };
        let mut lines = summary_lines(plan);
        let (shown, total) = &preview.skipped;
        if !shown.is_empty() {
            let names = listed(shown, *total);
            lines.push(if is_en() {
                format!("Right columns not compared: {names}")
            } else {
                format!("右表里没有核对的列：{names}")
            });
        }
        if plan.issues() == 0 {
            let first = lines.remove(0);
            let title = if plan.keys_only {
                pick("仅核对匹配列，未核对内容", "Keys match. Values were not compared")
            } else {
                pick("两张表一致", "The sheets match")
            };
            ui_kit::state_banner(ui, ui_kit::StateKind::Info, title, &first);
        }
        let color = crate::theme::palette().text_weak;
        for line in lines {
            ui.add(egui::Label::new(egui::RichText::new(&line).color(color)).truncate())
                .on_hover_text(&line);
        }
    }
}

#[cfg(test)]
impl ReconcilePanel {
    /// 阻塞到预览完成。
    pub(super) fn settle(&mut self, view: &SplitView<'_>) {
        let start = std::time::Instant::now();
        loop {
            self.refresh_tables(view);
            self.refresh_preview(view);
            if self.planning.is_none() && !self.pair.loading() {
                return;
            }
            assert!(start.elapsed().as_secs() < 60, "核对超时");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.preview.is_none()
    }

    pub(super) fn choose(&mut self, left: u32, right: Option<u32>) {
        let c = self.choices.iter_mut().find(|c| c.left == left).unwrap();
        (c.on, c.right) = (true, right);
    }

    pub(super) fn chosen(&self) -> Vec<(u32, u32)> {
        self.request().map(|r| r.columns).unwrap_or_default()
    }
}

fn pick_owned(zh: &str, en: &str) -> String {
    if is_en() { en } else { zh }.to_owned()
}

fn summary_lines(plan: &ReconcilePlan) -> Vec<String> {
    let en = is_en();
    let equal = plan.paired - plan.differing;
    let [left, right] = plan.rows;
    let mut lines = vec![match (plan.issues(), en) {
        (0, false) => format!("左表 {left} 行、右表 {right} 行，都能对上"),
        (0, true) => format!("{left} left rows and {right} right rows, all equal"),
        (_, false) => format!("左表 {left} 行、右表 {right} 行，一致的有 {equal} 条"),
        (_, true) => format!("{left} left rows and {right} right rows, {equal} records equal"),
    }];
    if plan.keys_only {
        lines[0] = if en {
            format!("{equal} matching keys. Values were not compared.")
        } else {
            format!("匹配列对上 {equal} 条，未核对其他列的内容")
        };
    }
    if plan.differing > 0 {
        let who = listed(&plan.differing_samples, plan.differing);
        lines.push(if en {
            format!("{} records differ in {} cells: {who}", plan.differing, plan.different_cells)
        } else {
            format!("{} 条内容不同，共 {} 处：{who}", plan.differing, plan.different_cells)
        });
    }
    for (side, zh, english) in [(LEFT, "左表", "left"), (RIGHT, "右表", "right")] {
        if plan.single[side] > 0 {
            let who = listed(&plan.single_samples[side], plan.single[side]);
            lines.push(if en {
                format!("{} rows only in the {english} sheet: {who}", plan.single[side])
            } else {
                format!("{} 行只在{zh}里有：{who}", plan.single[side])
            });
        }
    }
    let [a, b] = plan.duplicate;
    if a + b > 0 {
        let who = listed(&plan.duplicate_samples, plan.duplicate_keys);
        lines.push(if en {
            format!("Duplicate keys, not compared ({a} left, {b} right rows): {who}")
        } else {
            format!("匹配列重复，没有比较（左表 {a} 行、右表 {b} 行）：{who}")
        });
    }
    let notes = [
        (plan.no_key[0] + plan.no_key[1], "行匹配列为空", "rows have a blank key"),
        (plan.tolerated, "处有出入，在允许误差以内", "differences are within the tolerance"),
        (plan.hidden[0] + plan.hidden[1], "行被筛选隐藏，也一起核对了", "hidden rows were included"),
    ];
    let notes: Vec<_> = notes
        .iter()
        .filter(|(n, ..)| *n > 0)
        .map(|(n, zh, english)| format!("{n} {}", if en { english } else { zh }))
        .collect();
    if !notes.is_empty() {
        lines.push(notes.join(pick("；", "; ")));
    }
    lines
}

/// 状态栏上的完成提示。
pub(super) fn done_message(work: &ReconcileWork) -> String {
    let n = work.plan.issues();
    if n == 0 && work.plan.keys_only {
        return pick_owned("匹配列相符，未核对其他列的内容。已清掉上次的标色", "Keys match. Values were not compared. Earlier highlights cleared.");
    }
    match (n, work.mark, is_en()) {
        (0, _, false) => "两表核对：全部一致，已清掉上次的标色".into(),
        (0, _, true) => "Sheets match. Earlier highlights were cleared".into(),
        (n, true, false) => format!("两表核对：{n} 条需要核对，已在原表标色"),
        (n, true, true) => format!("{n} records to check, highlighted in both sheets"),
        (n, false, false) => format!("两表核对：{n} 条需要核对，已生成结果表"),
        (n, false, true) => format!("{n} records to check, listed on the result sheets"),
    }
}
