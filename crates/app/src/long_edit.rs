//! Edits over so many cells that working them out would hold up the window. The plan is made
//! from a snapshot, on a worker or in short slices of successive frames, and is committed in
//! one step through the ordinary transaction entry. Until then nothing has been changed.

use crate::selection_edit::EditError;
use crate::tx_exec::ExecutedBatch;
use sheetcore::richtext::RichRun;
use sheetcore::style::StyleTable;
use sheetcore::tx::{CellWrite, TxError};
use sheetcore::{Cell, Sheet, Value, Workbook};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;

pub(crate) type Rect = (u32, u32, u32, u32);

/// Selections with more stored cells than this are planned on a worker.
pub(crate) const ASYNC_PLAN_CELLS: usize = 16_384;

/// Shared by the window and whoever makes the plan.
#[derive(Default)]
pub(crate) struct PlanControl {
    cancelled: AtomicBool,
    done: AtomicUsize,
}

impl PlanControl {
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub(crate) fn advance(&self, n: usize) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn done(&self) -> usize {
        self.done.load(Ordering::Relaxed)
    }
}

type LiteralChange = Arc<dyn Fn(&Value) -> Result<Option<Value>, EditError> + Send + Sync>;

/// What a selection command does to each cell. Depends on nothing but the sheet it reads.
#[derive(Clone)]
pub(crate) enum SelectionPlan {
    /// Trim whitespace, optionally leaving cells alone whose error mark was dismissed.
    Trim { respect_ignored: bool },
    Literals(LiteralChange),
    NumberFormat(String),
}

/// How the outcome is worded in the status bar.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionReport {
    Edit,
    Trim,
}

pub(crate) type RichUpdates = Vec<(u32, u32, Option<Vec<RichRun>>)>;

pub(crate) struct PlannedEdit {
    pub writes: Vec<CellWrite>,
    pub rich_updates: RichUpdates,
    /// The style table the writes refer to, when the plan needed new styles.
    pub styles: Option<StyleTable>,
}

impl SelectionPlan {
    /// Scan only stored cells, even for entire columns. Rectangles may overlap. Content edits
    /// read authored literals; a format edit may also target numeric results, but can emit
    /// only a style write. Neither path edits filtered rows. `None` after a cancellation.
    pub(crate) fn work_out(
        &self,
        book: &Workbook,
        sheet: usize,
        rects: &[Rect],
        ctl: &PlanControl,
    ) -> Result<Option<PlannedEdit>, EditError> {
        let sh = book.sheets.get(sheet).ok_or(TxError::InvalidSheet)?;
        let mut rich_updates = RichUpdates::new();
        // Stage the style table together with its IDs. A rejected edit must not
        // leave unused styles in the document or consume the last available ID.
        let mut styles = matches!(self, Self::NumberFormat(_)).then(|| book.styles.clone());
        let mut formats = std::collections::HashMap::new();
        let mut seen = std::collections::HashSet::new();
        let mut writes = Vec::new();
        let mut chunk = 0usize;
        for &rect in rects {
            if rect.2 >= sheetcore::sync::MAX_ROWS || rect.3 >= sheetcore::sync::MAX_COLS {
                return Err(TxError::InvalidCellCoord.into());
            }
            if ctl.is_cancelled() {
                if chunk > 0 {
                    ctl.advance(chunk);
                }
                return Ok(None);
            }
            for (pos, cell) in sh.iter_rect(rect) {
                chunk += 1;
                if chunk >= 4_096 {
                    ctl.advance(chunk);
                    chunk = 0;
                    if ctl.is_cancelled() {
                        return Ok(None);
                    }
                }
                if sh.hidden_rows.contains(&pos.row) || (rects.len() > 1 && !seen.insert(pos)) {
                    continue;
                }
                let (r, c) = (pos.row, pos.col);
                let write = match self {
                    Self::Trim { respect_ignored } => {
                        if *respect_ignored && sh.ignored_errors.contains(&(r, c)) {
                            continue;
                        }
                        let style = book.styles.get(sh.style_of(r, c));
                        let Some((next, runs)) = sh.plan_trim_whitespace_cell(r, c, style) else {
                            continue;
                        };
                        if runs.is_some() || sh.rich.contains_key(&(r, c)) {
                            rich_updates.push((r, c, runs));
                        }
                        Some(CellWrite::cell(r, c, next))
                    }
                    Self::Literals(change) => plan_literal(sh, r, c, change)?,
                    Self::NumberFormat(format) => {
                        let styles = styles.as_mut().expect("staged above");
                        plan_number_format(sh, r, c, &cell, format, styles, &mut formats)?
                    }
                };
                writes.extend(write);
            }
        }
        if chunk > 0 {
            ctl.advance(chunk);
        }
        Ok((!ctl.is_cancelled()).then_some(PlannedEdit { writes, rich_updates, styles }))
    }

    /// Everything the plan read is still as it was, so its result can be used as it is.
    pub(crate) fn inputs_unchanged(&self, before: &Workbook, live: &Workbook, sheet: usize, planned: &PlannedEdit) -> bool {
        let (Some(old), Some(now)) = (before.sheets.get(sheet), live.sheets.get(sheet)) else { return false };
        now.matches_reorder_source(old)
            && now.dynamic_formula_declarations() == old.dynamic_formula_declarations()
            && before.precision_as_displayed == live.precision_as_displayed
            && match self {
                Self::Trim { respect_ignored } => {
                    before.styles.is_unchanged_in(&live.styles)
                        && (!respect_ignored || now.ignored_errors == old.ignored_errors)
                }
                Self::Literals(_) => true,
                // The staged table replaces the live one, so nothing may have been added to it.
                Self::NumberFormat(_) => planned.styles.is_none() || before.styles.ptr_eq(&live.styles),
            }
    }
}

fn plan_literal(sh: &Sheet, r: u32, c: u32, change: &LiteralChange) -> Result<Option<CellWrite>, EditError> {
    let Some(input) = sh.authored_input(r, c) else { return Ok(None) };
    if input.formula.is_some() || sh.rich.contains_key(&(r, c)) || sh.has_source_character_data(r, c) {
        return Ok(None);
    }
    let Some(value) = change(&input.value)? else { return Ok(None) };
    Ok((input.value != value).then(|| CellWrite::cell(r, c, Cell { value, formula: None })))
}

fn plan_number_format(
    sh: &Sheet,
    r: u32,
    c: u32,
    cell: &Cell,
    format: &str,
    styles: &mut StyleTable,
    cache: &mut std::collections::HashMap<u16, Option<u16>>,
) -> Result<Option<CellWrite>, EditError> {
    if !matches!(cell.value, Value::Number(_)) {
        return Ok(None);
    }
    let base = sh.style_of(r, c);
    let id = match cache.get(&base) {
        Some(&id) => id,
        None => {
            let id = if styles.get(base).format == format {
                None
            } else {
                let mut style = styles.get(base).clone();
                style.format = format.to_owned();
                let id = styles.intern_derived(base, style.clone());
                if styles.get(id) != &style
                    || styles.quote_of(id) != styles.quote_of(base)
                    || styles.theme_of(id) != styles.theme_of(base)
                    || styles.pattern_of(id) != styles.pattern_of(base)
                {
                    return Err(EditError::Invalid("工作簿样式数量已达上限，已取消整批操作"));
                }
                Some(id)
            };
            cache.insert(base, id);
            id
        }
    };
    Ok(id.map(|id| CellWrite::style(r, c, id)))
}

/// At most one per document. It stays with the document when another one is brought to the front.
pub(crate) enum LongEdit {
    Selection(SelectionJob),
    Rows(crate::autofit::RowHeightJob),
}

impl LongEdit {
    pub(crate) fn cancel(&self) {
        match self {
            Self::Selection(job) => job.ctl.cancel(),
            Self::Rows(job) => job.ctl.cancel(),
        }
    }

    pub(crate) fn progress_text(&self) -> String {
        let (label, done, total) = match self {
            Self::Selection(job) => (job.label.as_str(), job.ctl.done(), job.total),
            Self::Rows(job) => (job.label(), job.ctl.done(), job.total()),
        };
        // The last step, committing, comes after the count is complete.
        let percent = (done.saturating_mul(100) / total.max(1)).min(99);
        if crate::i18n::is_en() {
            format!("{label}: {percent}% (Esc to cancel)")
        } else {
            format!("正在{label} {percent}%（Esc 取消）")
        }
    }
}

pub(crate) type SelectionOutcome = Result<Option<(PlannedEdit, Option<ExecutedBatch>)>, EditError>;

pub(crate) struct SelectionJob {
    pub(crate) label: String,
    pub(crate) plan: SelectionPlan,
    pub(crate) report: SelectionReport,
    pub(crate) rects: Vec<Rect>,
    pub(crate) gate: crate::bg_gate::CoordGate,
    /// What the worker reads. Shares its pages with the live workbook.
    pub(crate) before: Workbook,
    pub(crate) total: usize,
    pub(crate) restarted: bool,
    pub(crate) ctl: Arc<PlanControl>,
    pub(crate) rx: Receiver<SelectionOutcome>,
}

impl Drop for SelectionJob {
    fn drop(&mut self) {
        self.ctl.cancel();
    }
}
