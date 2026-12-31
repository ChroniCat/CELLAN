//! Multi-column requests plan against a single immutable snapshot. A column
//! may never learn from another column that is about to be filled.
use super::*;
use sheetcore::{cell_name, model::col_label};

pub(crate) type Plans = Vec<FlashFillPlan>;
pub(crate) type Range = ((u32, u32), (u32, u32));

impl Request {
    pub fn part(&self, index: usize) -> &Request {
        if self.parts.is_empty() {
            self
        } else {
            &self.parts[index]
        }
    }

    fn part_mut(&mut self, index: usize) -> &mut Request {
        if self.parts.is_empty() {
            self
        } else {
            &mut self.parts[index]
        }
    }

    fn detect_targets(
        &mut self,
        sheet: &Sheet,
        progress: Option<&dyn Fn(u32, u32) -> bool>,
    ) -> Result<(), String> {
        let (top, left, bottom, right) = self.rect;
        if self.origin != Origin::Auto
            || left == right
            || !self.parts.is_empty()
            || self.examples.is_some()
            || self.excluded.is_some()
            || self.allowed.is_some()
        {
            return Ok(());
        }
        let Some((_, _, last, _)) = sheet.used_bounds() else {
            return Ok(());
        };
        let bottom = bottom.min(last);
        if top > bottom {
            return Ok(());
        }
        // Require two or more adjacent columns with aligned examples and
        // unfilled visible rows. A full source column is never a destination.
        let visible = |r| !sheet.hidden_rows.contains(&r) && !sheet.hidden_rows_user.contains(&r);
        let mut visible_rows = 0;
        for row in top..=bottom {
            if (row - top) % 1024 == 0 && progress.is_some_and(|p| !p(0, 1)) {
                return Err("已取消智能填充".into());
            }
            if visible(row) {
                visible_rows += 1;
            }
        }
        if visible_rows == 0 {
            return Ok(());
        }
        #[derive(Default, Clone)]
        struct Evidence {
            used: usize,
            first: Option<u32>,
            last: Option<u32>,
            literals: usize,
        }
        let mut counts = vec![Evidence::default(); (right - left + 1) as usize];
        for (i, (k, _)) in sheet
            .iter_rect_views((top, left, bottom, right))
            .enumerate()
        {
            if i % 1024 == 0 && progress.is_some_and(|p| !p(0, 1)) {
                return Err("已取消智能填充".into());
            }
            if !visible(k.row) {
                continue;
            }
            let input = sheet.input_state(k.row, k.col);
            if input.is_empty() {
                continue;
            }
            let n = &mut counts[(k.col - left) as usize];
            n.used += 1;
            if input.is_literal()
                && !sheet.rich.contains_key(&(k.row, k.col))
                && !sheet.has_source_character_data(k.row, k.col)
            {
                n.first.get_or_insert(k.row);
                n.last = Some(k.row);
                n.literals += 1;
            }
        }
        // A source may have holes, e.g. a blank separator in a selected block.
        // Only try grouping the sparsest columns with aligned examples.
        let fewest = counts
            .iter()
            .filter(|n| n.used < visible_rows && n.literals != 0)
            .map(|n| n.literals)
            .min()
            .unwrap_or(1);
        let mut cols = vec![];
        let mut pattern = None;
        for (offset, n) in counts.iter().enumerate() {
            let c = left + offset as u32;
            if n.used >= visible_rows || n.literals > fewest {
                continue;
            }
            let evidence = match (n.first, n.last) {
                (Some(a), Some(b)) => (a, b, n.literals),
                _ if top > 0
                    && visible(top - 1)
                    && sheet.input_state(top - 1, c).is_literal()
                    && !sheet.rich.contains_key(&(top - 1, c))
                    && !sheet.has_source_character_data(top - 1, c) =>
                {
                    (top - 1, top - 1, 1)
                }
                _ => continue,
            };
            if pattern.is_some_and(|p| p != evidence)
                || cols.last().is_some_and(|&prev| prev + 1 != c)
            {
                return Ok(());
            }
            pattern = Some(evidence);
            cols.push(c);
        }
        if cols.len() < 2 {
            return Ok(());
        }
        // Equal endpoints and counts alone do not prove that intermediate
        // examples line up. Check the real row positions before grouping.
        if let Some((start, end, count)) = pattern
            && count > 2
        {
            for (i, (k, _)) in sheet
                .iter_rect_views((start, cols[0], end, cols[0]))
                .enumerate()
            {
                if i % 1024 == 0 && progress.is_some_and(|p| !p(0, 1)) {
                    return Err("已取消智能填充".into());
                }
                let literal = |c| {
                    sheet.input_state(k.row, c).is_literal()
                        && !sheet.rich.contains_key(&(k.row, c))
                        && !sheet.has_source_character_data(k.row, c)
                };
                if visible(k.row) && literal(cols[0]) && !cols.iter().copied().all(literal) {
                    return Err("多列示例未对齐，请将示例放在相同的行或单独填充一列".into());
                }
            }
        }
        let excluded = Arc::new(cols.iter().copied().collect::<HashSet<_>>());
        // If the user included source data, keep inference inside that box.
        // A target-only selection may consult populated columns on either side.
        let source_selected = counts
            .iter()
            .enumerate()
            .any(|(i, n)| n.used > 0 && !excluded.contains(&(left + i as u32)));
        self.parts = cols
            .into_iter()
            .map(|c| Request {
                rect: if source_selected {
                    (top, left, bottom, right)
                } else {
                    (top, c, bottom, c)
                },
                anchor: (top, c),
                excluded: Some(excluded.clone()),
                ..Default::default()
            })
            .collect();
        Ok(())
    }

    pub fn plan_many(
        &mut self,
        wb: &Workbook,
        si: usize,
        progress: Option<&dyn Fn(u32, u32) -> bool>,
    ) -> Result<Plans, String> {
        self.detect_targets(wb.sheet(si), progress)?;
        if self.parts.is_empty() {
            return self.plan(wb, si, progress).map(|p| vec![p]);
        }
        let mut out = Vec::with_capacity(self.parts.len());
        for part in &mut self.parts {
            part.include_source_totals = self.include_source_totals;
        }
        for (i, part) in self.parts.iter().enumerate() {
            let report = |done: u32, total: u32| {
                let unit = 100_000u64;
                let scaled = (unit * i as u64 + unit * done as u64 / total.max(1) as u64)
                    / self.parts.len() as u64;
                progress.is_none_or(|p| p(scaled as u32, unit as u32))
            };
            if !report(0, 1) {
                return Err("已取消智能填充".into());
            }
            let plan = part.plan(wb, si, Some(&report)).map_err(|e| {
                format!(
                    "{} 列无法完成智能填充，整批未写入。{e}",
                    col_label(part.anchor.1)
                )
            })?;
            if plan.dst_col != part.anchor.1
                || plan
                    .source_cols
                    .iter()
                    .any(|c| part.excluded.as_ref().is_some_and(|set| set.contains(c)))
            {
                return Err("目标列之间不能互相引用，请只选择需要填充的列".into());
            }
            out.push(plan);
        }
        Ok(out)
    }
}

pub fn describe(plans: &[FlashFillPlan], refined: bool) -> String {
    if let [p] = plans {
        return summary(p, refined);
    }
    let written: usize = plans.iter().map(|p| p.writes.len()).sum();
    let missed: usize = plans.iter().map(|p| p.unmatched).sum();
    let mut s = format!("{} 列，共填充 {written} 格", plans.len());
    if missed != 0 {
        s.push_str(&format!("，{missed} 格未匹配"));
    }
    let preserved: usize = plans
        .iter()
        .map(|p| p.skipped_hidden + p.skipped_protected + p.skipped_summary)
        .sum();
    if preserved != 0 {
        s.push_str(&format!("，跳过 {preserved} 格"));
    }
    s
}

pub fn ranges(mut points: Vec<(u32, u32)>) -> Vec<Range> {
    points.sort_unstable_by_key(|&(r, c)| (c, r));
    points.dedup();
    let mut ranges: Vec<Range> = Vec::new();
    for (r, c) in points {
        if let Some((_, (end, col))) = ranges.last_mut()
            && *col == c
            && *end + 1 == r
        {
            *end = r;
        } else {
            ranges.push(((r, c), (r, c)));
        }
    }
    ranges
}

#[derive(Default, PartialEq, Eq)]
pub(crate) struct Notices {
    pub cells: Vec<(u32, u32)>,
    pub warnings: usize,
    pub first_message: String,
}

pub(super) enum Step {
    Choose(Vec<(usize, usize)>),
    Validate,
    Warning(Notices),
    Apply(Option<Notices>, u8),
}

pub(crate) struct Pending {
    pub target: SheetEditTarget,
    pub stamp: Stamp,
    pub req: Request,
    pub plans: Plans,
    pub(super) step: Step,
    pub dv: Vec<sheetcore::dv::DataValidation>,
}

pub(crate) enum Decision {
    Wait,
    Cancel,
    Inspect,
    Accept,
    Replan,
    Validate,
    Apply,
}

impl Pending {
    pub fn new(
        target: SheetEditTarget,
        stamp: Stamp,
        req: Request,
        plans: Plans,
        dv: Vec<sheetcore::dv::DataValidation>,
    ) -> Self {
        let choices: Vec<_> = plans
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                (p.needs_confirmation
                    && p.candidates.len() > 1
                    && req.part(i).alternative.is_none())
                .then_some((i, p.candidate_index))
            })
            .collect();
        let step = if choices.is_empty() {
            Step::Validate
        } else {
            Step::Choose(choices)
        };
        Self {
            target,
            stamp,
            req,
            plans,
            step,
            dv,
        }
    }

    pub fn ask(&self) -> bool {
        matches!(self.step, Step::Choose(_) | Step::Warning(_))
    }

    pub fn present(&mut self, ctx: &egui::Context) -> Decision {
        let tr = crate::i18n::pick;
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            return Decision::Cancel;
        }
        if let Step::Validate | Step::Apply(..) = &self.step {
            let validating = matches!(self.step, Step::Validate);
            let mut cancel = false;
            egui::Area::new("flash_commit_progress".into())
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_BOTTOM, [0., -42.])
                .show(ctx, |ui| {
                    crate::ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(if validating {
                                tr(
                                    "正在检查填充结果和数据验证",
                                    "Checking results and validation",
                                )
                            } else {
                                tr("即将应用填充结果", "Ready to apply Flash Fill")
                            });
                            cancel = crate::ui_kit::compact_button(ui, tr("取消", "Cancel")).clicked();
                        });
                    });
                });
            if cancel {
                return Decision::Cancel;
            }
            if ctx.input(|i| i.pointer.primary_down()) {
                return Decision::Wait;
            }
            if let Step::Apply(_, frames) = &mut self.step {
                // Leave the sizing and hit-test frames available to Cancel.
                // Never cross the commit boundary during a pointer press.
                if *frames > 0 {
                    *frames = frames.saturating_sub(1);
                    ctx.request_repaint();
                    return Decision::Wait;
                }
                return Decision::Apply;
            }
            return Decision::Validate;
        }
        let mut open = true;
        let mut choice = Decision::Wait;
        let mut ok = false;
        let title = if matches!(self.step, Step::Warning(_)) {
            tr("智能填充 · 数据验证", "Flash Fill · Data Validation")
        } else {
            tr("智能填充 · 选择规律", "Flash Fill · Choose a pattern")
        };
        crate::ui_kit::window(ctx, title, 480.)
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let primary = match &mut self.step {
                    Step::Choose(choices) => {
                        ui.label(tr(
                            "有多种规律符合示例。请先核对下方结果，或取消后再补充一个示例。",
                            "Several patterns match. Check the results or cancel and enter another example.",
                        ));
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, true])
                            .max_height(crate::ui_kit::body_height_above_footer(ui).clamp(80.0, 278.0))
                            .show(ui, |ui| {
                                for (i, selected) in choices.iter_mut() {
                                    let p = &self.plans[*i];
                                    ui.strong(format!("{} 列", col_label(p.dst_col)));
                                    for (idx, label) in p.candidates.iter().enumerate() {
                                        ui.radio_value(selected, idx, label);
                                        if let Some(samples) = p.previews.get(idx) {
                                            ui.indent((*i, idx), |ui| {
                                                ui.weak(samples.join("   ·   "));
                                            });
                                        }
                                    }
                                }
                            });
                        tr("按所选规律填充", "Use selected pattern")
                    }
                    Step::Warning(notices) => {
                        let total: usize = self.plans.iter().map(|p| p.writes.len()).sum();
                        let warnings = notices.warnings;
                        let info = notices.cells.len() - warnings;
                        ui.label(format!("预计填充 {total} 格，收到 {warnings} 个警告、{info} 条信息。"));
                        let addresses = notices.cells.iter().take(5)
                            .map(|&(r,c)| cell_name(r,c)).collect::<Vec<_>>();
                        ui.strong(addresses.join("、"));
                        ui.label(&notices.first_message);
                        if crate::ui_kit::compact_button(ui, tr("查看问题单元格", "Select flagged cells")).clicked() {
                            choice = Decision::Inspect;
                        }
                        tr("继续填充", "Continue")
                    }
                    _ => unreachable!(),
                };
                let (yes, no) = crate::ui_kit::footer_ok_cancel(ui, primary, true, tr("取消", "Cancel"));
                ok = yes;
                if no {
                    choice = Decision::Cancel;
                }
            });
        if !open {
            return Decision::Cancel;
        }
        if !ok {
            return choice;
        }
        if let Step::Choose(choices) = &self.step {
            let mut replan = false;
            for &(i, idx) in choices {
                let p = &self.plans[i];
                let part = self.req.part_mut(i);
                part.alternative = Some(p.candidates[idx].clone());
                part.candidate = idx;
                replan |= idx != p.candidate_index;
            }
            if replan {
                return Decision::Replan;
            }
            self.step = Step::Validate;
            return Decision::Validate;
        }
        Decision::Accept
    }
    pub fn warning(&mut self, notes: Notices) {
        self.step = Step::Warning(notes);
    }
    pub fn take_warning(&mut self) -> Option<Notices> {
        match std::mem::replace(&mut self.step, Step::Validate) {
            Step::Warning(notes) => Some(notes),
            Step::Apply(notes, _) => notes,
            _ => None,
        }
    }
    pub fn apply_later(&mut self, accepted: Option<Notices>) {
        self.step = Step::Apply(accepted, 2);
    }
}
