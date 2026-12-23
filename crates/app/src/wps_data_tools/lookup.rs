//! 「查找录入」弹窗：选数据源、匹配列和要录入的列，后台算出预览。
//!
//! 这里只读工作簿快照，写入由宿主通过统一事务提交。

use super::pair::{FileRequest, Refresh, SheetPair, SheetStamps, listed};
use super::split::{POLL, SplitJob, SplitView, column_caption};
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::lookup_fill::{self, Duplicates, LookupColumn, LookupPlan, LookupRequest};
use std::sync::Arc;

const TARGET: usize = 0;
const SOURCE: usize = 1;

pub(super) enum LookupEvent {
    None,
    Close,
    File(FileRequest),
    Commit,
}

/// 数据源里的一列。
struct Choice {
    source: u32,
    on: bool,
    /// `None` 表示新增一列
    target: Option<u32>,
}

#[derive(Clone, PartialEq)]
struct PlanKey {
    sheets: SheetStamps,
    recalc: bool,
    request: LookupRequest,
}

struct Preview {
    key: PlanKey,
    plan: Result<Arc<LookupPlan>, String>,
}

pub(super) struct LookupPanel {
    /// 录入表和数据源表
    pub pair: SheetPair,
    choices: Vec<Choice>,
    pub duplicates: Duplicates,
    pub overwrite: bool,
    preview: Option<Preview>,
    planning: Option<(PlanKey, SplitJob<LookupPlan>)>,
    pub error: String,
}

impl LookupPanel {
    pub(super) fn new(target: u64, active: (u32, u32), view: &SplitView<'_>) -> Self {
        Self {
            pair: SheetPair::new("lookup", target, active, view),
            choices: Vec::new(),
            duplicates: Duplicates::default(),
            overwrite: false,
            preview: None,
            planning: None,
            error: String::new(),
        }
    }

    /// 工作簿里没有别的表可用。
    fn no_source(&self) -> bool {
        self.pair.ids[SOURCE] == self.pair.ids[TARGET]
    }

    fn refresh_tables(&mut self, view: &SplitView<'_>) {
        match self.pair.refresh(view) {
            Refresh::Same => {}
            change => self.refresh_choices(change == Refresh::Fresh),
        }
    }

    /// 换了表就重新给默认值；只是内容或表头变化时保留用户的选择。
    fn refresh_choices(&mut self, fresh: bool) {
        if self.pair.layouts().is_none() {
            return;
        }
        if fresh {
            self.choices.clear();
        }
        let old = std::mem::take(&mut self.choices);
        self.choices = self
            .pair
            .columns(SOURCE)
            .iter()
            .map(|c| {
                let same = lookup_fill::same_title(self.pair.columns(TARGET), &c.title);
                match old.iter().find(|o| o.source == c.col) {
                    Some(o) => Choice {
                        source: c.col,
                        on: o.on,
                        target: o.target.filter(|&t| self.pair.has_column(TARGET, t)),
                    },
                    // 录入表里已有同名列，多半就是等着填的。
                    None => Choice { source: c.col, on: fresh && same.is_some(), target: same },
                }
            })
            .collect();
    }

    fn request(&self) -> Option<LookupRequest> {
        let [target, source] = self.pair.layouts()?;
        Some(LookupRequest {
            target,
            source,
            keys: self.pair.keys.clone(),
            columns: self
                .choices
                .iter()
                .filter(|c| c.on && !self.pair.is_key(SOURCE, c.source))
                .map(|c| LookupColumn {
                    source: c.source,
                    target: c.target.filter(|&t| !self.pair.is_key(TARGET, t)),
                })
                .collect(),
            duplicates: self.duplicates,
            overwrite: self.overwrite,
        })
    }

    fn plan_key(&self, view: &SplitView<'_>) -> Option<PlanKey> {
        Some(PlanKey {
            request: self.request()?,
            sheets: self.pair.stamps(view)?,
            recalc: view.recalc,
        })
    }

    /// 选项或数据变了就在后台重新匹配。同一时间只留一个线程，旧的先取消。
    fn refresh_preview(&mut self, view: &SplitView<'_>) {
        let wanted = self.plan_key(view).filter(|k| !k.request.columns.is_empty());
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
                self.preview = Some(Preview { key, plan: result.map(Arc::new) });
            }
        }
        let Some(key) = wanted else {
            self.preview = None;
            return;
        };
        if self.preview.as_ref().is_some_and(|p| p.key == key) {
            return;
        }
        let Some((snapshot, [target, source])) = self.pair.snapshot(view) else { return };
        let request = key.request.clone();
        let job = SplitJob::spawn(move |ctl| {
            lookup_fill::plan_on_snapshot(snapshot, target, source, &request, &|| {
                ctl.is_cancelled()
            })
        });
        self.planning = Some((key, job));
    }

    /// 可以提交的结果，或者现在不能提交的原因。
    pub(super) fn ready(
        &self,
        view: &SplitView<'_>,
        active_sheet: u64,
    ) -> Result<Arc<LookupPlan>, String> {
        let text = |zh: &str, en: &str| Err(pick_owned(zh, en));
        let Some((_, sheet)) = view.sheet(self.pair.ids[TARGET]) else {
            return text("录入表已被删除或隐藏", "The sheet to fill was deleted or hidden");
        };
        if active_sheet != self.pair.ids[TARGET] {
            return Err(if is_en() {
                format!("Switch back to \"{}\" to continue", sheet.name)
            } else {
                format!("请切回「{}」再继续", sheet.name)
            });
        }
        if self.pair.loading() {
            return text("正在读取文件…", "Reading the file…");
        }
        if self.no_source() || self.pair.indices(view).is_none() {
            return text("请选择数据源表", "Choose a source sheet");
        }
        let Some(key) = self.plan_key(view) else {
            return text("表里没有数据", "The sheet has no data");
        };
        if key.request.columns.is_empty() {
            return text("请勾选要录入的列", "Select the columns to fill");
        }
        let current = self.preview.as_ref().filter(|p| p.key == key);
        let Some(preview) = current else {
            return text("正在查找…", "Matching…");
        };
        let plan = preview.plan.clone()?;
        if plan.filled == 0 {
            return text("没有可填写的内容", "Nothing to fill");
        }
        Ok(plan)
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        view: &SplitView<'_>,
        active_sheet: u64,
    ) -> LookupEvent {
        self.refresh_tables(view);
        self.refresh_preview(view);
        if self.planning.is_some() || self.pair.loading() {
            ctx.request_repaint_after(POLL);
        }
        let mut open = true;
        let mut event = LookupEvent::None;
        ui_kit::window(ctx, pick("查找录入", "Look Up and Fill"), 600.0)
            .id_salt("lookup_fill")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                event = self.body(ui, view, active_sheet);
            });
        if open { event } else { LookupEvent::Close }
    }

    fn body(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>, active_sheet: u64) -> LookupEvent {
        let request = self.sheet_rows(ui, view);
        if self.no_source() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Empty,
                pick("本工作簿没有别的表", "This workbook has no other sheet"),
                pick("数据源可以从其他文件选。", "Pick the source from another file."),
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
                    "有重名时，可以再加部门等一起匹配",
                    "Add another column, such as department, to tell duplicates apart",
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
        let ready = self.ready(view, active_sheet);
        if let Err(reason) = &ready {
            ui.label(egui::RichText::new(reason).color(crate::theme::palette().text_weak));
        }
        let action = match (&ready, is_en()) {
            (Ok(plan), false) => format!("填写 {} 格", plan.filled),
            (Ok(plan), true) => format!("Fill {} Cells", plan.filled),
            (Err(_), false) => "填写".into(),
            (Err(_), true) => "Fill".into(),
        };
        let (ok, cancel) =
            ui_kit::footer_ok_cancel(ui, &action, ready.is_ok(), pick("取消", "Cancel"));
        if let Some(request) = request {
            LookupEvent::File(request)
        } else if cancel {
            LookupEvent::Close
        } else if ok {
            self.error.clear();
            LookupEvent::Commit
        } else {
            LookupEvent::None
        }
    }

    fn sheet_rows(&mut self, ui: &mut egui::Ui, view: &SplitView<'_>) -> Option<FileRequest> {
        ui_kit::field(ui, pick("录入到", "Fill Into"), |ui| {
            let text = view.sheet(self.pair.ids[TARGET]).map_or("", |(_, s)| s.name.as_str());
            // 与下一行的下拉框等宽，两行的「表头行」才能对齐。
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            ui.allocate_ui_with_layout(egui::vec2(250.0, 26.0), layout, |ui| {
                ui.set_min_width(250.0);
                ui.add(egui::Label::new(text).truncate()).on_hover_text(text);
            });
            self.pair.header_row(ui, TARGET);
        });
        ui_kit::field(ui, pick("数据源表", "Source"), |ui| {
            if self.pair.sheet_combo(ui, view, SOURCE, self.pair.ids[TARGET]) {
                self.error.clear();
            }
            self.pair.header_row(ui, SOURCE);
        });
        let request = self.pair.file_row(ui);
        self.refresh_tables(view);
        request
    }

    fn choice_list(&mut self, ui: &mut egui::Ui) {
        ui_kit::dialog_section_title(ui, pick("要录入的列", "Columns to Fill"));
        let keys = self.pair.keys.clone();
        let (target, source) = (self.pair.columns(TARGET), self.pair.columns(SOURCE));
        // 小屏上先压缩列表，保证底部按钮不用滚动就能看到。
        let extra = keys.len().saturating_sub(1) + 3 * usize::from(!self.error.is_empty());
        let room = ui.ctx().screen_rect().height() - 594.0 - 34.0 * extra as f32;
        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("lookup_columns")
            .max_height(room.clamp(90.0, 210.0))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for choice in &mut self.choices {
                    if keys.iter().any(|k| k.1 == choice.source) {
                        continue;
                    }
                    let Some(column) = source.iter().find(|c| c.col == choice.source) else {
                        continue;
                    };
                    ui.horizontal(|ui| {
                        let caption = column_caption(column);
                        if ui_kit::check_row(ui, &caption, choice.on, true, 230.0).clicked() {
                            choice.on = !choice.on;
                        }
                        if !choice.on {
                            return;
                        }
                        ui.label(pick("填到", "into"));
                        let fresh = pick("新增一列", "A new column");
                        let own = choice
                            .target
                            .filter(|t| keys.iter().all(|k| k.0 != *t))
                            .and_then(|t| target.iter().find(|c| c.col == t));
                        let text = own.map_or_else(|| fresh.to_owned(), column_caption);
                        let salt = ("lookup_into", choice.source);
                        let _ = ui_kit::combo_box_custom(ui, salt, &text, 200.0, |ui, close| {
                            if ui_kit::combo_option_row(ui, fresh, own.is_none(), 188.0).clicked() {
                                choice.target = None;
                                *close = true;
                            }
                            for c in target.iter().filter(|c| keys.iter().all(|k| k.0 != c.col)) {
                                let on = choice.target == Some(c.col);
                                if ui_kit::combo_option_row(ui, &column_caption(c), on, 188.0)
                                    .clicked()
                                {
                                    choice.target = Some(c.col);
                                    *close = true;
                                }
                            }
                        });
                    });
                }
            });
    }

    fn option_rows(&mut self, ui: &mut egui::Ui) {
        ui_kit::field(ui, pick("已有内容", "Existing"), |ui| {
            if let Some(v) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.overwrite),
                &[
                    (false, pick("保留，只填空白格", "Keep, fill blanks only")),
                    (true, pick("覆盖", "Overwrite")),
                ],
            ) {
                self.overwrite = v;
            }
        });
        ui_kit::field(ui, pick("查到多条", "Duplicates"), |ui| {
            let _ = ui_kit::combo_box(
                ui,
                "lookup_duplicates",
                &mut self.duplicates,
                &[
                    (Duplicates::Skip, pick("内容不一致就不填", "Skip if they differ")),
                    (Duplicates::First, pick("取第一条", "Use the first")),
                    (Duplicates::Last, pick("取最后一条", "Use the last")),
                ],
                170.0,
            );
        });
    }

    fn summary(&self, ui: &mut egui::Ui) {
        let slow = self.planning.as_ref().is_some_and(|(_, j)| j.slow());
        if slow {
            ui.spinner();
        }
        match self.preview.as_ref().map(|p| &p.plan) {
            Some(Ok(plan)) => {
                let color = crate::theme::palette().text_weak;
                for line in summary_lines(plan) {
                    ui.add(egui::Label::new(egui::RichText::new(&line).color(color)).truncate())
                        .on_hover_text(&line);
                }
            }
            Some(Err(e)) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("按当前设置无法录入", "Cannot fill with these settings"),
                    e,
                );
            }
            None => {}
        }
    }
}

#[cfg(test)]
impl LookupPanel {
    /// 阻塞到预览完成。
    pub(super) fn settle(&mut self, view: &SplitView<'_>) {
        let start = std::time::Instant::now();
        loop {
            self.refresh_tables(view);
            self.refresh_preview(view);
            if self.planning.is_none() && !self.pair.loading() {
                return;
            }
            assert!(start.elapsed().as_secs() < 60, "预览超时");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    pub(super) fn choose(&mut self, source: u32, target: Option<u32>) {
        let c = self.choices.iter_mut().find(|c| c.source == source).unwrap();
        (c.on, c.target) = (true, target);
    }

    pub(super) fn chosen(&self) -> Vec<(u32, Option<u32>)> {
        self.request()
            .map(|r| r.columns.iter().map(|c| (c.source, c.target)).collect())
            .unwrap_or_default()
    }
}

fn pick_owned(zh: &str, en: &str) -> String {
    if is_en() { en } else { zh }.to_owned()
}

fn summary_lines(plan: &LookupPlan) -> Vec<String> {
    let en = is_en();
    let mut lines = vec![if en {
        format!("{} of {} rows matched, {} cells to fill", plan.matched, plan.rows, plan.filled)
    } else {
        format!("共 {} 行，匹配到 {} 行，将填写 {} 格", plan.rows, plan.matched, plan.filled)
    }];
    if plan.unmatched > 0 {
        let who = listed(&plan.unmatched_samples, plan.unmatched);
        lines.push(if en {
            format!("{} rows not found: {who}", plan.unmatched)
        } else {
            format!("{} 行没找到：{who}", plan.unmatched)
        });
    }
    if plan.conflicts > 0 {
        let who = listed(&plan.conflict_samples, plan.conflicts);
        lines.push(if en {
            format!("{} rows have several different records, left as is: {who}", plan.conflicts)
        } else {
            format!("{} 行查到多条不同的记录，没有填：{who}", plan.conflicts)
        });
    }
    let notes = [
        (plan.replaced, "格原有内容会被覆盖", "existing cells will be overwritten"),
        (plan.kept, "格已有不同的内容，保留原值", "cells keep their different content"),
        (plan.kept_formulas, "格是公式，保留不动", "formula cells stay unchanged"),
        (plan.blank_source, "格在数据源里是空的", "cells are blank in the source"),
        (plan.error_source, "格在数据源里是错误值，没有填", "cells are errors in the source"),
        (plan.hidden, "行被筛选隐藏，没有处理", "rows hidden by the filter were skipped"),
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
pub(super) fn done_message(plan: &LookupPlan, skipped_widths: bool) -> String {
    let left = plan.unmatched + plan.conflicts;
    let mut message = match (left, is_en()) {
        (0, false) => format!("查找录入：已填写 {} 格", plan.filled),
        (n, false) => format!("查找录入：已填写 {} 格，{n} 行没有填，请核对", plan.filled),
        (0, true) => format!("Filled {} cells", plan.filled),
        (n, true) => format!("Filled {} cells; {n} rows were left for you to check", plan.filled),
    };
    if skipped_widths {
        message.push_str(if is_en() {
            ". Column widths were left as is because this shared fill is large"
        } else {
            "。协作中数据较多，新列的列宽没有调整"
        });
    }
    message
}
