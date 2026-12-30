//! 「批量处理文本」弹窗：选好处理方式，后台算出预览，确认后写入选区。
//!
//! 这里只读工作簿快照，写入由宿主通过统一事务提交。

use super::split::{POLL, SplitJob, SplitView};
use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::text_batch::{self, Breaks, Kinds, Part, Spaces, TextOp, TextPlan};

pub(super) type Rect = (u32, u32, u32, u32);

/// 一次最多截取的位数，和单元格能存的长度一致。
const MAX_COUNT: f64 = 32_767.0;

pub(super) enum TextBatchEvent {
    None,
    Close,
    Commit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Add,
    Cut,
    Filter,
    Clean,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    First,
    Last,
    Middle,
}

#[derive(Clone, PartialEq)]
struct PlanKey {
    /// (身份, 内容版本, 样式版本, 隐藏行版本)
    sheet: (u64, u64, u64, u64),
    rects: Vec<Rect>,
    op: TextOp,
    numbers: bool,
}

struct Preview {
    key: PlanKey,
    plan: Result<TextPlan, String>,
}

pub(super) struct TextBatchPanel {
    pub mode: Mode,
    pub prefix: String,
    pub suffix: String,
    /// 保留还是删除选中的部分，「按位置」和「按字符类型」各记各的
    pub keep_part: bool,
    pub keep_kinds: bool,
    pub place: Place,
    pub from: f64,
    pub count: f64,
    pub kinds: Kinds,
    pub breaks: Breaks,
    pub spaces: Spaces,
    /// 数值也按显示的样子处理
    pub numbers: bool,
    preview: Option<Preview>,
    planning: Option<(PlanKey, SplitJob<TextPlan>)>,
    focused: bool,
    pub error: String,
}

impl Default for TextBatchPanel {
    fn default() -> Self {
        Self {
            mode: Mode::Add,
            prefix: String::new(),
            suffix: String::new(),
            keep_part: true,
            keep_kinds: true,
            place: Place::First,
            from: 1.0,
            count: 1.0,
            kinds: Kinds { digits: true, ..Kinds::default() },
            breaks: Breaks::Remove,
            spaces: Spaces::Extra,
            numbers: false,
            preview: None,
            planning: None,
            focused: false,
            error: String::new(),
        }
    }
}

impl TextBatchPanel {
    fn op(&self) -> TextOp {
        let (from, count) = (self.from as u32, self.count as u32);
        match self.mode {
            Mode::Add => TextOp::Add { prefix: self.prefix.clone(), suffix: self.suffix.clone() },
            Mode::Cut => TextOp::Cut {
                part: match self.place {
                    Place::First => Part::First(count),
                    Place::Last => Part::Last(count),
                    Place::Middle => Part::Middle { from, count },
                },
                keep: self.keep_part,
            },
            Mode::Filter => TextOp::Filter { kinds: self.kinds, keep: self.keep_kinds },
            Mode::Clean => TextOp::Clean { breaks: self.breaks, spaces: self.spaces },
        }
    }

    fn plan_key(&self, view: &SplitView<'_>, sheet: usize, rects: &[Rect]) -> Option<PlanKey> {
        let sh = view.book.sheets.get(sheet)?;
        Some(PlanKey {
            sheet: (
                sh.identity,
                sh.cell_revision(),
                sh.display_style_revision(),
                sh.hidden_rows.revision(),
            ),
            rects: rects.to_vec(),
            op: self.op(),
            numbers: self.mode != Mode::Clean && self.numbers,
        })
    }

    /// 选项、选区或数据变了就在后台重算。同一时间只留一个线程，旧的先取消。
    fn refresh_preview(&mut self, view: &SplitView<'_>, sheet: usize, rects: &[Rect]) {
        let wanted = self.plan_key(view, sheet, rects).filter(|k| !k.op.is_blank());
        if let Some((key, plan)) = SplitJob::take_preview(&mut self.planning, wanted.as_ref()) {
            self.preview = Some(Preview { key, plan });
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
        // 工作簿内容按页共享，快照不复制单元格。
        let book = view.book.clone();
        let (op, rects, numbers) = (key.op.clone(), key.rects.clone(), key.numbers);
        let job = SplitJob::spawn(move |ctl| {
            text_batch::plan(
                &book.sheets[sheet],
                &book.styles,
                book.date_system,
                &rects,
                &op,
                numbers,
                &|| ctl.is_cancelled(),
            )
        });
        self.planning = Some((key, job));
    }

    /// 可以提交的结果，或者现在不能提交的原因。
    pub(super) fn ready(
        &self,
        view: &SplitView<'_>,
        sheet: usize,
        rects: &[Rect],
    ) -> Result<&TextPlan, String> {
        let text = |zh: &str, en: &str| Err(pick(zh, en).to_owned());
        let Some(key) = self.plan_key(view, sheet, rects) else {
            return text("工作表已被删除", "The sheet was deleted");
        };
        if key.op.is_blank() {
            return match self.mode {
                Mode::Add => text("请输入要添加的文字", "Enter the text to add"),
                Mode::Cut => text("请填写位数", "Enter the number of characters"),
                Mode::Filter => text("请勾选字符类型", "Select at least one character type"),
                Mode::Clean => text("请选择要清理的内容", "Choose what to clean up"),
            };
        }
        let Some(preview) = self.preview.as_ref().filter(|p| p.key == key) else {
            return text("正在计算…", "Working…");
        };
        let plan = preview.plan.as_ref().map_err(Clone::clone)?;
        if plan.writes.is_empty() {
            return text("选区里没有需要更改的单元格", "Nothing to change in the selection");
        }
        Ok(plan)
    }

    /// 取走要写入的结果。没有写成时预览会自动重算。
    pub(super) fn take_plan(&mut self) -> Option<TextPlan> {
        self.preview.take()?.plan.ok()
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        view: &SplitView<'_>,
        sheet: usize,
        rects: &[Rect],
    ) -> TextBatchEvent {
        self.refresh_preview(view, sheet, rects);
        if self.planning.is_some() {
            ctx.request_repaint_after(POLL);
        }
        let mut open = true;
        let mut event = TextBatchEvent::None;
        ui_kit::window(ctx, pick("批量处理文本", "Batch Edit Text"), 520.0)
            .id_salt("text_batch")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                event = self.body(ui, view, sheet, rects);
            });
        if open { event } else { TextBatchEvent::Close }
    }

    fn body(
        &mut self,
        ui: &mut egui::Ui,
        view: &SplitView<'_>,
        sheet: usize,
        rects: &[Rect],
    ) -> TextBatchEvent {
        let before = (self.op(), self.numbers);
        ui_kit::field(ui, pick("处理范围", "Range"), |ui| {
            ui.add(egui::Label::new(range_text(rects)).truncate());
        });
        ui_kit::field(ui, pick("处理方式", "Action"), |ui| {
            if let Some(mode) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.mode),
                &[
                    (Mode::Add, pick("添加文字", "Add Text")),
                    (Mode::Cut, pick("按位置截取", "By Position")),
                    (Mode::Filter, pick("按字符类型", "By Character")),
                    (Mode::Clean, pick("清理空白", "Clean Up")),
                ],
            ) {
                self.mode = mode;
            }
        });
        match self.mode {
            Mode::Add => self.add_rows(ui),
            Mode::Cut => self.cut_rows(ui),
            Mode::Filter => self.filter_rows(ui),
            Mode::Clean => self.clean_rows(ui),
        }
        if self.mode != Mode::Clean {
            ui_kit::field(ui, "", |ui| {
                let label = pick("数值也一起处理", "Include numbers");
                ui_kit::checkbox(ui, &mut self.numbers, label).on_hover_text(pick(
                    "按显示的样子处理，结果变成文本，不能再直接求和。日期不处理",
                    "Numbers are edited as displayed and become text, so they no longer sum. Dates are skipped",
                ));
            });
        }
        if (self.op(), self.numbers) != before {
            self.error.clear();
        }
        self.summary(ui);
        if !self.error.is_empty() {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                pick("没有写入", "Nothing was written"),
                &self.error,
            );
        }
        let ready = self.ready(view, sheet, rects);
        let failed = self.preview.as_ref().is_some_and(|p| p.plan.is_err());
        if let Err(reason) = &ready
            && !failed
        {
            ui.label(egui::RichText::new(reason).color(crate::theme::palette().text_weak));
        }
        let action = match (&ready, is_en()) {
            (Ok(plan), false) => format!("处理 {} 格", plan.writes.len()),
            (Ok(plan), true) => format!("Change {} Cells", plan.writes.len()),
            (Err(_), false) => "处理".into(),
            (Err(_), true) => "Change".into(),
        };
        let (ok, cancel) =
            ui_kit::footer_ok_cancel(ui, &action, ready.is_ok(), pick("取消", "Cancel"));
        if cancel {
            TextBatchEvent::Close
        } else if ok {
            self.error.clear();
            TextBatchEvent::Commit
        } else {
            TextBatchEvent::None
        }
    }

    fn add_rows(&mut self, ui: &mut egui::Ui) {
        let hint = pick("例如 PZ", "e.g. INV-");
        ui_kit::field(ui, pick("开头加", "Before"), |ui| {
            let r = ui_kit::text_input(ui, &mut self.prefix, hint);
            if !std::mem::replace(&mut self.focused, true) {
                r.request_focus();
            }
        });
        ui_kit::field(ui, pick("结尾加", "After"), |ui| {
            ui_kit::text_input(ui, &mut self.suffix, pick("可以留空", "Optional"));
        });
    }

    fn cut_rows(&mut self, ui: &mut egui::Ui) {
        ui_kit::field(ui, pick("操作", "Do"), |ui| keep_pills(ui, &mut self.keep_part));
        ui_kit::field(ui, pick("位置", "Position"), |ui| {
            let _ = ui_kit::combo_box(
                ui,
                "text_batch_place",
                &mut self.place,
                &[
                    (Place::First, pick("开头", "First")),
                    (Place::Last, pick("结尾", "Last")),
                    (Place::Middle, pick("中间", "Middle")),
                ],
                92.0,
            );
            if self.place == Place::Middle {
                ui.label(pick("从第", "from"));
                ui_kit::spin(ui, &mut self.from, 1.0, MAX_COUNT, 1.0, 72.0);
                ui.label(pick("位起，共", "take"));
            }
            ui_kit::spin(ui, &mut self.count, 1.0, MAX_COUNT, 1.0, 72.0);
            ui.label(pick("位", "characters"));
        });
    }

    fn filter_rows(&mut self, ui: &mut egui::Ui) {
        ui_kit::field(ui, pick("操作", "Do"), |ui| keep_pills(ui, &mut self.keep_kinds));
        ui_kit::field(ui, pick("字符", "Characters"), |ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            let k = &mut self.kinds;
            ui_kit::checkbox(ui, &mut k.digits, pick("数字", "Digits")).on_hover_text(pick(
                "数字中间的小数点和最前面的负号跟着数字走",
                "A decimal point inside a number and a leading minus sign go with the digits",
            ));
            ui_kit::checkbox(ui, &mut k.han, pick("汉字", "Chinese"));
            ui_kit::checkbox(ui, &mut k.letters, pick("字母", "Letters"));
            ui_kit::checkbox(ui, &mut k.symbols, pick("标点符号", "Symbols"));
            ui_kit::checkbox(ui, &mut k.spaces, pick("空格换行", "Spaces"));
        });
    }

    fn clean_rows(&mut self, ui: &mut egui::Ui) {
        ui_kit::field(ui, pick("换行", "Line Breaks"), |ui| {
            if let Some(v) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.breaks),
                &[
                    (Breaks::Remove, pick("删除", "Remove")),
                    (Breaks::Space, pick("换成空格", "Replace with space")),
                    (Breaks::Keep, pick("保留", "Keep")),
                ],
            ) {
                self.breaks = v;
            }
        });
        ui_kit::field(ui, pick("空格", "Spaces"), |ui| {
            if let Some(v) = ui_kit::dialog_segmented_pills(
                ui,
                Some(self.spaces),
                &[
                    (Spaces::Extra, pick("只删多余的", "Remove extra")),
                    (Spaces::All, pick("全部删除", "Remove all")),
                    (Spaces::Keep, pick("保留", "Keep")),
                ],
            ) {
                self.spaces = v;
            }
        });
        if self.spaces != Spaces::Keep {
            ui_kit::field(ui, "", |ui| {
                let text = if self.spaces == Spaces::Extra {
                    pick(
                        "去掉首尾空格，中间连续的只留一个，看不见的字符一并删除",
                        "Trims both ends, collapses repeats and removes invisible characters",
                    )
                } else {
                    pick("看不见的字符一并删除", "Also removes invisible characters")
                };
                ui.label(
                    egui::RichText::new(text)
                        .size(ui_kit::T_SMALL)
                        .color(crate::theme::palette().text_weak),
                );
            });
        }
    }

    fn summary(&self, ui: &mut egui::Ui) {
        if self.planning.as_ref().is_some_and(|(_, j)| j.slow()) {
            ui.spinner();
        }
        let pal = crate::theme::palette();
        match self.preview.as_ref().map(|p| &p.plan) {
            Some(Ok(plan)) => {
                if !plan.samples.is_empty() {
                    let dots = self.mode == Mode::Clean;
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui_kit::dialog_section_title(ui, pick("预览", "Preview"));
                        sample_rows(ui, plan, dots);
                    });
                }
                for line in summary_lines(plan) {
                    ui.add(egui::Label::new(egui::RichText::new(line).color(pal.text_weak)).wrap());
                }
            }
            Some(Err(e)) => {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    pick("按当前设置无法处理", "Cannot apply these settings"),
                    e,
                );
            }
            None => {}
        }
    }
}

fn keep_pills(ui: &mut egui::Ui, keep: &mut bool) {
    let items = [(true, pick("只保留", "Keep only")), (false, pick("删除", "Remove"))];
    if let Some(v) = ui_kit::dialog_segmented_pills(ui, Some(*keep), &items) {
        *keep = v;
    }
}

fn range_text(rects: &[Rect]) -> String {
    match rects {
        &[(r, c, rr, cc)] if (r, c) == (rr, cc) => sheetcore::model::cell_name(r, c),
        &[(r, c, rr, cc)] => crate::range_label((r, c), (rr, cc)),
        _ if is_en() => format!("{} selections", rects.len()),
        _ => format!("{} 个选区", rects.len()),
    }
}

/// 换行和空格画成看得见的记号，否则清理前后看着一样。
fn visible(text: &str, dots: bool) -> String {
    text.chars()
        .filter(|&c| c != '\r')
        .map(|c| match c {
            '\n' => '↵',
            c if dots && c.is_whitespace() => '·',
            c => c,
        })
        .collect()
}

fn sample_rows(ui: &mut egui::Ui, plan: &TextPlan, dots: bool) {
    let weak = crate::theme::palette().text_weak;
    ui.spacing_mut().item_spacing.y = 4.0;
    let width = (ui.available_width() - 52.0 - 24.0 - 4.0 * ui.spacing().item_spacing.x) / 2.0;
    for s in &plan.samples {
        ui.horizontal(|ui| {
            let cell = |ui: &mut egui::Ui, width: f32, text: egui::RichText, tip: &str| {
                let layout = egui::Layout::left_to_right(egui::Align::Center);
                ui.allocate_ui_with_layout(egui::vec2(width, 20.0), layout, |ui| {
                    ui.set_min_width(width);
                    let label = ui.add(egui::Label::new(text).truncate());
                    if !tip.is_empty() {
                        label.on_hover_text(tip);
                    }
                });
            };
            let name = sheetcore::model::cell_name(s.row, s.col);
            cell(ui, 52.0, egui::RichText::new(name).color(weak), "");
            cell(ui, width, egui::RichText::new(visible(&s.before, dots)), &s.before);
            cell(ui, 24.0, egui::RichText::new("→").color(weak), "");
            if s.after.is_empty() {
                let blank = pick("（空）", "(blank)");
                cell(ui, width, egui::RichText::new(blank).color(weak), "");
            } else {
                cell(ui, width, egui::RichText::new(visible(&s.after, dots)), &s.after);
            }
        });
    }
}

fn summary_lines(plan: &TextPlan) -> Vec<String> {
    let en = is_en();
    let join = |notes: &[(usize, &str, &str)]| {
        let notes: Vec<_> = notes
            .iter()
            .filter(|(n, ..)| *n > 0)
            .map(|(n, zh, english)| format!("{n} {}", if en { english } else { zh }))
            .collect();
        (!notes.is_empty()).then(|| notes.join(pick("，", ", ")))
    };
    let mut lines = Vec::new();
    lines.extend(join(&[
        (plan.emptied, "格处理后变成空白", "cells become blank"),
        (plan.converted, "格数值变成文本", "numbers become text"),
    ]));
    if let Some(left) = join(&[
        (plan.formulas, "格公式", "formulas"),
        (plan.numbers, "格数值", "numbers"),
        (plan.others, "格日期或其他类型", "dates and other types"),
        (plan.rich, "格部分文字带单独格式", "cells with mixed text formatting"),
        (plan.hidden, "格被筛选隐藏", "cells hidden by the filter"),
    ]) {
        lines.push(if en { format!("Skipped: {left}") } else { format!("不处理：{left}") });
    }
    lines
}

/// 状态栏上的完成提示。
pub(super) fn done_message(plan: &TextPlan) -> String {
    let left = plan.formulas + plan.numbers + plan.others + plan.rich + plan.hidden;
    let n = plan.writes.len();
    match (left, is_en()) {
        (0, false) => format!("批量处理文本：已处理 {n} 格"),
        (left, false) => format!("批量处理文本：已处理 {n} 格，另有 {left} 格没有处理"),
        (0, true) => format!("Changed {n} cells"),
        (left, true) => format!("Changed {n} cells; {left} were skipped"),
    }
}

#[cfg(test)]
impl TextBatchPanel {
    /// 阻塞到预览完成。
    pub(super) fn settle(&mut self, view: &SplitView<'_>, sheet: usize, rects: &[Rect]) {
        let start = std::time::Instant::now();
        loop {
            self.refresh_preview(view, sheet, rects);
            if self.planning.is_none() {
                return;
            }
            assert!(start.elapsed().as_secs() < 60, "预览超时");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

#[cfg(test)]
#[test]
fn preview_aba_retries_cancelled_text_and_commits_once() {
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
    let mut a = mk();
    for r in 0..5000 {
        a.wb.sheet_mut(0).set(
            r,
            0,
            Cell {
                value: Value::Text("T".into()),
                formula: None,
            },
        );
    }
    a.sel = (0, 0);
    a.sel_end = (4999, 0);
    let rects = a.sel_rects();
    let v = a.split_view();
    let mut p = TextBatchPanel::default();
    p.prefix = "A".into();
    let key = p.plan_key(&v, 0, &rects).unwrap();
    let request = key.clone();
    let book = a.wb.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let job = SplitJob::spawn(move |ctl| {
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        text_batch::plan(
            &book.sheets[0],
            &book.styles,
            book.date_system,
            &request.rects,
            &request.op,
            request.numbers,
            &|| ctl.is_cancelled(),
        )
    });
    p.planning = Some((key, job));
    p.prefix = "B".into();
    p.refresh_preview(&v, 0, &rects);
    p.prefix = "A".into();
    p.refresh_preview(&v, 0, &rects);
    tx.send(()).unwrap();
    p.settle(&v, 0, &rects);
    for _ in 0..10 {
        p.refresh_preview(&v, 0, &rects);
    }

    assert!(p.planning.is_none());
    assert!(p.ready(&v, 0, &rects).is_ok());
    let before = a.undo.depth();
    a.commit_text_batch(a.doc_uid, &mut p).unwrap();
    assert_eq!(a.undo.depth(), (before.0 + 1, 0));
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("AT"));
    assert_eq!(a.wb.sheet(0).value(4999, 0), Value::text("AT"));
    a.do_undo(false);
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("T"));
    a.do_undo(true);
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("AT"));
    let path = env.path("prefix.xlsx");
    sheetcore::xlsx::save(&path, &a.wb).unwrap();
    assert_eq!(
        sheetcore::xlsx::load(&path)
            .unwrap()
            .sheet(0)
            .value(4999, 0),
        Value::text("AT")
    );
    let mut again = mk();
    again.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::text("T"),
            formula: None,
        },
    );
    let mut panel = TextBatchPanel::default();
    for prefix in ["A", "B", "A"] {
        panel.prefix = prefix.into();
        let view = again.split_view();
        let selection = again.sel_rects();
        panel.settle(&view, 0, &selection);
        assert!(panel.ready(&view, 0, &selection).is_ok());
    }
}

#[cfg(test)]
mod m5p2a_r;
