//! Ctrl+E planning, result ownership and background work. No live workbook mutations.
use crate::selection_index::{CellRect, SelectionIndexKey, merge_intervals};
use crate::sheet_edit_target::SheetEditTarget;
use eframe::egui;
use sheetcore::flashfill::{self, FlashFillOptions, FlashFillPlan};
use sheetcore::{Cell, InputOrigin, Sheet, Workbook};
use std::collections::HashSet;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

mod batch;
pub(super) use batch::{Decision, Notices, Pending, Plans, describe, ranges};

pub(super) const ASYNC_ROWS: u32 = 10_000;

#[derive(Clone, PartialEq)]
pub(super) struct Stamp {
    pub include_source_totals: bool,
    generation: u64,
    cells: sheetcore::store::CellVersion,
    display: u64,
    merges: u64,
    hidden: (u64, u64),
    selection: SelectionIndexKey,
    anchor: (u32, u32),
}

impl Stamp {
    fn same_sheet_data(&self, sh: &Sheet) -> bool {
        self.cells == *sh.cell_version()
            && self.display == sh.display_style_revision()
            && self.merges == sh.merges_revision()
            && self.hidden == (sh.hidden_rows.revision(), sh.hidden_rows_user.revision())
    }

    pub fn new(
        sheet: &Sheet,
        generation: u64,
        selection: SelectionIndexKey,
        anchor: (u32, u32),
        include_source_totals: bool,
    ) -> Self {
        Self {
            include_source_totals,
            generation,
            cells: sheet.cell_version().clone(),
            display: sheet.display_style_revision(),
            merges: sheet.merges_revision(),
            hidden: (
                sheet.hidden_rows.revision(),
                sheet.hidden_rows_user.revision(),
            ),
            selection,
            anchor,
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
pub(super) enum Origin {
    #[default]
    Auto,
    Manual {
        source: u32,
        dest: u32,
        aux: Option<u32>,
    },
    Drag,
}

#[derive(Default)]
pub(super) struct Request {
    pub rect: CellRect,
    pub anchor: (u32, u32),
    pub origin: Origin,
    pub examples: Option<Vec<u32>>,
    pub allowed: Option<Arc<HashSet<u32>>>,
    pub overwrite: Option<Arc<HashSet<u32>>>,
    pub include_source_totals: bool,
    pub candidate: usize,
    pub alternative: Option<String>,
    pub dialog_fallback: bool,
    pub excluded: Option<Arc<HashSet<u32>>>,
    pub parts: Vec<Request>,
    pub retry_only: bool,
    pub expected_rule: Option<(flashfill::Rule, Vec<u32>)>,
}

impl Request {
    fn plain_auto(&self) -> bool {
        self.origin == Origin::Auto
            && self.rect.1 == self.anchor.1
            && self.rect.3 == self.anchor.1
            && self.examples.is_none()
            && self.overwrite.is_none()
            && self.allowed.is_none()
            && self.excluded.is_none()
            && self.candidate == 0
            && self.alternative.is_none()
            && self.parts.is_empty()
            && !self.retry_only
            && self.expected_rule.is_none()
    }

    pub fn combine(mut requests: Vec<Self>) -> Self {
        if requests.len() == 1 {
            return requests.pop().unwrap();
        }
        let mut rect = requests[0].rect;
        for req in &requests {
            rect.0 = rect.0.min(req.rect.0);
            rect.1 = rect.1.min(req.rect.1);
            rect.2 = rect.2.max(req.rect.2);
            rect.3 = rect.3.max(req.rect.3);
        }
        Self {
            anchor: requests[0].anchor,
            rect,
            parts: requests,
            ..Default::default()
        }
    }

    pub fn selected(rects: &[CellRect], anchor: (u32, u32), last: u32) -> Result<Self, String> {
        let mut rect = *rects.last().ok_or("请先选择目标区域")?;
        let mut allowed = None;
        if rects.len() > 1 {
            if rects
                .iter()
                .any(|&(_, c, _, d)| c != anchor.1 || d != anchor.1)
            {
                return Err("多选区域请限定在同一个目标列，或框选连续的源列和目标列".into());
            }
            let intervals = merge_intervals(
                rects
                    .iter()
                    .map(|&(a, _, b, _)| (a, b.min(last)))
                    .filter(|(a, b)| a <= b)
                    .collect(),
            );
            rect.0 = intervals.first().ok_or("选区内没有数据")?.0;
            rect.2 = intervals.last().unwrap().1;
            if intervals.len() > 1 || rect.0 == rect.2 {
                allowed = Some(Arc::new(
                    intervals.into_iter().flat_map(|(a, b)| a..=b).collect(),
                ));
            }
        }
        Ok(Self {
            rect,
            anchor,
            allowed,
            ..Self::default()
        })
    }

    pub fn large(&self, sheet: &Sheet) -> bool {
        let (lo, _, hi, _) = self.rect;
        let last = sheet.used_bounds().map_or(0, |b| b.2);
        let rows = if lo == hi && self.origin == Origin::Auto {
            last + 1
        } else {
            hi.min(last).saturating_sub(lo) + 1
        };
        let width = self.rect.3.saturating_sub(self.rect.1) + 1;
        rows.saturating_mul(width.max(self.parts.len() as u32)) >= ASYNC_ROWS
    }

    pub fn plan(
        &self,
        wb: &Workbook,
        si: usize,
        progress: Option<&dyn Fn(u32, u32) -> bool>,
    ) -> Result<FlashFillPlan, String> {
        let options = FlashFillOptions {
            allowed_rows: self.allowed.as_deref(),
            excluded_cols: self.excluded.as_deref(),
            progress,
            candidate_index: self.candidate,
            include_source_totals: self.include_source_totals,
        };
        let examples = self.examples.as_deref();
        let overwrite = self.overwrite.as_deref();
        let plan = match self.origin {
            Origin::Manual { source, dest, aux } => {
                flashfill::plan_flash_fill_in_workbook_with_options(
                    wb,
                    si,
                    source,
                    dest,
                    self.rect.0,
                    self.rect.2,
                    aux,
                    examples,
                    overwrite,
                    options,
                )
            }
            _ => flashfill::plan_auto_flash_fill_with_options(
                wb,
                si,
                self.rect,
                self.anchor,
                examples,
                overwrite,
                options,
            ),
        }?;
        if let Some(label) = &self.alternative {
            if plan.candidates.get(plan.candidate_index) != Some(label) {
                return Err("可选规律已变化，请重新按 Ctrl+E".into());
            }
        }
        if let Some((rule, sources)) = &self.expected_rule
            && (&plan.rule != rule || &plan.source_cols != sources)
        {
            return Err("原填充规律或源列已变化，请核对示例后重新按 Ctrl+E".into());
        }
        Ok(plan)
    }
}

pub(super) struct FlashFillSession {
    pub target: SheetEditTarget,
    pub stamp: Stamp,
    pub undo_id: Option<u64>,
    // A correction with unmatched rows may refresh the menu without creating
    // history. Undoing the original batch still invalidates the inherited rows.
    pub owner_id: Option<u64>,
    pub dst_col: u32,
    pub last_row: u32,
    rect: CellRect,
    origin: Origin,
    allowed: Option<Arc<HashSet<u32>>>,
    examples: Vec<(u32, Cell)>,
    // Keep the actual typed input and format. Equal display text alone never
    // authorizes replacing a formula, a spill, or a differently typed value.
    // Kept in planner row order so initial fills need neither hashing nor sorting.
    filled: Vec<(u32, Cell, u16)>,
    // A retry can keep old values that were hidden or edited by someone else.
    // Its new stamp alone cannot vouch for those inherited results.
    inherited_results: bool,
    // Menu navigation may refresh the visible badge stamp. Keep the original
    // selection and data version for the repeated-command check.
    completed: Option<Box<Stamp>>,
    pub first_unmatched: Option<u32>,
    pub unmatched: Vec<u32>,
    pub siblings: Vec<FlashFillSession>,
    excluded: Option<Arc<HashSet<u32>>>,
    pub cursor: Option<(u32, u32)>,
    pub previews: Vec<Vec<String>>,
    pub summary: String,
    candidates: Vec<String>,
    active: usize,
    active_rule: (flashfill::Rule, Vec<u32>),
    pub dismissed: bool,
}

pub(super) fn summary(p: &FlashFillPlan, refined: bool) -> String {
    let mut parts = vec![if p.writes.is_empty() {
        if p.unmatched > 0 {
            "未找到可填充的匹配结果"
        } else if refined {
            "当前结果无需更新"
        } else {
            "没有可填充的空白单元格"
        }
        .to_owned()
    } else {
        format!(
            "已{} {} 格",
            if refined { "更新" } else { "填充" },
            p.writes.len()
        )
    }];
    for (n, s) in [
        (p.skipped_hidden, "行已隐藏"),
        (p.skipped_protected, "格已保留"),
        (p.skipped_summary, "行表头或合计已跳过"),
        (p.unmatched, "格未匹配"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {s}"));
        }
    }
    if p.unmatched > 0 {
        parts.push("可补充示例后再按 Ctrl+E".into());
    } else if !p.writes.is_empty() && p.candidates.len() > 1 {
        parts.push("可在填充选项中切换规律".into());
    }
    parts.join("，")
}

fn row_range<T>(rows: &[T], rect: CellRect, row: impl Fn(&T) -> u32) -> std::ops::Range<usize> {
    let start = rows.partition_point(|v| row(v) < rect.0);
    let len = rows[start..].partition_point(|v| row(v) <= rect.2);
    start..start + len
}

impl FlashFillSession {
    pub fn completed_auto(&self, stamp: &Stamp, req: &Request) -> bool {
        self.completed.as_deref() == Some(stamp)
            && &self.stamp == stamp
            && self.siblings.is_empty()
            && self.target.at == req.anchor
            && stamp.selection.primary == req.rect
            && req.plain_auto()
    }

    pub fn columns(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(self.siblings.iter())
    }

    pub fn contains_row(&self, row: u32) -> bool {
        (self.rect.0..=self.rect.2).contains(&row)
    }

    // Matching rendered text is insufficient. A formula, an inline rich run,
    // or a peer's replacement is no longer a result of the original fill.
    fn local_literal<'a>(
        sh: &'a Sheet,
        row: u32,
        col: u32,
        local: &impl Fn(u32, u32) -> bool,
    ) -> Option<std::borrow::Cow<'a, Cell>> {
        if sh.hidden_rows.contains(&row)
            || sh.hidden_rows_user.contains(&row)
            || !local(row, col)
            || sh.rich.contains_key(&(row, col))
            || sh.has_source_character_data(row, col)
        {
            return None;
        }
        let state = sh.input_state(row, col);
        (state.origin == InputOrigin::Literal).then_some(state.input).flatten()
    }

    pub fn current_results(&self, sh: &Sheet, local: impl Fn(u32, u32) -> bool) -> Vec<(u32, u32)> {
        let mut cells = vec![];
        for column in self.columns() {
            let c = column.dst_col;
            for (row, cell, sid) in &column.filled {
                if Self::local_literal(sh, *row, c, &local).as_deref() == Some(cell)
                    && sh.style_of(*row, c) == *sid
                {
                    cells.push((*row, c));
                }
            }
        }
        cells
    }

    pub fn coordinates(&self, results: bool) -> Vec<(u32, u32)> {
        let mut cells = vec![];
        for s in self.columns() {
            if results {
                cells.extend(s.filled.iter().map(|v| (v.0, s.dst_col)));
            } else {
                cells.extend(s.unmatched.iter().map(|&r| (r, s.dst_col)));
            }
        }
        cells
    }

    // Each column's unmatched rows are already sorted. A jump needs at most
    // two binary searches per column, even on a million-row sheet.
    pub fn neighbor(&self, back: bool) -> Option<((u32, u32), usize, usize)> {
        let mut nearest = None;
        let mut wrap = None;
        let mut total = 0;
        for col in self.columns() {
            let rows = &col.unmatched;
            total += rows.len();
            let c = col.dst_col;
            let prefer = |a, b| {
                if back {
                    std::cmp::max(a, b)
                } else {
                    std::cmp::min(a, b)
                }
            };
            let edge = if back { rows.last() } else { rows.first() };
            if let Some(&r) = edge {
                wrap = Some(wrap.map_or((r, c), |old| prefer(old, (r, c))));
            }
            if let Some(cursor) = self.cursor {
                let next = if back {
                    rows.partition_point(|&r| (r, c) < cursor)
                        .checked_sub(1)
                        .and_then(|i| rows.get(i))
                } else {
                    rows.get(rows.partition_point(|&r| (r, c) <= cursor))
                };
                if let Some(&r) = next {
                    nearest = Some(nearest.map_or((r, c), |old| prefer(old, (r, c))));
                }
            }
        }
        let cell = nearest.or(wrap)?;
        let pos = self
            .columns()
            .map(|s| s.unmatched.partition_point(|&r| (r, s.dst_col) <= cell))
            .sum();
        Some((cell, pos, total))
    }

    pub fn new(
        target: SheetEditTarget,
        stamp: Stamp,
        undo_id: Option<u64>,
        sheet: &Sheet,
        p: FlashFillPlan,
        req: &Request,
        previous: Option<Self>,
    ) -> Self {
        let owner_id = undo_id.or_else(|| {
            req.overwrite.as_ref()?;
            previous.as_ref()?.owner_id
        });
        let original_allowed = if req.retry_only {
            previous.as_ref().and_then(|s| s.allowed.clone())
        } else {
            req.allowed.clone()
        };
        let summary = summary(&p, req.overwrite.is_some());
        let last_row = p.writes.last().map_or(p.r2, |w| w.row);
        // Planner outputs and in-range examples are disjoint, sorted and
        // unique. Together they must account for every row in the data block.
        let completed = (req.plain_auto()
            && req.anchor.1 == p.dst_col
            && req.rect == stamp.selection.primary
            && stamp.selection.extra_len == 0
            && stamp.anchor == req.anchor
            && (req.rect.0 == req.rect.2 || (req.rect.0, req.rect.2) == (p.r1, p.r2))
            && (p.r1..=p.r2).contains(&req.anchor.0)
            && p.example_rows.first().is_some_and(|&r| r >= p.r1)
            && p.example_rows.last().is_some_and(|&r| r <= p.r2)
            && !p.writes.is_empty()
            && undo_id.is_some()
            && p.skipped_hidden == 0
            && p.skipped_protected == 0
            && p.skipped_summary == 0
            && p.unmatched == 0
            && p.unmatched_rows.is_empty()
            && p.writes.len() + p.example_rows.len() == (p.r2 - p.r1 + 1) as usize)
            .then(|| Box::new(stamp.clone()));
        let previous = previous.filter(|_| req.overwrite.is_some());
        let old = previous.map(|s| s.filled).unwrap_or_default();
        let fresh_rows = p.writes.len();
        let mut rect = req.rect;
        rect.0 = p.r1;
        rect.2 = p.r2;
        let range = if req.retry_only {
            0..old.len()
        } else {
            row_range(&old, rect, |v| v.0)
        };
        // Retrying misses adds new rows. A correction instead replaces rows
        // within a possibly tiny subrange of the previous result.
        let capacity = if req.retry_only {
            range.len() + fresh_rows
        } else {
            range.len().max(fresh_rows)
        };
        let mut filled = Vec::with_capacity(capacity);
        // Corrections can leave unchanged rows out of the write set. Merge
        // those rows once, keeping only cells we still own in this selection.
        let keep = |r: u32| {
            (req.retry_only || req.allowed.as_ref().is_none_or(|a| a.contains(&r)))
                && p.example_rows.binary_search(&r).is_err()
        };
        let mut old = old
            .into_iter()
            .skip(range.start)
            .take(range.len())
            .filter(|v| keep(v.0))
            .peekable();
        for w in p.writes {
            while old.peek().is_some_and(|v| v.0 < w.row) {
                filled.push(old.next().unwrap());
            }
            if old.peek().is_some_and(|v| v.0 == w.row) {
                old.next();
            }
            filled.push((w.row, w.cell, sheet.style_of(w.row, w.col)));
        }
        filled.extend(old);
        Self {
            target,
            stamp,
            undo_id,
            owner_id,
            dst_col: p.dst_col,
            last_row,
            rect,
            origin: if req.origin == Origin::Drag {
                Origin::Auto
            } else {
                req.origin
            },
            allowed: original_allowed,
            examples: p
                .example_rows
                .iter()
                .filter_map(|&row| {
                    sheet
                        .authored_input(row, p.dst_col)
                        .map(|input| (row, input.into_owned()))
                })
                .collect(),
            inherited_results: filled.len() > fresh_rows,
            completed,
            filled,
            first_unmatched: p.first_unmatched,
            unmatched: p.unmatched_rows,
            siblings: vec![],
            excluded: req.excluded.clone(),
            cursor: None,
            previews: p.previews,
            summary,
            candidates: p.candidates,
            active: p.candidate_index,
            active_rule: (p.rule, p.source_cols),
            dismissed: false,
        }
    }

    pub fn unmatched_request(
        &self,
        sh: &Sheet,
        local: impl Fn(u32, u32) -> bool + Copy,
    ) -> Option<Request> {
        if self.unmatched.is_empty() {
            return None;
        }
        let select = Request {
            anchor: (self.rect.0, self.dst_col),
            ..Default::default()
        };
        self.make_retry(sh, &select, None, local, true)
    }

    // An explicit new selection always bounds writes. Outside it the original
    // examples are still evidence, but previous generated values are not.
    pub fn retry(
        &self,
        sh: &Sheet,
        selected: &Request,
        choice: Option<usize>,
        local: impl Fn(u32, u32) -> bool,
    ) -> Option<Request> {
        self.make_retry(sh, selected, choice, local, false)
    }

    fn make_retry(
        &self,
        sh: &Sheet,
        selected: &Request,
        choice: Option<usize>,
        local: impl Fn(u32, u32) -> bool,
        retry_only: bool,
    ) -> Option<Request> {
        let c = self.dst_col;
        let (r, col) = selected.anchor;
        if choice.is_none()
            && (col != c
                || (!(self.rect.0..=self.rect.2).contains(&r)
                    && !self.examples.iter().any(|(row, _)| *row == r)))
        {
            return None;
        }
        let mut rect = self.rect;
        let mut allowed = self.allowed.clone();
        let explicit = selected.rect.0 != selected.rect.2
            || selected.rect.1 != selected.rect.3
            || selected.allowed.is_some();
        if choice.is_none() && explicit {
            if selected.rect.1 != c || selected.rect.3 != c {
                return None;
            }
            rect.0 = selected.rect.0;
            rect.2 = selected.rect.2;
            allowed = selected.allowed.clone();
        }
        // A repeated shortcut can only refine a fill after a manual correction.
        // Do not build a million-row overwrite set just to discard it. An
        // explicit alternative still requires the live ownership/style checks.
        let pristine = !self.inherited_results && self.stamp.same_sheet_data(sh);
        if !retry_only && choice.is_none() && pristine {
            return None;
        }
        let unmatched = &self.unmatched[row_range(&self.unmatched, rect, |&r| r)];
        let mut examples = Vec::new();
        let mut changed = false;
        for (row, original) in &self.examples {
            let input = sh.input_state(*row, c);
            if input.is_literal() {
                if input.input.as_deref() != Some(original) {
                    if !local(*row, c) {
                        continue;
                    }
                    changed = true;
                }
                examples.push(*row);
            }
        }
        let mut overwrite = HashSet::new();
        // A new session may inherit a manual correction hidden during its
        // previous retry, even if no content changed after that retry.
        let inspect = !retry_only || !pristine;
        let filled = if inspect {
            &self.filled[row_range(&self.filled, rect, |v| v.0)]
        } else {
            &[]
        };
        for (row, cell, sid) in filled {
            let row = *row;
            if allowed.as_ref().is_some_and(|a| !a.contains(&row)) {
                continue;
            }
            let Some(literal) = Self::local_literal(sh, row, c, &local) else {
                continue;
            };
            if literal.as_ref() == cell {
                if !retry_only && sh.style_of(row, c) == *sid {
                    overwrite.insert(row);
                }
            } else {
                changed = true;
                examples.push(row);
            }
        }
        // A newly supplied example in an unmatched row is also a correction.
        if choice.is_none() {
            for &row in unmatched {
                if allowed.as_ref().is_none_or(|a| a.contains(&row))
                    && !sh.hidden_rows.contains(&row)
                    && !sh.hidden_rows_user.contains(&row)
                    && local(row, c)
                    && sh.input_state(row, c).is_literal()
                {
                    examples.push(row);
                    changed = true;
                }
            }
        }
        if !retry_only && choice.is_none() && !changed {
            return None;
        }
        let keep_rule = retry_only && !changed;
        let choice = if keep_rule { Some(self.active) } else { choice };
        examples.sort_unstable();
        examples.dedup();
        // Never silently restore a deliberately cleared result or expand into gaps.
        let overwrite = Arc::new(overwrite);
        let mut eligible = overwrite.clone();
        let mut additional = unmatched.iter().copied().filter(|row| {
            allowed.as_ref().is_none_or(|a| a.contains(row))
                && (!retry_only
                    || (!sh.hidden_rows.contains(row) && !sh.hidden_rows_user.contains(row)))
                && local(*row, c)
                && sh.input_state(*row, c).is_empty()
        });
        if let Some(first) = additional.next() {
            Arc::make_mut(&mut eligible).extend(std::iter::once(first).chain(additional));
        }
        if retry_only && eligible.is_empty() {
            return None;
        }
        Some(Request {
            rect,
            anchor: (self.target.at.0, c),
            origin: self.origin,
            allowed: Some(eligible),
            examples: Some(examples),
            overwrite: Some(overwrite),
            candidate: choice.unwrap_or(0),
            alternative: choice.and_then(|idx| self.candidates.get(idx).cloned()),
            retry_only,
            expected_rule: keep_rule.then(|| self.active_rule.clone()),
            dialog_fallback: false,
            excluded: self.excluded.clone(),
            ..Default::default()
        })
    }
}

type Completed = (Request, Result<Plans, String>);

#[derive(Default)]
struct Progress {
    cancel: AtomicBool,
    fraction: AtomicU64,
}

pub(super) struct Job {
    pub target: SheetEditTarget,
    pub stamp: Stamp,
    rx: mpsc::Receiver<Completed>,
    progress: Arc<Progress>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.progress.cancel.store(true, Ordering::Release);
    }
}

impl Job {
    #[cfg(test)]
    pub fn pending_for_test(
        target: SheetEditTarget,
        stamp: Stamp,
    ) -> (Self, mpsc::Sender<Completed>) {
        let (tx, rx) = mpsc::channel();
        (
            Self {
                target,
                stamp,
                rx,
                progress: Arc::default(),
            },
            tx,
        )
    }

    pub fn start(
        wb: Workbook,
        mut req: Request,
        target: SheetEditTarget,
        stamp: Stamp,
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let progress = Arc::new(Progress::default());
        let handle = progress.clone();
        std::thread::Builder::new()
            .name("flash-fill".into())
            .spawn(move || {
                let report = |done: u32, total: u32| {
                    handle
                        .fraction
                        .store(((done as u64) << 32) | total as u64, Ordering::Relaxed);
                    !handle.cancel.load(Ordering::Acquire)
                };
                let result = req.plan_many(&wb, 0, Some(&report));
                let _ = tx.send((req, result));
            })
            .map_err(|e| format!("智能填充启动失败，{e}"))?;
        Ok(Self {
            target,
            stamp,
            rx,
            progress,
        })
    }

    pub fn poll(&self, ctx: &egui::Context) -> Result<Option<Completed>, String> {
        let mut cancel = false;
        let fraction = self.progress.fraction.load(Ordering::Relaxed);
        let ratio = (fraction >> 32) as f32 / (fraction as u32).max(1) as f32;
        egui::Area::new("flash_progress".into())
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_BOTTOM, [0., -42.])
            .show(ctx, |ui| {
                crate::ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(if fraction == 0 {
                            "正在分析示例"
                        } else if ratio <= 0.5 {
                            "正在识别填充规律"
                        } else {
                            "正在生成填充结果"
                        });
                        ui.allocate_ui(egui::vec2(120., 17.), |ui| {
                            crate::ui_kit::progress_bar(ui, ratio, "");
                        });
                        cancel = crate::ui_kit::small_action(ui, "取消").clicked();
                    });
                });
            });
        if cancel {
            return Err("智能填充已取消，未写入数据".into());
        }
        // Keep the same Cancel widget alive from press through release,
        // even if a worker finishes between those two input events.
        if ctx.input(|i| i.pointer.primary_down()) {
            return Ok(None);
        }
        match self.rx.try_recv() {
            Ok(value) => Ok(Some(value)),
            Err(mpsc::TryRecvError::Disconnected) => Err("智能填充未完成，未写入数据".into()),
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(40));
                Ok(None)
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Locate(bool),
    Select(bool),
    Retry,
    Choose(u32, usize),
    Undo,
}

pub(super) fn badge(
    ctx: &egui::Context,
    anchor: egui::Pos2,
    session: &mut FlashFillSession,
    stale: bool,
) -> Option<Action> {
    let mut action = None;
    let tr = crate::i18n::pick;
    let screen = ctx.screen_rect();
    let pos = egui::pos2(
        (anchor.x + 4.)
            .min(screen.right() - 112.)
            .max(screen.left() + 4.),
        (anchor.y + 4.)
            .min(screen.bottom() - 66.)
            .max(screen.top() + 4.),
    );
    egui::Area::new("flash_result".into())
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            ui.menu_button(tr("智能填充 ▾", "Flash Fill ▾"), |ui| {
                ui.set_max_width(280.);
                if stale {
                    if crate::ui_kit::popup_item(ui, tr("仅重试未匹配行", "Retry unmatched only"), true, 0.)
                        .clicked()
                    {
                        action = Some(Action::Retry);
                        ui.close_menu();
                    }
                    if crate::ui_kit::popup_item(ui, tr("关闭填充选项", "Dismiss"), true, 0.).clicked() {
                        session.dismissed = true;
                        ui.close_menu();
                    }
                    return;
                }
                ui.label(&session.summary);
                let missing = session.columns().map(|s| s.unmatched.len()).sum::<usize>();
                if missing > 0 {
                    if crate::ui_kit::popup_item(ui, tr("定位未匹配单元格", "Go to unmatched cell"), true, 0.)
                        .clicked()
                    {
                        action = Some(Action::Locate(false));
                    }
                    if missing > 1 {
                        ui.horizontal(|ui| {
                            if crate::ui_kit::small_action(ui, tr("上一处", "Previous")).clicked() {
                                action = Some(Action::Locate(true));
                            }
                            if crate::ui_kit::small_action(ui, tr("下一处", "Next")).clicked() {
                                action = Some(Action::Locate(false));
                            }
                        });
                        if crate::ui_kit::popup_item(ui, tr("选择全部未匹配单元格", "Select all unmatched"), true, 0.)
                            .clicked()
                        {
                            action = Some(Action::Select(false));
                        }
                    }
                    if crate::ui_kit::popup_item(ui, tr("仅重试未匹配行", "Retry unmatched only"), true, 0.)
                        .clicked()
                    {
                        action = Some(Action::Retry);
                    }
                }
                if session.columns().any(|s| !s.filled.is_empty())
                    && crate::ui_kit::popup_item(ui, tr("选择本次填充结果", "Select filled cells"), true, 0.)
                        .clicked()
                {
                    action = Some(Action::Select(true));
                }
                ui.separator();
                ui.weak(tr("填充规律", "Pattern"));
                egui::ScrollArea::vertical()
                    .auto_shrink([false, true])
                    .max_height(230.)
                    .show(ui, |ui| {
                        for s in session.columns() {
                            if !session.siblings.is_empty() {
                                ui.strong(format!("{} 列", sheetcore::model::col_label(s.dst_col)));
                            }
                            for (i, label) in s.candidates.iter().enumerate() {
                                if crate::ui_kit::selectable_item(ui, i == s.active, label).clicked()
                                    && i != s.active
                                {
                                    action = Some(Action::Choose(s.dst_col, i));
                                }
                                if let Some(examples) = s.previews.get(i)
                                    && !examples.is_empty()
                                {
                                    ui.weak(examples.join(" · "));
                                }
                            }
                        }
                    });
                ui.separator();
                if session.undo_id.is_some()
                    && crate::ui_kit::popup_item(ui, tr("撤销本次填充", "Undo Flash Fill"), true, 0.).clicked()
                {
                    action = Some(Action::Undo);
                }
                if crate::ui_kit::popup_item(ui, tr("关闭填充选项", "Dismiss"), true, 0.).clicked() {
                    session.dismissed = true;
                }
                if action.is_some() || session.dismissed {
                    ui.close_menu();
                }
            });
        });
    action
}
