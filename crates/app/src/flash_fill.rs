//! Ctrl+E planning, result ownership and background work. No live workbook mutations.
use crate::selection_index::{CellRect, SelectionIndexKey, merge_intervals};
use crate::sheet_edit_target::SheetEditTarget;
use eframe::egui;
use sheetcore::flashfill::{self, FlashFillOptions, FlashFillPlan};
use sheetcore::{Cell, InputOrigin, Sheet, Workbook};
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

pub(super) const ASYNC_ROWS: u32 = 10_000;

#[derive(Clone, PartialEq)]
pub(super) struct Stamp {
    generation: u64,
    cells: sheetcore::store::CellVersion,
    display: u64,
    merges: u64,
    hidden: (u64, u64),
    selection: SelectionIndexKey,
    anchor: (u32, u32),
}

impl Stamp {
    pub fn new(
        sheet: &Sheet,
        generation: u64,
        selection: SelectionIndexKey,
        anchor: (u32, u32),
    ) -> Self {
        Self {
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
    pub overwrite: Option<HashSet<u32>>,
    pub candidate: usize,
    pub alternative: Option<String>,
    pub dialog_fallback: bool,
}

impl Request {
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
        rows >= ASYNC_ROWS
    }

    pub fn plan(
        &self,
        wb: &Workbook,
        si: usize,
        progress: Option<&dyn Fn(u32, u32) -> bool>,
    ) -> Result<FlashFillPlan, String> {
        let options = FlashFillOptions {
            allowed_rows: self.allowed.as_deref(),
            progress,
            candidate_index: self.candidate,
        };
        let examples = self.examples.as_deref();
        let overwrite = self.overwrite.as_ref();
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
    filled: HashMap<u32, (Cell, u16)>,
    pub first_unmatched: Option<u32>,
    unmatched: Vec<u32>,
    pub summary: String,
    candidates: Vec<String>,
    active: usize,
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

impl FlashFillSession {
    pub fn new(
        target: SheetEditTarget,
        stamp: Stamp,
        undo_id: Option<u64>,
        sheet: &Sheet,
        p: &FlashFillPlan,
        req: &Request,
        previous: Option<Self>,
    ) -> Self {
        let owner_id = undo_id.or_else(|| {
            req.overwrite.as_ref()?;
            previous.as_ref()?.owner_id
        });
        let mut filled = if req.overwrite.is_some() {
            previous.map(|old| old.filled).unwrap_or_default()
        } else {
            HashMap::new()
        };
        for &r in &p.example_rows {
            filled.remove(&r);
        }
        for w in &p.writes {
            filled.insert(w.row, (w.cell.clone(), sheet.style_of(w.row, w.col)));
        }
        filled.retain(|r, _| {
            (p.r1..=p.r2).contains(r) && req.allowed.as_ref().is_none_or(|a| a.contains(r))
        });
        let mut rect = req.rect;
        rect.0 = p.r1;
        rect.2 = p.r2;
        Self {
            target,
            stamp,
            undo_id,
            owner_id,
            dst_col: p.dst_col,
            last_row: p.writes.last().map_or(p.r2, |w| w.row),
            rect,
            origin: if req.origin == Origin::Drag {
                Origin::Auto
            } else {
                req.origin
            },
            allowed: req.allowed.clone(),
            examples: p
                .example_rows
                .iter()
                .filter_map(|&row| {
                    sheet
                        .authored_input(row, p.dst_col)
                        .map(|input| (row, input.into_owned()))
                })
                .collect(),
            filled,
            first_unmatched: p.first_unmatched,
            unmatched: p.unmatched_rows.clone(),
            summary: summary(p, req.overwrite.is_some()),
            candidates: p.candidates.clone(),
            active: p.candidate_index,
            dismissed: false,
        }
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
        for (&row, (cell, sid)) in &self.filled {
            if row < rect.0
                || row > rect.2
                || allowed.as_ref().is_some_and(|a| !a.contains(&row))
                || sh.hidden_rows.contains(&row)
                || sh.hidden_rows_user.contains(&row)
                || !local(row, c)
                || sh.rich.contains_key(&(row, c))
            {
                continue;
            }
            let state = sh.input_state(row, c);
            if state.origin != InputOrigin::Literal {
                continue;
            }
            if state.input.as_deref() == Some(cell) && sh.style_of(row, c) == *sid {
                overwrite.insert(row);
            } else if state.input.as_deref() != Some(cell) {
                changed = true;
                examples.push(row);
            }
        }
        // A newly supplied example in an unmatched row is also a correction.
        if choice.is_none() {
            for &row in &self.unmatched {
                if (rect.0..=rect.2).contains(&row)
                    && allowed.as_ref().is_none_or(|a| a.contains(&row))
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
        if choice.is_none() && !changed {
            return None;
        }
        examples.sort_unstable();
        examples.dedup();
        // Never silently restore a deliberately cleared result or expand into gaps.
        let mut eligible = overwrite.clone();
        eligible.extend(self.unmatched.iter().copied().filter(|row| {
            (rect.0..=rect.2).contains(row)
                && allowed.as_ref().is_none_or(|a| a.contains(row))
                && local(*row, c)
                && sh.input_state(*row, c).is_empty()
        }));
        allowed = Some(eligible.into());
        Some(Request {
            rect,
            anchor: (self.target.at.0, c),
            origin: self.origin,
            allowed,
            examples: Some(examples),
            overwrite: Some(overwrite),
            candidate: choice.unwrap_or(0),
            alternative: choice.and_then(|idx| self.candidates.get(idx).cloned()),
            dialog_fallback: false,
        })
    }
}

type Completed = (Request, Result<FlashFillPlan, String>);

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
        req: Request,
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
                let result = req.plan(&wb, 0, Some(&report));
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
                        ui.label("正在识别填充规律");
                        ui.add(
                            egui::ProgressBar::new(ratio)
                                .desired_width(120.)
                                .show_percentage(),
                        );
                        cancel = ui.button("取消").clicked();
                    });
                });
            });
        if cancel {
            return Err("智能填充已取消，未写入数据".into());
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

pub(super) fn derived_format(
    palette: &mut sheetcore::style::StyleTable,
    base: u16,
    fmt: &str,
) -> Result<u16, String> {
    let mut style = palette.get(base).clone();
    style.format = fmt.to_owned();
    let id = palette.intern_derived(base, style.clone());
    if palette.get(id) != &style
        || palette.quote_of(id) != palette.quote_of(base)
        || palette.theme_of(id) != palette.theme_of(base)
        || palette.pattern_of(id) != palette.pattern_of(base)
    {
        return Err("无法新增填充格式，未写入数据".into());
    }
    Ok(id)
}

pub(super) enum Action {
    Locate(u32),
    Choose(usize),
    Undo,
}

pub(super) fn badge(
    ctx: &egui::Context,
    anchor: egui::Pos2,
    session: &mut FlashFillSession,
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
                ui.label(&session.summary);
                if let Some(row) = session.first_unmatched {
                    if ui
                        .button(tr("定位未匹配单元格", "Go to unmatched cell"))
                        .clicked()
                    {
                        action = Some(Action::Locate(row));
                    }
                }
                ui.separator();
                ui.weak(tr("填充规律", "Pattern"));
                for (i, label) in session.candidates.iter().enumerate() {
                    if ui.selectable_label(i == session.active, label).clicked()
                        && i != session.active
                    {
                        action = Some(Action::Choose(i));
                    }
                }
                ui.separator();
                if session.undo_id.is_some()
                    && ui.button(tr("撤销本次填充", "Undo Flash Fill")).clicked()
                {
                    action = Some(Action::Undo);
                }
                if ui.button(tr("关闭填充选项", "Dismiss")).clicked() {
                    session.dismissed = true;
                }
                if action.is_some() || session.dismissed {
                    ui.close_menu();
                }
            });
        });
    action
}
