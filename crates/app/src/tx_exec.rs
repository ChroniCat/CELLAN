//! Unified local transaction executor and post-commit side-effect driver for `SheetApp`.

use super::{SheetApp, StructuralRecalc};
use crate::long_edit::{ASYNC_PLAN_CELLS, LongEdit, PlannedEdit, Rect, SelectionJob, SelectionOutcome, SelectionPlan, SelectionReport};
use crate::selection_edit::{EditError, EditResult, Edited, SelectionEdit, SelectionEditHost};
use sheetcore::{
    protection::ProtOp,
    sync::SheetMetaKind,
    transform::CoordTransform,
    tx::{
        CellBatchIntent, CellRichDelta, CellWrite, RecalcScope, SheetTabIntent, TxCollabPayload, TxCollabSync,
        TxCommit, TxDeliveryState, TxEffects, TxError, TxIntent, WorkbookTx,
    },
    undo::{CellDelta, ChartUndoEdit, MetaEdit, PivotUndoEdit, StructureSnapshot},
};

/// Anti-drift guard captured during preflight and re-verified immediately before
/// committing a [`PreparedEdit`], preventing stale cross-document or moved/replaced-sheet
/// mutations after tab switches or async turns.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CommitGuard {
    doc_uid: u64,
    sheet: usize,
    sheet_identity: Option<u64>,
    coordinate_revision: Option<u64>,
    planned_sheet_name: Option<String>,
}

impl CommitGuard {
    fn for_live_sheet(doc_uid: u64, sheet: usize, live: &sheetcore::Sheet) -> Self {
        Self {
            doc_uid,
            sheet,
            sheet_identity: Some(live.identity),
            coordinate_revision: Some(live.coordinate_revision()),
            planned_sheet_name: None,
        }
    }

    fn for_planned_sheet(doc_uid: u64, sheet: usize, planned_sheet_name: String) -> Self {
        Self {
            doc_uid,
            sheet,
            sheet_identity: None,
            coordinate_revision: None,
            planned_sheet_name: Some(planned_sheet_name),
        }
    }

    fn verify(&self, app: &SheetApp) -> Result<(), TxError> {
        if self.doc_uid != app.doc_uid {
            return Err(TxError::InvalidSheet);
        }
        let live = app.wb.sheets.get(self.sheet).ok_or(TxError::InvalidSheet)?;
        if let Some(expected_id) = self.sheet_identity {
            if live.identity != expected_id || self.coordinate_revision != Some(live.coordinate_revision()) {
                return Err(TxError::InvalidSheet);
            }
        } else if let Some(expected_name) = &self.planned_sheet_name
            && live.name != *expected_name
        {
            return Err(TxError::InvalidSheet);
        }
        Ok(())
    }
}

/// Single-use type-state token proving that workbook preflight, sheet protection, and
/// collaboration-lock checks passed for a specific [`CommitGuard`].
///
/// All fields are strictly private to `tx_exec.rs` so external modules cannot forge or
/// mutate a token to bypass preflight before committing.
pub(crate) struct PreparedEdit {
    guard: CommitGuard,
    intent: CellBatchIntent,
    strip_rich: bool,
    rich_updates: Vec<(u32, u32, Option<Vec<sheetcore::richtext::RichRun>>)>,
    /// More sheets committed in the same undo step. Only
    /// [`SheetApp::prepare_sheet_batches`] fills this, for [`SheetApp::commit_sheet_batches`].
    more: Vec<(CommitGuard, CellBatchIntent)>,
    /// The same writes already carried out on a copy. Only [`SheetApp::commit_selection_plan`]
    /// fills this, having checked that the live sheet is still what the copy was made from.
    executed: Option<ExecutedBatch>,
    /// These formulas originate outside the workbook and may name a file.
    resolve_external_books: bool,
}

/// A large batch a worker carried out on a snapshot, see [`WorkbookTx::prepare_batch_on_copy`].
pub(crate) struct ExecutedBatch {
    prepared: sheetcore::tx::PreparedBatch,
    source: sheetcore::Sheet,
}

#[cfg(test)]
std::thread_local! {
    /// Batches taken over from a worker instead of being carried out in the window.
    pub(crate) static EXECUTED_BATCHES_INSTALLED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl ExecutedBatch {
    pub(crate) fn prepare(
        mut book: sheetcore::Workbook, sheet: usize, planned: &PlannedEdit, label: &str,
    ) -> Option<Self> {
        let first = planned.writes.first()?;
        let focus = (sheet, first.row, first.col);
        let source = book.sheets.get(sheet)?.reorder_snapshot();
        if let Some(styles) = &planned.styles {
            book.styles = styles.clone();
        }
        let batch = CellBatchIntent::new(sheet, planned.writes.clone());
        let intent = if planned.rich_updates.is_empty() {
            TxIntent::CellBatch(batch)
        } else {
            TxIntent::CellBatchRich { batch, rich: planned.rich_updates.clone() }
        };
        let prepared = WorkbookTx::prepare_batch_on_copy(book, intent, label, focus)?;
        Some(Self { prepared, source })
    }
}

/// Multi-sheet anti-drift guard captured when a Find & Replace scan begins
/// and re-verified before preparing or committing a [`PreparedReplacement`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReplacementGuard {
    doc_uid: u64,
    scoped_sheet: Option<(usize, u64)>,
    sheet_identities: Vec<u64>,
}

/// Single-use type-state token proving that document/sheet [`CommitGuard`]s,
/// pivot-overlap checks, sheet protection (`content` + optional `FormatCells`),
/// and collaboration lock preflight passed for a synchronous or async Replace All batch.
///
/// All fields are strictly private to `tx_exec.rs` so external modules cannot forge
/// or bypass preflight before committing.
pub(crate) struct PreparedReplacement {
    doc_uid: u64,
    scoped_sheet: Option<(usize, u64)>,
    guards: Vec<CommitGuard>,
    array_edits: Vec<sheetcore::undo::ArrayEdit>,
    large: bool,
    before: std::sync::Arc<sheetcore::Workbook>,
    sheets: std::collections::BTreeMap<usize, (sheetcore::Sheet, Vec<(u32, u32)>)>,
    history: Option<sheetcore::undo::PreparedAction>,
    sample: Vec<CellDelta>,
    changes: usize,
    formula_edit: bool,
    replace_style: Option<u16>,
    status: String,
}

/// Backward-compatible alias used by staged sandbox committers (`ai_sandbox/host_ops.rs`).
pub(crate) type PreparedCellBatch = PreparedEdit;

/// Lightweight permission and collaboration-lock query contract shared across batch edits
/// and M5.3 paste/cut/fill/replace families.
///
/// Contiguous large targets are declared as inclusive `(r1, c1, r2, c2)` rectangles rather
/// than expanded into per-cell coordinate vectors, avoiding million-row materialization.
#[derive(Clone, Debug, Default)]
pub(crate) struct AccessRequirements {
    pub(crate) sheet: usize,
    pub(crate) content_cells: Vec<(u32, u32)>,
    pub(crate) content_rects: Vec<(u32, u32, u32, u32)>,
    pub(crate) format_cells: bool,
    pub(crate) format_cell_coords: Vec<(u32, u32)>,
    pub(crate) format_cell_rects: Vec<(u32, u32, u32, u32)>,
    pub(crate) format_rows: bool,
    pub(crate) format_cols: bool,
    pub(crate) edit_objects: bool,
    pub(crate) source_clear_sheet: Option<usize>,
    pub(crate) source_clear_cells: Vec<(u32, u32)>,
    pub(crate) source_clear_rects: Vec<(u32, u32, u32, u32)>,
    pub(crate) source_clear_formats: bool,
}

impl AccessRequirements {
    pub(crate) fn for_sheet(sheet: usize) -> Self {
        Self {
            sheet,
            ..Self::default()
        }
    }

    pub(crate) fn from_cell_batch(intent: &CellBatchIntent) -> Self {
        let mut req = Self::for_sheet(intent.sheet);
        for w in &intent.writes {
            if w.cell.is_some() {
                req.content_cells.push((w.row, w.col));
            }
            if w.style.is_some() {
                req.format_cell_coords.push((w.row, w.col));
            }
        }
        req
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.content_cells.is_empty()
            && self.content_rects.is_empty()
            && !self.format_cells
            && self.format_cell_coords.is_empty()
            && self.format_cell_rects.is_empty()
            && !self.format_rows
            && !self.format_cols
            && !self.edit_objects
            && self.source_clear_cells.is_empty()
            && self.source_clear_rects.is_empty()
            && !self.source_clear_formats
    }

    #[allow(dead_code)]
    pub(crate) fn with_content_rect(mut self, rect: (u32, u32, u32, u32)) -> Self {
        self.content_rects.push(rect);
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_format_cells(mut self) -> Self {
        self.format_cells = true;
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_format_rect(mut self, rect: (u32, u32, u32, u32)) -> Self {
        self.format_cell_rects.push(rect);
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_format_rows(mut self) -> Self {
        self.format_rows = true;
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_format_cols(mut self) -> Self {
        self.format_cols = true;
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_edit_objects(mut self) -> Self {
        self.edit_objects = true;
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_source_clear(
        mut self,
        sheet: usize,
        cells: Vec<(u32, u32)>,
        rects: Vec<(u32, u32, u32, u32)>,
        clears_formats: bool,
    ) -> Self {
        self.source_clear_sheet = Some(sheet);
        self.source_clear_cells = cells;
        self.source_clear_rects = rects;
        self.source_clear_formats = clears_formats;
        self
    }
}

/// Execution options for [`SheetApp::finalize_local_commit`].
#[derive(Default)]
struct LocalCommitOptions {
    defer_recalc: bool,
    broadcast_collab: bool,
    prev_active_id: Option<u64>,
    structural_recalc: Option<StructuralRecalc>,
    record_empty_structural_revision: bool,
}

impl LocalCommitOptions {
    fn local_only() -> Self {
        Self::default()
    }
}

/// Structured outcome returned by [`SheetApp::execute_cell_batch_tx_detailed`] and
/// [`SheetApp::finalize_local_commit`].
#[derive(Clone, Debug)]
pub(crate) struct TxBatchOutcome {
    pub entry_id: u64,
    #[allow(dead_code)]
    pub delivery: TxDeliveryState,
    pub effects: TxEffects,
    /// Data-changed coordinates that require recalculation even when `defer_recalc == true`
    /// suppresses immediate recalculation inside `tx_exec`.
    pub deferred_recalc_cells: Vec<(usize, u32, u32)>,
    #[allow(dead_code)]
    pub collab_sync: TxCollabSync,
}

/// Outcome of a values-only cell batch edit that strips target character-level rich text.
#[derive(Debug)]
pub(crate) enum ValuesBatchOutcome {
    Committed(TxBatchOutcome),
    QueuedInRoom,
    NoOp,
}

/// Include metadata readers in the same post-commit calculation, never in
/// the history entry or the coordinates published to collaborators.
pub(crate) fn with_style_readers(
    wb: &sheetcore::Workbook,
    calc: &crate::doc_session::DocCalcState,
    scope: RecalcScope,
) -> RecalcScope {
    if matches!(scope, RecalcScope::Full) {
        return scope;
    }
    if !calc.deps_built || !calc.pending_dep_updates.is_empty() || wb.names_dirty {
        return if crate::document_tasks::style_may_change_cached_results(wb) {
            RecalcScope::Full
        } else {
            scope
        };
    }
    let Some(mut readers) = calc
        .deps
        .style_reader_seeds(crate::recalc_sched::INCREMENTAL_RECALC_MAX_KEYS)
    else {
        return RecalcScope::Full;
    };
    if readers.is_empty() {
        return scope;
    }
    if let RecalcScope::Cells(keys) = scope {
        if keys.len() + readers.len() > crate::recalc_sched::INCREMENTAL_RECALC_MAX_KEYS {
            return RecalcScope::Full;
        }
        readers.extend(keys);
        readers.sort_unstable();
        readers.dedup();
    }
    RecalcScope::Cells(readers)
}

pub(crate) fn merge_needs_calculation(
    wb: &sheetcore::Workbook,
    calc: &crate::doc_session::DocCalcState,
    rects: impl IntoIterator<Item = (usize, (u32, u32, u32, u32))>,
) -> bool {
    if !calc.deps_built
        || !calc.pending_dep_updates.is_empty()
        || wb.calc_pending
        || calc.bg_recalc_rx.is_some()
    {
        return rects.into_iter().any(|(si, _)| {
            wb.sheets.get(si).is_some_and(|s| {
                s.has_formulas() || !s.spilled.is_empty() || !s.spill_shapes.is_empty()
            })
        });
    }
    calc.deps.merge_overlaps_spill(rects)
}

impl SheetApp {
    /// Prepare the destination within the caller's existing commit_pivot_tx edit.
    pub(crate) fn stage_pivot_report_destination(&mut self, index: usize, name: &str) -> Result<(), String> {
        if self.wb.append_blank_report_sheet(index, name) {
            Ok(())
        } else {
            Err("工作表列表已变化，请重新选择透视表的移动位置".into())
        }
    }

    pub(crate) fn apply_selection_edit(&mut self, edit: SelectionEdit) -> bool {
        let result = edit.apply(self);
        self.report_selection_edit(edit.label(), SelectionReport::Edit, result)
    }

    pub(crate) fn report_selection_edit(&mut self, label: &str, report: SelectionReport, result: EditResult) -> bool {
        match result {
            Ok(Edited::Started) => true,
            Ok(Edited::Sent(count)) => {
                if report == SelectionReport::Trim {
                    self.mark_last_queued_trim(count);
                    self.status = format!("已请求去除 {count} 个单元格的首尾空格，正在等待主持人确认");
                }
                true
            }
            Ok(Edited::Cells(count)) => {
                self.status = match report {
                    SelectionReport::Edit if count == 0 => "所选区域没有需要更改的单元格".into(),
                    SelectionReport::Edit => format!("{label}完成，已更改 {count} 个单元格"),
                    SelectionReport::Trim if count == 0 => "所选区域没有需要去除首尾空格的文本单元格".into(),
                    SelectionReport::Trim => format!("已去除 {count} 个单元格的首尾空格"),
                };
                true
            }
            Err(err) => {
                match err {
                    EditError::Invalid(msg) => self.status = msg.into(),
                    EditError::Transaction(TxError::WriteBlocked | TxError::CollabRejected) => {}
                    EditError::Transaction(error) => self.status = error.message().into(),
                }
                false
            }
        }
    }

    /// Commit what a [`SelectionPlan`] worked out as one step. `executed` spares the window
    /// from carrying out a large batch a second time; permissions, protection and locks are
    /// checked here either way.
    pub(crate) fn commit_selection_plan(
        &mut self,
        sheet: usize,
        planned: PlannedEdit,
        label: &str,
        executed: Option<ExecutedBatch>,
    ) -> EditResult {
        let PlannedEdit { writes, rich_updates, styles } = planned;
        let Some(first) = writes.first() else { return Ok(Edited::Cells(0)) };
        let focus = (sheet, first.row, first.col);
        let count = writes.len();
        let mut prepared = self.prepare_cell_batch_edit(CellBatchIntent::new(sheet, writes), label)?;
        let keeps_rich = rich_updates.is_empty();
        if !keeps_rich && (self.net.is_some() || self.doc.collab.room_lost) {
            prepared.guard.verify(self)?;
            let mut draft = self.wb.clone();
            let commit = WorkbookTx::execute_cell_batch_with_rich(
                &mut draft,
                prepared.intent,
                &rich_updates,
                label,
                focus,
            )?;
            return if commit.is_noop() {
                Ok(Edited::Cells(0))
            } else if self.submit_room_paste_draft(draft, false, true) {
                Ok(Edited::Sent(count))
            } else {
                Err(TxError::CollabRejected.into())
            };
        }
        prepared.rich_updates = rich_updates;
        prepared.executed = executed;
        let previous = styles.map(|styles| std::mem::replace(&mut self.wb.styles, styles));
        let outcome = self.commit_prepared_edit(prepared, Some(label.into()), focus, false, keeps_rich);
        match outcome {
            Ok(outcome) if outcome.entry_id != 0 => Ok(Edited::Cells(count)),
            other => {
                if let Some(previous) = previous {
                    self.wb.styles = previous;
                }
                Ok(other.map(|_| Edited::Cells(0))?)
            }
        }
    }

    fn stored_cells_exceed(&self, sheet: usize, rects: &[Rect], limit: usize) -> bool {
        self.wb.sheets.get(sheet).is_some_and(|sh| {
            sh.len() > limit && rects.iter().flat_map(|&r| sh.iter_rect_views(r)).take(limit + 1).count() > limit
        })
    }

    /// Run a selection command on the current selection. Returns `true` when it was carried
    /// out or, for very many cells, when a worker has started on it.
    pub(crate) fn run_selection_plan(&mut self, label: &str, plan: SelectionPlan, report: SelectionReport) -> bool {
        let result = self.start_or_run_selection_plan(label, plan, report);
        self.report_selection_edit(label, report, result)
    }

    pub(crate) fn start_or_run_selection_plan(
        &mut self, label: &str, plan: SelectionPlan, report: SelectionReport,
    ) -> EditResult {
        if self.long_edit_in_the_way() {
            return Err(TxError::WriteBlocked.into());
        }
        let (sheet, rects) = (self.sheet_idx, self.sel_rects());
        if self.stored_cells_exceed(sheet, &rects, ASYNC_PLAN_CELLS) {
            self.start_selection_job(label, plan, report, sheet, rects, false);
            return Ok(Edited::Started);
        }
        self.run_selection_plan_now(label, &plan, sheet, &rects)
    }

    /// Only one long edit at a time, because the next one would be planned from cells the
    /// first is about to change.
    pub(crate) fn long_edit_in_the_way(&mut self) -> bool {
        if self.tasks.long_edit.is_none() {
            return false;
        }
        self.status = crate::i18n::pick(
            "正在处理上一项批量操作，请稍候",
            "Still working on the previous bulk change, please wait",
        ).into();
        true
    }

    /// Undo during a long edit gives up that edit, the latest thing the user asked for. It must
    /// not take back an older step and let the edit land afterwards.
    pub(crate) fn undo_meets_long_edit(&mut self, redo: bool) -> bool {
        match self.tasks.long_edit.as_deref() {
            // Heights that follow a change already in the history go away with it.
            None => false,
            Some(LongEdit::Rows(job)) if job.follows_a_step() => false,
            Some(_) if redo => self.long_edit_in_the_way(),
            Some(edit) => {
                edit.cancel();
                true
            }
        }
    }

    fn run_selection_plan_now(
        &mut self, label: &str, plan: &SelectionPlan, sheet: usize, rects: &[Rect],
    ) -> EditResult {
        let planned = plan.work_out(&self.wb, sheet, rects, &crate::long_edit::PlanControl::default())?;
        planned.map_or(Ok(Edited::Cells(0)), |planned| self.commit_selection_plan(sheet, planned, label, None))
    }

    fn start_selection_job(
        &mut self, label: &str, plan: SelectionPlan, report: SelectionReport, sheet: usize, rects: Vec<Rect>,
        restarted: bool,
    ) {
        let Some(gate) = crate::bg_gate::CoordGate::sheet(self.doc_uid, &self.wb, sheet) else { return };
        let area = rects.iter().map(|r| u64::from(r.2 - r.0 + 1) * u64::from(r.3 - r.1 + 1)).sum::<u64>();
        let total = usize::try_from(area).unwrap_or(usize::MAX).min(self.wb.sheet(sheet).len());
        let ctl = std::sync::Arc::new(crate::long_edit::PlanControl::default());
        let (tx, rx) = std::sync::mpsc::channel();
        let before = self.wb.clone();
        let (book, worker, work, spans, title) =
            (self.wb.clone(), ctl.clone(), plan.clone(), rects.clone(), label.to_owned());
        crate::bg_gate::spawn_named("cellan-selection-edit", move || {
            let result = work.work_out(&book, sheet, &spans, &worker).map(|planned| {
                planned.map(|planned| {
                    let done = (!planned.writes.is_empty())
                        .then(|| ExecutedBatch::prepare(book, sheet, &planned, &title))
                        .flatten();
                    (planned, done)
                })
            });
            // A cancelled result is freed here instead of in the window.
            if !worker.is_cancelled() {
                let _ = tx.send(result);
            }
        });
        let job = SelectionJob { label: label.into(), plan, report, rects, gate, before, total, restarted, ctl, rx };
        self.status = {
            let edit = LongEdit::Selection(job);
            let text = edit.progress_text();
            self.tasks.long_edit = Some(Box::new(edit));
            text
        };
    }

    /// Called once per frame for the document in front.
    pub(crate) fn poll_long_edit(&mut self) {
        match self.tasks.long_edit.as_deref() {
            None => {}
            Some(LongEdit::Rows(_)) => self.advance_row_height_job(),
            Some(LongEdit::Selection(job)) => {
                if job.ctl.is_cancelled() {
                    self.drop_long_edit(crate::i18n::pick("已取消，没有更改单元格", "Cancelled. No cells were changed"));
                    return;
                }
                let result = match job.rx.try_recv() {
                    Err(std::sync::mpsc::TryRecvError::Empty) => return,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.drop_long_edit(crate::i18n::pick("批量操作未完成，请重试", "The bulk change did not finish. Try again"));
                        return;
                    }
                    Ok(result) => result,
                };
                if let Some(edit) = self.tasks.long_edit.take()
                    && let LongEdit::Selection(job) = *edit
                {
                    self.finish_selection_job(job, result);
                }
            }
        }
    }

    fn drop_long_edit(&mut self, status: &str) {
        if let Some(job) = self.tasks.long_edit.take() {
            crate::recalc_sched::dispose_large_value(job);
        }
        self.status = status.into();
    }

    fn finish_selection_job(&mut self, job: SelectionJob, result: SelectionOutcome) {
        let Some(sheet) = job.gate.matches_sheet(self.doc_uid, &self.wb) else {
            self.status = crate::i18n::pick(
                "表格结构已变更，没有更改单元格，请重新操作",
                "The sheet layout changed. No cells were changed, please try again",
            ).into();
            crate::recalc_sched::dispose_large_value((job, result));
            return;
        };
        let label = job.label.clone();
        let result = match result {
            Ok(Some((planned, executed))) => {
                if !job.plan.inputs_unchanged(&job.before, &self.wb, sheet, &planned) {
                    // Someone edited the sheet meanwhile. Plan again from what is there now; if
                    // that happens twice, plan the rest in one go so the command always ends.
                    let (plan, report, rects) = (job.plan.clone(), job.report, job.rects.clone());
                    let again = !job.restarted;
                    crate::recalc_sched::dispose_large_value((job, planned, executed));
                    if again {
                        self.start_selection_job(&label, plan, report, sheet, rects, true);
                    } else {
                        let result = self.run_selection_plan_now(&label, &plan, sheet, &rects);
                        self.report_selection_edit(&label, report, result);
                    }
                    return;
                }
                self.commit_selection_plan(sheet, planned, &label, executed)
            }
            Ok(None) => return,
            Err(err) => Err(err),
        };
        let report = job.report;
        crate::recalc_sched::dispose_large_value(job);
        self.report_selection_edit(&label, report, result);
    }

    /// Show how far a long edit has come, and let Esc give it up.
    pub(crate) fn show_long_edit_progress(&mut self, ctx: &eframe::egui::Context) {
        let Some(edit) = self.tasks.long_edit.as_deref() else { return };
        if self.editing.is_none() && ctx.input(|i| i.key_pressed(eframe::egui::Key::Escape)) {
            edit.cancel();
            return;
        }
        self.status = edit.progress_text();
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
    }

/// Poll like the frame loop does until no long edit is left.
    #[cfg(test)]
    pub(crate) fn drain_long_edit(&mut self) {
        let start = std::time::Instant::now();
        while self.tasks.long_edit.is_some() {
            self.poll_long_edit();
            assert!(start.elapsed().as_secs() < 120, "{}", self.status);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    pub(crate) fn trim_selected_error_whitespace(&mut self) -> bool {
        let label = crate::i18n::pick("清除前后空字符串", "Trim Whitespace");
        self.run_selection_plan(label, SelectionPlan::Trim { respect_ignored: true }, SelectionReport::Edit)
    }

    /// Structural and room operations bypass the frame-budgeted queue. Put all
    /// older coordinates on the same network FIFO before changing their meaning.
    pub(crate) fn flush_before_ordered_change(&mut self) -> Result<(), String> {
        if self.doc.collab.outbox.is_empty() {
            return Ok(());
        }
        let report = self.drain_collab_outbox_all();
        if report.stopped_by_transport || report.remaining_ops != 0 {
            self.status = "前一批协作编辑尚未发出，请恢复连接后重试".into();
            return Err(self.status.clone());
        }
        Ok(())
    }

    /// Invalidate specific render / layout caches according to a fine-grained bitmask (F40),
    /// avoiding unnecessary eviction of unrelated `sheet_lru`, `charts`, `cell_galleys`, or `view_axes_cache`.
    pub(crate) fn invalidate_render_caches_with(
        &mut self,
        flags: crate::grid_render_cache::RenderCacheInvalidation,
    ) {
        use crate::grid_render_cache::RenderCacheInvalidation as Inv;
        if self.workspace.polling_parked_collab || flags.is_empty() {
            return;
        }
        if flags.contains(Inv::CF) {
            self.caches.cf_stats_gen = u64::MAX;
            self.caches.cf_cache = None;
            self.caches.cf_inputs.clear_split_cf_caches();
            self.caches.cf_inputs.cancel_cf_worker_in_flight();
            self.caches.cf_inputs.grid.invalidate_viewport();
            self.caches.normal_page_breaks.print_preview = None;
        }
        if flags.contains(Inv::DV) {
            self.caches.invalid_gen = u64::MAX;
        }
        if flags.contains(Inv::MERGES) {
            self.caches.cf_cache = None;
            self.caches.cf_inputs.clear_split_cf_caches();
            self.caches.cf_inputs.grid.invalidate_row_neighbors();
            self.caches.normal_page_breaks.print_preview = None;
        }
        if flags.contains(Inv::LAYOUT) {
            *self.caches.view_axes_cache.borrow_mut() = None;
            self.caches.normal_page_breaks.invalidate_layout_and_pivot_caches();
            self.caches.cf_inputs.grid.invalidate_viewport();
        }
        if flags.contains(Inv::SHEET_LRU) {
            self.caches.cf_inputs.clear_sheet_lru();
        } else if flags.contains(Inv::CHARTS) {
            self.caches.cf_inputs.clear_charts_cache();
        }
    }

    /// Invalidate all coordinate-, layout-, conditional-format-, validation-,
    /// formula-bar-, and print-preview render caches after a workbook mutation.
    pub(crate) fn invalidate_render_and_layout_caches(&mut self) {
        self.invalidate_render_caches_with(crate::grid_render_cache::RenderCacheInvalidation::ALL);
    }

    /// Dismiss transient pivot popups and resync the pivot sidebar with the live selection.
    pub(crate) fn clear_transient_pivot_popups(&mut self) {
        if self.workspace.polling_parked_collab {
            return;
        }
        self.pivot_ui.field_settings = None;
        self.pivot_ui.grid_filter = None;
        self.pivot_ui.change_source = None;
        self.pivot_ui.options_pivot_id = None;
        self.pivot_ui.options_draft = None;
        self.sync_pivot_sidebar_selection();
    }

    /// Synchronize coordinate-sensitive UI caches whenever `self.wb.coord_epoch()`
    /// advances through any local transaction, undo/redo, or remote structural /
    /// cell-shift / snapshot update.
    pub(crate) fn sync_coord_epoch_side_effects(&mut self) -> bool {
        let epoch = self.wb.coord_epoch();
        if epoch == self.doc.calc.last_seen_coord_epoch {
            return false;
        }
        self.doc.calc.last_seen_coord_epoch = epoch;
        if self.workspace.polling_parked_collab {
            return true;
        }
        self.invalidate_render_and_layout_caches();
        self.clear_transient_pivot_popups();
        true
    }

    pub(crate) fn clear_doc_xlink_tracking(&mut self, uid: u64) {
        self.app.xlink_stamps.retain(|&(doc, _), _| doc != uid);
        self.app.xlink_resolved.retain(|&(doc, _), _| doc != uid);
        self.app.xlink_tab_gens.retain(|&(doc, _), _| doc != uid);
        self.app.xlink_tab_uids.retain(|&(doc, _), _| doc != uid);
        self.app.xlink_bg_rx = None;
    }

    /// Single shared post-mutation finalizer used by BOTH forward transactions
    /// (`apply_tx_effects_internal`) and undo/redo (`apply_undo`).
    pub(crate) fn finish_post_mutation_effects(
        &mut self,
        recalc: &RecalcScope,
        invalidate_deps: bool,
        invalidate_render_caches: bool,
        clear_transient_pivot_ui: bool,
        structural_recalc: Option<StructuralRecalc>,
    ) {
        if self.undo.take_external_links_changed() {
            self.clear_doc_xlink_tracking(self.doc_uid);
        }
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.tasks.last_edit = Some(std::time::Instant::now());
        if !self.workspace.polling_parked_collab {
            self.dismiss_last_paste();
        }
        self.audit_sync_undo_steps();

        let epoch_changed = self.sync_coord_epoch_side_effects();
        if !epoch_changed && invalidate_render_caches {
            self.invalidate_render_and_layout_caches();
        }

        if let Some(updates) = structural_recalc {
            if matches!(updates, StructuralRecalc::Full) {
                self.wb.calc_manual |= self.doc.calc.manual_calc;
            }
            self.recalc_after_structural(updates);
        } else {
            match recalc {
                RecalcScope::Full => {
                    self.wb.calc_manual |= self.doc.calc.manual_calc;
                    self.recalc_all_and_deps_adaptive();
                }
                RecalcScope::Cells(keys) => {
                    if invalidate_deps {
                        self.wb.calc_manual |= self.doc.calc.manual_calc;
                        self.recalc_all_and_deps_adaptive();
                    } else if !keys.is_empty() {
                        self.fast_recalc_cells(keys);
                    }
                }
                RecalcScope::None => {
                    if invalidate_deps {
                        self.doc.calc.deps_built = false;
                    }
                }
            }
        }

        if !epoch_changed && clear_transient_pivot_ui {
            self.clear_transient_pivot_popups();
        }
    }

    /// Single unified post-commit side-effect driver for transactions:
    /// focus transition, workbook dirty/generation bump, coordinate-epoch &
    /// render cache invalidation, recalculation, transient pivot popup cleanup,
    /// and per-sheet revision logging.
    pub(crate) fn apply_tx_effects(&mut self, label: &str, effects: &TxEffects) {
        self.apply_tx_effects_internal(label, effects, None, None, false);
    }

    /// Execute a local workbook transaction atomically through `WorkbookTx`,
    /// push its unified `Entry::Tx` onto `self.undo`, and run `apply_tx_effects`.
    pub(crate) fn execute_local_tx(
        &mut self,
        intent: TxIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
    ) -> Result<(u64, TxEffects), TxError> {
        self.execute_local_tx_with_recalc(intent, label, focus, None)
    }

    /// Same as [`Self::execute_local_tx`], allowing callers that pre-computed an
    /// incremental/background [`StructuralRecalc`] plan before mutating the workbook
    /// to reuse it without losing unified transaction execution or cache invalidation.
    pub(crate) fn execute_local_tx_with_recalc(
        &mut self,
        intent: TxIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
        structural_recalc: Option<StructuralRecalc>,
    ) -> Result<(u64, TxEffects), TxError> {
        // The generic intent API must not turn a cell batch into a structural
        // transaction without write access checks or outbound synchronization.
        if let TxIntent::CellBatch(batch) = intent {
            return self.execute_cell_batch_tx_opts(batch, label, focus, false, true);
        }
        let intent = match intent {
            TxIntent::SheetTab(SheetTabIntent::Replace { index, sheet })
                if (self.net.is_some() || self.doc.collab.room_lost)
                    && !self.doc.collab.shift_intro.applying_room_sheet_tab =>
            {
                return self
                    .submit_room_replace_sheet_in_place(index, *sheet, label)
                    .map(|_| (0, TxEffects::default()));
            }
            TxIntent::SheetTab(tab)
                if self.net.is_some() && !self.doc.collab.shift_intro.applying_room_sheet_tab =>
            {
                // The request ID is not an undo entry. History is installed on acknowledgement.
                return self.submit_sheet_tab_intent_in_room(tab, label)
                    .map(|_| (0, TxEffects::default()));
            }
            other => other,
        };
        let is_sheet_tab =
            matches!(intent, TxIntent::SheetTab(_) | TxIntent::SheetTabPatchLocal(_));
        let is_data_table = matches!(intent, TxIntent::DataTable { .. });
        let is_break_link = matches!(intent, TxIntent::BreakLink { .. });
        let is_cell_shift = matches!(
            intent,
            TxIntent::Transform(CoordTransform::AxisShift { band: Some(_), .. })
        );
        let prev_active_id = self.wb.sheets.get(self.sheet_idx).map(|s| s.identity);
        let deleted_sheet_ids: Vec<u64> = match &intent {
            TxIntent::SheetTab(SheetTabIntent::Delete { index }) => self
                .wb
                .sheets
                .get(*index)
                .map(|s| vec![s.identity])
                .unwrap_or_default(),
            TxIntent::SheetTab(SheetTabIntent::DeleteMany { indices }) => indices
                .iter()
                .filter_map(|&idx| self.wb.sheets.get(idx).map(|s| s.identity))
                .collect(),
            TxIntent::SheetTabPatchLocal(patch) => patch
                .deleted_sheets_pre_tx(true)
                .into_iter()
                .filter_map(|(idx, _)| self.wb.sheets.get(idx).map(|s| s.identity))
                .collect(),
            _ => Vec::new(),
        };
        let save_view_before = matches!(
            intent,
            TxIntent::SheetTab(
                SheetTabIntent::Append { .. }
                    | SheetTabIntent::AppendMany { .. }
                    | SheetTabIntent::Insert { .. }
                    | SheetTabIntent::Duplicate { .. }
                    | SheetTabIntent::DuplicateMany { .. }
            )
        );

        let delivery = self.local_tx_delivery_state();
        if !matches!(delivery, TxDeliveryState::RemoteApplied) {
            let check_label = label.as_deref().unwrap_or("编辑");
            if let Err(msg) =
                crate::doc_io::xls_bounds_guard::check_tx_intent_bounds(&self.wb, &intent, check_label)
            {
                self.status = msg.clone();
                self.doc.load.push_notice(
                    crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(self.doc_uid, msg),
                );
                return Err(TxError::WriteBlocked);
            }
        }
        let biff8_struct_reason = if !matches!(delivery, TxDeliveryState::RemoteApplied) {
            crate::doc_io::xls_bounds_guard::biff8_unsupported_structural_reason(&self.wb, &intent)
        } else {
            None
        };

        // Preflight before touching view caches or workbook state so failures are 100% atomic.
        if let TxIntent::SheetTab(SheetTabIntent::Replace { index, .. }) = &intent
            && let Some(sh) = self.wb.sheets.get(*index)
            && sh.protection.as_ref().is_some_and(|p| p.sheet)
        {
            self.status = format!("工作表「{}」受保护，无法原位替换内容", sh.name);
            return Err(TxError::WriteBlocked);
        }
        WorkbookTx::preflight(&self.wb, &intent)?;
        if save_view_before {
            self.remember_sheet_view();
        }

        let sources = self.clipboard.paste_sources.take().map(|source| {
            (source, self.wb.capture_external_links(), self.only_shared_cell_edits())
        });
        let commit = WorkbookTx::execute_with_label(&mut self.wb, intent, label, focus)?
            .with_delivery(delivery);
        if !commit.is_noop() {
            for deleted_id in deleted_sheet_ids {
                self.doc.view.sheet_views.remove(&deleted_id);
            }
            if is_sheet_tab {
                self.interaction.selected_sheets.clear();
                self.clear_internal_clip();
            }
            // The first calculation has to see the pasted formulas and their source caches.
            if let Some((source, links_before, shared_only)) = sources {
                self.commit_cross_book_links(source, links_before, shared_only);
            }
        }
        let outcome = self.finalize_local_commit(
            commit,
            LocalCommitOptions {
                defer_recalc: false,
                broadcast_collab: is_data_table || is_break_link,
                prev_active_id,
                structural_recalc,
                record_empty_structural_revision: is_cell_shift,
            },
        );
        if outcome.entry_id != 0
            && let Some(reason) = biff8_struct_reason
        {
            self.tasks.arm_format_pause(&self.wb, self.doc_gen);
            let (status_tail, banner) =
                crate::doc_io::xls_bounds_guard::biff8_structural_ceiling_notice(
                    &self.wb,
                    self.doc_uid,
                    reason,
                );
            if !self.status.contains("原包不支持") {
                self.status.push_str(&status_tail);
            }
            self.doc.load.push_notice(banner);
        }
        Ok((outcome.entry_id, outcome.effects))
    }

    /// Replace an existing worksheet's contents IN PLACE inside a collaboration room via a
    /// single reversible `ConditionalPastePatch` targeted at `index`, preserving `sheet.identity`,
    /// `biff8_origin`, and all cross-sheet formulas/CF/DV/charts/defined names with 1-step Undo.
    fn submit_room_replace_sheet_in_place(
        &mut self,
        index: usize,
        mut replacement: sheetcore::model::Sheet,
        label: Option<String>,
    ) -> Result<(), TxError> {
        use sheetcore::cell_shift_patch::{ConditionalPastePatch, MAX_CONDITIONAL_PASTE_ENTRIES};
        use sheetcore::room_tx::RoomTxPatch;
        use sheetcore::sync::CellShiftPhase;

        let op_label = label.as_deref().unwrap_or("更新工作表");
        if self.waiting_for_shared_snapshot() {
            return Err(TxError::CollabRejected);
        }
        if self.net.as_ref().is_some_and(crate::net::Net::pending_structure) {
            self.status = "正在等待宿主确认插删操作".into();
            return Err(TxError::CollabRejected);
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return Err(TxError::CollabRejected);
        }
        if self.doc.collab.room_lost || self.net.is_none() {
            self.status = format!("协作连接已断开，请重连后再{op_label}");
            return Err(TxError::CollabRejected);
        }
        if !self.net.as_ref().is_some_and(|n| n.supports_conditional_paste()) {
            self.status = "协作主持人版本较旧，请升级后再执行此操作".into();
            return Err(TxError::CollabRejected);
        }
        if let Some(sh) = self.wb.sheets.get(index)
            && sh.protection.as_ref().is_some_and(|p| p.sheet)
        {
            self.status = format!("工作表「{}」受保护，无法原位替换内容", sh.name);
            return Err(TxError::WriteBlocked);
        }
        // Flatten any axis styles on the replacement sheet onto cell styles before diffing.
        sheetcore::room_tx::flatten_sheet_axis_styles(&mut replacement);
        let check_intent = TxIntent::from_sheet_tab(SheetTabIntent::Replace {
            index,
            sheet: Box::new(replacement.clone()),
        });
        if let Err(msg) =
            crate::doc_io::xls_bounds_guard::check_tx_intent_bounds(&self.wb, &check_intent, op_label)
        {
            self.status = msg.clone();
            self.doc.load.push_notice(
                crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(self.doc_uid, msg),
            );
            return Err(TxError::WriteBlocked);
        }
        WorkbookTx::preflight(&self.wb, &check_intent)?;

        let existing = &self.wb.sheets[index];
        if !existing.charts.is_empty()
            || !existing.pictures.is_empty()
            || !existing.textboxes.is_empty()
            || !existing.tables.is_empty()
            || !existing.sparklines.is_empty()
            || existing.filter.is_some()
            || existing.in_place_advanced_filter != replacement.in_place_advanced_filter
            || existing.hidden_rows != replacement.hidden_rows
            || existing.freeze != replacement.freeze
            || !existing.row_styles.is_empty()
            || !existing.col_styles.is_empty()
            || !existing.row_levels.is_empty()
            || !existing.col_levels.is_empty()
            || !existing.hidden_rows_user.is_empty()
            || !existing.hidden_cols.is_empty()
            || existing.visibility() != replacement.visibility()
        {
            self.status =
                "目标工作表包含图表、图片、形状、超级表、筛选或行列样式，协作房间暂不支持原位替换，请取消勾选「更新已有目录表」以新建工作表"
                    .into();
            return Err(TxError::CollabRejected);
        }

        let mut height_rows: Vec<u32> = Vec::new();
        for spans in [existing.rows.spans(), replacement.rows.spans()] {
            for span in spans {
                let len = span.end.saturating_sub(span.start).saturating_add(1) as usize;
                if height_rows.len().saturating_add(len) > MAX_CONDITIONAL_PASTE_ENTRIES {
                    self.status = "目标工作表自定义行高数量超出协作原位替换上限，请改用新建工作表".into();
                    return Err(TxError::CollabRejected);
                }
                height_rows.extend(span.start..=span.end);
            }
        }
        height_rows.sort_unstable();
        height_rows.dedup();

        let mut draft = self.wb.clone();
        WorkbookTx::execute_with_label(
            &mut draft,
            TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                index,
                sheet: Box::new(replacement),
            }),
            None,
            (index, 0, 0),
        )?;

        let Some(patch) = ConditionalPastePatch::between_with_cut_targets(
            &self.wb, &draft, index, false, false, [],
        )
        .and_then(|p| p.with_row_heights(&self.wb, &draft, &height_rows)) else {
            self.status = "工作表原位替换超出协作事务上限，请改用新建工作表".into();
            return Err(TxError::CollabRejected);
        };
        if patch.is_empty() {
            self.status = format!("{op_label}已是最新内容，无需更新");
            return Ok(());
        }
        let Ok(id) = getrandom::u64() else {
            self.status = "无法创建协作事务，请重试".into();
            return Err(TxError::CollabRejected);
        };
        if self.queue_room_paste(
            id,
            CellShiftPhase::Forward,
            std::sync::Arc::new(RoomTxPatch::ConditionalPaste(patch)),
            None,
        ) {
            if let Some(lbl) = label {
                self.status = format!("正在等待主持人确认{lbl}");
            }
            Ok(())
        } else {
            Err(TxError::CollabRejected)
        }
    }

    fn local_tx_delivery_state(&self) -> TxDeliveryState {
        if self.doc.collab.shift_intro.applying_room_sheet_tab
            || self.doc.collab.shift_intro.applying_room_canvas_objects
            || self.doc.collab.shift_intro.applying_room_table
            || self.doc.collab.shift_intro.applying_room_delete_row_intervals
            || self.doc.collab.shift_intro.applying_room_axis_structural
            || self.doc.collab.shift_intro.applying_room_subtotal
            || self.doc.collab.shift_intro.applying_room_band_delete
        {
            TxDeliveryState::RemoteApplied
        } else if self.net.as_ref().is_some_and(|n| n.hosting) {
            TxDeliveryState::HostConfirmed
        } else {
            TxDeliveryState::LocalCommitted
        }
    }

    /// Single authoritative local commit exit for all [`TxCommit`] transactions in `SheetApp`.
    ///
    /// Guarantees:
    /// 1. True no-op commits (`commit.is_noop()`) never mutate `self.undo`, `self.wb.dirty`,
    ///    `self.doc_gen`, `self.tasks.last_edit`, recalc state, render caches, or outbound sync.
    /// 2. [`TxDeliveryState::RemoteApplied`] commits never record local undo history and never
    ///    trigger outbound collaboration broadcasts (zero echo-loop guarantee).
    /// 3. Non-noop commits uniformly push `Entry::Tx`, apply focus/dirty/doc_gen/recalc/cache/
    ///    revision side effects, and dispatch authoritative [`TxCollabSync`] payloads decoupled
    ///    from `RecalcScope` and `defer_recalc`.
    fn finalize_local_commit(
        &mut self,
        commit: TxCommit,
        opts: LocalCommitOptions,
    ) -> TxBatchOutcome {
        let delivery = commit.delivery;
        if commit.is_noop() {
            return TxBatchOutcome {
                entry_id: 0,
                delivery,
                effects: commit.effects,
                deferred_recalc_cells: Vec::new(),
                collab_sync: TxCollabSync::default(),
            };
        }

        let mut commit = commit;
        let commit_label = commit.label.clone();
        let should_broadcast = opts.broadcast_collab && commit.should_broadcast();
        let collab_sync = if delivery.allows_outbound_sync() {
            std::mem::take(&mut commit.collab_sync)
        } else {
            TxCollabSync::default()
        };
        // Undo consumes only the transaction delta. Transfer host effects and
        // sync buffers instead of duplicating a whole column on the UI thread.
        let mut effects = std::mem::take(&mut commit.effects);
        if let Some(StructuralRecalc::Local(ref keys)) = opts.structural_recalc {
            effects.invalidate_deps = false;
            effects.recalc = if keys.is_empty() {
                RecalcScope::None
            } else {
                RecalcScope::Cells(keys.clone())
            };
        }
        let deferred_recalc_cells = match &mut effects.recalc {
            RecalcScope::Cells(keys) if opts.defer_recalc => std::mem::take(keys),
            RecalcScope::Cells(keys) => keys.clone(),
            RecalcScope::None | RecalcScope::Full => Vec::new(),
        };
        let entry_id = if commit.should_record_undo() {
            self.undo.push_tx(commit)
        } else {
            0
        };

        if opts.defer_recalc && matches!(effects.recalc, RecalcScope::Cells(_)) {
            effects.recalc = RecalcScope::None;
        }

        self.apply_tx_effects_internal(
            &commit_label,
            &effects,
            opts.prev_active_id,
            opts.structural_recalc,
            opts.record_empty_structural_revision,
        );

        if let Some((room_tx_id, room_phase)) = self.doc.collab.shift_intro.active_room_tx_xlink {
            self.apply_room_tx_external_ref_changes(
                room_tx_id,
                room_phase,
                &effects.external_ref_changes,
            );
        } else if !effects.external_ref_changes.is_empty() {
            self.propagate_external_ref_changes_with_key(
                &effects.external_ref_changes,
                (entry_id != 0).then_some(crate::app_state::XlinkHistoryKey::LocalEntry(entry_id)),
            );
        }

        if should_broadcast {
            self.broadcast_tx_collab_sync(&collab_sync, delivery);
        }

        TxBatchOutcome {
            entry_id,
            delivery,
            effects,
            deferred_recalc_cells,
            collab_sync,
        }
    }

    /// Broadcast authoritative collaborative sync payloads produced by a committed [`TxCommit`].
    ///
    /// Performs an **exhaustive, wildcard-free** destructuring of [`TxCollabSync`] so every
    /// field (`cells`, `styles`, `meta`, `rich`, `overwritten_spills`) is explicitly handled
    /// at compile time — completely decoupled from `RecalcScope` and `defer_recalc`.
    /// Never re-broadcasts [`TxDeliveryState::RemoteApplied`].
    fn broadcast_tx_collab_sync(
        &mut self,
        sync: &TxCollabSync,
        delivery: TxDeliveryState,
    ) {
        if !delivery.allows_outbound_sync() || sync.is_empty() {
            return;
        }
        let TxCollabSync {
            cells,
            styles,
            meta,
            rich,
            overwritten_spills,
        } = sync;

        // 1. Style updates (`Msg::Style` / offline rejoin style outbox).
        if !styles.is_empty() && (self.net.is_some() || self.should_queue_rejoin_outbox()) {
            for group in styles.chunk_by(|a, b| a.sheet == b.sheet) {
                let sheet = group[0].sheet;
                for chunk in group.chunks(sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS) {
                    let wire: Vec<(u32, u32, sheetcore::style::CellStyle)> = chunk
                        .iter()
                        .map(|item| {
                            (
                                item.row,
                                item.col,
                                self.wb.styles.get(item.style_id).clone(),
                            )
                        })
                        .collect();
                    self.queue_or_broadcast_style(sheet, wire);
                }
            }
        }

        if self.net.is_some() {
            for (si, kind) in meta.iter().filter(|(_, k)| k.retires_arrays_before_cells()) {
                self.enqueue_collab_sheet_meta(*si, kind.clone());
            }
        }

        // 2. Cell value/formula inputs plus explicit handling of `overwritten_spills` and `rich`.
        //    - Every overwritten spill coordinate must be sent as an authored cell op so peers
        //      evict the derived spill tail; merge any coordinate missing from `cells`.
        //    - Stripped rich runs (`after_runs.is_none()`) or changed cell text must also be sent
        //      as cell ops so peers clear stale `sh.rich` and converge cell text.
        //    - Added/modified rich runs (`after_runs.is_some()`) have no standalone cell-op wire
        //      channel (live rooms sync them via RoomTx/ConditionalPastePatch); surface explicit
        //      status when connected instead of silently dropping `rich`.
        let mut extra_cells = overwritten_spills.clone();
        let mut has_rich_run_additions = false;
        for rd in rich {
            let coord = (rd.sheet, rd.row, rd.col);
            let needs_cell_op = rd.after_runs.is_none()
                || rd.before_cell.value != rd.after_cell.value
                || rd.before_cell.formula != rd.after_cell.formula;
            if needs_cell_op {
                extra_cells.push(coord);
            }
            if rd.after_runs.is_some() {
                has_rich_run_additions = true;
            }
        }
        if !extra_cells.is_empty() {
            // Keep the first occurrence in commit order without searching a
            // million-cell paste once per stripped rich run or overwritten tail.
            let mut missing: std::collections::HashSet<_> = extra_cells.iter().copied().collect();
            for coord in cells { missing.remove(coord); }
            extra_cells.retain(|coord| missing.remove(coord));
        }
        if !cells.is_empty() {
            self.enqueue_collab_cell_ops(cells);
        }
        if !extra_cells.is_empty() {
            self.enqueue_collab_cell_ops(&extra_cells);
        }
        if has_rich_run_additions && self.net.is_some() {
            self.status = "富文本字符格式增量需通过协作会话事务同步，已同步单元格文本内容".into();
        }

        // 3. Sheet metadata updates (`Msg::SheetMeta`) routed through CollabOutbox to preserve FIFO order.
        if !meta.is_empty() && self.net.is_some() {
            for (si, kind) in meta.iter().filter(|(_, k)| !k.retires_arrays_before_cells()) {
                self.enqueue_collab_sheet_meta(*si, kind.clone());
            }
        }
    }

    /// 检查下游工作簿外部引用自动改写是否触及受保护工作表/锁定单元格/结构锁定工作簿。
    fn external_ref_mutation_blocked_by_protection(
        &self,
        res: &sheetcore::xlinks::ExternalRefApplyResult,
    ) -> bool {
        if res.names_changed
            && self.wb.protection.as_ref().is_some_and(|p| p.lock_structure)
        {
            return true;
        }
        if res.changed_cells.iter().any(|&(si, r, c)| {
            self.wb.sheets.get(si).is_some_and(|sh| sh.protection.is_some())
                && self.cell_locked_on(si, r, c)
        }) {
            return true;
        }
        if res.changed_cf_sheets.iter().any(|&si| {
            self.wb
                .sheets
                .get(si)
                .and_then(|sh| sh.protection.as_ref())
                .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::FormatCells))
        }) {
            return true;
        }
        if res.changed_cf_ranges.iter().any(|&(si, rect)| {
            self.wb.sheets.get(si).is_some_and(|sh| {
                sh.protection.is_some()
                    && crate::column_clip::rect_has_any_locked(&self.wb, sh, rect)
            })
        }) {
            return true;
        }
        if res.changed_dv_sheets.iter().any(|&si| {
            self.wb
                .sheets
                .get(si)
                .and_then(|sh| sh.protection.as_ref())
                .is_some_and(|p| p.sheet)
        }) {
            return true;
        }
        if res.changed_table_sheets.iter().any(|&si| {
            self.wb.sheets.get(si).is_some_and(|sh| sh.protection.is_some())
        }) {
            return true;
        }
        false
    }

    /// 统一校验下游工作簿的保护规则与协作准入，并在协作房间内把单元格、`ExternalLinks`
    /// 以及非单元格公式容器（条件格式/数据验证/表格计算列/定义名称）一致地同步到房间，
    /// 任一环节不满足准入时原子回滚到 `before_wb`，杜绝 Host/Guest 状态分裂。
    fn commit_or_rollback_external_ref_mutation(
        &mut self,
        dep_uid: u64,
        link_indices: &[usize],
        prev_polling: bool,
        before_wb: Option<sheetcore::Workbook>,
        before_links: Option<(Vec<sheetcore::xlinks::ExternalBook>, bool)>,
        was_shared_only: bool,
        res: &sheetcore::xlinks::ExternalRefApplyResult,
    ) -> bool {
        let in_room = self.net.is_some();
        if self.external_ref_mutation_blocked_by_protection(res) {
            if let Some(orig) = before_wb {
                self.wb = orig;
            }
            return false;
        }
        if !in_room {
            for &lidx in link_indices {
                self.app.xlink_tab_gens.remove(&(dep_uid, lidx));
            }
            if let Some(cancel) = self.doc.calc.bg_recalc_cancel.take() {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            self.doc.calc.bg_recalc_rx = None;
            self.tasks.needs_full = true;
            self.finish_post_mutation_effects(&RecalcScope::None, true, true, false, None);
            if prev_polling {
                self.doc.calc.last_seen_coord_epoch = self.wb.coord_epoch().wrapping_sub(1);
            }
            return true;
        }

        let Some(orig_wb) = before_wb else {
            return false;
        };
        let my_site = self.net.as_ref().map_or(0, |n| n.site);
        let lock_conflict = res.changed_cells.iter().any(|&(s, r, c)| {
            self.doc.collab.locks.is_locked_by_other(s, r, c, my_site)
                || self
                    .net
                    .as_ref()
                    .is_some_and(|n| n.host_lock_conflict_cells(s, &[(r, c)]).is_some())
        });
        if lock_conflict {
            self.wb = orig_wb;
            return false;
        }

        let links_before = before_links.unwrap_or_else(|| orig_wb.capture_external_links());
        let needs_links_sync = if res.links_changed {
            let (after, removed_after) = self.wb.capture_external_links();
            if links_before.0 != after || links_before.1 != removed_after {
                let kind = SheetMetaKind::ExternalLinks {
                    before: links_before.0.clone(),
                    after,
                    removed_before: links_before.1,
                    removed_after,
                };
                let ok = self
                    .net
                    .as_ref()
                    .is_some_and(|n| n.can_send_peer_eq_meta(0, &kind))
                    && orig_wb.sheet_meta_admission(0, &kind).is_ok();
                if !ok {
                    self.wb = orig_wb;
                    return false;
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        let has_non_cell = res.names_changed
            || !res.changed_cf_sheets.is_empty()
            || !res.changed_dv_sheets.is_empty()
            || !res.changed_table_sheets.is_empty();

        if !has_non_cell && (!needs_links_sync || res.changed_cells.is_empty()) {
            if needs_links_sync && !self.sync_external_links_meta(links_before, was_shared_only) {
                self.wb = orig_wb;
                return false;
            }
            for &lidx in link_indices {
                self.app.xlink_tab_gens.remove(&(dep_uid, lidx));
            }
            if let Some(cancel) = self.doc.calc.bg_recalc_cancel.take() {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            self.doc.calc.bg_recalc_rx = None;
            self.tasks.needs_full = true;
            self.finish_post_mutation_effects(&RecalcScope::None, true, true, false, None);
            if prev_polling {
                self.doc.calc.last_seen_coord_epoch = self.wb.coord_epoch().wrapping_sub(1);
            }
            if !res.changed_cells.is_empty() {
                self.enqueue_collab_cell_ops(&res.changed_cells);
            }
            return true;
        }

        // Non-cell formula containers (CF / DV / Table calculated columns / Defined Names)
        // in a live collaboration room must travel through host-arbitrated `ConditionalPastePatch`
        // so Host and Guest never diverge. Revert to `orig_wb` before submitting, and abort cleanly
        // with zero local mutation if the patch cannot be constructed or admitted.
        let dest = res
            .changed_cf_sheets
            .first()
            .or_else(|| res.changed_dv_sheets.first())
            .or_else(|| res.changed_table_sheets.first())
            .copied()
            .or_else(|| res.changed_cells.first().map(|c| c.0))
            .unwrap_or(0)
            .min(orig_wb.sheets.len().saturating_sub(1));
        let Some(patch) = sheetcore::cell_shift_patch::ConditionalPastePatch::between(
            &orig_wb, &self.wb, dest, false, false,
        ) else {
            self.wb = orig_wb;
            return false;
        };
        if patch.is_empty() {
            self.wb = orig_wb;
            return false;
        }
        let caps_ok = self.net.as_ref().is_some_and(|n| {
            n.supports_conditional_paste()
                && (!patch.uses_validations() || n.supports_validation_sync())
                && (!patch.uses_table_or_image() || n.supports_table_image_sync())
        });
        if !caps_ok {
            self.wb = orig_wb;
            return false;
        }
        let Ok(tx_id) = getrandom::u64() else {
            self.wb = orig_wb;
            return false;
        };
        self.wb = orig_wb;
        let queued = self.queue_room_paste(
            tx_id,
            sheetcore::sync::CellShiftPhase::Forward,
            std::sync::Arc::new(sheetcore::tx::RoomTxPatch::ConditionalPaste(patch)),
            None,
        );
        if !queued {
            return false;
        }
        self.mark_last_queued_paste_preserve_clipboard();
        true
    }

    /// 协作 RoomTx 提交 / 撤销 / 重做统一外部引用传播入口：
    /// - `Forward`: 正向传播并按 `XlinkHistoryKey::RoomTx(id)` 保存可逆快照；
    /// - `Undo` / `Redo`: 优先按 `RoomTx(id)` 精确回放快照（恢复 `#REF!` 等破坏性变更），
    ///   仅当历史未命中（例如下游工作簿在正向提交之后才打开）时回退到正向/逆向改写。
    pub(crate) fn apply_room_tx_external_ref_changes(
        &mut self,
        room_tx_id: u64,
        phase: sheetcore::sync::CellShiftPhase,
        changes: &[sheetcore::xlinks::ExternalRefChange],
    ) {
        match phase {
            sheetcore::sync::CellShiftPhase::Forward => {
                if !changes.is_empty() {
                    self.propagate_external_ref_changes_with_key(
                        changes,
                        Some(crate::app_state::XlinkHistoryKey::RoomTx(room_tx_id)),
                    );
                }
            }
            sheetcore::sync::CellShiftPhase::Undo | sheetcore::sync::CellShiftPhase::Redo => {
                let redo = matches!(phase, sheetcore::sync::CellShiftPhase::Redo);
                let replayed = self.replay_external_ref_history_by_key(
                    crate::app_state::XlinkHistoryKey::RoomTx(room_tx_id),
                    redo,
                );
                if !replayed && !changes.is_empty() {
                    self.propagate_external_ref_changes_with_key(changes, None);
                }
            }
        }
    }

    pub(crate) fn has_external_ref_candidates(&self) -> bool {
        self.workspace.tabs.iter().enumerate().any(|(ti, tab)| {
            ti != self.workspace.active_tab
                && matches!(
                    tab,
                    crate::doc_session::TabSlot::Parked(doc)
                        if doc.core.tasks.open_rx.is_none() && !doc.core.wb.links.is_empty()
                )
        })
    }

    /// 将当前工作簿上发生的结构/工作表/移动变更自动传播到同窗口已打开、且外部链接指向本工作簿的所有下游工作簿。
    pub(crate) fn propagate_external_ref_changes(
        &mut self,
        changes: &[sheetcore::xlinks::ExternalRefChange],
        source_entry_id: Option<u64>,
    ) {
        self.propagate_external_ref_changes_with_key(
            changes,
            source_entry_id.map(crate::app_state::XlinkHistoryKey::LocalEntry),
        );
    }

    /// Consume an adopted first path while the source UID still exists.
    /// No lookup by title, and no redraw-dependent switch to the recipient.
    pub(crate) fn bind_first_saved_source(&mut self, source: u64, path: &std::path::Path) {
        if !path.is_absolute() || self.app.xlink_tab_uids.is_empty() {
            return;
        }
        let mut deps = std::collections::HashSet::new();
        for (&(uid, _), &bound) in &self.app.xlink_tab_uids {
            if source == bound && uid != source {
                deps.insert(uid);
            }
        }
        if deps.is_empty() {
            return;
        }
        let mut skipped = false;
        if deps.remove(&self.doc_uid) {
            skipped |= !self.apply_first_source_path(source, path);
        }
        for i in 0..self.workspace.tabs.len() {
            let crate::doc_session::TabSlot::Parked(doc) = &self.workspace.tabs[i] else {
                continue;
            };
            if deps.remove(&doc.core.doc_uid) {
                skipped |= self.with_parked_doc_shielded(i, |app| {
                    app.apply_first_source_path(source, path)
                }) != Some(true);
            }
        }
        if skipped {
            self.status = crate::i18n::pick(
                "源工作簿已保存。部分引用簿暂不能更新来源，请在关闭前核对外部链接",
                "Source saved. Check external links before closing. Some books could not update their source.",
            ).into();
        }
    }

    fn apply_first_source_path(&mut self, source: u64, path: &std::path::Path) -> bool {
        use crate::doc_io::xlinks;
        let uid = self.doc_uid;
        let mut positions = Vec::new();
        for (i, link) in self.wb.links.iter().enumerate() {
            let key = (uid, link.index);
            if self.app.xlink_tab_uids.get(&key) != Some(&source)
                || !xlinks::pending_tab_target(link)
                || self.app.xlink_tab_gens.get(&key)
                    .is_some_and(|old| !old.matches_pending_source(source, link))
            {
                continue;
            }
            positions.push((i, link.index));
        }
        if positions.is_empty() {
            return true;
        }
        if xlinks::is_auto_xlinks_suppressed(&self.wb)
            || self.tasks.open_rx.is_some()
            || self.doc.collab.room_lost
            || self.edit_blocked_non_lock()
        {
            return false;
        }
        let Some((target, abs)) = xlinks::xlink_file_targets(self.wb.path.as_deref(), path) else {
            return false;
        };
        let replace = |links: &mut [sheetcore::xlinks::ExternalBook]| {
            for &(i, _) in &positions {
                let l = &mut links[i];
                l.target.clone_from(&target);
                l.abs = Some(abs.clone());
            }
        };
        let shared = self.net.is_some();
        let was_shared = shared && self.only_shared_or_pending_outbox_edits();
        if shared {
            let (before, removed) = self.wb.capture_external_links();
            let mut after = before.clone();
            replace(&mut after);
            let meta = SheetMetaKind::ExternalLinks {
                before, after, removed_before: removed, removed_after: removed,
            };
            if self.wb.sheet_meta_admission(0, &meta).is_err() {
                return false;
            }
            // Synchronized metadata must describe the new list. Do not claim
            // the new generation until an ordered send has been accepted.
            let old_targets: Vec<_> = positions.iter()
                .map(|&(i, _)| self.wb.links[i].target.clone()).collect();
            replace(&mut self.wb.links);
            if !self.sync_gen6_meta_after_local_change(0, meta, false) {
                for (&(i, _), old) in positions.iter().zip(old_targets) {
                    self.wb.links[i].target = old;
                    self.wb.links[i].abs = None;
                }
                return false;
            }
        } else {
            replace(&mut self.wb.links);
        }
        self.finish_post_mutation_effects(&RecalcScope::None, false, true, false, None);
        if was_shared {
            self.doc.collab.shared_cell_generation = Some((uid, self.doc_gen));
        }
        for &(_, index) in &positions {
            let key = (uid, index);
            self.app.xlink_tab_uids.insert(key, source);
            if let Some(stamp) = self.app.xlink_tab_gens.get_mut(&key) {
                stamp.note_file_target(&target, &abs);
            }
            self.app.xlink_stamps.remove(&key);
            self.app.xlink_resolved.insert(key, Some(path.to_owned()));
        }
        true
    }

    pub(crate) fn propagate_external_ref_changes_with_key(
        &mut self,
        changes: &[sheetcore::xlinks::ExternalRefChange],
        history_key: Option<crate::app_state::XlinkHistoryKey>,
    ) {
        if changes.is_empty() {
            return;
        }
        if !self.has_external_ref_candidates() {
            return;
        }

        let src_uid = self.doc_uid;
        let src_path = self.wb.path.clone();
        let src_open_path = self.tasks.open_path.clone();
        let src_title = crate::collab_session::doc_title_with_remote(
            &self.wb,
            self.tasks.open_path.as_ref(),
            self.net.as_ref(),
            false,
        );
        let prev_polling = self.workspace.polling_parked_collab;

        let mut targets: Vec<(usize, u64, Vec<usize>, Vec<usize>)> = Vec::new();
        for (ti, tab) in self.workspace.tabs.iter().enumerate() {
            if ti == self.workspace.active_tab {
                continue;
            }
            let crate::doc_session::TabSlot::Parked(doc) = tab else {
                continue;
            };
            if doc.core.tasks.open_rx.is_some()
                || doc.core.wb.links.is_empty()
                || crate::doc_io::xlinks::is_offline_binary_xlinks(&doc.core.wb)
            {
                continue;
            }
            if doc.core.net.is_some()
                && (doc.state.collab.room_lost
                    || doc.state.collab.in_snapshot
                    || !doc.state.collab.joined_doc)
            {
                continue;
            }
            let positions = crate::doc_io::xlinks::matching_link_positions_for_source(
                doc.core.doc_uid,
                doc.core.wb.path.as_deref(),
                &doc.core.wb.links,
                src_uid,
                src_path.as_deref(),
                src_open_path.as_deref(),
                &src_title,
                &self.app.xlink_tab_uids,
                &self.app.xlink_resolved,
            );
            if !positions.is_empty() {
                let link_indices = positions
                    .iter()
                    .filter_map(|&pos| doc.core.wb.links.get(pos).map(|l| l.index))
                    .collect();
                targets.push((ti, doc.core.doc_uid, positions, link_indices));
            }
        }
        if targets.is_empty() {
            return;
        }

        let mut dependents: Vec<crate::app_state::DependentXlinkRollback> = Vec::new();
        for (ti, dep_uid, positions, link_indices) in targets {
            let maybe_rb = self.with_parked_doc_shielded(ti, |dep_app| {
                let in_room = dep_app.net.is_some();
                let has_protection = dep_app.wb.protection.is_some()
                    || dep_app.wb.sheets.iter().any(|sh| sh.protection.is_some());
                let need_guard = in_room || has_protection;
                let before_wb = need_guard.then(|| dep_app.wb.clone());
                let before_links = in_room.then(|| dep_app.wb.capture_external_links());
                let was_shared_only = in_room && dep_app.only_shared_or_pending_outbox_edits();
                let need_rb = history_key.is_some();
                let owners = if need_rb {
                    positions.iter().map(|&pos| {
                        let link = &dep_app.wb.links[pos];
                        (pos,link.target.clone(),link.abs.clone())
                    }).collect()
                } else { Vec::new() };
                let apply_res = dep_app.wb.apply_external_ref_changes(
                    &positions,
                    changes,
                    need_guard,
                    need_rb,
                );
                if !apply_res.changed {
                    return None;
                }
                if !dep_app.commit_or_rollback_external_ref_mutation(
                    dep_uid,
                    &link_indices,
                    prev_polling,
                    before_wb,
                    before_links,
                    was_shared_only,
                    &apply_res,
                ) {
                    return None;
                }
                history_key.and_then(|_| {
                    apply_res
                        .rollback
                        .map(|rollback| crate::app_state::DependentXlinkRollback {
                            dep_doc_uid: dep_uid,
                            link_indices: link_indices.clone(),
                            owners,
                            rollback,
                        })
                })
            });
            if let Some(Some(dep_rb)) = maybe_rb {
                dependents.push(dep_rb);
            }
        }

        if let Some(key) = history_key
            && !dependents.is_empty()
        {
            use crate::app_state::XlinkHistoryKey::{LocalEntry,RoomTx};
            let entries = self.app.xlink_ref_history.entry(src_uid).or_default();
            entries.retain(|e| e.key != key);
            if entries.len() >= 32 {
                let retained = self.undo.retained_entry_ids();
                entries.retain(|e| match e.key {
                    LocalEntry(id) => retained.contains(&id),
                    RoomTx(_) => true,
                });
                if matches!(key, RoomTx(_)) && entries.iter().filter(|e| matches!(e.key, RoomTx(_))).count() >= 32
                    && let Some(i) = entries.iter().position(|e| matches!(e.key,RoomTx(_)))
                {
                    entries.remove(i);
                }
            }
            entries.push_back(crate::app_state::SourceXlinkHistoryEntry {
                key,dependents,applied:true,saved:false,
                at_snapshot:self.tasks.active_save_generation().map(|g| (g,false)),
            });
        }
    }

    /// 当源工作簿执行撤销或重做时，对称回放此前自动传播到下游打开工作簿的外部引用改写记录。
    pub(crate) fn replay_external_ref_history(&mut self, source_entry_id: u64, redo: bool) {
        let _ = self.replay_external_ref_history_by_key(
            crate::app_state::XlinkHistoryKey::LocalEntry(source_entry_id),
            redo,
        );
    }

    /// 按统一键（本地撤销条目或协作 RoomTx ID）回放外部引用传播历史，命中返回 `true`。
    pub(crate) fn replay_external_ref_history_by_key(
        &mut self,
        key: crate::app_state::XlinkHistoryKey,
        redo: bool,
    ) -> bool {
        let src_uid = self.doc_uid;
        let extracted = self
            .app
            .xlink_ref_history
            .get_mut(&src_uid)
            .and_then(|entries| {
                let pos = entries.iter().position(|e| e.key == key)?;
                entries.remove(pos)
            });
        let Some(mut entry) = extracted else {
            return false;
        };
        let source = self.wb.path.clone();
        self.replay_dependent_links(src_uid,source.as_deref(),&mut entry,redo);
        entry.applying(redo,self.tasks.active_save_generation());
        let entries = self.app.xlink_ref_history.entry(src_uid).or_default();
        entries.push_back(entry);
        true
    }

    fn replay_dependent_links(
        &mut self, src_uid:u64, src_path:Option<&std::path::Path>,
        entry:&mut crate::app_state::SourceXlinkHistoryEntry, redo:bool,
    ) {
        let prev_polling = self.workspace.polling_parked_collab;
        for dep in &mut entry.dependents {
            let dep_uid = dep.dep_doc_uid;
            let parked = self.workspace.tabs.iter().enumerate().position(|(i, tab)| {
                i != self.workspace.active_tab
                    && matches!(
                        tab,
                        crate::doc_session::TabSlot::Parked(doc)
                            if doc.core.doc_uid == dep_uid
                                && doc.core.tasks.open_rx.is_none()
                                && !(doc.core.net.is_some()
                                    && (doc.state.collab.room_lost
                                        || doc.state.collab.in_snapshot
                                        || !doc.state.collab.joined_doc))
                    )
            });
            let link_indices = dep.link_indices.clone();
            let rb = &mut dep.rollback;
            let mut replay = |dep_app: &mut Self| {
                // When a source has been replaced, slot 1 can still be slot 1.
                // Do not use the old positional journal for a new owner.
                if dep_app.tasks.open_rx.is_some() || dep.owners.len() != link_indices.len()
                    || !dep.owners.iter().zip(&link_indices).all(|((pos,target,abs),&idx)| {
                        let Some(link) = dep_app.wb.links.get(*pos) else { return false; };
                        if link.index != idx { return false; }
                        let bound = dep_app.app.xlink_tab_uids.get(&(dep_uid,idx)).copied();
                        if bound.is_some_and(|uid| uid != src_uid) { return false; }
                        if link.target == *target && link.abs == *abs { return true; }
                        // Permit the original document's first save or URI normalization.
                        bound == Some(src_uid) && src_path.is_some_and(|path| {
                            sheetcore::xlinks::resolve_link_target_lexical(link,dep_app.wb.path.as_deref())
                                .is_some_and(|p| crate::doc_io::xlinks::paths_match_for_xlink(&p,path))
                        })
                    })
                {
                    return;
                }
                let in_room = dep_app.net.is_some();
                let has_protection = dep_app.wb.protection.is_some()
                    || dep_app.wb.sheets.iter().any(|sh| sh.protection.is_some());
                let need_guard = in_room || has_protection;
                let before_wb = need_guard.then(|| dep_app.wb.clone());
                let before_links = in_room.then(|| dep_app.wb.capture_external_links());
                let was_shared_only = in_room && dep_app.only_shared_or_pending_outbox_edits();
                let mut rb_clone = need_guard.then(|| rb.clone());
                let replay_res = dep_app
                    .wb
                    .replay_external_ref_rollback_detailed(rb, redo, need_guard);
                if !replay_res.changed {
                    return;
                }
                if !dep_app.commit_or_rollback_external_ref_mutation(
                    dep_uid,
                    &link_indices,
                    prev_polling,
                    before_wb,
                    before_links,
                    was_shared_only,
                    &replay_res,
                ) {
                    if let Some(orig_rb) = rb_clone.take() {
                        *rb = orig_rb;
                    }
                }
            };
            if self.doc_uid == dep_uid {
                replay(self);
            } else if let Some(ti) = parked {
                let _ = self.with_parked_doc_shielded(ti,replay);
            }
        }
    }

    /// Only an explicit local discard can retract unsaved local propagation.
    /// Undo/redo already put the most recently touched entry at the back.
    pub(crate) fn discard_unsaved_source_links(&mut self, index:usize) {
        use crate::doc_session::TabSlot;
        let Some(tab)=self.workspace.tabs.get(index) else { return; };
        let (uid,source) = match tab {
            TabSlot::Active if self.net.is_none() && !self.doc.collab.room_lost =>
                (self.doc_uid,self.wb.path.clone()),
            TabSlot::Parked(t) if t.core.net.is_none() && !t.state.collab.room_lost =>
                (t.core.doc_uid,t.core.wb.path.clone()),
            _ => return,
        };
        let Some(source) = source else { return; };
        let Some(mut entries) = self.app.xlink_ref_history.remove(&uid) else { return; };
        for entry in entries.iter_mut().rev() {
            if matches!(entry.key,crate::app_state::XlinkHistoryKey::LocalEntry(_)) && entry.saved != entry.applied {
                let saved = entry.saved;
                self.replay_dependent_links(uid,Some(&source),entry,saved);
            }
        }
    }

    /// Idempotently apply a remote collaborative [`TxCollabPayload`] onto `self.wb`.
    ///
    /// - Marks the resulting commit [`TxDeliveryState::RemoteApplied`];
    /// - Never records an entry on `self.undo` and never re-broadcasts;
    /// - Skips dirtying and cache/generation bumps when replay is a duplicate no-op.
    #[allow(dead_code)]
    pub(crate) fn apply_remote_tx_payload(
        &mut self,
        payload: &TxCollabPayload,
    ) -> Result<TxCommit, TxError> {
        let commit = WorkbookTx::apply_remote_sync(&mut self.wb, payload)?;
        debug_assert_eq!(commit.delivery, TxDeliveryState::RemoteApplied);
        debug_assert!(!commit.should_record_undo());
        debug_assert!(!commit.should_broadcast());
        if !commit.is_noop() {
            self.apply_tx_effects(&commit.label, &commit.effects);
        }
        Ok(commit)
    }

    /// Receive the ordered acknowledgement before changing the note or its
    /// generated summary. The receipt only covers this single replacement.
    pub(crate) fn commit_comment_replacement(
        &mut self,
        change: crate::find_replace::CommentReplacement,
    ) -> bool {
        let (focus, edit) = change.into_parts();
        self.commit_single_comment_tx("替换批注", focus, edit)
    }

    pub(crate) fn commit_dialog_comment(
        &mut self,
        label: &str,
        change: crate::note_editor_dialog::DialogComment,
    ) -> bool {
        let (focus, edit) = change.into_parts();
        self.commit_single_comment_tx(label, focus, edit)
    }

    fn commit_single_comment_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        edit: MetaEdit,
    ) -> bool {
        let _scope = self.net.as_ref()
            .map(|_| crate::collab_session::scoped_delegated_pre_broadcast_meta());
        if !self.send_comment_diffs_ordered(edit.sheet, &edit.notes, &edit.threads, true).is_empty() {
            return false;
        }
        self.wb.apply_accepted_comments(&edit);
        self.commit_meta_tx(label, focus, edit, RecalcScope::None, false, Vec::new());
        true
    }

    /// Commit a pre-applied `MetaEdit` as a unified `Entry::Tx(TxDelta::Meta)` through
    /// [`Self::finalize_local_commit`], broadcasting any collaborative `SheetMetaKind` items.
    pub(crate) fn commit_meta_tx(
        &mut self,
        label: impl Into<String>,
        focus: (usize, u32, u32),
        edit: MetaEdit,
        recalc: RecalcScope,
        invalidate_render_caches: bool,
        sync_kinds: Vec<(usize, SheetMetaKind)>,
    ) -> u64 {
        if edit.is_empty() && sync_kinds.is_empty() {
            let _ = crate::collab_session::take_delegated_pre_broadcast_meta();
            return 0;
        }
        let pre_broadcast_meta = crate::collab_session::take_delegated_pre_broadcast_meta();
        let meta_cov = Self::meta_edit_delegated_coverage(&edit, &sync_kinds, pre_broadcast_meta);
        let prev_gen = self.doc_gen;
        let chained_post_commit =
            crate::collab_session::has_armed_delegated_post_commit_sync(self.doc_uid, prev_gen);
        let sync_kinds_valid = sync_kinds.iter().all(|(si, kind)| kind.valid(*si));
        let delegated_eligible = meta_cov.is_some()
            && sync_kinds_valid
            && self.tasks.saving.is_none()
            && self.is_delegated_or_live_remote_guest()
            && (self.only_shared_or_pending_outbox_edits() || chained_post_commit);
        let label = label.into();
        let sheet = edit.sheet;
        let effects = TxEffects {
            invalidate_deps: matches!(recalc, RecalcScope::Full),
            recalc,
            invalidate_render_caches,
            touched_sheets: vec![sheet],
            ..TxEffects::default()
        };
        let delivery = self.local_tx_delivery_state();
        let commit = TxCommit::from_meta(label, focus, edit)
            .with_effects(effects)
            .with_meta_sync(sync_kinds)
            .with_delivery(delivery);
        let entry_id = self
            .finalize_local_commit(
                commit,
                LocalCommitOptions {
                    broadcast_collab: true,
                    ..LocalCommitOptions::local_only()
                },
            )
            .entry_id;
        if entry_id > 0
            && delegated_eligible
            && let Some((touches_layout, touches_notes, touches_links)) = meta_cov
        {
            if touches_layout {
                self.mark_sheet_layout_synced(sheet, true);
            }
            if touches_notes
                && let Some(sh) = self.wb.sheets.get(sheet)
            {
                crate::collab_session::mark_sheet_notes_synced(
                    self.doc_uid,
                    sh,
                    &mut self.doc.collab,
                    true,
                );
            }
            if touches_links
                && let Some(sh) = self.wb.sheets.get(sheet)
            {
                crate::collab_session::mark_sheet_hyperlinks_synced(
                    self.doc_uid,
                    sh,
                    &mut self.doc.collab,
                    true,
                );
            }
            if chained_post_commit {
                crate::collab_session::advance_delegated_post_commit_sync_gen(
                    self.doc_uid,
                    prev_gen,
                    self.doc_gen,
                );
            } else {
                let _ = self.certify_delegated_edit(false);
            }
        }
        entry_id
    }

    fn meta_edit_delegated_coverage(
        edit: &MetaEdit,
        sync_kinds: &[(usize, SheetMetaKind)],
        pre_broadcast_meta: bool,
    ) -> Option<(bool, bool, bool)> {
        let MetaEdit {
            sheet,
            page_breaks,
            col_widths,
            row_heights,
            row_height_auto,
            hidden_rows_user,
            row_ranges,
            hidden_cols,
            notes,
            threads,
            ignored_errors,
            cf,
            filter,
            filter_table,
            filter_hidden_explicit: _,
            filter_adv_flags: _,
            tables,
            outline,
            rich,
            dv,
            hyperlinks,
            sparklines,
            names,
            kinds,
            batch_tab_colors,
        } = edit;
        if page_breaks.is_some()
            || row_ranges.is_some()
            || !ignored_errors.is_empty()
            || cf.is_some()
            || filter.is_some()
            || filter_table.is_some()
            || tables.is_some()
            || outline.is_some()
            || !rich.is_empty()
            || dv.is_some()
            || sparklines.is_some()
            || names.is_some()
            || !kinds.is_empty()
            || !batch_tab_colors.is_empty()
        {
            return None;
        }
        let has_col_w = !col_widths.is_empty();
        let has_row_h = !row_heights.is_empty() || !row_height_auto.is_empty();
        let has_hid_r = !hidden_rows_user.is_empty();
        let has_hid_c = !hidden_cols.is_empty();
        let has_notes = !notes.is_empty() || !threads.is_empty();
        let has_links = !hyperlinks.is_empty();
        if !(has_col_w || has_row_h || has_hid_r || has_hid_c || has_notes || has_links) {
            return None;
        }
        let has_sync = |pred: fn(&SheetMetaKind) -> bool| {
            sync_kinds.iter().any(|(si, k)| *si == *sheet && pred(k))
        };
        let col_w_ok = !has_col_w || has_sync(|k| matches!(k, SheetMetaKind::ColWidths(_)));
        let row_h_ok = !has_row_h
            || has_sync(|k| matches!(k, SheetMetaKind::RowHeights(_) | SheetMetaKind::RowHeightsAuto(_)));
        let hid_r_ok = !has_hid_r || has_sync(|k| matches!(k, SheetMetaKind::HiddenRows(_)));
        let hid_c_ok = !has_hid_c || has_sync(|k| matches!(k, SheetMetaKind::HiddenCols(_)));
        let notes_ok = !has_notes
            || pre_broadcast_meta
            || has_sync(|k| {
                matches!(
                    k,
                    SheetMetaKind::Note { .. }
                        | SheetMetaKind::Thread { .. }
                        | SheetMetaKind::ThreadChange { .. }
                        | SheetMetaKind::ThreadReply { .. }
                        | SheetMetaKind::ThreadResolve { .. }
                )
            });
        let links_ok = !has_links || has_sync(|k| matches!(k, SheetMetaKind::Hyperlink { .. }));
        if col_w_ok && row_h_ok && hid_r_ok && hid_c_ok && notes_ok && links_ok {
            let touches_layout = has_col_w || has_row_h || has_hid_r || has_hid_c;
            Some((touches_layout, has_notes, has_links))
        } else {
            None
        }
    }

    /// Unified M6-clean local commit + Gen 6 collaborative sync entry for peer-equality
    /// worksheet and workbook metadata (`Freeze`, `PageSetup`, `Outline`, `Sparklines`,
    /// `TabColor`, `Scenarios`, `IgnoredErrors`, `SheetView`, `SheetProtection`,
    /// `WorkbookProtection`, `ClearOpenPassword`, `CalcSettings`).
    pub(crate) fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: impl Into<String>,
        kind: SheetMetaKind,
    ) -> Result<bool, String> {
        let is_guest = self.is_collab_guest();
        if let Some(net) = self.net.as_ref() {
            if kind.requires_gen6_sync() {
                if self.doc.collab.room_lost
                    || !net.is_live()
                    || (!net.hosting && !self.doc.collab.joined_doc)
                {
                    let msg = "协作连接尚未就绪或已中断，暂无法同步此设置".to_string();
                    self.set_status_warn(msg.clone());
                    return Err(msg);
                }
                if !net.supports_peer_eq_meta() {
                    let msg = "当前协作房间存在旧版客户端，暂不支持实时同步此设置，请升级客户端后再试"
                        .to_string();
                    self.set_status_warn(msg.clone());
                    return Err(msg);
                }
            }
            if !net.can_send_peer_eq_meta(sheet, &kind) {
                let msg = "该工作表或工作簿设置超出协作同步单帧限制或连接不可用，已取消修改"
                    .to_string();
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
        }
        if let Err(err) = self.wb.sheet_meta_admission(sheet, &kind) {
            self.set_status_warn(err);
            return Err(err.to_owned());
        }
        if matches!(kind, SheetMetaKind::ClearOpenPassword { .. }) && is_guest {
            if !self.send_ordered_sheet_meta(0, kind) {
                let msg = "发送取消打开密码请求失败，请检查协作连接".to_string();
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
            self.status = "已向主持人发送取消打开密码请求…".into();
            return Ok(true);
        }
        let was_shared_only = self.only_shared_cell_edits();
        let layout_ok_before = self
            .wb
            .sheets
            .get(sheet)
            .is_some_and(|sh| !sh.layout_dirty || self.sheet_layout_is_synced(sh));
        let needs_recalc = self.wb.meta_kind_needs_recalc(&kind);
        let Some(edit) = self.wb.apply_local_sheet_meta(sheet, &kind) else {
            return Ok(false);
        };
        if matches!(kind, SheetMetaKind::SheetProtection { .. }) {
            if let Some(identity) = self.wb.sheets.get(sheet).map(|sh| sh.identity) {
                self.doc
                    .analysis
                    .range_grants
                    .retain(|(doc, sid, _)| (*doc, *sid) != (self.doc_uid, identity));
                self.doc
                    .collab
                    .peer_range_grants
                    .retain(|&(_, sid), _| sid != identity);
            }
        }
        if let SheetMetaKind::SheetView {
            show_gridlines,
            show_headings,
        } = &kind
        {
            if sheet == self.sheet_idx {
                self.doc.view.show_gridlines = *show_gridlines;
                self.doc.view.show_headings = *show_headings;
            }
        }
        if let SheetMetaKind::CalcSettings { after, .. } = &kind {
            self.doc.calc.manual_calc = after.calc_manual;
        }
        let focus = (
            sheet.min(self.wb.sheets.len().saturating_sub(1)),
            self.sel.0,
            self.sel.1,
        );
        let recalc = if needs_recalc {
            RecalcScope::Full
        } else {
            RecalcScope::None
        };
        let _ = self.commit_meta_tx(label, focus, edit, recalc, true, vec![(sheet, kind.clone())]);
        if self.net.is_some() {
            self.mark_peer_eq_meta_synced(sheet, &kind, layout_ok_before);
            if was_shared_only {
                self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
            }
        }
        Ok(true)
    }

    /// Atomically update worksheet tab colors across multiple worksheets as a single
    /// 1-step Undo/Redo transaction with Gen-6 collaborative `TabColor` synchronization.
    pub(crate) fn commit_batch_tab_colors(
        &mut self,
        updates: &[(usize, Option<[u8; 3]>)],
        label: impl Into<String>,
    ) -> Result<usize, String> {
        let mut seen = std::collections::HashSet::with_capacity(updates.len());
        let mut planned: Vec<(usize, u64, Option<[u8; 3]>, Option<[u8; 3]>, SheetMetaKind, bool)> =
            Vec::new();
        for &(si, after) in updates {
            if !seen.insert(si) {
                continue;
            }
            let Some(sh) = self.wb.sheets.get(si) else {
                return Err("目标工作表无效，未执行操作".into());
            };
            let before = sh.tab_color;
            if before == after {
                continue;
            }
            let kind = SheetMetaKind::TabColor { before, after };
            if let Err(err) = self.wb.sheet_meta_admission(si, &kind) {
                self.set_status_warn(err);
                return Err(err.to_owned());
            }
            let layout_ok_before = !sh.layout_dirty || self.sheet_layout_is_synced(sh);
            planned.push((si, sh.identity, before, after, kind, layout_ok_before));
        }
        if planned.is_empty() {
            return Ok(0);
        }
        if let Some(net) = self.net.as_ref() {
            if self.doc.collab.room_lost
                || !net.is_live()
                || (!net.hosting && !self.doc.collab.joined_doc)
            {
                let msg = "协作连接尚未就绪或已中断，暂无法同步此设置".to_string();
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
            if !net.supports_peer_eq_meta() {
                let msg = "当前协作房间存在旧版客户端，暂不支持实时同步此设置，请升级客户端后再试"
                    .to_string();
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
            for &(si, _, _, _, ref kind, _) in &planned {
                if !net.can_send_peer_eq_meta(si, kind) {
                    let msg = "该工作表或工作簿设置超出协作同步单帧限制或连接不可用，已取消修改"
                        .to_string();
                    self.set_status_warn(msg.clone());
                    return Err(msg);
                }
            }
        }
        let was_shared_only = self.only_shared_cell_edits();
        let mut batch_tab_colors = Vec::with_capacity(planned.len());
        let mut sync_kinds = Vec::with_capacity(planned.len());
        for &(si, sid, before, after, ref kind, _) in &planned {
            let _ = self.wb.apply_local_sheet_meta(si, kind);
            batch_tab_colors.push((si, sid, before, after));
            sync_kinds.push((si, kind.clone()));
        }
        let primary_sheet = planned[0].0;
        let focus = (
            self.sheet_idx.min(self.wb.sheets.len().saturating_sub(1)),
            self.sel.0,
            self.sel.1,
        );
        let edit = MetaEdit {
            sheet: primary_sheet,
            batch_tab_colors,
            ..MetaEdit::default()
        };
        let _ = self.commit_meta_tx(label, focus, edit, RecalcScope::None, true, sync_kinds);
        if self.net.is_some() {
            for &(si, _, _, _, ref kind, layout_ok_before) in &planned {
                self.mark_peer_eq_meta_synced(si, kind, layout_ok_before);
            }
            if was_shared_only {
                self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
            }
        }
        Ok(planned.len())
    }

    /// Broadcast and record delegated-save coverage for a Gen 6 peer-equality metadata delta
    /// already applied locally to `self.wb` (external links, CSV sources, legacy CSE arrays).
    pub(crate) fn sync_gen6_meta_after_local_change(
        &mut self,
        sheet: usize,
        kind: SheetMetaKind,
        was_shared_only: bool,
    ) -> bool {
        let Some(net) = self.net.as_ref() else {
            return false;
        };
        if self.doc.collab.room_lost
            || !net.is_live()
            || (!net.hosting && !self.doc.collab.joined_doc)
            || !net.supports_peer_eq_meta()
            || !net.can_send_peer_eq_meta(sheet, &kind)
        {
            return false;
        }
        let sent = self.send_ordered_sheet_meta(sheet, kind.clone());
        if sent {
            self.mark_peer_eq_meta_synced(sheet, &kind, true);
            if was_shared_only {
                self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
            }
        }
        sent
    }

    /// Atomically break the `i`-th (0-based) external link via [`TxIntent::BreakLink`],
    /// making the operation fully reversible across Undo/Redo (`wb.links`, `wb.names`,
    /// frozen cells, detached dynamic spill tails, CF/DV, `xlink_*` tracking maps, and collab sync).
    pub(crate) fn execute_break_link_tx(&mut self, i: usize) -> Option<(String, usize)> {
        if i >= self.wb.links.len() || self.edit_blocked() {
            return None;
        }
        let en = crate::i18n::is_en();
        let break_lbl = crate::i18n::pick("断开外部链接", "Break External Link");
        let affected_by_sheet = sheetcore::xlinks::break_link_affected_cells(&self.wb, i);
        for (si, coords) in &affected_by_sheet {
            if !self.write_preflight_on(*si, coords, break_lbl) {
                return None;
            }
        }
        let uid = self.doc_uid;
        let link_idx = self.wb.links[i].index;
        let name = sheetcore::xlinks::label(&self.wb.links[i]);
        let before_links = self.wb.capture_external_links();
        if (self.net.is_some() || self.doc.collab.room_lost)
            && (self.doc.collab.room_lost
                || self.net.as_ref().is_some_and(|n| n.supports_paste_arrays_links())
                || sheetcore::xlinks::break_link_changes_names_or_rules(&self.wb, i))
        {
            return self.submit_room_break_link(i).map(|converted| (name, converted));
        }
        if let Some(reason) = self.break_link_room_conflict(i, &before_links) {
            self.status = reason;
            return None;
        }
        let was_shared = self.only_shared_cell_edits();
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let Ok((_entry_id, _effects)) = self.execute_local_tx(
            TxIntent::BreakLink { link_idx: i },
            Some("断开外部链接".into()),
            focus,
        ) else {
            return None;
        };
        let converted = self.undo.last_break_link_converted().unwrap_or(0);
        let old_max = self.wb.links.len() + 1;
        self.app.xlink_stamps.remove(&(uid, link_idx));
        self.app.xlink_resolved.remove(&(uid, link_idx));
        self.app.xlink_tab_gens.remove(&(uid, link_idx));
        self.app.xlink_tab_uids.remove(&(uid, link_idx));
        for k in (link_idx + 1)..=old_max {
            if let Some(v) = self.app.xlink_stamps.remove(&(uid, k)) {
                self.app.xlink_stamps.insert((uid, k - 1), v);
            }
            if let Some(v) = self.app.xlink_resolved.remove(&(uid, k)) {
                self.app.xlink_resolved.insert((uid, k - 1), v);
            }
            if let Some(v) = self.app.xlink_tab_gens.remove(&(uid, k)) {
                self.app.xlink_tab_gens.insert((uid, k - 1), v);
            }
            if let Some(v) = self.app.xlink_tab_uids.remove(&(uid, k)) {
                self.app.xlink_tab_uids.insert((uid, k - 1), v);
            }
        }
        self.app.xlink_bg_rx = None;
        self.set_deps(sheetcore::formula::deps::Deps::build(&self.wb).into());
        self.doc.calc.deps_built = true;
        self.sync_external_links_meta(before_links, was_shared);
        self.status = if en {
            format!("Broke link to {name} and converted {converted} formula(s) to values")
        } else {
            format!("已断开 {name}，并将 {converted} 处公式转为当前数值")
        };
        Some((name, converted))
    }

    /// Names, rules and calculated columns change together with the link, so the whole edit is
    /// one room transaction. Nothing is written until the host confirms it.
    fn submit_room_break_link(&mut self, i: usize) -> Option<usize> {
        if self.doc.collab.room_lost || self.net.as_ref().is_none_or(|n| !n.is_live()) {
            self.status = crate::i18n::pick(
                "协作会话已关闭，未断开链接",
                "The shared session has ended. The link was not broken",
            )
            .into();
            return None;
        }
        let mut draft = self.wb.clone();
        let converted = sheetcore::xlinks::break_link(&mut draft, i);
        let Some(patch) = sheetcore::cell_shift_patch::ConditionalPastePatch::between_broken_link(
            &self.wb,
            &draft,
            self.sheet_idx,
            i,
        ) else {
            self.status = crate::i18n::pick(
                "断开该链接涉及的内容超出协作事务范围，请退出共享后再操作",
                "Breaking this link changes too much for a shared session. Leave it to break this link",
            )
            .into();
            return None;
        };
        let Ok(id) = getrandom::u64() else {
            self.status = crate::i18n::pick(
                "无法创建协作事务，请重试",
                "Cannot create the shared edit. Try again",
            )
            .into();
            return None;
        };
        self.queue_room_paste(
            id,
            sheetcore::sync::CellShiftPhase::Forward,
            std::sync::Arc::new(sheetcore::tx::RoomTxPatch::ConditionalPaste(patch)),
            None,
        )
        .then_some(converted)
    }

    /// Members receive the changed cells and the new link list, nothing else.
    fn break_link_room_conflict(
        &self,
        i: usize,
        before: &(Vec<sheetcore::xlinks::ExternalBook>, bool),
    ) -> Option<String> {
        if self.net.is_none() && !self.doc.collab.room_lost {
            return None;
        }
        let mut after = before.0.clone();
        after.remove(i);
        for (k, link) in after.iter_mut().enumerate() {
            link.index = k + 1;
        }
        let kind = SheetMetaKind::ExternalLinks {
            before: before.0.clone(),
            after,
            removed_before: before.1,
            removed_after: true,
        };
        let sendable = !self.doc.collab.room_lost
            && self.net.as_ref().is_some_and(|n| n.can_send_peer_eq_meta(0, &kind));
        (!sendable).then(|| {
            crate::i18n::pick(
                "当前协作房间无法同步外部链接变更，请退出共享后再断开链接",
                "This shared session cannot sync external links. Leave it to break this link",
            ).into()
        })
    }

    pub(crate) fn sync_external_links_meta(
        &mut self,
        before: (Vec<sheetcore::xlinks::ExternalBook>, bool),
        was_shared_only: bool,
    ) -> bool {
        let (after, removed_after) = self.wb.capture_external_links();
        if before.0 == after && before.1 == removed_after {
            return false;
        }
        self.sync_gen6_meta_after_local_change(
            0,
            SheetMetaKind::ExternalLinks {
                before: before.0,
                after,
                removed_before: before.1,
                removed_after,
            },
            was_shared_only,
        )
    }

    pub(crate) fn sync_external_sources_meta(
        &mut self,
        before: Vec<sheetcore::external::Source>,
        was_shared_only: bool,
    ) -> bool {
        let after = self.wb.capture_external_sources();
        if before == after {
            return false;
        }
        self.sync_gen6_meta_after_local_change(
            0,
            SheetMetaKind::ExternalSources { before, after },
            was_shared_only,
        )
    }

    /// Style changes affect cached numeric results at display precision.
    /// Use the ordinary host effects once, without creating a local undo step
    /// or sending generated array elements back to the author.
    pub(crate) fn finish_remote_style_batch(&mut self) {
        let scope = if self.wb.precision_as_displayed {
            RecalcScope::Full
        } else {
            with_style_readers(&self.wb, &self.doc.calc, RecalcScope::None)
        };
        self.finish_post_mutation_effects(&scope, false, true, false, None);
    }

    /// Check the exact metadata transition before installing a CSE or a data table.
    /// A formula-only replacement at the same registration needs no metadata packet.
    pub(crate) fn preflight_array_registration(
        &mut self,
        registration: &sheetcore::undo::ArrayEdit,
        feature: &str,
    ) -> Result<Vec<(sheetcore::CellRef, sheetcore::transfer::Rect)>, String> {
        let sheet = registration.sheet;
        let before = sheetcore::tx::canonical_legacy_arrays(&registration.before);
        let after = sheetcore::tx::canonical_legacy_arrays(&registration.after);
        if before == after {
            return Ok(before);
        }
        let kind = SheetMetaKind::LegacyArrays { before: before.clone(), after };
        if self.doc.collab.room_lost
            || self.net.as_ref().is_some_and(|net| !net.is_live() || (!net.hosting && !self.doc.collab.joined_doc))
        {
            let msg = format!("协作连接尚未就绪或已中断，暂无法同步{feature}");
            self.set_status_warn(msg.clone());
            return Err(msg);
        }
        if let Some(net) = self.net.as_ref() {
            if !net.supports_peer_eq_meta() {
                let msg = format!("当前协作房间存在旧版客户端，暂不支持实时同步{feature}，请升级客户端后再试");
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
            if !net.can_send_peer_eq_meta(sheet, &kind) {
                let msg = format!("{feature}数组区域超出协作同步单帧限制或连接不可用，已取消修改");
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
        }
        if let Err(err) = self.wb.sheet_meta_admission(sheet, &kind) {
            self.set_status_warn(err);
            return Err(err.to_owned());
        }
        Ok(before)
    }

    /// The editor evaluates the formula before sending its room operations,
    /// sharing the interactive deadline with the dependency refresh.
    pub(crate) fn commit_editor_array_tx(
        &mut self,
        action: sheetcore::undo::Action,
        refs: sheetcore::undo::MoveReferences,
        runs: sheetcore::undo::NoteUndoEdit,
    ) {
        self.commit_action_with_refs_and_sync(
            action, Some(runs), refs, true, RecalcScope::None, true, &[], false,
        );
    }

    pub(crate) fn sync_legacy_arrays_meta(
        &mut self,
        sheet: usize,
        before: Vec<(sheetcore::model::CellRef, (u32, u32, u32, u32))>,
        was_shared_only: bool,
    ) -> bool {
        let Some(after) = self.wb.capture_legacy_arrays_canonical(sheet) else {
            return false;
        };
        if before == after {
            return true;
        }
        self.sync_gen6_meta_after_local_change(
            sheet,
            SheetMetaKind::LegacyArrays { before, after },
            was_shared_only,
        )
    }

    /// Atomically commit pre-evaluated Data Table cells and legacy array registration as one
    /// single undoable `TxIntent::DataTable` transaction, preflighting target-sheet access
    /// (`AccessRequirements` + `preflight_access`), pivots, merges, filter-hidden rows, CSE
    /// array indivisibility, and collaborative `LegacyArrays` admission before mutating any state.
    pub(crate) fn execute_data_table_tx(
        &mut self,
        sheet: usize,
        out_rect: (u32, u32, u32, u32),
        cells: Vec<((u32, u32), sheetcore::model::Cell)>,
        label: &str,
    ) -> Result<bool, String> {
        let (or1, oc1, or2, oc2) = out_rect;
        if sheet >= self.wb.sheets.len() {
            let msg = "目标工作表不存在".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        if or1 > or2
            || oc1 > oc2
            || or2 >= sheetcore::sync::MAX_ROWS
            || oc2 >= sheetcore::sync::MAX_COLS
            || cells.iter().any(|&((r, c), _)| {
                r >= sheetcore::sync::MAX_ROWS || c >= sheetcore::sync::MAX_COLS
            })
        {
            let msg = "模拟运算表输出区域坐标无效".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        let mut req = AccessRequirements::for_sheet(sheet).with_content_rect(out_rect);
        for &(pos, _) in &cells {
            if pos.0 < or1 || pos.0 > or2 || pos.1 < oc1 || pos.1 > oc2 {
                req.content_cells.push(pos);
            }
        }
        if self.preflight_access(&req, label).is_err() {
            return Err(self.status.clone());
        }
        if self.rect_overlaps_any_pivot(sheet, out_rect)
            || cells
                .iter()
                .any(|&((r, c), _)| self.rect_overlaps_any_pivot(sheet, (r, c, r, c)))
        {
            let msg = format!("不能修改数据透视表结果，不能{label}");
            self.status = msg.clone();
            return Err(msg);
        }
        {
            let sh = self.wb.sheet(sheet);
            if !sh.merges.overlapping_rect(or1, oc1, or2, oc2).is_empty()
                || cells
                    .iter()
                    .any(|&((r, c), _)| sh.merges.at(r, c).is_some())
            {
                let msg = format!("不能在合并单元格区域内{label}");
                self.status = msg.clone();
                return Err(msg);
            }
            if sh.hidden_rows.intersects_range(or1, or2)
                || cells.iter().any(|&((r, _), _)| sh.hidden_rows.contains(&r))
            {
                let msg = format!("目标区域包含筛选隐藏行，不能{label}");
                self.status = msg.clone();
                return Err(msg);
            }
        }
        let registration = sheetcore::undo::ArrayEdit::plan_registration(sheet, self.wb.sheet(sheet), out_rect)
            .map_err(|why| {
                self.status = format!("{why}，不能{label}");
                self.status.clone()
            })?;
        self.preflight_array_registration(&registration, "模拟运算表")?;
        let intent = TxIntent::DataTable {
            sheet,
            out_rect,
            cells,
        };
        if self.net.is_some() || self.doc.collab.room_lost {
            if self.doc.collab.room_lost || sheet != self.sheet_idx {
                return Err("协作连接或目标工作表已改变，未写入模拟运算表".into());
            }
            let mut draft = self.wb.clone();
            let commit = WorkbookTx::execute_with_label(
                &mut draft, intent, Some(label.to_owned()), (sheet, or1, oc1),
            ).map_err(|e| e.message().to_owned())?;
            if commit.is_noop() { return Ok(false); }
            return if self.submit_room_paste_draft(draft, false, false) {
                Ok(true)
            } else {
                Err(self.status.clone())
            };
        }
        match self.execute_local_tx(intent, Some(label.to_owned()), (sheet, or1, oc1)) {
            Ok(_) => Ok(true),
            Err(TxError::NoOp) => Ok(false),
            Err(err) => Err(format!("提交模拟运算表失败：{err:?}")),
        }
    }

    pub(crate) fn external_links_covered_for_collab(&self) -> bool {
        match self.doc.collab.synced_external_links.as_ref() {
            Some((uid, links, removed)) => {
                *uid == self.doc_uid
                    && *links == self.wb.links
                    && *removed == self.wb.links_removed
            }
            None => !self.wb.links.iter().any(|l| l.refreshed) && !self.wb.links_removed,
        }
    }

    /// Commit a pre-applied rich-text cell batch as a unified `Entry::Tx(TxDelta::CellBatch)`
    /// through [`Self::finalize_local_commit`].
    pub(crate) fn commit_rich_cell_batch_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        deltas: Vec<CellDelta>,
        rich: Vec<CellRichDelta>,
    ) -> u64 {
        if deltas.is_empty() && rich.is_empty() {
            return 0;
        }
        let mut sheets: Vec<_> = deltas
            .iter()
            .map(|d| d.sheet)
            .chain(rich.iter().map(|d| d.sheet))
            .collect();
        sheets.sort_unstable();
        sheets.dedup();
        let sheet_ids = sheets
            .iter()
            .map(|&si| (si, self.wb.sheet(si).identity))
            .collect();
        let effects = TxEffects {
            invalidate_render_caches: true,
            revision_deltas: deltas.clone().into(),
            touched_sheets: sheets,
            ..TxEffects::default()
        };
        let delivery = self.local_tx_delivery_state();
        let commit = TxCommit::from_cell_batch(
            label,
            focus,
            deltas,
            sheet_ids,
            rich,
            Vec::new(),
            self.wb.precision_as_displayed,
        )
        .with_effects(effects)
        .with_delivery(delivery);
        self.finalize_local_commit(commit, LocalCommitOptions::local_only())
            .entry_id
    }

    /// Commit a pre-applied `ChartUndoEdit` as a unified `Entry::Tx(TxDelta::Chart)`
    /// through [`Self::finalize_local_commit`].
    pub(crate) fn commit_chart_tx(
        &mut self,
        label: impl Into<String>,
        focus: (usize, u32, u32),
        edit: ChartUndoEdit,
    ) -> u64 {
        let sheet = edit.sheet;
        let effects = TxEffects {
            invalidate_render_caches: true,
            touched_sheets: vec![sheet],
            ..TxEffects::default()
        };
        let delivery = self.local_tx_delivery_state();
        let commit = TxCommit::from_chart(label, focus, edit)
            .with_effects(effects)
            .with_delivery(delivery);
        let entry_id = self
            .finalize_local_commit(commit, LocalCommitOptions::local_only())
            .entry_id;
        if self
            .net
            .as_ref()
            .is_some_and(|n| !n.supports_canvas_object_tx())
            && !self.doc.collab.room_lost
        {
            self.set_status_warn("房间中有旧版本成员，图表修改仅保留在本机，暂不会同步给其他成员");
            self.set_notice(crate::NoticeBanner {
                level: crate::NoticeLevel::Warn,
                title: "图表修改仅保留在本机".into(),
                detail: "当前房间存在旧版本客户端，图表的新增、编辑、移动与删除暂不会同步给协作成员；请所有成员升级到最新版以开启完整图表协同。".into(),
                actions: Vec::new(),
                tag: Some("collab_chart_local_only"),
                target_doc_uid: Some(self.doc_uid),
            });
        }
        entry_id
    }

    pub(crate) fn commit_confirmed_external_pivot(&mut self, edit: PivotUndoEdit, anchor: (u32, u32)) -> u64 {
        let focus = (edit.target_sheet, anchor.0, anchor.1);
        let mut commit = TxCommit::from_pivot(sheetcore::pivot_sync::EXTERNAL_DELETE, focus, edit)
            .with_delivery(self.local_tx_delivery_state());
        commit.effects.recalc = sheetcore::tx::RecalcScope::Full;
        commit.effects.invalidate_deps = true;
        self.finalize_local_commit(commit, LocalCommitOptions::local_only()).entry_id
    }

    /// Commit a pre-applied `PivotUndoEdit` as a unified `Entry::Tx(TxDelta::Pivot)`
    /// through [`Self::finalize_local_commit`] (including coordinate-epoch & transient
    /// pivot popup cleanup when `!edit.inserted_sheets.is_empty()`).
    ///
    /// Check [`Self::pivot_edit_refused`] afterwards: a refused edit has been taken back, together
    /// with any new sheet, and `status` holds the reason.
    pub(crate) fn commit_pivot_tx(
        &mut self,
        label: impl Into<String>,
        focus: (usize, u32, u32),
        edit: PivotUndoEdit,
    ) -> u64 {
        let (edit, drafts) = self.suspend_pivot_drafts(edit);
        let label = label.into();
        let was_shared_only = self.only_shared_cell_edits();
        let sync_payload = (self.net.is_some() || self.doc.collab.room_lost).then(|| {
            let patch = sheetcore::pivot_sync::PivotSyncPatch::from_undo_edit(
                &label, &edit, &self.wb, true,
            );
            let base_sheets = Self::pre_pivot_sheet_names(&self.wb, &patch, &[]);
            (patch, base_sheets)
        });
        // A literal move cannot fall back to an unrelated refresh. Refuse
        // before history, sheet remapping, or any network effect on either role.
        if let Some((patch, _)) = &sync_payload
            && edit.pivots_after.iter().any(|after| edit.pivots_before.iter().any(|before| {
                before.id == after.id && (before.anchor != after.anchor || before.target_sheet != after.target_sheet)
            }))
            && (!patch.wire_valid() || !patch.fits_wire_limit())
        {
            self.wb.revert_pivot_edit(edit);
            self.resume_pivot_drafts(drafts);
            self.doc.collab.shift_intro.pivot_refused = true;
            self.status = "移动后的透视表及关联公式超过共享上限，已保留原位置".into();
            return 0;
        }
        let delivery = self.local_tx_delivery_state();
        let commit = TxCommit::from_pivot(label, focus, edit).with_delivery(delivery);
        let entry_id = self
            .finalize_local_commit(commit, LocalCommitOptions::local_only())
            .entry_id;
        self.doc.collab.shift_intro.pivot_refused = false;
        if let Some((patch, base_sheets)) = sync_payload {
            self.broadcast_pivot_sync(patch, base_sheets, was_shared_only);
        }
        self.resume_pivot_drafts(drafts);
        entry_id
    }

    /// Commit a pre-applied structural/layout snapshot pair as a unified
    /// `Entry::Tx(TxDelta::Structure)` through [`Self::finalize_local_commit`].
    pub(crate) fn commit_structure_tx(
        &mut self,
        label: impl Into<String>,
        focus: (usize, u32, u32),
        before: StructureSnapshot,
        after: StructureSnapshot,
        effects: TxEffects,
    ) -> u64 {
        let delivery = self.local_tx_delivery_state();
        let commit =
            TxCommit::from_structure(label, focus, before, after, effects).with_delivery(delivery);
        self.finalize_local_commit(commit, LocalCommitOptions::local_only())
            .entry_id
    }

    /// Commit a pre-applied `Action` (cell deltas, merges, shapes, pictures) through
    /// the unified app commit funnel: optionally records per-sheet revision deltas,
    /// pushes onto `self.undo`, and runs unified post-commit side effects.
    pub(crate) fn commit_cell_action_tx(
        &mut self,
        action: sheetcore::undo::Action,
        record_revision: bool,
        recalc: RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64> {
        self.commit_action_with_refs_and_sync(
            action,
            None,
            sheetcore::undo::MoveReferences::default(),
            record_revision,
            recalc,
            invalidate_render_caches,
            &[],
            false,
        )
    }

    /// An offline grouped style change can contain row/column defaults as
    /// well as sparse explicit overrides. Record only the sheets that changed.
    pub(crate) fn commit_grouped_styles_tx(
        &mut self,
        label: &str,
        before: &[(usize, sheetcore::Sheet)],
        focus: (usize, u32, u32),
    ) -> Option<(u64, Vec<usize>)> {
        self.commit_grouped_snapshots_tx(label, before, focus, false)
    }

    pub(crate) fn commit_grouped_snapshots_tx(
        &mut self,
        label: &str,
        before: &[(usize, sheetcore::Sheet)],
        focus: (usize, u32, u32),
        clear_inputs: bool,
    ) -> Option<(u64, Vec<usize>)> {
        for (si, sheet) in before {
            self.wb.normalize_displayed_sheet_formats(*si, sheet);
        }
        let (id, mut effects) = self
            .undo
            .commit_grouped_styles(label, before, &self.wb, focus)?;
        if clear_inputs {
            effects.recalc = RecalcScope::Full;
            effects.invalidate_deps = true;
            effects.invalidate_render_caches = true;
            if self.doc.audit.audit_state.tracking_active(&self.wb) {
                let cells = before.iter()
                    .map(|(si, sh)| self.audit_note_local_cow_cells_only(*si, sh))
                    .sum();
                self.tasks.last_cow_audit_undo = Some((id, cells));
            }
        }
        effects.recalc = with_style_readers(&self.wb, &self.doc.calc, effects.recalc);
        self.apply_tx_effects(label, &effects);
        Some((id, effects.touched_sheets))
    }

    /// Commit a large single-sheet CoW batch (`before_sheet` vs live `self.wb.sheet(sheet_idx)`)
    /// through the unified app commit funnel, returning `None` with zero side effects when
    /// `before_sheet` and the live sheet have no differences.
    pub(crate) fn commit_cow_batch_tx(
        &mut self,
        label: impl Into<String>,
        sheet_idx: usize,
        before_sheet: &sheetcore::Sheet,
        focus: (usize, u32, u32),
        recalc: RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64> {
        let label = label.into();
        let recalc = if self.wb.normalize_displayed_sheet_formats(sheet_idx, before_sheet) {
            RecalcScope::Full
        } else {
            recalc
        };
        let before_id = self.undo.top_undo_id();
        self.undo.push_cow_batch(
            label.clone(),
            sheet_idx,
            before_sheet,
            self.wb.sheet(sheet_idx),
            focus,
        );
        let after_id = self.undo.top_undo_id();
        if after_id == before_id {
            return None;
        }
        let mut merge_recalc = false;
        if let Some(merge_diff) = sheetcore::undo::MergeEdit::between(
            sheet_idx,
            &before_sheet.merges,
            &self.wb.sheet(sheet_idx).merges,
        ) {
            merge_recalc =
                merge_needs_calculation(&self.wb, &self.doc.calc, merge_diff.iter_rects());
            for (si, rect) in merge_diff.iter_rects() {
                self.audit_note_merge(None, si, rect);
            }
        }
        if self.doc.audit.audit_state.tracking_active(&self.wb) {
            let changed_cells = self.audit_note_local_cow_cells_only(sheet_idx, before_sheet);
            self.tasks.last_cow_audit_undo = after_id.map(|id| (id, changed_cells));
        }
        // Narrow `RecalcScope::Full` to exact incremental cell seeds from the CoW diff when
        // no spill/array/table/precision-as-displayed condition requires a full recalculation.
        let recalc = match recalc {
            RecalcScope::Full => {
                let after = self.wb.sheet(sheet_idx);
                let safe_incremental = !self.wb.precision_as_displayed
                    && !after.has_pending_spill_invalidation()
                    && before_sheet.spilled == after.spilled
                    && before_sheet.spill_shapes == after.spill_shapes
                    && before_sheet.arrays == after.arrays
                    && before_sheet.dynamic_formula_declarations()
                        == after.dynamic_formula_declarations()
                    && before_sheet.tables == after.tables;
                if safe_incremental
                    && let Some(keys) = self
                        .undo
                        .top_cow_batch_recalc_keys(crate::recalc_sched::INCREMENTAL_RECALC_MAX_KEYS)
                {
                    if keys.is_empty() {
                        RecalcScope::None
                    } else {
                        RecalcScope::Cells(keys)
                    }
                } else {
                    RecalcScope::Full
                }
            }
            other => other,
        };
        let recalc = if merge_recalc {
            RecalcScope::Full
        } else if before_sheet.display_style_revision()
            != self.wb.sheet(sheet_idx).display_style_revision()
        {
            with_style_readers(&self.wb, &self.doc.calc, recalc)
        } else {
            recalc
        };
        let axis_delegated = crate::collab_session::take_delegated_axis_style_commit(sheet_idx);
        let axis_eligible = axis_delegated
            && self.tasks.saving.is_none()
            && self.is_delegated_or_live_remote_guest()
            && self.only_shared_or_pending_outbox_edits();
        let (row_styles_ok_before, col_styles_ok_before) = if axis_eligible {
            crate::collab_session::sheet_axis_styles_covered(
                self.doc_uid,
                before_sheet,
                &self.doc.collab,
            )
        } else {
            (false, false)
        };
        let effects = TxEffects {
            invalidate_deps: matches!(recalc, RecalcScope::Full),
            recalc,
            invalidate_render_caches,
            touched_sheets: vec![sheet_idx],
            ..TxEffects::default()
        };
        self.apply_tx_effects(&label, &effects);
        if axis_eligible
            && let Some(sh) = self.wb.sheets.get(sheet_idx)
        {
            crate::collab_session::mark_sheet_axis_styles_synced(
                self.doc_uid,
                sh,
                &mut self.doc.collab,
                row_styles_ok_before,
                col_styles_ok_before,
            );
            let _ = self.certify_delegated_edit(false);
        }
        after_id
    }

    /// Execute a cell/formula/style batch transaction through `WorkbookTx`,
    /// push `Entry::Tx(TxDelta::CellBatch)` onto `self.undo`, run `apply_tx_effects`,
    /// and optionally broadcast authoritative `TxCommit::collab_sync` payloads.
    #[allow(dead_code)]
    pub(crate) fn execute_cell_batch_tx(
        &mut self,
        intent: CellBatchIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
    ) -> Result<(u64, TxEffects), TxError> {
        self.execute_cell_batch_tx_opts(intent, label, focus, false, false)
    }

    /// Same as [`Self::execute_cell_batch_tx`], with explicit control over deferred
    /// recalculation (used by batched AI write rounds) and collaborative sync broadcast.
    pub(crate) fn execute_cell_batch_tx_opts(
        &mut self,
        intent: CellBatchIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
        defer_recalc: bool,
        broadcast_touched: bool,
    ) -> Result<(u64, TxEffects), TxError> {
        let outcome = self.execute_cell_batch_tx_detailed(
            intent,
            label,
            focus,
            defer_recalc,
            broadcast_touched,
        )?;
        Ok((outcome.entry_id, outcome.effects))
    }

    /// Unified batch cell/formula/style transaction executor shared by ordinary batch edits
    /// and AI writes (`ai_agent` + `ai_sandbox`).
    ///
    /// Enforces protection and collaboration lock preflight before any mutation, skips
    /// undo/dirty/broadcast on true no-op batches, and broadcasts styles + cells directly
    /// from `TxCommit::collab_sync` independently of `RecalcScope` and `defer_recalc`.
    pub(crate) fn execute_cell_batch_tx_detailed(
        &mut self,
        intent: CellBatchIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
        defer_recalc: bool,
        broadcast_touched: bool,
    ) -> Result<TxBatchOutcome, TxError> {
        let prepared = self.prepare_cell_batch_tx(intent, label.as_deref().unwrap_or("批量写入"), None)?;
        self.commit_prepared_cell_batch_tx(prepared, label, focus, defer_recalc, broadcast_touched)
    }

    fn classify_preflight_keys_denial(&self, sheet: usize, keys: &[(u32, u32)]) -> TxError {
        let collab_blocked = self.doc.collab.in_snapshot
            || self.net.as_ref().is_some_and(|n| {
                (!n.hosting && !self.doc.collab.joined_doc && !self.doc.collab.room_lost)
                    || n.pending_structure()
                    || n.host_lock_conflict_cells(sheet, keys).is_some()
            })
            || keys
                .iter()
                .any(|&(r, c)| self.lock_holder_on(sheet, r, c).is_some());
        if collab_blocked {
            TxError::CollabRejected
        } else {
            TxError::WriteBlocked
        }
    }

    fn preflight_keys_op(
        &mut self,
        sheet: usize,
        keys: &[(u32, u32)],
        label: &str,
        op: Option<ProtOp>,
    ) -> Result<(), TxError> {
        if keys.iter().any(|&(r, c)| r >= sheetcore::sync::MAX_ROWS || c >= sheetcore::sync::MAX_COLS) {
            return Err(TxError::InvalidCellCoord);
        }
        if self.write_preflight_on_op(sheet, keys, label, op) {
            Ok(())
        } else {
            Err(self.classify_preflight_keys_denial(sheet, keys))
        }
    }

    /// Range-aware permission and collaboration-lock preflight over an inclusive rectangle
    /// `(r1, c1, r2, c2)` with zero per-cell coordinate materialization.
    fn preflight_rect_op(
        &mut self,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        label: &str,
        op: Option<ProtOp>,
    ) -> Result<(), TxError> {
        let norm = (
            rect.0.min(rect.2),
            rect.1.min(rect.3),
            rect.0.max(rect.2),
            rect.1.max(rect.3),
        );
        if norm.2 >= sheetcore::sync::MAX_ROWS || norm.3 >= sheetcore::sync::MAX_COLS {
            return Err(TxError::InvalidCellCoord);
        }
        // Check document-wide gates (`waiting_for_shared_snapshot`, `pending_structure`,
        // `deps_pending`) and sheet-wide `ProtOp` permission first.
        self.preflight_keys_op(sheet, &[], label, op)?;

        // For content writes on a protected sheet, query the sparse layered style index
        // directly instead of expanding million-row selections into coordinate vectors.
        if op.is_none()
            && self.wb.sheet(sheet).protection.is_some()
            && self.local_has_any_locked(self.wb.sheet(sheet), norm)
        {
            let name = self.wb.sheet(sheet).name.clone();
            self.status = format!("工作表「{name}」受保护：目标区域含锁定单元格，不能{label}");
            return Err(TxError::WriteBlocked);
        }

        // Check live host leases and local lease cache in O(active_locks).
        if let Some((_, holder, r, c)) = self
            .net
            .as_ref()
            .and_then(|n| n.host_lock_conflict_rect(sheet, norm))
        {
            self.status = format!("{holder} 正在编辑 {}，不能{label}", sheetcore::cell_name(r, c));
            return Err(TxError::CollabRejected);
        }
        if !self.doc.collab.locks.is_empty() {
            let site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
            if let Some(((r, c), holder)) = self.doc.collab.locks.conflicts_rect(
                sheet, norm.0, norm.1, norm.2, norm.3, site, self.lock_now(),
            ) {
                let name = holder.name.clone();
                self.status = format!("{name} 正在编辑 {}，不能{label}", sheetcore::cell_name(r, c));
                return Err(TxError::CollabRejected);
            }
        }
        Ok(())
    }

    /// Pivot output is read-only. CSE arrays are indivisible. Count only the distinct requested points
    /// outside the rectangle union; never expand a whole column to coordinates.
    fn check_content_coverage(
        &mut self, sheet: usize, points: &[(u32, u32)], rects: &[crate::grid::CellRect], label: &str,
    ) -> Result<(), TxError> {
        self.check_transfer_coverage(sheet, points, rects, None, label)
    }

    fn check_transfer_coverage(
        &mut self, sheet: usize, points: &[(u32, u32)], rects: &[crate::grid::CellRect],
        cleared: Option<crate::grid::CellRect>, label: &str,
    ) -> Result<(), TxError> {
        use sheetcore::transfer::{RegionCoverage, region_coverage};
        if points.is_empty() && rects.is_empty() {
            return Ok(());
        }
        let mut targets = self.excluded_pivot_rects_on_sheet(sheet);
        let pivot_count = targets.len();
        targets.extend(self.wb.sheet(sheet).arrays.iter().filter_map(|&(_, rect)| {
            let moved = cleared.is_some_and(|(r, c, b, d)| {
                r <= rect.0.min(rect.2) && rect.0.max(rect.2) <= b
                    && c <= rect.1.min(rect.3) && rect.1.max(rect.3) <= d
            });
            (!moved).then_some(rect)
        }));
        if targets.is_empty() {
            return Ok(());
        }
        let coverage = region_coverage(&targets, points, rects);
        let (pivots, arrays) = coverage.split_at(pivot_count);
        if pivots.iter().any(|&hit| hit != RegionCoverage::Disjoint) {
            self.status = format!("不能修改数据透视表结果，不能{label}");
            return Err(TxError::WriteBlocked);
        }
        if arrays.contains(&RegionCoverage::Partial) {
            self.status = format!("不能只修改数组公式的一部分，不能{label}");
            return Err(TxError::WriteBlocked);
        }
        Ok(())
    }

    /// Evaluate a lightweight [`AccessRequirements`] declaration against live sheet
    /// protection and collaboration lock state without mutating workbook state or
    /// materializing large ranges.
    pub(crate) fn preflight_access(
        &mut self,
        req: &AccessRequirements,
        label: &str,
    ) -> Result<(), TxError> {
        if req.sheet >= self.wb.sheets.len() {
            return Err(TxError::InvalidSheet);
        }
        if let Some(src) = req.source_clear_sheet
            && src >= self.wb.sheets.len()
        {
            return Err(TxError::InvalidSheet);
        }
        if req.is_empty() {
            return Ok(());
        }
        let source = req.source_clear_sheet.unwrap_or(req.sheet);
        self.check_content_coverage(source, &req.source_clear_cells, &req.source_clear_rects, label)?;
        // Check the source independently. Only a complete, verified source
        // may overlap its own destination. Pivots and locks still apply to both.
        let cleared = match req.source_clear_rects.as_slice() {
            // Sparse cuts can list the nonempty keys in addition to the
            // complete, independently checked source rectangle.
            &[rect] if source == req.sheet && req.source_clear_cells.iter().all(|&(r, c)| {
                (rect.0..=rect.2).contains(&r) && (rect.1..=rect.3).contains(&c)
            }) => Some(rect),
            _ => None,
        };
        self.check_transfer_coverage(req.sheet, &req.content_cells, &req.content_rects, cleared, label)?;

        // 1. Target content writes (sparse coords + unexpanded rects).
        if !req.content_cells.is_empty() {
            self.preflight_keys_op(req.sheet, &req.content_cells, label, None)?;
        }
        for &rect in &req.content_rects {
            self.preflight_rect_op(req.sheet, rect, label, None)?;
        }

        // 2. Target cell formatting (`ProtOp::FormatCells` + lock conflict checks).
        if !req.format_cell_coords.is_empty() {
            self.preflight_keys_op(
                req.sheet,
                &req.format_cell_coords,
                label,
                Some(ProtOp::FormatCells),
            )?;
        }
        for &rect in &req.format_cell_rects {
            self.preflight_rect_op(req.sheet, rect, label, Some(ProtOp::FormatCells))?;
        }
        if req.format_cells
            && req.format_cell_coords.is_empty()
            && req.format_cell_rects.is_empty()
        {
            self.preflight_keys_op(req.sheet, &[], label, Some(ProtOp::FormatCells))?;
        }

        // 3. Sheet-level row/column format and object permissions.
        if req.format_rows {
            self.preflight_keys_op(req.sheet, &[], label, Some(ProtOp::FormatRows))?;
        }
        if req.format_cols {
            self.preflight_keys_op(req.sheet, &[], label, Some(ProtOp::FormatColumns))?;
        }
        if req.edit_objects {
            self.preflight_keys_op(req.sheet, &[], label, Some(ProtOp::EditObjects))?;
        }

        // 4. Cut/move source-clear checks (both content clear and optional format clear).
        if !req.source_clear_cells.is_empty()
            || !req.source_clear_rects.is_empty()
            || req.source_clear_formats
        {
            let src = req.source_clear_sheet.unwrap_or(req.sheet);
            if !req.source_clear_cells.is_empty() {
                self.preflight_keys_op(src, &req.source_clear_cells, label, None)?;
                if req.source_clear_formats {
                    self.preflight_keys_op(
                        src,
                        &req.source_clear_cells,
                        label,
                        Some(ProtOp::FormatCells),
                    )?;
                }
            }
            for &rect in &req.source_clear_rects {
                self.preflight_rect_op(src, rect, label, None)?;
                if req.source_clear_formats {
                    self.preflight_rect_op(src, rect, label, Some(ProtOp::FormatCells))?;
                }
            }
            if req.source_clear_formats
                && req.source_clear_cells.is_empty()
                && req.source_clear_rects.is_empty()
            {
                self.preflight_keys_op(src, &[], label, Some(ProtOp::FormatCells))?;
            }
        }
        Ok(())
    }

    /// Check Gen 6 `LegacyArrays` collaborative admission when a local content edit on
    /// `sheet` will remove one or more fully-covered legacy CSE array entries.
    pub(crate) fn preflight_clear_covered_arrays_in_room(
        &mut self,
        sheet: usize,
        content_coords: &[(u32, u32)],
        label: &str,
    ) -> Result<(), TxError> {
        if sheet >= self.wb.sheets.len()
            || self.wb.sheet(sheet).arrays.is_empty()
            || content_coords.is_empty()
        {
            return Ok(());
        }
        let mut sorted = content_coords.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut after_arrays = self.wb.sheet(sheet).arrays.clone();
        if !sheetcore::tx::remove_fully_covered_arrays(&mut after_arrays, &sorted) {
            return Ok(());
        }
        if self.net.is_none() && !self.doc.collab.room_lost {
            return Ok(());
        }
        let before = sheetcore::tx::canonical_legacy_arrays(&self.wb.sheet(sheet).arrays);
        let after = sheetcore::tx::canonical_legacy_arrays(&after_arrays);
        if before == after {
            return Ok(());
        }
        let kind = SheetMetaKind::LegacyArrays { before, after };
        let Some(net) = self.net.as_ref() else {
            let msg = format!("协作连接已中断，暂无法同步清除数组公式，不能{label}");
            self.set_status_warn(msg);
            return Err(TxError::CollabRejected);
        };
        if self.doc.collab.room_lost
            || !net.is_live()
            || (!net.hosting && !self.doc.collab.joined_doc)
        {
            let msg = format!("协作连接尚未就绪或已中断，暂无法同步清除数组公式，不能{label}");
            self.set_status_warn(msg);
            return Err(TxError::CollabRejected);
        }
        if !net.supports_peer_eq_meta() {
            let msg = format!(
                "当前协作房间存在旧版客户端，暂不支持实时同步清除数组公式，不能{label}"
            );
            self.set_status_warn(msg);
            return Err(TxError::CollabRejected);
        }
        if !net.can_send_peer_eq_meta(sheet, &kind) {
            let msg = format!("数组公式同步超出单帧限制或连接不可用，不能{label}");
            self.set_status_warn(msg);
            return Err(TxError::CollabRejected);
        }
        if let Err(err) = self.wb.sheet_meta_admission(sheet, &kind) {
            self.set_status_warn(err);
            return Err(TxError::WriteBlocked);
        }
        Ok(())
    }

    /// Keys whose replacement takes the cell out of its legacy array. Rewriting the text of
    /// a single-cell `{=...}` formula edits that array in place and keeps its braces.
    fn array_clearing_keys(
        arrays: &[(sheetcore::model::CellRef, (u32, u32, u32, u32))],
        replaced: &sheetcore::Sheet,
        keys: &[(u32, u32)],
    ) -> Vec<(u32, u32)> {
        let single: std::collections::HashSet<(u32, u32)> = arrays
            .iter()
            .filter(|&&(_, (r1, c1, r2, c2))| (r1, c1) == (r2, c2))
            .map(|&(a, _)| (a.row, a.col))
            .collect();
        keys.iter()
            .copied()
            .filter(|k| !single.contains(k) || replaced.formula_of(k.0, k.1).is_none())
            .collect()
    }

    /// Check the two permissions independently. A style-only target can be locked for
    /// content, and a target that receives both kinds of edits must pass both checks.
    pub(crate) fn preflight_cell_write_access(
        &mut self,
        sheet: usize,
        label: &str,
        writes: impl IntoIterator<Item = ((u32, u32), bool, bool)>,
    ) -> Result<(), TxError> {
        let mut req = AccessRequirements::for_sheet(sheet);
        for (pos, writes_value, writes_style) in writes {
            if writes_value {
                req.content_cells.push(pos);
            }
            if writes_style {
                req.format_cell_coords.push(pos);
            }
        }
        self.preflight_access(&req, label)
    }

    /// Existing targets always use live permissions. Only a sheet appended by a
    /// preflighted script can be absent here, and appending is forbidden in a room.
    pub(crate) fn prepare_cell_batch_tx(
        &mut self,
        intent: CellBatchIntent,
        label: &str,
        planned_tabs: Option<&sheetcore::Workbook>,
    ) -> Result<PreparedEdit, TxError> {
        self.prepare_cell_batch_tx_with_options(intent, label, planned_tabs, false)
    }

    fn prepare_cell_batch_tx_with_options(
        &mut self,
        intent: CellBatchIntent,
        label: &str,
        planned_tabs: Option<&sheetcore::Workbook>,
        strip_rich: bool,
    ) -> Result<PreparedEdit, TxError> {
        let sheet = intent.sheet;
        let existing_sheet = sheet < self.wb.sheets.len();
        if let Err(msg) =
            crate::doc_io::xls_bounds_guard::check_cell_batch(&self.wb, &intent, label)
        {
            self.status = msg.clone();
            self.doc.load.push_notice(
                crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(self.doc_uid, msg),
            );
            return Err(TxError::WriteBlocked);
        }
        let tx = TxIntent::CellBatch(intent);
        let guard = if existing_sheet {
            WorkbookTx::preflight(&self.wb, &tx)?;
            CommitGuard::for_live_sheet(self.doc_uid, sheet, &self.wb.sheets[sheet])
        } else {
            let tabs = planned_tabs.ok_or(TxError::InvalidSheet)?;
            WorkbookTx::preflight(tabs, &tx)?;
            if self.net.is_some() || tabs.sheet(sheet).protection.is_some() {
                return Err(TxError::InvalidSheet);
            }
            // No live cell or collaboration locks can exist on the new tab. Check
            // document-wide gates before a prior tab operation can start a recalc.
            if !self.write_preflight_on(self.sheet_idx, &[], label) {
                return Err(TxError::WriteBlocked);
            }
            CommitGuard::for_planned_sheet(self.doc_uid, sheet, tabs.sheet(sheet).name.clone())
        };
        let TxIntent::CellBatch(intent) = tx else { unreachable!() };
        if existing_sheet {
            let mut req = AccessRequirements::from_cell_batch(&intent);
            if strip_rich
                && {
                    let sh = self.wb.sheet(sheet);
                    intent.writes.iter().any(|w| {
                        w.cell.is_some()
                            && (sh.rich.contains_key(&(w.row, w.col))
                                || sh.has_source_character_data(w.row, w.col))
                    })
                }
                && self.needs_format_cells_permission(sheet, |_, _| true)
            {
                req = req.with_format_cells();
            }
            self.preflight_access(&req, label)?;
            self.preflight_clear_covered_arrays_in_room(sheet, &req.content_cells, label)?;
        }
        Ok(PreparedEdit {
            guard,
            intent,
            strip_rich,
            rich_updates: Vec::new(),
            more: Vec::new(),
            executed: None,
            resolve_external_books: false,
        })
    }

    /// Prepare a single-sheet [`CellBatchIntent`] against live workbook permissions and locks,
    /// returning an unforgeable [`PreparedEdit`] bound to `(doc_uid, sheet_identity)`.
    fn prepare_cell_batch_edit(
        &mut self,
        intent: CellBatchIntent,
        label: &str,
    ) -> Result<PreparedEdit, TxError> {
        self.prepare_cell_batch_tx(intent, label, None)
    }

    /// Commit a previously prepared [`PreparedEdit`] through [`Self::finalize_local_commit`],
    /// re-verifying its [`CommitGuard`] against live document and sheet identity.
    fn commit_prepared_edit(
        &mut self,
        prepared: PreparedEdit,
        label: Option<String>,
        focus: (usize, u32, u32),
        defer_recalc: bool,
        broadcast_touched: bool,
    ) -> Result<TxBatchOutcome, TxError> {
        self.commit_prepared_cell_batch_tx(
            prepared,
            label,
            focus,
            defer_recalc,
            broadcast_touched,
        )
    }

    /// Derive the exact styles for both validation and commit. The caller owns
    /// the COW palette until the final transaction is accepted.
    fn stage_flash_writes(
        book: &sheetcore::Workbook,
        si: usize,
        plans: &[sheetcore::flashfill::FlashFillPlan],
    ) -> Result<(Vec<CellWrite>, Option<sheetcore::style::StyleTable>), String> {
        let sheet = book.sheet(si);
        let mut palette = None;
        let mut formats = std::collections::HashMap::new();
        let mut writes = Vec::with_capacity(plans.iter().map(|p| p.writes.len()).sum());
        for w in plans.iter().flat_map(|p| &p.writes) {
            if w.text.len() > 32_767 && w.text.encode_utf16().count() > 32_767 {
                return Err("智能填充结果超过单元格长度限制，未写入数据".into());
            }
            let write = if let Some(fmt) = &w.auto_format {
                let base = sheet.style_of(w.row, w.col);
                let id = match formats.entry((base, fmt.as_str())) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let styles = palette.get_or_insert_with(|| book.styles.clone());
                        *entry.insert(styles.derive_format(base, fmt)?)
                    }
                };
                CellWrite::cell_and_style(w.row, w.col, w.cell.clone(), id)
            } else {
                CellWrite::cell(w.row, w.col, w.cell.clone())
            };
            writes.push(write);
        }
        Ok((writes, palette))
    }

    /// Check the typed candidates together. Custom formulas and lists may depend
    /// on another target, and a drag must use the rules from before the drag.
    pub(crate) fn validate_flash_fill(
        &self,
        plans: &[sheetcore::flashfill::FlashFillPlan],
        drag: bool,
    ) -> Result<crate::flash_fill::Notices, String> {
        self.validate_flash_fill_in(self.sheet_idx, plans, drag)
    }

    pub(crate) fn validate_flash_fill_in(
        &self,
        si: usize,
        plans: &[sheetcore::flashfill::FlashFillPlan],
        drag: bool,
    ) -> Result<crate::flash_fill::Notices, String> {
        let prior = self.editor.last_fill.as_ref().filter(|_| drag);
        let rules = prior
            .and_then(|f| f.before_dv.as_deref())
            .unwrap_or(&self.wb.sheet(si).dv);
        if rules.is_empty() || plans.iter().all(|p| p.writes.is_empty()) {
            return Ok(Default::default());
        }
        let index = sheetcore::dv::DvIndex::new(rules);
        let targets: Vec<_> = plans
            .iter()
            .flat_map(|p| &p.writes)
            .filter_map(|w| index.find(rules, w.row, w.col).map(|dv| (w, dv)))
            .collect();
        if targets.is_empty() {
            return Ok(Default::default());
        }
        let mut preview = None;
        if drag
            || self.wb.precision_as_displayed
            || targets.iter().any(|(_, dv)| {
                dv.kind == sheetcore::dv::DvKind::List || dv.needs_formula_eval(self.wb.date_system)
            })
        {
            let mut draft = self.wb.clone();
            if let Some(guard) = prior.and_then(|f| f.flash_guard.as_ref()) {
                draft.sheets[si] = guard.original.as_ref().clone();
                draft.sheets[si].dv = rules.clone();
            }
            let (writes, palette) = Self::stage_flash_writes(&draft, si, plans)?;
            if let Some(styles) = palette {
                draft.styles = styles;
            }
            let mut seen = std::collections::HashSet::new();
            let refresh_sources = targets.iter().any(|(_, dv)| {
                dv.kind == sheetcore::dv::DvKind::List
                    && seen.insert(dv.f1.as_str())
                    && crate::cell_edit::list_requires_refresh(&draft, si, &dv.f1)
            });
            preview = Some(
                WorkbookTx::preview_cell_batches(
                    draft,
                    vec![CellBatchIntent::new(si, writes)],
                    (si, self.sel.0, self.sel.1),
                    refresh_sources,
                )
                .map_err(|e| e.message().to_owned())?,
            );
        }
        let wb = preview.as_ref().unwrap_or(&self.wb);
        let mut notices = crate::flash_fill::Notices::default();
        // DvIndex resolves overlapping ranges to the lowest original rule
        // index, exactly as the single-cell validator's linear lookup does.
        for (w, dv) in targets {
            if let Err((msg, alert)) = Self::check_matched_dv_for_cell_in(
                wb,
                si,
                dv,
                w.row,
                w.col,
                &w.text,
                true,
                Some(if preview.is_some() {
                    wb.sheet(si).value(w.row, w.col)
                } else {
                    w.cell.value.clone()
                }),
                &mut None,
            ) {
                if let Some(reason) = msg {
                    return Err(format!(
                        "{} 未通过数据验证，未执行智能填充。{reason}",
                        sheetcore::cell_name(w.row, w.col)
                    ));
                }
                let alert = alert.ok_or("数据验证未完成，请检查规则")?;
                if notices.cells.is_empty() {
                    notices.first_message = alert.msg;
                }
                notices.warnings += usize::from(!alert.info_only);
                notices.cells.push((w.row, w.col));
            }
        }
        Ok(notices)
    }

    /// Stage derived formats on a COW palette. Rejection must not leave a palette
    /// entry behind or consume a history ID, even for a mixed content/style batch.
    pub(crate) fn commit_flash_batch(
        &mut self,
        plans: &[sheetcore::flashfill::FlashFillPlan],
        label: &str,
    ) -> Result<u64, String> {
        let si = self.sheet_idx;
        let (writes, palette) = Self::stage_flash_writes(&self.wb, si, plans)?;
        let previous = palette.map(|styles| std::mem::replace(&mut self.wb.styles, styles));
        let focus = (si, self.sel.0, self.sel.1);
        match self.execute_cell_batch_edit(CellBatchIntent::new(si, writes), label, focus) {
            Ok(out) if out.entry_id != 0 => Ok(out.entry_id),
            result => {
                if let Some(styles) = previous {
                    self.wb.styles = styles;
                }
                match result {
                    Ok(_) => Ok(0),
                    Err(TxError::WriteBlocked | TxError::CollabRejected) => {
                        Err(self.status.clone())
                    }
                    Err(e) => Err(e.message().into()),
                }
            }
        }
    }

    /// High-level single-sheet batch edit entry (`prepare -> commit -> finalize`).
    #[allow(dead_code)]
    pub(crate) fn execute_cell_batch_edit(
        &mut self,
        intent: CellBatchIntent,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<TxBatchOutcome, TxError> {
        let prepared = self.prepare_cell_batch_edit(intent, label)?;
        self.commit_prepared_edit(prepared, Some(label.into()), focus, false, true)
    }

    /// Commit a batch whose focus cell was typed. `typed_style` is the format derived from that
    /// input (date, percent, quote prefix, wrap); as in `commit_edit`, it needs content
    /// permission only, never pass a format the user picked.
    pub(crate) fn execute_typed_cell_batch(
        &mut self,
        intent: CellBatchIntent,
        typed_style: Option<u16>,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<TxBatchOutcome, TxError> {
        let mut prepared = self.prepare_cell_batch_edit(intent, label)?;
        let typed = (focus.1, focus.2);
        if let Some(w) = prepared.intent.writes.iter_mut().find(|w| (w.row, w.col) == typed) {
            w.style = typed_style;
        }
        self.commit_prepared_edit(prepared, Some(label.into()), focus, false, true)
    }

    /// Check permissions, protection and collaboration locks for one batch per sheet.
    /// Nothing is written, so a caller can still give up without side effects.
    /// Returns `None` when there is nothing to write.
    pub(crate) fn prepare_sheet_batches(
        &mut self,
        batches: Vec<CellBatchIntent>,
        label: &str,
    ) -> Result<Option<PreparedEdit>, TxError> {
        let mut all: Option<PreparedEdit> = None;
        for batch in batches.into_iter().filter(|b| !b.is_empty()) {
            let next = self.prepare_cell_batch_edit(batch, label)?;
            match &mut all {
                Some(first) => first.more.push((next.guard, next.intent)),
                None => all = Some(next),
            }
        }
        Ok(all)
    }

    /// Commit [`Self::prepare_sheet_batches`] as one undo step and one sync receipt.
    pub(crate) fn commit_sheet_batches(
        &mut self,
        prepared: PreparedEdit,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<TxBatchOutcome, TxError> {
        self.commit_prepared_edit(prepared, Some(label.into()), focus, false, true)
    }

    /// High-level single-sheet values-only batch edit that strips target character-level
    /// rich text runs (`Sheet::rich`) even when plain text is unchanged, checks `FormatCells`
    /// protection when stripping rich text, and routes room-mode rich stripping through
    /// `ConditionalPastePatch` so remote peers converge identically.
    pub(crate) fn execute_cell_batch_values_edit(
        &mut self,
        intent: CellBatchIntent,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<ValuesBatchOutcome, TxError> {
        let sheet = intent.sheet;
        let clears_target_rich = sheet < self.wb.sheets.len()
            && {
                let sh = self.wb.sheet(sheet);
                intent.writes.iter().any(|w| {
                    w.cell.is_some()
                        && (sh.rich.contains_key(&(w.row, w.col))
                            || sh.has_source_character_data(w.row, w.col))
                })
            };
        let prepared = self.prepare_cell_batch_tx_with_options(intent, label, None, true)?;
        if clears_target_rich && (self.net.is_some() || self.doc.collab.room_lost) {
            prepared.guard.verify(self)?;
            let mut draft = self.wb.clone();
            let commit = WorkbookTx::execute_with_label(
                &mut draft,
                TxIntent::CellBatchStripRich(prepared.intent),
                Some(label.into()),
                focus,
            )?;
            if commit.is_noop() {
                return Ok(ValuesBatchOutcome::NoOp);
            }
            return if self.submit_room_paste_draft(draft, false, false) {
                Ok(ValuesBatchOutcome::QueuedInRoom)
            } else {
                Err(TxError::CollabRejected)
            };
        }
        let outcome = self.commit_prepared_edit(prepared, Some(label.into()), focus, false, true)?;
        if outcome.entry_id == 0 {
            Ok(ValuesBatchOutcome::NoOp)
        } else {
            Ok(ValuesBatchOutcome::Committed(outcome))
        }
    }

    /// Unified single-sheet compound paste executor (`preflight -> WorkbookTx -> finalize/room`).
    ///
    /// Routes pure cell/style/strip-rich pastes through `execute_cell_batch_edit` /
    /// `execute_cell_batch_values_edit` for incremental collaboration sync, and routes
    /// compound pastes (merges, CF, DV, notes/threads, copied rich runs, dynamic declarations,
    /// deferred style values, column widths) through `TxIntent::SheetPaste` (offline) or
    /// `ConditionalPastePatch` (live/disconnected collab room).
    pub(crate) fn execute_sheet_paste_edit(
        &mut self,
        intent: sheetcore::tx::SheetPasteIntent,
        req: &AccessRequirements,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<ValuesBatchOutcome, TxError> {
        self.execute_sheet_paste_with_sources(intent, req, label, focus, None)
    }

    pub(crate) fn execute_sheet_paste_with_sources(
        &mut self,
        intent: sheetcore::tx::SheetPasteIntent,
        req: &AccessRequirements,
        label: &str,
        focus: (usize, u32, u32),
        sources: Option<crate::clipboard::cross_book::CrossBookPasteSession>,
    ) -> Result<ValuesBatchOutcome, TxError> {
        if let Err(msg) =
            crate::doc_io::xls_bounds_guard::check_sheet_paste(&self.wb, &intent, label)
        {
            self.status = msg.clone();
            self.doc.load.push_notice(
                crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(self.doc_uid, msg),
            );
            return Err(TxError::WriteBlocked);
        }
        if !self.preflight_paste_access(req, label) {
            return Err(TxError::WriteBlocked);
        }
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        let has_dynamic_clear = intent.sheet < self.wb.sheets.len()
            && !self.wb.sheet(intent.sheet).dynamic_formula_declarations().is_empty()
            && intent.writes.iter().any(|w| {
                w.dynamic == Some(false)
                    && self
                        .wb
                        .sheet(intent.sheet)
                        .is_declared_dynamic_formula(w.row, w.col)
            });
        if sources.is_none() && intent.is_simple_cell_batch() && !has_dynamic_clear {
            let strip_rich = intent.strips_rich_uniformly();
            let batch = intent.into_cell_batch();
            if strip_rich {
                return self.execute_cell_batch_values_edit(batch, label, focus);
            }
            let outcome = self.execute_cell_batch_edit(batch, label, focus)?;
            return if outcome.entry_id == 0 {
                Ok(ValuesBatchOutcome::NoOp)
            } else {
                Ok(ValuesBatchOutcome::Committed(outcome))
            };
        }
        let tx = TxIntent::SheetPaste(Box::new(intent));
        WorkbookTx::preflight(&self.wb, &tx)?;
        if in_room {
            let mut draft = self.wb.clone();
            if let Some(source) = sources.as_ref() {
                for (id, asset) in source.staged_cell_images() {
                    draft.retired_cell_images.remove(id);
                    draft.cell_image_catalog.insert(id.clone());
                    draft.cell_images.entry(id.clone()).or_insert_with(|| asset.clone());
                }
            }
            let commit =
                WorkbookTx::execute_with_label(&mut draft, tx, Some(label.into()), focus)?;
            if commit.is_noop() {
                return Ok(ValuesBatchOutcome::NoOp);
            }
            let submitted = match sources {
                Some(source) => self.submit_linked_room_draft(draft, source),
                None => self.submit_room_paste_draft(draft, false, false),
            };
            return if submitted {
                Ok(ValuesBatchOutcome::QueuedInRoom)
            } else {
                Err(TxError::CollabRejected)
            };
        }
        self.clipboard.paste_sources = sources;
        let done = self.execute_local_tx(tx, Some(label.into()), focus);
        self.clipboard.paste_sources = None;
        let (entry_id, effects) = done?;
        if entry_id == 0 {
            Ok(ValuesBatchOutcome::NoOp)
        } else {
            Ok(ValuesBatchOutcome::Committed(TxBatchOutcome {
                entry_id,
                delivery: TxDeliveryState::LocalCommitted,
                effects,
                deferred_recalc_cells: Vec::new(),
                collab_sync: TxCollabSync::default(),
            }))
        }
    }

    /// High-level sparse authored-cell value transform over an inclusive rectangle
    /// `(r1, c1, r2, c2)`. Skips derived dynamic-array spill tails via `authored_input`,
    /// enforces protection and collaboration locks via [`PreparedEdit`], and commits
    /// through [`Self::finalize_local_commit`].
    #[allow(dead_code)]
    pub(crate) fn execute_cell_value_transform<F>(
        &mut self,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        label: &str,
        transform: F,
    ) -> Result<TxBatchOutcome, TxError>
    where
        F: FnMut(u32, u32, &sheetcore::Cell) -> Option<sheetcore::Cell>,
    {
        let intent =
            CellBatchIntent::transform_authored_in_rect(&self.wb, sheet, rect, transform)?;
        let focus = intent
            .writes
            .first()
            .map(|w| (sheet, w.row, w.col))
            .unwrap_or((sheet, rect.0.min(rect.2), rect.1.min(rect.3)));
        self.execute_cell_batch_edit(intent, label, focus)
    }

    /// High-level sparse authored plain-text transform over an inclusive rectangle
    /// `(r1, c1, r2, c2)` (e.g. `trim`, case normalization), inheriting protection,
    /// collaboration locks, strict no-op, undo/redo, recalc, and live broadcast automatically.
    pub(crate) fn execute_text_transform_in_rect<F>(
        &mut self,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        label: &str,
        transform: F,
    ) -> Result<TxBatchOutcome, TxError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let intent = CellBatchIntent::transform_text_in_rect(&self.wb, sheet, rect, transform)?;
        let focus = intent
            .writes
            .first()
            .map(|w| (sheet, w.row, w.col))
            .unwrap_or((sheet, rect.0.min(rect.2), rect.1.min(rect.3)));
        self.execute_cell_batch_edit(intent, label, focus)
    }

    /// Multi-selection sibling of [`Self::execute_text_transform_in_rect`]: evaluates all
    /// rectangles as a single atomic `PreparedEdit` transaction (single preflight, single undo
    /// step, single commit-ordered `CollabOutbox` batch).
    fn execute_text_transform_in_rects<F>(
        &mut self,
        sheet: usize,
        rects: &[(u32, u32, u32, u32)],
        label: &str,
        mut transform: F,
    ) -> Result<TxBatchOutcome, TxError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        if rects.len() == 1 {
            return self.execute_text_transform_in_rect(sheet, rects[0], label, transform);
        }
        let mut writes = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for &rect in rects {
            let part =
                CellBatchIntent::transform_text_in_rect(&self.wb, sheet, rect, &mut transform)?;
            for w in part.writes {
                if seen.insert((w.row, w.col)) {
                    writes.push(w);
                }
            }
        }
        let fallback = rects
            .first()
            .map(|r| (sheet, r.0.min(r.2), r.1.min(r.3)))
            .unwrap_or((sheet, 0, 0));
        let focus = writes
            .first()
            .map(|w| (sheet, w.row, w.col))
            .unwrap_or(fallback);
        self.execute_cell_batch_edit(CellBatchIntent::new(sheet, writes), label, focus)
    }

    /// Product-grade M5.5 closure command: trim leading/trailing whitespace from authored
    /// plain-text cells in the active selection (including multi-selection `extra_sel`).
    ///
    /// Zero boilerplate: delegates protection, collaboration locks, dynamic-array spill-tail
    /// safety, strict no-op, undo/redo, dirty/doc_gen, recalculation, and commit-ordered
    /// `CollabOutbox` broadcast entirely to `execute_text_transform_in_rect(s)`.
    pub(crate) fn trim_selected_cells(&mut self) {
        let plan = SelectionPlan::Trim { respect_ignored: false };
        self.run_selection_plan("去除首尾空格", plan, SelectionReport::Trim);
    }

    fn prepare_sandbox_image_sources(
        &mut self,
        batches: &mut [PreparedEdit],
    ) -> Result<Option<crate::clipboard::cross_book::CrossBookPasteSession>, String> {
        for batch in batches.iter() {
            batch.guard.verify(self).map_err(|e| e.message().to_owned())?;
        }
        self.resolve_ai_formula_sources(batches.iter_mut().map(|batch| &mut batch.intent))
            .map_err(|_| self.status.clone())
    }

    /// Apply the final DISPIMG formulas, original inputs, styles and gallery additions
    /// as one edit. All gates are verified before the first write, including other sheets.
    pub(crate) fn commit_sandbox_image_batches(
        &mut self,
        mut batches: Vec<PreparedEdit>,
        images: sheetcore::cell_images::Assets,
    ) -> Result<bool, String> {
        let Some(first) = batches.first().map(|batch| &batch.intent) else { return Ok(false) };
        let Some(write) = first.writes.first() else { return Ok(false) };
        let focus = (first.sheet, write.row, write.col);
        let sources = self.prepare_sandbox_image_sources(&mut batches)?
            .map(|s| (s, self.wb.capture_external_links(), self.only_shared_cell_edits()));
        let (commit, added) = self.wb.apply_cell_image_batches(
            batches.into_iter().map(|b| b.intent).collect(), images, focus,
        ).map_err(|e| e.message().to_owned())?;
        if commit.is_noop() { return Ok(false); }
        if let Some((session, before, shared)) = sources {
            self.commit_cross_book_links(session, before, shared);
        }
        let outcome = self.finalize_local_commit(commit, LocalCommitOptions::local_only());
        self.undo.attach_added_images(outcome.entry_id, added);
        Ok(true)
    }

    /// Execute an atomic offline cell/floating image batch transaction via [`Self::execute_local_tx`].
    pub(crate) fn execute_image_batch_tx(
        &mut self,
        intent: sheetcore::image_batch::ImageBatchIntent,
        focus: (usize, u32, u32),
    ) -> Result<TxBatchOutcome, TxError> {
        if self.net.is_some() || self.doc.collab.room_lost {
            return Err(TxError::CollabRejected);
        }
        let label = intent.label.clone();
        let (entry_id, effects) = self.execute_local_tx(
            TxIntent::ImageBatch(Box::new(intent)),
            Some(label),
            focus,
        )?;
        if entry_id != 0 {
            self.caches.img_cache.forget_document(self.doc_uid);
        }
        Ok(TxBatchOutcome {
            entry_id,
            delivery: self.local_tx_delivery_state(),
            effects,
            deferred_recalc_cells: Vec::new(),
            collab_sync: TxCollabSync::default(),
        })
    }

    /// Submit a collaborative embedded cell-image batch through the existing
    /// conditional-paste RoomTx pipeline so peers receive matching image bytes atomically.
    pub(crate) fn submit_cell_image_batch_in_room(
        &mut self,
        sheet: usize,
        writes: Vec<CellWrite>,
        images: sheetcore::cell_images::Assets,
    ) -> Result<Option<u64>, String> {
        let prepared = self
            .prepare_cell_batch_tx(CellBatchIntent::new(sheet, writes), "批量匹配插图", None)
            .map_err(|e| e.message().to_owned())?;
        let styles = self.wb.styles.clone();
        let widths = std::collections::BTreeMap::new();
        self.submit_sandbox_image_batches(vec![prepared], images, sheet, styles, &widths)
    }

    /// Execute an atomic offline workbook slimming transaction via [`Self::execute_local_tx`].
    pub(crate) fn execute_workbook_slim_tx(
        &mut self,
        intent: sheetcore::workbook_slim::WorkbookSlimIntent,
        expected_doc_uid: u64,
        expected_wb_epoch: u64,
    ) -> Result<sheetcore::workbook_slim::SlimExecutionSummary, TxError> {
        if self.net.is_some() || self.doc.collab.room_lost {
            return Err(TxError::CollabRejected);
        }
        if self.doc_uid != expected_doc_uid || self.workspace.wb_epoch != expected_wb_epoch {
            return Err(TxError::InvalidSheet);
        }
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let (entry_id, _) = self.execute_local_tx(
            TxIntent::WorkbookSlim(Box::new(intent)),
            Some("工作簿瘦身".into()),
            focus,
        )?;
        if entry_id == 0 {
            return Ok(sheetcore::workbook_slim::SlimExecutionSummary::default());
        }
        self.caches.img_cache.forget_document(self.doc_uid);
        Ok(self.undo.last_workbook_slim_summary().unwrap_or_default())
    }

    /// Execute an atomic multi-level cascading dropdown configuration via [`Self::execute_local_tx`].
    pub(crate) fn execute_cascade_validation_tx(
        &mut self,
        intent: sheetcore::cascade_dv::CascadeValidationIntent,
    ) -> Result<(), String> {
        if self.net.is_some() || self.doc.collab.room_lost {
            return Err("多级联动向导暂不支持在实时协作房间内应用，请退出协作后重试".into());
        }
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        self.execute_local_tx(
            TxIntent::CascadeValidation(Box::new(intent)),
            Some("设置多级联动下拉".into()),
            focus,
        )
        .map(|_| ())
        .map_err(|e| e.message().to_owned())
    }

    /// Apply or clear a single/double diagonal header atomically as a single undoable transaction.
    pub(crate) fn execute_diagonal_header_tx(
        &mut self,
        sheet: usize,
        plan: sheetcore::diagonal_header::DiagonalHeaderPlan,
    ) -> Result<(), String> {
        let label = if plan.is_clear {
            "清除斜线表头"
        } else {
            "设置斜线表头"
        };
        if sheet >= self.wb.sheets.len() {
            let msg = "目标工作表不存在".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        if self.rect_overlaps_any_pivot(sheet, plan.rect) {
            let msg = format!("不能修改数据透视表结果，不能{label}");
            self.status = msg.clone();
            return Err(msg);
        }
        if plan.cell_text.is_some() {
            let sh = self.wb.sheet(sheet);
            let (r, c) = plan.anchor;
            if sh.input_state(r, c).is_spill_tail() {
                let msg = format!("目标单元格位于动态数组溢出区域，不能{label}");
                self.status = msg.clone();
                return Err(msg);
            }
            if sh.arrays.iter().any(|&(_, (ar1, ac1, ar2, ac2))| {
                let (r1, r2) = (ar1.min(ar2), ar1.max(ar2));
                let (c1, c2) = (ac1.min(ac2), ac1.max(ac2));
                r >= r1 && r <= r2 && c >= c1 && c <= c2
            }) {
                let msg = format!("不能修改数组公式区域，不能{label}");
                self.status = msg.clone();
                return Err(msg);
            }
        }
        let mut req = AccessRequirements::for_sheet(sheet);
        if plan.cell_text.is_some() {
            req.content_cells.push(plan.anchor);
        }
        req.format_cell_coords.push(plan.anchor);
        req.format_cells = true;
        req.format_cols = plan.col_width.is_some();
        req.format_rows = plan.row_height.is_some();
        req.edit_objects = plan.next_textboxes.is_some();

        if self.net.is_some() || self.doc.collab.room_lost {
            if plan.next_textboxes.is_some() {
                return Err(
                    "双斜线表头包含矢量斜线对象，暂不支持在实时协作房间内一步应用，请退出协作或使用单斜线模式"
                        .into(),
                );
            }
            if self.doc.collab.room_lost {
                let msg = format!("协作连接已中断，无法{label}");
                self.status = msg.clone();
                return Err(msg);
            }
            if sheet != self.sheet_idx {
                return Err(format!("请先切换到目标工作表再{label}"));
            }
            if self.preflight_access(&req, label).is_err() {
                return Err(self.status.clone());
            }
            // The row height travels in the same room transaction as the cell, so a refusal
            // leaves nothing behind and one undo reverts both.
            let rows: Vec<u32> = plan.row_height.iter().map(|&(row, _)| row).collect();
            let focus = (sheet, plan.anchor.0, plan.anchor.1);
            let mut draft = self.wb.clone();
            WorkbookTx::execute_with_label(
                &mut draft,
                TxIntent::DiagonalHeader { sheet, plan: Box::new(plan), anchor_granted: true },
                Some(label.into()),
                focus,
            )
            .map_err(|e| Self::diagonal_header_error(e, label))?;
            return if self.submit_room_draft_with_row_heights(draft, &rows) {
                Ok(())
            } else {
                Err(self.status.clone())
            };
        }
        if self.preflight_access(&req, label).is_err() {
            return Err(self.status.clone());
        }
        let focus = (sheet, plan.anchor.0, plan.anchor.1);
        self.execute_local_tx(
            TxIntent::DiagonalHeader {
                sheet,
                plan: Box::new(plan),
                // `preflight_access` above covers unlocked edit ranges.
                anchor_granted: true,
            },
            Some(label.into()),
            focus,
        )
        .map(|_| ())
        .map_err(|e| Self::diagonal_header_error(e, label))
    }

    fn diagonal_header_error(err: TxError, label: &str) -> String {
        match err {
            TxError::WriteBlocked => "工作表或目标单元格受保护，无法修改斜线表头".into(),
            TxError::NoOp => "当前斜线表头配置未产生变化".into(),
            TxError::Conflict(sheetcore::structural::CellShiftConflict::Pivot) => {
                format!("不能修改数据透视表结果，不能{label}")
            }
            TxError::Conflict(sheetcore::structural::CellShiftConflict::ArrayOrSpill) => {
                format!("不能修改数组公式区域，不能{label}")
            }
            other => format!("{label}失败：{other:?}"),
        }
    }

    /// Update workbook `fileSharing` policy (modify password / read-only recommended) atomically
    /// through `WorkbookTx` / `UndoStack` (single-step Undo/Redo, BIFF8 baseline safety, and
    /// stale `"file_sharing"` notice cleanup).
    pub(crate) fn apply_workbook_file_sharing(
        &mut self,
        sharing: Option<sheetcore::file_sharing::FileSharing>,
        status: String,
    ) {
        if self.net.is_some() || self.doc.collab.room_lost {
            self.status = crate::i18n::pick(
                "协同编辑期间暂不支持修改「修改密码与只读建议」，请先退出协作后再操作",
                "Modify password & read-only recommendation cannot be changed during collaboration",
            )
            .into();
            return;
        }
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        match self.execute_local_tx(
            TxIntent::FileSharing {
                after: sharing.map(Box::new),
            },
            Some("修改文件共享权限".into()),
            focus,
        ) {
            Ok(_) => {
                let requires_pw = self
                    .wb
                    .file_sharing
                    .as_ref()
                    .is_some_and(sheetcore::file_sharing::FileSharing::requires_password);
                let warns_or_blocks = requires_pw
                    || self
                        .wb
                        .file_sharing
                        .as_ref()
                        .is_some_and(|s| s.read_only_recommended);
                if !warns_or_blocks
                    || (!requires_pw
                        && self.doc.load.notice.as_ref().is_some_and(|n| {
                            n.tag == Some("file_sharing") && n.title.contains("修改密码")
                        }))
                {
                    self.clear_notice_tag("file_sharing");
                }
                self.status = status;
            }
            Err(TxError::NoOp) => {}
            Err(TxError::WriteBlocked | TxError::CollabRejected) => {}
            Err(err) => {
                self.status = err.message().into();
            }
        }
    }

    /// Shared images travel in the existing conditional paste protocol. Never publish
    /// a standalone DISPIMG formula before peers have the matching image bytes.
    pub(crate) fn submit_sandbox_image_batches(
        &mut self,
        mut batches: Vec<PreparedEdit>,
        images: sheetcore::cell_images::Assets,
        destination: usize,
        styles: sheetcore::style::StyleTable,
        widths: &std::collections::BTreeMap<usize, std::collections::BTreeMap<u32, f32>>,
    ) -> Result<Option<u64>, String> {
        if !self.net.as_ref().is_some_and(|net| {
            net.is_live() && (net.hosting || net.supports_peer_eq_meta())
        }) || self.doc.collab.room_lost || !self.doc.collab.shift_intro.conditional_queue.is_empty()
        {
            return Err("请等待协作连接和之前的编辑确认后再插入图片".into());
        }
        // Room patches may reuse a registered index, but cannot publish new
        // sources. The resolver rejects new ones before anything is queued.
        self.prepare_sandbox_image_sources(&mut batches)?;
        let patch = self.wb.prepare_cell_image_paste(
            batches.into_iter().map(|b| b.intent).collect(), images, destination, styles, widths,
        ).map_err(|e| e.message().to_owned())?;
        if patch.is_empty() { return Ok(None); }
        let id = getrandom::u64().map_err(|_| "无法生成图片协作事务编号")?;
        let patch = std::sync::Arc::new(sheetcore::tx::RoomTxPatch::ConditionalPaste(patch));
        if self.queue_room_paste(id, sheetcore::sync::CellShiftPhase::Forward, patch, None) {
            Ok(Some(id))
        } else {
            Err(self.status.clone())
        }
    }

    pub(crate) fn commit_sandbox_cell_batch(
        &mut self,
        batch: PreparedCellBatch,
        label: &str,
    ) -> Result<Option<u64>, String> {
        let intent = &batch.intent;
        let Some(first) = intent.writes.first() else { return Ok(None) };
        let focus = (intent.sheet, first.row, first.col);
        let result = self.commit_ai_formula_batches(batch, label, focus, false)
            .map_err(|err| match err {
                TxError::CollabRejected if !self.status.is_empty() => self.status.clone(),
                _ => err.message().to_owned(),
            })?;
        Ok((result.entry_id > 0).then_some(result.entry_id))
    }

    pub(crate) fn commit_sandbox_cell_batches(
        &mut self,
        batches: Vec<PreparedCellBatch>,
        label: &str,
    ) -> Result<Option<u64>, String> {
        let mut iter = batches.into_iter();
        let Some(mut combined) = iter.next() else {
            return Ok(None);
        };
        for extra in iter {
            combined.more.push((extra.guard, extra.intent));
        }
        self.commit_sandbox_cell_batch(combined, label)
    }

    /// Track which edits the shared writer can confirm even when the member
    /// also owns a local copy. Only that copy's own save can clear its dirty flag.
    pub(crate) fn is_delegated_or_live_remote_guest(&self) -> bool {
        self.doc.collab.peer.is_some()
            && crate::collab_session::is_live_collab_guest_session(
                self.net.as_ref(),
                &self.doc.collab,
            )
    }

    /// Whether the room gets the cells, formats and merges of the edit being made, now or after
    /// a reconnect. Comments and links are only sent while connected.
    pub(crate) fn room_gets_edit(&self, with_notes: bool) -> bool {
        self.is_delegated_or_live_remote_guest()
            || (!with_notes
                && self.doc.collab.peer.is_some()
                && crate::collab_session::awaits_rejoin(self.net.as_ref(), &self.doc.collab)
                && (self.wb.path.is_none() || self.is_shared_client_source()))
    }

    pub(crate) fn only_shared_or_pending_outbox_edits(&self) -> bool {
        crate::collab_session::doc_only_shared_or_pending_outbox_edits(
            self.doc_uid,
            self.doc_gen,
            &self.wb,
            self.net.as_ref(),
            &self.doc.collab,
        )
    }

    pub(crate) fn certify_delegated_edit(&mut self, sent_cell_ops: bool) -> bool {
        crate::collab_session::certify_delegated_edit(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            &mut self.doc.collab,
            sent_cell_ops,
        )
    }

    /// Enqueue current sheet styles for `keys` through the unified collaboration outbox.
    pub(crate) fn sync_collab_cell_styles(&mut self, keys: &[(usize, u32, u32)]) {
        if self.net.is_none() && !self.doc.collab.room_lost {
            return;
        }
        for chunk in keys.chunks(sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS) {
            for group in chunk.chunk_by(|a, b| a.0 == b.0) {
                let sheet = group[0].0;
                let Some(sh) = self.wb.sheets.get(sheet) else { continue };
                let mut cache: std::collections::HashMap<u16, sheetcore::style::CellStyle> =
                    std::collections::HashMap::new();
                let items = group
                    .iter()
                    .map(|&(_, r, c)| {
                        let sid = sh.style_of(r, c);
                        let st = cache
                            .entry(sid)
                            .or_insert_with(|| self.wb.styles.get(sid).clone())
                            .clone();
                        (r, c, st)
                    })
                    .collect();
                if self
                    .net
                    .as_ref()
                    .is_some_and(|n| n.is_live() && !self.doc.collab.room_lost)
                {
                    let _ = self.enqueue_collab_styles(sheet, items);
                } else if self.should_queue_rejoin_outbox() {
                    self.push_rejoin_style(sheet, items);
                }
            }
        }
    }

    pub(crate) fn capture_record_meta_coverage(
        &self,
        sheets: &[usize],
    ) -> Vec<(usize, bool, bool, bool)> {
        let mut out: Vec<(usize, bool, bool, bool)> = Vec::new();
        for &si in sheets {
            if out.iter().any(|&(s, ..)| s == si) {
                continue;
            }
            if let Some(sh) = self.wb.sheets.get(si) {
                let (notes_ok, rich_ok, links_ok) =
                    crate::collab_session::sheet_record_metadata_covered(
                        self.doc_uid,
                        sh,
                        &self.doc.collab,
                    );
                out.push((si, notes_ok, rich_ok, links_ok));
            }
        }
        out
    }

    pub(crate) fn mark_note_undo_edit_record_metadata_synced(
        &mut self,
        edit: &sheetcore::undo::NoteUndoEdit,
        pre_cov: &[(usize, bool, bool, bool)],
    ) {
        for &(si, notes_ok, rich_ok, links_ok) in pre_cov {
            let Some(sh) = self.wb.sheets.get(si) else {
                continue;
            };
            let touched_notes = edit.notes.iter().any(|(s, ..)| *s == si)
                || edit.threads.iter().any(|(s, ..)| *s == si);
            if touched_notes {
                crate::collab_session::mark_sheet_notes_synced(
                    self.doc_uid,
                    sh,
                    &mut self.doc.collab,
                    notes_ok,
                );
            }
            let touched_links = edit.links.iter().any(|(s, ..)| *s == si);
            if touched_links {
                crate::collab_session::mark_sheet_hyperlinks_synced(
                    self.doc_uid,
                    sh,
                    &mut self.doc.collab,
                    links_ok,
                );
            }
            let stripped_rich_only = edit.rich.iter().any(|(s, ..)| *s == si)
                && edit
                    .rich
                    .iter()
                    .filter(|(s, ..)| *s == si)
                    .all(|(_, _, _, after)| after.is_none());
            if stripped_rich_only {
                crate::collab_session::mark_sheet_rich_synced(
                    self.doc_uid,
                    sh,
                    &mut self.doc.collab,
                    rich_ok,
                );
            }
        }
    }

    /// Resolve final, preflighted writes against one shared set of source indices.
    /// Publication waits for the cell or embedded-image transaction to succeed.
    fn resolve_ai_formula_sources<'a>(
        &mut self,
        intents: impl IntoIterator<Item = &'a mut CellBatchIntent>,
    ) -> Result<Option<crate::clipboard::cross_book::CrossBookPasteSession>, TxError> {
        let mut sources = None;
        for intent in intents {
            // Keep the original write sequence: intermediate values may strip
            // rich runs even if the final text matches the initial text. Only
            // the last content write at each address can require a source.
            let mut pending = std::collections::HashMap::new();
            for (i, write) in intent.writes.iter().enumerate() {
                let Some(cell) = &write.cell else { continue };
                let at = (write.row, write.col);
                if cell.formula.as_deref().is_some_and(|f| f.contains('[') && f.contains('!')) {
                    pending.insert(at, i);
                } else if !pending.is_empty() {
                    pending.remove(&at);
                }
            }
            if pending.is_empty() { continue; }
            let session = sources.get_or_insert_with(|| self.cross_book_session_for_xmlss());
            for (i, write) in intent.writes.iter_mut().enumerate() {
                if pending.get(&(write.row, write.col)) == Some(&i)
                    && let Some(formula) = write.cell.as_mut().and_then(|c| c.formula.as_mut())
                {
                    *formula = session.normalize_input_formula(formula).into();
                }
            }
        }
        let sources = sources.filter(|s| s.has_staged_links());
        self.check_ai_external_books(sources.as_ref())?;
        Ok(sources)
    }

    /// A paste made of AI writes. External workbooks named by its formulas are
    /// registered with it, exactly as a plain AI cell batch does.
    pub(crate) fn execute_ai_sheet_paste(
        &mut self,
        mut intent: sheetcore::tx::SheetPasteIntent,
        req: &AccessRequirements,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<ValuesBatchOutcome, TxError> {
        let external = |cell: &sheetcore::Cell| {
            cell.formula.as_deref().is_some_and(|f| f.contains('[') && f.contains('!'))
        };
        let mut sources = None;
        for formula in intent
            .writes
            .iter_mut()
            .filter_map(|w| w.cell.as_mut())
            .filter(|cell| external(cell))
            .filter_map(|cell| cell.formula.as_mut())
        {
            let session = sources.get_or_insert_with(|| self.cross_book_session_for_xmlss());
            *formula = session.normalize_input_formula(formula).into();
        }
        let sources = sources.filter(|s| s.has_staged_links());
        self.check_ai_external_books(sources.as_ref())?;
        self.execute_sheet_paste_with_sources(intent, req, label, focus, sources)
    }

    /// The synchronous AI receipt cannot attest to a pending room paste. Never
    /// publish a numbered reference before its book.
    fn check_ai_external_books(
        &mut self,
        sources: Option<&crate::clipboard::cross_book::CrossBookPasteSession>,
    ) -> Result<(), TxError> {
        if (self.net.is_some() || self.doc.collab.room_lost)
            && sources.is_some_and(|s| s.adds_books(self.wb.links.len()))
        {
            self.status = "共享工作簿中请先通过粘贴或直接输入登记外部链接，再让 AI 写入公式。".into();
            return Err(TxError::CollabRejected);
        }
        Ok(())
    }

    pub(crate) fn commit_ai_formula_batches(
        &mut self,
        mut batch: PreparedEdit,
        label: &str,
        focus: (usize, u32, u32),
        defer_recalc: bool,
    ) -> Result<TxBatchOutcome, TxError> {
        batch.resolve_external_books = true;
        self.commit_prepared_cell_batch_tx(batch, Some(label.into()), focus, defer_recalc, true)
    }

    pub(crate) fn execute_ai_formula_batch(
        &mut self,
        intent: CellBatchIntent,
        label: &str,
        focus: (usize, u32, u32),
        defer_recalc: bool,
    ) -> Result<TxBatchOutcome, TxError> {
        let prepared = self.prepare_cell_batch_tx(intent, label, None)?;
        self.commit_ai_formula_batches(prepared, label, focus, defer_recalc)
    }

    /// Consume exactly the writes admitted on this UI turn. Earlier batches may
    /// already have started a background recalc, so do not repeat dynamic gates.
    fn commit_prepared_cell_batch_tx(
        &mut self,
        batch: PreparedEdit,
        label: Option<String>,
        focus: (usize, u32, u32),
        defer_recalc: bool,
        broadcast_touched: bool,
    ) -> Result<TxBatchOutcome, TxError> {
        batch.guard.verify(self)?;
        for (guard, _) in &batch.more {
            guard.verify(self)?;
        }
        let mut batch = batch;
        let sources = if batch.resolve_external_books {
            self.resolve_ai_formula_sources(
                std::iter::once(&mut batch.intent).chain(batch.more.iter_mut().map(|(_, b)| b)),
            )?
        } else {
            None
        };
        let sources = sources.map(|s| (s, self.wb.capture_external_links(), self.only_shared_cell_edits()));
        let rich_covered: Vec<_> = std::iter::once(&batch.intent)
            .chain(batch.more.iter().map(|(_, intent)| intent))
            .map(|intent| {
                let covered = self.wb.sheets.get(intent.sheet).is_some_and(|sh| {
                    crate::collab_session::sheet_record_metadata_covered(
                        self.doc_uid,
                        sh,
                        &self.doc.collab,
                    )
                    .1
                });
                (intent.sheet, covered)
            })
            .collect();
        // Checking access can apply waiting changes, so look once more at what the copy was made of.
        let executed = batch.executed.filter(|done| {
            self.wb.sheets.get(batch.intent.sheet).is_some_and(|live| live.matches_reorder_source(&done.source))
        });
        let tx_intent = if !batch.more.is_empty() {
            let more = batch.more.into_iter().map(|(_, intent)| intent);
            TxIntent::CellBatches(std::iter::once(batch.intent).chain(more).collect())
        } else if batch.strip_rich {
            TxIntent::CellBatchStripRich(batch.intent)
        } else if !batch.rich_updates.is_empty() {
            TxIntent::CellBatchRich {
                batch: batch.intent,
                rich: batch.rich_updates,
            }
        } else {
            TxIntent::CellBatch(batch.intent)
        };
        let (tx_intent, leftovers) = match executed {
            Some(done) => {
                #[cfg(test)]
                EXECUTED_BATCHES_INSTALLED.with(|n| n.set(n.get() + 1));
                (TxIntent::Prepared(std::sync::Arc::new(done.prepared)), Some((done.source, tx_intent)))
            }
            None => (tx_intent, None),
        };
        // Sample before execution marks the workbook dirty. Never let one
        // shared edit cover earlier local-only changes on a delegated guest.
        let prior_seq = (broadcast_touched && !defer_recalc
            // A pending local save has provisionally cleared the dirty flag.
            && self.tasks.saving.is_none()
            && self.room_gets_edit(false)
            && self.only_shared_or_pending_outbox_edits())
            .then(|| self.doc.collab.outbox.latest_commit_seq());
        let delivery = self.local_tx_delivery_state();
        let commit = WorkbookTx::execute_with_label(&mut self.wb, tx_intent, label, focus)?
            .with_delivery(delivery);
        // Freeing the old cells takes long, and this holds on to them until here.
        crate::recalc_sched::dispose_large_value(leftovers);
        if !commit.is_noop() && let Some((session, before, shared)) = sources {
            self.commit_cross_book_links(session, before, shared);
        }
        let outcome = self.finalize_local_commit(
            commit,
            LocalCommitOptions {
                defer_recalc,
                broadcast_collab: broadcast_touched,
                ..LocalCommitOptions::local_only()
            },
        );
        if broadcast_touched && self.net.is_some() {
            for (si, kind) in &outcome.collab_sync.meta {
                if matches!(kind, SheetMetaKind::LegacyArrays { .. }) {
                    self.mark_peer_eq_meta_synced(*si, kind, true);
                }
            }
        }
        // Cell ops require an observed Host ACK; style ops advance the guest's
        // local watermark in `net.broadcast_style`. Both must pass Host receipts.
        // Never cover unbroadcast rich-run additions or arbitrary sheet metadata.
        let sync = &outcome.collab_sync;
        let has_rich_additions = sync.rich.iter().any(|rd| rd.after_runs.is_some());
        let has_sent_cell_ops = !sync.cells.is_empty()
            || !sync.overwritten_spills.is_empty()
            || !sync.rich.is_empty();
        let has_supported_sync = has_sent_cell_ops || !sync.styles.is_empty();
        let meta_is_legacy_arrays_only = sync
            .meta
            .iter()
            .all(|(_, kind)| matches!(kind, SheetMetaKind::LegacyArrays { .. }));
        if let Some(seq) = prior_seq
            && has_supported_sync
            && meta_is_legacy_arrays_only
            && !has_rich_additions
            && (!has_sent_cell_ops || self.doc.collab.peer.is_some())
            && self.doc.collab.outbox.latest_commit_seq() > seq
        {
            for (sheet, rich_ok_before) in rich_covered {
                if !sync.rich.is_empty()
                    && let Some(sh) = self.wb.sheets.get(sheet)
                {
                    crate::collab_session::mark_sheet_rich_synced(
                        self.doc_uid,
                        sh,
                        &mut self.doc.collab,
                        rich_ok_before,
                    );
                }
            }
            let _ = self.certify_delegated_edit(has_sent_cell_ops);
        }
        Ok(outcome)
    }

    fn apply_tx_effects_internal(
        &mut self,
        label: &str,
        effects: &TxEffects,
        prev_active_id: Option<u64>,
        structural_recalc: Option<StructuralRecalc>,
        record_empty_structural_revision: bool,
    ) {
        self.apply_tx_focus(effects, prev_active_id);

        let invalidate_render =
            effects.invalidate_render_caches || effects.coord_changed || effects.structural;
        let clear_pivot_ui = effects.coord_changed || effects.structural;
        self.finish_post_mutation_effects(
            &effects.recalc,
            effects.invalidate_deps,
            invalidate_render,
            clear_pivot_ui,
            structural_recalc,
        );

        if !effects.revision_deltas.is_empty() {
            for group in effects.revision_deltas.chunk_by(|a, b| a.sheet == b.sheet) {
                self.record_revision(label, group);
            }
        } else if record_empty_structural_revision && effects.structural {
            self.record_revision(label, &[]);
        }
    }

    /// Some keeps the same sheet at a new position. None means that the original
    /// sheet is no longer installed at its old index, so no editor may flush to it.
    pub(crate) fn remap_canvas_sheet(&mut self, new_idx: Option<usize>) {
        if self.workspace.polling_parked_collab {
            return;
        }
        let shape_undo = &mut self.dialogs.collab_chart_app.shape_studio_pending_undo;
        if let Some(target) = new_idx {
            if let Some((idx, ..)) = &mut self.chart_studio.pending_undo
                && *idx == self.sheet_idx
            {
                *idx = target;
            }
            if let Some((idx, ..)) = shape_undo
                && *idx == self.sheet_idx
            {
                *idx = target;
            }
            return;
        }
        *shape_undo = None;
        self.chart_studio.pending_undo = None;
        self.chart_studio.inline_title_modal = None;
        self.chart_studio.template_save_modal = None;
        self.chart_studio.active_popover = None;
        self.print_studio.clear_sheet_drafts();
        if let Some(ctx) = self.caches.ui_ctx.as_ref() {
            crate::frame_pipeline::close_status_zoom_popover(ctx);
        }
        self.interaction.chart_ctx_menu = None;
        self.interaction.tb_inline_edit = None;
        self.dialogs.collab_chart_app.tb_dlg = None;
        self.dialogs.collab_chart_app.pic_crop_dlg = None;
        self.dialogs.collab_chart_app.chart_edit = None;
        self.clear_canvas_focus();
    }

    fn apply_tx_focus(&mut self, effects: &TxEffects, prev_active_id: Option<u64>) {
        if let Some((sheet, row, col)) = effects.new_focus {
            if self.wb.sheets.is_empty() {
                return;
            }
            let target = sheet.min(self.wb.sheets.len() - 1);
            match prev_active_id {
                Some(prev_id)
                    if self
                        .wb
                        .sheets
                        .get(target)
                        .is_some_and(|s| s.identity == prev_id) =>
                {
                    // Same active sheet moved to a new index (e.g. sheet move or delete of earlier tab).
                    // Keep its live selection, scroll, zoom, and multi-selection intact.
                    self.remap_canvas_sheet(Some(target));
                    self.sheet_idx = target;
                }
                Some(prev_id) => {
                    // Switched to a different sheet (append/insert/copy or delete of active sheet).
                    // Caller already saved the prior active sheet's view by identity if it survived.
                    self.drop_merge_confirmation();
                    if self.wb.sheets.get(self.sheet_idx).is_some_and(|s| s.identity == prev_id) {
                        self.load_sheet_view(target);
                    } else {
                        crate::structural_ops::load_replaced_sheet_view(self, target);
                    }
                    if (row, col) != (0, 0) {
                        self.doc.view.extra_sel.clear();
                        self.sel = (row, col);
                        self.sel_end = (row, col);
                        self.interaction.nav_rect = None;
                    }
                }
                None => {
                    if self.sheet_idx < self.wb.sheets.len() && target != self.sheet_idx {
                        self.switch_sheet_view(target);
                    } else if self.sheet_idx >= self.wb.sheets.len() {
                        self.drop_merge_confirmation();
                        crate::structural_ops::load_replaced_sheet_view(self, target);
                    }
                    if self.sel != (row, col) {
                        self.doc.view.extra_sel.clear();
                        self.sel = (row, col);
                        self.sel_end = (row, col);
                        self.interaction.nav_rect = None;
                    }
                }
            }
        } else if self.sheet_idx >= self.wb.sheets.len() && !self.wb.sheets.is_empty() {
            self.drop_merge_confirmation();
            let last = self.wb.sheets.len() - 1;
            crate::structural_ops::load_replaced_sheet_view(self, last);
        }
    }

    // --- Unified M5.3a / M5.3b Action, Note & MoveReferences commit exits ---

    /// Shared commit core for pre-applied cell `Action`s with optional notes/hyperlinks,
    /// cross-sheet `MoveReferences`, and commit-ordered `CollabOutbox` synchronization.
    ///
    /// Guarantees:
    /// - True no-op (`action.is_empty() && notes.is_none() && refs.is_empty()`) leaves
    ///   `self.undo`, `self.wb.dirty`, `self.doc_gen`, `self.tasks.last_edit`, caches,
    ///   recalc state, and `CollabOutbox` completely untouched.
    /// - Records per-sheet revision deltas via `TxEffects`, pushes onto `self.undo`, drives
    ///   unified post-mutation side effects, and routes cell + note broadcasts strictly
    ///   through `CollabOutbox` (preserving commit order ≡ CRDT order ≡ FIFO send order).
    #[allow(clippy::too_many_arguments)]
    fn commit_action_with_refs_and_sync(
        &mut self,
        action: sheetcore::undo::Action,
        notes: Option<sheetcore::undo::NoteUndoEdit>,
        refs: sheetcore::undo::MoveReferences,
        record_revision: bool,
        recalc: RecalcScope,
        invalidate_render_caches: bool,
        broadcast_cells: &[(usize, u32, u32)],
        broadcast_notes: bool,
    ) -> Option<u64> {
        let notes = notes.filter(|n| !n.is_empty());
        if action.is_empty() && notes.is_none() && refs.is_empty() {
            return None;
        }
        let mut action = action;
        let precision_changed = self.wb.normalize_displayed_delta_inputs(&mut action.deltas);
        let recalc = if precision_changed
            || action
                .merges
                .as_ref()
                .is_some_and(|m| merge_needs_calculation(&self.wb, &self.doc.calc, m.iter_rects()))
        {
            RecalcScope::Full
        } else if !matches!(recalc, RecalcScope::Full)
            && action.deltas.iter().any(|d| {
                if d.before_style == d.after_style {
                    return false;
                }
                let old = self.wb.styles.get(d.before_style);
                let new = self.wb.styles.get(d.after_style);
                old.format != new.format || old.locked != new.locked
            })
        {
            with_style_readers(&self.wb, &self.doc.calc, recalc)
        } else {
            recalc
        };
        let invalidate_render_caches = invalidate_render_caches || refs.changes_arrays();
        let label = action.label.clone();
        let revision_deltas = if record_revision && !action.deltas.is_empty() {
            action.deltas.clone()
        } else {
            Vec::new()
        };
        let local_merge_rects: Vec<(usize, (u32, u32, u32, u32))> = action
            .merges
            .as_ref()
            .map(|m| m.iter_rects().collect())
            .unwrap_or_default();
        let note_sync = if broadcast_notes { notes.clone() } else { None };
        let before_id = self.undo.top_undo_id();
        if !refs.is_empty() || refs.has_inherited_styles() || notes.is_some() {
            self.undo.push_with_move_references(action, notes, refs);
        } else {
            self.undo.push(action);
        }
        for (si, rect) in local_merge_rects {
            self.audit_note_merge(None, si, rect);
        }
        let after_id = self.undo.top_undo_id();
        let pre_broadcast = crate::collab_session::take_delegated_pre_broadcast_cell_action();
        let delegated_eligible = self.tasks.saving.is_none()
            && self.room_gets_edit(note_sync.is_some())
            && self.only_shared_or_pending_outbox_edits();
        let note_cov_before = if delegated_eligible
            && let Some(note_edit) = note_sync.as_ref()
        {
            let mut sheets = Vec::new();
            sheets.extend(note_edit.notes.iter().map(|(s, ..)| *s));
            sheets.extend(note_edit.threads.iter().map(|(s, ..)| *s));
            sheets.extend(note_edit.links.iter().map(|(s, ..)| *s));
            sheets.extend(note_edit.rich.iter().map(|(s, ..)| *s));
            self.capture_record_meta_coverage(&sheets)
        } else {
            Vec::new()
        };
        let prev_shared_gen = self.doc.collab.shared_cell_generation;
        let effects = TxEffects {
            invalidate_deps: matches!(recalc, RecalcScope::Full),
            recalc,
            invalidate_render_caches,
            revision_deltas: revision_deltas.into(),
            ..TxEffects::default()
        };
        self.apply_tx_effects(&label, &effects);
        if pre_broadcast {
            if delegated_eligible {
                let _ = self.certify_delegated_edit(false);
            }
        } else {
            crate::collab_session::arm_delegated_post_commit_sync(
                delegated_eligible,
                self.doc_uid,
                self.doc_gen,
                prev_shared_gen,
            );
        }
        if !broadcast_cells.is_empty() {
            let _ = self.enqueue_collab_cell_ops(broadcast_cells);
        }
        if let Some(note_edit) = note_sync.as_ref() {
            self.broadcast_note_undo_edit(note_edit);
            if delegated_eligible {
                self.mark_note_undo_edit_record_metadata_synced(note_edit, &note_cov_before);
            }
        }
        if after_id != before_id {
            after_id
        } else {
            None
        }
    }

    /// Commit a pre-applied paste/cut `Action` with optional notes/hyperlinks and
    /// `MoveReferences` through the unified app commit funnel.
    pub(crate) fn commit_move_references_tx(
        &mut self,
        action: sheetcore::undo::Action,
        notes: Option<sheetcore::undo::NoteUndoEdit>,
        refs: sheetcore::undo::MoveReferences,
        record_revision: bool,
        recalc: RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64> {
        let recalc = if refs.changes_arrays() { RecalcScope::Full } else { recalc };
        self.commit_action_with_refs_and_sync(
            action,
            notes,
            refs,
            record_revision,
            recalc,
            invalidate_render_caches,
            &[],
            false,
        )
    }

    /// Commit a fill/clear/move/copy cell action with optional note edits, move
    /// references, and commit-ordered `CollabOutbox` broadcasts.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_fill_move_references_tx(
        &mut self,
        action: sheetcore::undo::Action,
        notes: Option<sheetcore::undo::NoteUndoEdit>,
        refs: sheetcore::undo::MoveReferences,
        record_revision: bool,
        recalc: RecalcScope,
        invalidate_render_caches: bool,
        broadcast_cells: &[(usize, u32, u32)],
        broadcast_notes: bool,
    ) -> Option<u64> {
        let recalc = if refs.changes_arrays() { RecalcScope::Full } else { recalc };
        self.commit_action_with_refs_and_sync(
            action,
            notes,
            refs,
            record_revision,
            recalc,
            invalidate_render_caches,
            broadcast_cells,
            broadcast_notes,
        )
    }

    /// Commit a fill/clear/copy cell action with optional note/comment edits (no move
    /// references) through the unified transaction side-effect driver.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_fill_notes_tx(
        &mut self,
        action: sheetcore::undo::Action,
        notes: Option<sheetcore::undo::NoteUndoEdit>,
        record_revision: bool,
        recalc: RecalcScope,
        invalidate_render_caches: bool,
        broadcast_cells: &[(usize, u32, u32)],
        broadcast_notes: bool,
    ) -> Option<u64> {
        self.commit_action_with_refs_and_sync(
            action,
            notes,
            sheetcore::undo::MoveReferences::default(),
            record_revision,
            recalc,
            invalidate_render_caches,
            broadcast_cells,
            broadcast_notes,
        )
    }

    /// Keep complete link metadata across both immediate and host-confirmed edits.
    pub(crate) fn commit_hyperlinks(
        &mut self,
        at: (usize, u32, u32),
        text: Option<String>,
        links: Vec<((u32, u32), Option<sheetcore::hyperlinks::Hyperlink>)>,
        label: &str,
    ) -> Option<crate::tx_exec::ValuesBatchOutcome> {
        let (si, pos) = (at.0, (at.1, at.2));
        let mut intent = sheetcore::tx::SheetPasteIntent::new(si);
        let mut req = AccessRequirements::for_sheet(si);
        if let Some(text) = text {
            let cell = sheetcore::Cell {
                value: sheetcore::Value::Text(text.into()),
                formula: None,
            };
            intent.writes.push(sheetcore::tx::PasteCellWrite {
                row: pos.0,
                col: pos.1,
                cell: Some(cell),
                dynamic: None,
                style: None,
                rich: sheetcore::tx::PasteRichWrite::Clear,
            });
            req.content_cells.push(pos);
        }
        // A span can cover locked cells far beyond its anchor. It is metadata, not a
        // rectangular content write, so it must not trigger clearing of covered arrays.
        self.preflight_keys_op(si, &[], label, Some(ProtOp::InsertHyperlinks))
            .ok()?;
        for (anchor, replacement) in &links {
            let old = self.wb.sheet(si).hyperlinks.get(anchor).map(|h| h.rect(*anchor));
            let new = replacement.as_ref().map(|h| h.rect(*anchor));
            if let Some(rect) = old {
                self.preflight_rect_op(si, rect, label, None).ok()?;
            }
            if let Some(rect) = new
                && new != old
            {
                self.preflight_rect_op(si, rect, label, None).ok()?;
            }
        }
        intent.hyperlinks = links;
        // A caller can undo and request a delegated save in the same UI frame.
        // For a losslessly representable single removal, record it immediately
        // in the ordered metadata stream so undo cannot target the previous edit.
        if intent.writes.is_empty()
            && let [(anchor, None)] = intent.hyperlinks.as_slice()
            && self.net.as_ref().is_some_and(|n| {
                n.is_live() && (n.hosting || self.doc.collab.joined_doc)
                    && n.supports_conditional_paste() && n.supports_paste_arrays_links()
            })
            && !self.doc.collab.room_lost
            && !self.doc.collab.in_snapshot
            && self.doc.collab.shift_intro.conditional_queue.is_empty()
            && crate::doc_io::xls_bounds_guard::check_sheet_paste(&self.wb, &intent, label).is_ok()
        {
            if !self.preflight_paste_access(&req, label) {
                return None;
            }
            let pos = *anchor;
            let clear = sheetcore::hyperlinks::sync_kind(pos, None);
            if self.net.as_ref().is_some_and(|n| n.can_send_peer_eq_meta(si, &clear))
                && let Some(edit) = self.wb.apply_local_sheet_meta(si, &clear)
            {
                let entry_id = self.commit_meta_tx(
                    label, at, edit, RecalcScope::None, true, vec![(si, clear)],
                );
                return Some(ValuesBatchOutcome::Committed(TxBatchOutcome {
                    entry_id,
                    delivery: self.local_tx_delivery_state(),
                    effects: TxEffects {
                        invalidate_render_caches: true,
                        touched_sheets: vec![si],
                        ..TxEffects::default()
                    },
                    deferred_recalc_cells: Vec::new(),
                    collab_sync: TxCollabSync::default(),
                }));
            }
        }
        match self.execute_sheet_paste_edit(intent, &req, label, at) {
            Ok(outcome) => {
                if matches!(&outcome, ValuesBatchOutcome::QueuedInRoom) {
                    self.mark_last_queued_paste_preserve_clipboard();
                }
                Some(outcome)
            }
            Err(TxError::WriteBlocked | TxError::CollabRejected) => None,
            Err(err) => {
                self.set_status_warn(err.message());
                None
            }
        }
    }

    // --- M5.4 / M5.3c Replace & Outbox commit exits ---

    /// Commit-time CRDT signing & FIFO enqueue for cell mutations.
    ///
    /// Hard invariant (M5.4): every committed cell op is signed synchronously at commit time via
    /// `Peer::local_set_shared` using `Sheet::authored_input` (fixing monotonic Lamport `ts` and
    /// capturing an immutable authored snapshot), then pushed into the document/session-bound
    /// `CollabOutbox`. Never defers `local_set*` or live workbook reads to later frames.
    ///
    /// If the outbox was empty and the session is live, drains up to `COLLAB_OUTBOX_FRAME_BUDGET`
    /// ops on the current frame; if earlier chunks remain queued, appends strictly behind them so
    /// commit order ≡ CRDT timestamp order ≡ wire FIFO send order.
    pub(crate) fn enqueue_collab_cell_ops(&mut self, keys: &[(usize, u32, u32)]) -> u64 {
        if keys.is_empty() {
            return 0;
        }
        let Some(net) = self.net.as_ref() else {
            return 0;
        };
        let session_id = net.outbox_session_id();
        let live = net.is_live() && !self.doc.collab.room_lost;
        let deny_count = net.write_deny_count();
        let Some(peer) = self.doc.collab.peer.as_mut() else {
            return 0;
        };
        let blank = sheetcore::Cell::default();
        let mut ops = Vec::with_capacity(keys.len());
        let tracking = &mut self.doc.collab.shift_intro;
        let remember = !net.hosting || tracking.checked_copies.iter().any(|(key, ..)| key.strong_count() != 0);
        let previous = &mut tracking.before_local_cells;
        for &(si, r, c) in keys {
            let Some(sh) = self.wb.sheets.get(si) else {
                continue;
            };
            let cell = sh.authored_input(r, c);
            if remember && let Some(old) = peer.cells.get(&(si, r, c)) {
                let shared = match old {
                    sheetcore::sync::OpView::Shared(op) => op.clone(),
                    sheetcore::sync::OpView::Owned(op) => std::sync::Arc::new(op),
                };
                previous.insert(peer.clock.saturating_add(1), shared);
            }
            ops.push(peer.local_set_shared(si, r, c, cell.as_deref().unwrap_or(&blank)));
        }
        if ops.is_empty() {
            return 0;
        }
        let was_empty = self.doc.collab.outbox.is_empty();
        self.doc
            .collab
            .outbox
            .record_deny_baseline_if_unset(deny_count);
        let commit_seq = self
            .doc
            .collab
            .outbox
            .enqueue_cells(self.doc_uid, &session_id, ops);
        if was_empty && live {
            self.drain_committed_outbox();
        }
        crate::collab_session::finish_delegated_post_commit_sync_step(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            &mut self.doc.collab,
            true,
        );
        self.enforce_collab_outbox_capacity();
        commit_seq
    }

    /// Commit-time FIFO enqueue for style updates bound to `(doc_uid, session_id)`.
    pub(crate) fn enqueue_collab_styles(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) -> u64 {
        if items.is_empty() {
            return 0;
        }
        let Some(net) = self.net.as_ref() else {
            return 0;
        };
        let session_id = net.outbox_session_id();
        let live = net.is_live() && !self.doc.collab.room_lost;
        let deny_count = net.write_deny_count();
        let was_empty = self.doc.collab.outbox.is_empty();
        self.doc
            .collab
            .outbox
            .record_deny_baseline_if_unset(deny_count);
        let commit_seq = self
            .doc
            .collab
            .outbox
            .enqueue_styles(self.doc_uid, &session_id, sheet, items);
        if was_empty && live {
            self.drain_committed_outbox();
        }
        crate::collab_session::finish_delegated_post_commit_sync_step(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            &mut self.doc.collab,
            false,
        );
        self.enforce_collab_outbox_capacity();
        commit_seq
    }

    /// Commit-time FIFO enqueue for style updates carrying explicit pre-edit baseline styles.
    pub(crate) fn enqueue_collab_styles_with_before(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle, sheetcore::style::CellStyle)>,
    ) -> u64 {
        if items.is_empty() {
            return 0;
        }
        let Some(net) = self.net.as_ref() else {
            return 0;
        };
        let session_id = net.outbox_session_id();
        let live = net.is_live() && !self.doc.collab.room_lost;
        let deny_count = net.write_deny_count();
        let was_empty = self.doc.collab.outbox.is_empty();
        self.doc
            .collab
            .outbox
            .record_deny_baseline_if_unset(deny_count);
        let commit_seq = self
            .doc
            .collab
            .outbox
            .enqueue_styles_with_before(self.doc_uid, &session_id, sheet, items);
        if was_empty && live {
            self.drain_committed_outbox();
        }
        crate::collab_session::finish_delegated_post_commit_sync_step(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            &mut self.doc.collab,
            false,
        );
        self.enforce_collab_outbox_capacity();
        commit_seq
    }

    /// For callers that must decide whether to roll back from a synchronous
    /// host response. Fire-and-forget edits use `enqueue_collab_sheet_meta`.
    pub(crate) fn send_ordered_sheet_meta(&mut self, sheet: usize, kind: SheetMetaKind) -> bool {
        let uid = self.doc_uid;
        let Some(net) = self.net.as_ref() else { return true };
        let sent = self.doc.collab.send_ordered_sheet_meta(uid, net, sheet, kind);
        self.promote_completed_outbox_delegated_coverage();
        crate::collab_session::note_delegated_pre_broadcast_meta_result(sent);
        sent
    }

    /// Commit-time FIFO enqueue for sheet metadata updates bound to `(doc_uid, session_id)`.
    pub(crate) fn enqueue_collab_sheet_meta(
        &mut self,
        sheet: usize,
        kind: SheetMetaKind,
    ) -> u64 {
        let Some(net) = self.net.as_ref() else {
            return 0;
        };
        let session_id = net.outbox_session_id();
        let live = net.is_live() && !self.doc.collab.room_lost;
        let deny_count = net.write_deny_count();
        let was_empty = self.doc.collab.outbox.is_empty();
        self.doc
            .collab
            .outbox
            .record_deny_baseline_if_unset(deny_count);
        let commit_seq =
            self.doc
                .collab
                .outbox
                .enqueue_sheet_meta(self.doc_uid, &session_id, sheet, kind);
        if was_empty && live {
            self.drain_committed_outbox();
        }
        if crate::collab_session::awaits_rejoin(self.net.as_ref(), &self.doc.collab) {
            crate::collab_session::abandon_delegated_post_commit_sync(&mut self.doc.collab);
        }
        crate::collab_session::finish_delegated_post_commit_sync_step(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            &mut self.doc.collab,
            false,
        );
        self.enforce_collab_outbox_capacity();
        commit_seq
    }

    /// Commit-time FIFO enqueue for merge-range changes bound to `(doc_uid, session_id)`.
    pub(crate) fn enqueue_collab_merge(
        &mut self,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        on: bool,
    ) -> u64 {
        let Some(net) = self.net.as_ref() else {
            return 0;
        };
        let session_id = net.outbox_session_id();
        let live = net.is_live() && !self.doc.collab.room_lost;
        if live && !net.hosting && let Some(sh) = self.wb.sheets.get(sheet) {
            self.doc.collab.shift_intro.unconfirmed_merges.push((sh.identity, rect, on));
        }
        let deny_count = net.write_deny_count();
        let was_empty = self.doc.collab.outbox.is_empty();
        self.doc
            .collab
            .outbox
            .record_deny_baseline_if_unset(deny_count);
        let commit_seq =
            self.doc
                .collab
                .outbox
                .enqueue_merge(self.doc_uid, &session_id, sheet, rect, on);
        if was_empty && live {
            self.drain_committed_outbox();
        }
        crate::collab_session::finish_delegated_post_commit_sync_step(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            &mut self.doc.collab,
            false,
        );
        self.enforce_collab_outbox_capacity();
        commit_seq
    }

    /// Single-cell replacement commit exit (M5.3c): routes through `AccessRequirements` +
    /// `preflight_access` (distinguishing content write vs `FormatCells` when `new_style` is set),
    /// `CommitGuard`, `WorkbookTx`, `finalize_local_commit`, and commit-ordered `CollabOutbox`.
    pub(crate) fn execute_single_replace_tx(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        new_cell: sheetcore::Cell,
        new_style: Option<u16>,
    ) -> Result<bool, TxError> {
        if self.wb.sheets.get(sheet).is_some_and(|sh|
            crate::table_growth::includes_header(sh, (r, c, r, c)) && sh.authored_input(r, c).as_deref() != Some(&new_cell))
        {
            self.status = crate::table_growth::header_edit_notice();
            return Err(TxError::WriteBlocked);
        }
        if new_cell.formula.is_some()
            && self.wb.sheets.get(sheet).is_some_and(|sh| {
                sh.arrays.iter().any(|&(_, rect)| rect == (r, c, r, c))
            })
        {
            return self.replace_single_cell_array_formula(sheet, r, c, new_cell, new_style);
        }
        let write = match new_style {
            Some(sid) => sheetcore::tx::CellWrite::cell_and_style(r, c, new_cell, sid),
            None => sheetcore::tx::CellWrite::cell(r, c, new_cell),
        };
        let intent = CellBatchIntent::new(sheet, vec![write]);
        let prepared = self.prepare_cell_batch_edit(intent, "替换")?;
        let outcome = self.commit_prepared_edit(
            prepared,
            Some("替换".into()),
            (sheet, r, c),
            false,
            true,
        )?;
        if outcome.entry_id > 0 && sheet == self.sheet_idx {
            let _ = self.sync_edited_cells_for_wrap(&[(r, c)], None, Some(outcome.entry_id));
        }
        Ok(outcome.entry_id > 0)
    }

    /// Replace text inside a single-cell legacy array formula through the Replace All commit,
    /// which keeps the array. An ordinary cell batch would turn it into a plain formula.
    fn replace_single_cell_array_formula(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        after: sheetcore::Cell,
        new_style: Option<u16>,
    ) -> Result<bool, TxError> {
        let guard = self.capture_replacement_guard(None);
        let source = self.wb.sheet(sheet);
        let before = source.authored_input(r, c).map(|v| v.into_owned()).unwrap_or_default();
        let before_style = source.style_of(r, c);
        let after_style = new_style.unwrap_or(before_style);
        if before.same_input(&after) && before_style == after_style {
            return Ok(false);
        }
        let staged = source.with_replaced_cell(r, c, after.clone(), after_style);
        let deltas = vec![CellDelta {
            dynamic: None,
            sheet,
            row: r,
            col: c,
            before,
            after,
            before_style,
            after_style,
        }];
        let history = sheetcore::undo::Action {
            label: "替换".into(),
            deltas: deltas.clone(),
            focus: (sheet, r, c),
            merges: None,
            snap_before: None,
            snap_after: None,
            by_site: 0,
            pictures: None,
            shapes: None,
            refresh_sizes: None,
        }
        .prepare();
        let snapshot = std::sync::Arc::new(self.wb.clone());
        let prepared = self.prepare_replacement_tx(
            &guard,
            false,
            snapshot,
            std::collections::BTreeMap::from([(sheet, (staged, vec![(r, c)]))]),
            Some(history),
            deltas,
            1,
            true,
            new_style,
            self.status.clone(),
        )?;
        self.commit_prepared_replacement_tx(prepared).map(|(changes, _)| changes > 0)
    }

    /// Capture an anti-drift [`ReplacementGuard`] bound to `doc_uid` and live sheet identities
    /// when a synchronous or asynchronous Replace All operation starts.
    pub(crate) fn capture_replacement_guard(&self, scoped_sheet: Option<usize>) -> ReplacementGuard {
        ReplacementGuard {
            doc_uid: self.doc_uid,
            scoped_sheet: scoped_sheet
                .and_then(|si| self.wb.sheets.get(si).map(|sh| (si, sh.identity))),
            sheet_identities: self.wb.sheets.iter().map(|sh| sh.identity).collect(),
        }
    }

    /// Verify that the active document and target sheet identities still match `guard`.
    pub(crate) fn verify_replacement_guard(&self, guard: &ReplacementGuard) -> Result<(), TxError> {
        if self.doc_uid != guard.doc_uid {
            return Err(TxError::InvalidSheet);
        }
        if let Some((si, expected_id)) = guard.scoped_sheet {
            if self.sheet_idx != si {
                return Err(TxError::InvalidSheet);
            }
            if !self
                .wb
                .sheets
                .get(si)
                .is_some_and(|sh| sh.identity == expected_id)
            {
                return Err(TxError::InvalidSheet);
            }
        }
        if self.wb.sheets.len() != guard.sheet_identities.len()
            || self
                .wb
                .sheets
                .iter()
                .zip(&guard.sheet_identities)
                .any(|(sh, &id)| sh.identity != id)
        {
            return Err(TxError::InvalidSheet);
        }
        Ok(())
    }

    /// Preflight a prepared Replace All batch across all touched sheets atomically:
    /// checks [`ReplacementGuard`], pivot overlap, and unified [`AccessRequirements`] +
    /// [`Self::preflight_access`] (including `ProtOp::FormatCells` when `replace_style` is set),
    /// binding a per-sheet [`CommitGuard`] before returning [`PreparedReplacement`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_replacement_tx(
        &mut self,
        guard: &ReplacementGuard,
        large: bool,
        before: std::sync::Arc<sheetcore::Workbook>,
        sheets: std::collections::BTreeMap<usize, (sheetcore::Sheet, Vec<(u32, u32)>)>,
        history: Option<sheetcore::undo::PreparedAction>,
        sample: Vec<CellDelta>,
        changes: usize,
        formula_edit: bool,
        replace_style: Option<u16>,
        status: String,
    ) -> Result<PreparedReplacement, TxError> {
        let drop_on_err = |large: bool,
                           before: std::sync::Arc<sheetcore::Workbook>,
                           sheets: std::collections::BTreeMap<usize, (sheetcore::Sheet, Vec<(u32, u32)>)>,
                           history: Option<sheetcore::undo::PreparedAction>| {
            if large {
                std::thread::spawn(move || {
                    drop(before);
                    drop(sheets);
                    drop(history);
                });
            }
        };

        if let Err(err) = self.verify_replacement_guard(guard) {
            drop_on_err(large, before, sheets, history);
            return Err(err);
        }

        let mut guards = Vec::with_capacity(sheets.len());
        let mut array_edits = Vec::new();
        for (&si, (staged, keys)) in &sheets {
            let Some(live_sh) = self.wb.sheets.get(si) else {
                drop_on_err(large, before, sheets, history);
                return Err(TxError::InvalidSheet);
            };
            if !live_sh.tables.is_empty()
                && keys.iter().any(|&(r, c)| {
                    crate::table_growth::includes_header(live_sh, (r, c, r, c))
                        && live_sh.authored_input(r, c) != staged.authored_input(r, c)
                })
            {
                self.status = crate::table_growth::header_edit_notice();
                drop_on_err(large, before, sheets, history);
                return Err(TxError::WriteBlocked);
            }
            guards.push(CommitGuard::for_live_sheet(self.doc_uid, si, live_sh));
            if keys.is_empty() {
                continue;
            }
            let mut req = AccessRequirements::for_sheet(si);
            req.content_cells.extend_from_slice(keys);
            if replace_style.is_some() {
                req.format_cell_coords.extend_from_slice(keys);
            }
            if let Err(err) = self.preflight_access(&req, "全部替换") {
                drop_on_err(large, before, sheets, history);
                return Err(err);
            }
            let sh = self.wb.sheet(si);
            if sh.arrays.is_empty() {
                continue;
            }
            let clearing = Self::array_clearing_keys(&sh.arrays, staged, keys);
            match sheetcore::undo::ArrayEdit::plan_overwrite(si, sh, &clearing, &[]) {
                Ok(Some(edit)) => array_edits.push(edit),
                Ok(None) => continue,
                Err(message) => {
                    self.status = message.into();
                    drop_on_err(large, before, sheets, history);
                    return Err(TxError::WriteBlocked);
                }
            }
            if let Err(err) = self.preflight_clear_covered_arrays_in_room(si, &clearing, "全部替换") {
                drop_on_err(large, before, sheets, history);
                return Err(err);
            }
        }

        Ok(PreparedReplacement {
            doc_uid: guard.doc_uid,
            scoped_sheet: guard.scoped_sheet,
            guards,
            array_edits,
            large,
            before,
            sheets,
            history,
            sample,
            changes,
            formula_edit,
            replace_style,
            status,
        })
    }

    /// Single authoritative commit exit for synchronous and asynchronous Replace All (M5.3c + M5.4):
    /// re-verifies every [`CommitGuard`], mutates live sheets, records revision + undo via
    /// `push_prepared_replacement`, runs unified [`Self::finish_post_mutation_effects`], and
    /// synchronously signs monotonic Lamport ops into [`CollabOutbox`].
    pub(crate) fn commit_prepared_replacement_tx(
        &mut self,
        mut prepared: PreparedReplacement,
    ) -> Result<(usize, String), TxError> {
        let guard_ok = prepared.doc_uid == self.doc_uid
            && prepared.scoped_sheet.is_none_or(|(si, id)| {
                self.sheet_idx == si
                    && self
                        .wb
                        .sheets
                        .get(si)
                        .is_some_and(|sh| sh.identity == id)
            })
            && prepared.guards.iter().all(|g| g.verify(self).is_ok());
        if !guard_ok {
            if prepared.large {
                crate::recalc_sched::dispose_large_value(prepared);
            }
            return Err(TxError::InvalidSheet);
        }

        // There is no safe "history-less" write mode for local replacements.
        // Reject incomplete or inconsistent plans before touching any sheet.
        let target_count: usize = prepared.sheets.values().map(|(_, keys)| keys.len()).sum();
        if target_count != prepared.changes
            || prepared.history.is_some() != (target_count != 0)
        {
            self.status = "替换计划与历史记录不一致，已取消操作".into();
            return Err(TxError::WriteBlocked);
        }
        let delegated_eligible = self.tasks.saving.is_none()
            && self.is_delegated_or_live_remote_guest()
            && self.only_shared_or_pending_outbox_edits();
        let touched_sheets: Vec<usize> = prepared.sheets.keys().copied().collect();
        let rec_cov_before = if delegated_eligible {
            self.capture_record_meta_coverage(&touched_sheets)
        } else {
            Vec::new()
        };
        let was_shared_only = self.only_shared_cell_edits();
        // Large offline plans use Full/None recalc. No coordinate copy is
        // needed unless the outbox will actually consume it.
        let collect_keys = !prepared.large || (self.net.is_some() && self.doc.collab.peer.is_some());
        let mut all_keys = Vec::with_capacity(if collect_keys { prepared.changes } else { 0 });
        let mut rich_notes = sheetcore::undo::NoteUndoEdit::default();
        let array_edits = std::mem::take(&mut prepared.array_edits);
        let mut synced_array_sheets: Vec<(
            usize,
            Vec<(sheetcore::model::CellRef, (u32, u32, u32, u32))>,
        )> = Vec::new();
        for (&si, (staged, keys)) in &mut prepared.sheets {
            let sh = &mut self.wb.sheets[si];
            let before_rich = crate::fill_ops::capture_rich_before_coords(sh, keys);
            let before_vm = sheetcore::undo::NoteUndoEdit::capture_vm(sh, si, keys);
            if prepared.large {
                sh.take_row_changes(staged);
                // Installing staged column pages bypasses Sheet::set. Retire
                // only successfully replaced anchors, after rebase has restored
                // any concurrent edits and marked literal blockers as authored.
                if !sh.dynamic_formula_declarations().is_empty() {
                    for &(r, c) in keys.iter() {
                        if sh.is_declared_dynamic_formula(r, c)
                            && prepared.before.sheet(si).formula_of(r, c) != sh.formula_of(r, c)
                        {
                            sh.set_dynamic_formula_declaration(r, c, false);
                        }
                    }
                }
                if !sh.rich.is_empty() {
                    for &pos in keys.iter() {
                        let keep_rich = sh.rich.get(&pos).is_some_and(|runs| {
                            sh.get(pos.0, pos.1).is_some_and(|cell| {
                                matches!(
                                    (&cell.formula, &cell.value),
                                    (None, sheetcore::Value::Text(t))
                                        if sheetcore::richtext::runs_text(runs) == t.as_ref()
                                )
                            })
                        });
                        if !keep_rich {
                            sh.rich.remove(&pos);
                        }
                    }
                }
            } else {
                for &(r, c) in keys.iter() {
                    let next = staged
                        .get(r, c)
                        .map(|cell| cell.into_owned())
                        .unwrap_or_default();
                    sh.set(r, c, next);
                }
            }
            rich_notes.vm.extend(sheetcore::undo::NoteUndoEdit::finish_vm(before_vm, sh));
            if let Some(edit) = array_edits.iter().find(|a| a.sheet == si) {
                synced_array_sheets.push((si, sheetcore::tx::canonical_legacy_arrays(&edit.before)));
                edit.install(sh);
            }
            if let Some(sheet_rich) = crate::fill_ops::finish_rich_note_edit(si, sh, before_rich) {
                sh.rich_dirty = true;
                sh.bump_display_style_revision();
                rich_notes.rich.extend(sheet_rich.rich);
            }
            if let Some(sid) = prepared.replace_style {
                for &(r, c) in keys.iter() {
                    sh.set_style(r, c, sid);
                }
            }
            if collect_keys {
                all_keys.extend(keys.iter().map(|&(r, c)| (si, r, c)));
            }
        }

        let status = prepared.status.clone();
        let changes = prepared.changes;
        let cleared_any_arrays = !array_edits.is_empty();
        if let Some(mut history) = prepared.history.take() {
            if !array_edits.is_empty() {
                history.set_arrays(array_edits);
            }
            let rich_notes_for_cov = (!rich_notes.is_empty()).then(|| rich_notes.clone());
            self.undo.push_prepared_replacement_with_notes(
                history,
                &prepared.before,
                (!rich_notes.is_empty()).then_some(rich_notes),
            );
            self.audit_sync_undo_steps();
            self.audit_note_local_sheet_keys_diff(
                "全部替换",
                &prepared.before,
                prepared
                    .sheets
                    .iter()
                    .map(|(&si, (_, keys))| (si, keys.as_slice())),
                &prepared.sample,
                prepared.changes,
            );
            if !prepared.sample.is_empty() {
                self.record_revision_sample_only("全部替换", &prepared.sample, prepared.changes);
            }
            let recalc = if cleared_any_arrays {
                RecalcScope::Full
            } else if prepared.large {
                let needs_full = prepared.formula_edit
                    || !self.doc.calc.deps_built
                    || !self.doc.calc.deps.is_empty()
                    || self.wb.sheets.iter().any(|s| {
                        s.has_formulas() || !s.arrays.is_empty() || !s.spilled.is_empty()
                    });
                if needs_full {
                    RecalcScope::Full
                } else {
                    RecalcScope::None
                }
            } else {
                RecalcScope::Cells(all_keys.clone())
            };
            self.finish_post_mutation_effects(&recalc, cleared_any_arrays, true, false, None);
            if (self.net.is_some() || self.doc.collab.room_lost) && !synced_array_sheets.is_empty() {
                for (si, before_canonical) in synced_array_sheets {
                    let _ = self.sync_legacy_arrays_meta(si, before_canonical, was_shared_only);
                }
            }
            if !all_keys.is_empty() {
                self.enqueue_collab_cell_ops(&all_keys);
            }
            if let Some(sid) = prepared.replace_style {
                let style = self.wb.styles.get(sid).clone();
                for (&si, (_, keys)) in &prepared.sheets {
                    if !keys.is_empty() {
                        let items = keys.iter().map(|&(r, c)| (r, c, style.clone())).collect();
                        self.queue_or_broadcast_style(si, items);
                    }
                }
            }
            if delegated_eligible && !all_keys.is_empty() {
                if let Some(rn) = rich_notes_for_cov.as_ref() {
                    self.mark_note_undo_edit_record_metadata_synced(rn, &rec_cov_before);
                }
                let _ = self.certify_delegated_edit(true);
            }
            if let Some((_, active_keys)) = prepared.sheets.get(&self.sheet_idx)
                && !active_keys.is_empty()
            {
                let undo_id = self.undo.top_undo_id();
                let _ = self.sync_edited_cells_for_wrap(active_keys, None, undo_id);
            }
        }
        self.status = status.clone();
        if prepared.large {
            crate::recalc_sched::dispose_large_value(prepared);
        }
        Ok((changes, status))
    }
}

impl SelectionEditHost for SheetApp {
    fn transform_plain_text(&mut self, label: &str, f: fn(&str) -> String) -> EditResult {
        self.start_or_run_selection_plan(label, SelectionPlan::Literals(std::sync::Arc::new(move |value| match value {
            sheetcore::Value::Text(text) => {
                let next = f(text);
                if next.encode_utf16().count() > 32_767 {
                    return Err(EditError::Invalid("转换后的文本过长，已取消整批操作"));
                }
                Ok(Some(sheetcore::Value::Text(next.into())))
            }
            _ => Ok(None),
        })), SelectionReport::Edit)
    }

    fn transform_numbers(&mut self, label: &str, f: impl Fn(f64) -> f64 + Send + Sync + 'static) -> EditResult {
        self.start_or_run_selection_plan(label, SelectionPlan::Literals(std::sync::Arc::new(move |value| {
            let sheetcore::Value::Number(n) = value else { return Ok(None) };
            let next = f(*n);
            if !next.is_finite() {
                return Err(EditError::Invalid("计算结果超出数值范围，已取消整批操作"));
            }
            Ok(Some(sheetcore::Value::Number(next)))
        })), SelectionReport::Edit)
    }

    fn format_numbers(&mut self, label: &str, format: &str) -> EditResult {
        self.start_or_run_selection_plan(label, SelectionPlan::NumberFormat(format.into()), SelectionReport::Edit)
    }
}

#[cfg(test)]
mod tests {
    use crate::arch_guard_tests;

    #[test]
    fn m6_flash_sorted_column_coverage_preserves_array_holes() {
        let _env = crate::test_env::TestEnv::new("flash-coverage");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb
            .sheet_mut(0)
            .arrays
            .push((sheetcore::CellRef::new(4, 1), (4, 1, 6, 1)));
        for (points, ok) in [
            (vec![(1, 1), (9, 1)], true),
            (vec![(1, 1), (4, 1), (5, 1), (6, 1)], true),
            (vec![(4, 1), (6, 1)], false),
            (vec![(4, 1), (4, 1), (6, 1)], false),
            (vec![(4, 1), (5, 2), (6, 1)], false),
            (vec![(3, 2), (5, 2), (6, 2)], true),
            (vec![(6, 1), (5, 1), (4, 1)], true),
        ] {
            assert_eq!(
                app.check_content_coverage(0, &points, &[], "填充").is_ok(),
                ok,
                "{points:?}"
            );
        }
        assert!(
            app.check_content_coverage(0, &[(4, 1), (6, 1)], &[(5, 1, 5, 1)], "填充")
                .is_ok()
        );
        app.wb
            .sheet_mut(0)
            .arrays
            .push((sheetcore::CellRef::new(10, 0), (15, 1, 10, 0)));
        assert!(
            app.check_content_coverage(0, &[(11, 0)], &[], "填充")
                .is_err()
        );
        assert!(
            app.check_content_coverage(0, &[(9, 0), (16, 0)], &[], "填充")
                .is_ok()
        );
        assert!(
            app.check_content_coverage(0, &[], &[(10, 0, 15, 1)], "填充")
                .is_ok()
        );
        app.wb.external_pivots.push(
            sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
                app.wb.sheet(0).identity,
                "费用".into(),
                "xl/pivotTables/pivotTable1.xml".into(),
                (25, 1, 20, 0),
            ),
        );
        assert!(
            app.check_content_coverage(0, &[(21, 0)], &[], "填充")
                .is_err()
        );
        assert!(
            app.check_content_coverage(0, &[(19, 0), (26, 0)], &[], "填充")
                .is_ok()
        );
    }

    #[test]
    fn m6_flash_formats_reuse_only_identical_base_and_number_format() {
        use sheetcore::{Cell, Value};
        let _env = crate::test_env::TestEnv::new("flash-format-reuse");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let mut bold = app.wb.styles.get(0).clone();
        bold.bold = true;
        let sid = app.wb.styles.intern(bold);
        let mut percent = app.wb.styles.get(0).clone();
        percent.format = "0%".into();
        let pct = app.wb.styles.intern(percent);
        let sh = app.wb.sheet_mut(0);
        for r in 0..=512 {
            let rate = if r % 4 < 2 {
                "税率10%"
            } else {
                "税率12.5%"
            };
            sh.set(
                r,
                0,
                Cell {
                    value: Value::text(rate),
                    formula: None,
                },
            );
            if r % 2 == 1 {
                sh.set_style(r, 1, sid);
            }
        }
        sh.set(
            0,
            1,
            Cell {
                value: Value::Number(0.1),
                formula: None,
            },
        );
        sh.set_style(0, 1, pct);
        let plan =
            sheetcore::flashfill::plan_flash_fill_in_workbook(&app.wb, 0, 0, 1, 0, 512, None)
                .unwrap();
        assert_eq!(plan.writes.len(), 512);
        assert!(app.commit_flash_batch(&[plan], "智能填充").unwrap() > 0);
        let check = |app: &crate::SheetApp| {
            for r in 1..=512 {
                let sh = app.wb.sheet(0);
                let style = app.wb.styles.get(sh.style_of(r, 1));
                assert_eq!(style.bold, r % 2 == 1);
                assert_eq!(style.format, if r % 4 < 2 { "0%" } else { "0.0%" });
                assert_eq!(
                    sh.value(r, 1),
                    Value::Number(if r % 4 < 2 { 0.1 } else { 0.125 })
                );
            }
        };
        check(&app);
        assert!(app.apply_undo(false));
        for r in 1..=512 {
            assert!(app.wb.sheet(0).input_state(r, 1).is_empty());
            assert_eq!(
                app.wb.sheet(0).style_of(r, 1),
                if r % 2 == 1 { sid } else { 0 }
            );
        }
        assert!(app.apply_undo(true));
        check(&app);
    }

    #[test]
    fn m6_flash_indexed_validation_preserves_priority_and_batch_references() {
        use sheetcore::dv::{DataValidation, DvKind, DvStyle};
        use sheetcore::{Cell, Value};

        let _env = crate::test_env::TestEnv::new("flash-indexed-validation");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let sh = app.wb.sheet_mut(0);
        for (r, amount) in ["5元", "20元", "30元", "30元"].iter().enumerate() {
            sh.set(
                r as u32,
                0,
                Cell {
                    value: Value::text(*amount),
                    formula: None,
                },
            );
        }
        sh.set(
            0,
            1,
            Cell {
                value: Value::Number(5.),
                formula: None,
            },
        );
        let bound = DataValidation {
            kind: DvKind::Whole,
            f1: "1".into(),
            f2: "10".into(),
            ..Default::default()
        };
        sh.dv = vec![
            DataValidation {
                ranges: vec![(1, 1, 1, 1)],
                kind: DvKind::Custom,
                f1: "=B2+10=B3".into(),
                ..Default::default()
            },
            DataValidation {
                ranges: vec![(2, 1, 2, 1)],
                kind: DvKind::List,
                f1: "=$B$4:$B$4".into(),
                ..Default::default()
            },
            DataValidation {
                ranges: vec![(3, 1, 3, 1)],
                error_style: DvStyle::Warning,
                ..bound.clone()
            },
            // Starts earlier than all other ranges but has lower precedence.
            DataValidation {
                ranges: vec![(0, 1, 3, 1)],
                ..bound
            },
        ];
        let plans =
            [
                sheetcore::flashfill::plan_flash_fill_in_workbook(&app.wb, 0, 0, 1, 0, 3, None)
                    .unwrap(),
            ];
        assert_eq!(plans[0].writes.len(), 3);
        let before = (app.doc_gen, app.undo.depth());
        let notices = app.validate_flash_fill(&plans, false).unwrap();
        assert_eq!(notices.cells, [(3, 1)]);
        assert_eq!(notices.warnings, 1);

        app.wb.sheet_mut(0).dv[1].f1 = "=$B$2:$B$2".into();
        assert!(matches!(app.validate_flash_fill(&plans, false), Err(s) if s.contains("B3")));
        app.wb.sheet_mut(0).dv[0].f1 = "=B2+11=B3".into();
        assert!(matches!(app.validate_flash_fill(&plans, false), Err(s) if s.contains("B2")));
        app.wb.sheet_mut(0).dv[0].f1 = "=B2+10=B3".into();
        app.wb.sheet_mut(0).dv.swap(0, 3);
        assert!(matches!(app.validate_flash_fill(&plans, false), Err(s) if s.contains("B2")));
        assert_eq!(before, (app.doc_gen, app.undo.depth()));
        assert!((1..=3).all(|r| app.wb.sheet(0).input_state(r, 1).is_empty()));
    }

    #[test]
    fn canvas_drafts_follow_sheet_moves_and_are_discarded_on_last_tab_delete() {
        use crate::app_state::{CanvasFocus, RightSidebarSlot};
        use sheetcore::textbox::TextBox;

        let _env = crate::test_env::TestEnv::new("canvas-draft-sheet-move");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        assert!(sheetcore::sheet_ops::insert_sheet(&mut app.wb, 1, sheetcore::Sheet::new("B")));
        for (i, text) in ["A", "B"].into_iter().enumerate() {
            app.wb.sheet_mut(i).textboxes.push(TextBox {
                text: text.into(),
                ..TextBox::default()
            });
        }
        let sheet_id = app.wb.sheet(0).identity;
        let before = app.wb.sheet(0).textboxes.clone();
        app.set_canvas_focus(CanvasFocus::shape_single(0));
        app.open_non_ai_sidebar(RightSidebarSlot::ShapeStudio);
        app.dialogs.collab_chart_app.shape_studio_pending_undo =
            Some((0, "设置对象格式".into(), before.clone()));
        let assert_moved = |app: &crate::SheetApp, idx| {
            assert_eq!(app.sheet_idx, idx);
            assert_eq!(app.wb.sheet(idx).identity, sheet_id);
            assert_eq!(app.canvas_focus(), &CanvasFocus::shape_single(0));
            assert_eq!(app.active_non_ai_sidebar(), Some(RightSidebarSlot::ShapeStudio));
            let pending = &app.dialogs.collab_chart_app.shape_studio_pending_undo;
            assert_eq!(pending.as_ref().map(|p| p.0), Some(idx));
        };
        assert!(app.swap_sheet_positions(0, 1));
        assert_moved(&app, 1);
        assert!(app.apply_undo(false));
        assert_moved(&app, 0);
        assert!(app.apply_undo(true));
        assert_moved(&app, 1);

        // Removing the last tab invalidates its index, even though the surviving
        // sheet also has a shape at position zero.
        app.interaction.tb_inline_edit = Some((0, "A draft".into(), before));
        let depth = app.undo.depth().0;
        app.delete_sheet_immediate(1);
        assert_eq!(app.wb.sheets.len(), 1);
        assert_eq!(app.sheet_idx, 0);
        assert_eq!(app.wb.sheet(0).textboxes[0].text, "B");
        assert_eq!(app.undo.depth(), (depth + 1, 0));
        assert_eq!(app.canvas_focus(), &CanvasFocus::Grid);
        assert_eq!(app.active_non_ai_sidebar(), None);
        assert!(app.interaction.tb_inline_edit.is_none());
        assert!(app.dialogs.collab_chart_app.shape_studio_pending_undo.is_none());
    }

    #[test]
    fn guardrail_skips_test_fixtures_but_checks_the_next_production_function() {
        let parsed = arch_guard_tests::parse_production_source(
            "#[test]\nfn fixture() {\nwb.names.push(test_name);\n}\nfn actual() {\nwb.names.push(real_name);\n}",
        );
        let hits = arch_guard_tests::find_forbidden_defined_name_hits(&parsed);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 6);
        assert!(parsed.snippet(hits[0].line).contains("real_name"));
    }

    #[test]
    fn phase5_tx_architecture_guardrail_no_bypassed_undo_or_defined_names() {
        arch_guard_tests::assert_no_bypassed_phase5_undo_or_defined_names();
    }

    #[test]
    fn m3b_guardrail_no_manual_ai_cell_batch_broadcast_bypass() {
        use arch_guard_tests::{Delim, TokenKind};

        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root")
            .to_path_buf();
        let files = [
            "crates/app/src/ai_agent.rs",
            "crates/app/src/ai_sandbox/host_ops.rs",
        ];
        let mut violations = Vec::new();
        for rel in files {
            let src = std::fs::read_to_string(root.join(rel))
                .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));
            let parsed = arch_guard_tests::parse_production_source(&src);
            let tokens = &parsed.tokens;
            for i in 0..tokens.len().saturating_sub(2) {
                if tokens[i].kind == TokenKind::Dot
                    && matches!(
                        tokens[i + 1].kind,
                        TokenKind::Ident("broadcast_style" | "broadcast_cells")
                    )
                    && tokens[i + 2].kind == TokenKind::Open(Delim::Paren)
                {
                    let line = tokens[i + 1].line;
                    violations.push(format!("{rel}:{line}: {}", parsed.snippet(line)));
                }
            }
        }
        assert!(
            violations.is_empty(),
            "M3b guardrail violation: AI batch writes must broadcast solely via tx_exec/TxCommit::collab_sync:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn m3b_noop_cell_batch_leaves_undo_dirty_doc_gen_and_peer_untouched() {
        use sheetcore::tx::{CellBatchIntent, CellWrite, RecalcScope};
        use sheetcore::{Cell, Value};

        let env = crate::test_env::TestEnv::new("m3b-noop-cell-batch");
        let (mut host, _guest) = crate::data_reorder::sort_apps_with_baseline(&env, |_| {});
        let bold_sid = host.wb.sheet(0).style_of(0, 0);
        host.wb.dirty = false;
        let undo0 = host.undo.depth();
        let gen0 = host.doc_gen;

        // 1. Empty batch
        let empty = host
            .execute_cell_batch_tx_detailed(
                CellBatchIntent {
                    sheet: 0,
                    writes: Vec::new(),
                },
                Some("空批次".into()),
                (0, 0, 0),
                false,
                true,
            )
            .unwrap();
        assert_eq!(empty.entry_id, 0);
        assert!(empty.collab_sync.is_empty());
        assert_eq!(empty.effects.recalc, RecalcScope::None);
        assert!(!host.wb.dirty);
        assert_eq!(host.doc_gen, gen0);
        assert_eq!(host.undo.depth(), undo0);

        // 2. Same-value + same-style overwrite on normal non-spill cell (0, 0)
        let same = host
            .execute_cell_batch_tx_detailed(
                CellBatchIntent {
                    sheet: 0,
                    writes: vec![CellWrite::cell_and_style(
                        0,
                        0,
                        Cell {
                            value: Value::Number(2.0),
                            formula: None,
                        },
                        bold_sid,
                    )],
                },
                Some("同值覆写".into()),
                (0, 0, 0),
                false,
                true,
            )
            .unwrap();
        assert_eq!(same.entry_id, 0);
        assert!(same.collab_sync.is_empty());
        assert_eq!(same.effects.recalc, RecalcScope::None);
        assert!(!host.wb.dirty, "no-op CellBatch must not mark wb.dirty");
        assert_eq!(host.doc_gen, gen0, "no-op CellBatch must not bump doc_gen");
        assert_eq!(host.undo.depth(), undo0, "no-op CellBatch must not push undo");
    }

    #[test]
    fn m3b_pure_style_and_deferred_recalc_broadcast_complete_in_live_room() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::style::CellStyle;
        use sheetcore::tx::{CellBatchIntent, CellWrite, RecalcScope, TxDeliveryState};
        use sheetcore::{Cell, Value};

        let env = crate::test_env::TestEnv::new("m3b-pure-style-defer-recalc");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

        let mut highlight = CellStyle::default();
        highlight.font = "Calibri".into();
        highlight.size = 11.0;
        highlight.italic = true;
        highlight.fill = Some([255, 232, 200]);
        highlight.format = "#,##0.00".into();
        let highlight_id = host.wb.styles.intern(highlight.clone());

        // Part A: Pure style edit (values unchanged, RecalcScope::None) STILL broadcasts styles!
        let undo0 = host.undo.depth();
        let style_out = host
            .execute_cell_batch_tx_detailed(
                CellBatchIntent {
                    sheet: 0,
                    writes: vec![
                        CellWrite::style(1, 0, highlight_id),
                        CellWrite::style(3, 2, highlight_id),
                    ],
                },
                Some("纯样式批量修改".into()),
                (0, 1, 0),
                false,
                true,
            )
            .unwrap();
        assert!(style_out.entry_id > 0);
        assert_eq!(style_out.delivery, TxDeliveryState::HostConfirmed);
        assert_eq!(style_out.effects.recalc, RecalcScope::None);
        assert!(style_out.collab_sync.cells.is_empty());
        assert_eq!(style_out.collab_sync.styles.len(), 2);
        assert_eq!(host.undo.depth(), (undo0.0 + 1, 0));

        until(&mut host, &mut guest, |_, g| {
            let sh = g.wb.sheet(0);
            g.wb.styles.get(sh.style_of(1, 0)) == &highlight
                && g.wb.styles.get(sh.style_of(3, 2)) == &highlight
        });

        // Save/reload persistence check + Undo/Redo roundtrip for pure style edit
        let saved = env.path("pure_style_live.xlsx");
        sheetcore::xlsx::save_atomic(&saved, &host.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&saved).unwrap();
        assert_eq!(reloaded.styles.get(reloaded.sheets[0].style_of(1, 0)), &highlight);
        assert_eq!(reloaded.styles.get(reloaded.sheets[0].style_of(3, 2)), &highlight);

        assert!(host.apply_undo(false), "{}", host.status);
        assert!(!host.wb.styles.get(host.wb.sheet(0).style_of(1, 0)).italic);
        assert!(host.wb.styles.get(host.wb.sheet(0).style_of(3, 2)).fill.is_none());
        // Blank cell C4 (3, 2) pure-style undo also syncs reverted style to peer in live room!
        until(&mut host, &mut guest, |_, g| {
            let sh = g.wb.sheet(0);
            !g.wb.styles.get(sh.style_of(1, 0)).italic
                && g.wb.styles.get(sh.style_of(3, 2)).fill.is_none()
        });
        assert!(host.apply_undo(true), "{}", host.status);
        assert_eq!(host.wb.styles.get(host.wb.sheet(0).style_of(1, 0)), &highlight);
        until(&mut host, &mut guest, |_, g| {
            let sh = g.wb.sheet(0);
            g.wb.styles.get(sh.style_of(1, 0)) == &highlight
                && g.wb.styles.get(sh.style_of(3, 2)) == &highlight
        });

        // Verify remote modification by peer (`op.site != my_site`) STILL blocks host undo!
        host.execute_cell_batch_tx_opts(
            CellBatchIntent {
                sheet: 0,
                writes: vec![CellWrite::cell(
                    6,
                    0,
                    Cell { value: Value::Number(11.0), formula: None },
                )],
            },
            Some("宿主写入A7".into()),
            (0, 6, 0),
            false,
            true,
        )
        .unwrap();
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(6, 0) == Value::Number(11.0)
        });
        guest
            .execute_cell_batch_tx_opts(
                CellBatchIntent {
                    sheet: 0,
                    writes: vec![CellWrite::cell(
                        6,
                        0,
                        Cell { value: Value::Number(22.0), formula: None },
                    )],
                },
                Some("协作者改写A7".into()),
                (0, 6, 0),
                false,
                true,
            )
            .unwrap();
        until(&mut host, &mut guest, |h, _| {
            h.wb.sheet(0).value(6, 0) == Value::Number(22.0)
                && h.doc
                    .collab
                    .peer
                    .as_ref()
                    .and_then(|p| p.cells.get(&(0, 6, 0)))
                    .is_some_and(|op| op.site == 2)
        });
        assert!(
            !host.apply_undo(false),
            "host undo must skip cell modified by another peer"
        );
        assert_eq!(host.wb.sheet(0).value(6, 0), Value::Number(22.0));

        // Part B: defer_recalc = true STILL broadcasts BOTH cells and styles immediately!
        let mut blue = CellStyle::default();
        blue.bold = true;
        blue.fill = Some([210, 230, 255]);
        blue.format = "0.00".into();
        let blue_id = host.wb.styles.intern(blue.clone());

        let deferred = host
            .execute_cell_batch_tx_detailed(
                CellBatchIntent {
                    sheet: 0,
                    writes: vec![
                        CellWrite::cell_and_style(
                            4,
                            0,
                            Cell {
                                value: Value::Number(15.0),
                                formula: None,
                            },
                            blue_id,
                        ),
                        CellWrite::cell_and_style(
                            4,
                            1,
                            Cell {
                                value: Value::Empty,
                                formula: Some("=A5*3".into()),
                            },
                            blue_id,
                        ),
                    ],
                },
                Some("延迟重算批量写入".into()),
                (0, 4, 0),
                true,
                true,
            )
            .unwrap();
        assert!(deferred.entry_id > 0);
        assert_eq!(deferred.effects.recalc, RecalcScope::None);
        assert_eq!(deferred.deferred_recalc_cells, vec![(0, 4, 0), (0, 4, 1)]);
        assert_eq!(deferred.collab_sync.cells, vec![(0, 4, 0), (0, 4, 1)]);
        assert_eq!(deferred.collab_sync.styles.len(), 2);

        // Guest receives BOTH cells (and computes B5=45) AND blue styles BEFORE host runs deferred recalc!
        until(&mut host, &mut guest, |_, g| {
            let sh = g.wb.sheet(0);
            sh.value(4, 0) == Value::Number(15.0)
                && sh.formula_of(4, 1) == Some("=A5*3")
                && sh.value(4, 1) == Value::Number(45.0)
                && g.wb.styles.get(sh.style_of(4, 0)) == &blue
                && g.wb.styles.get(sh.style_of(4, 1)) == &blue
        });

        host.fast_recalc_cells(&deferred.deferred_recalc_cells);
        assert_eq!(host.wb.sheet(0).value(4, 1), Value::Number(45.0));
    }

    #[test]
    fn m3b_same_value_spill_tail_overwrite_syncs_to_peer_and_reverts_cleanly() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::tx::{CellBatchIntent, CellWrite};
        use sheetcore::{Cell, CellRef, Value};

        let env = crate::test_env::TestEnv::new("m3b-spill-tail-live");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

        host.execute_cell_batch_tx_opts(
            CellBatchIntent {
                sheet: 0,
                writes: vec![
                    CellWrite::cell(0, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(3,1)".into()) }),
                    CellWrite::cell(1, 0, Cell::default()),
                ],
            },
            Some("动态数组".into()),
            (0, 0, 0),
            false,
            true,
        )
        .unwrap();

        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(1, 0) == Value::Number(2.0)
                && h.wb.sheet(0).spilled.contains(&CellRef::new(1, 0))
                && g.wb.sheet(0).value(1, 0) == Value::Number(2.0)
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 0))
        });

        // Overwrite spill tail A2 with exact same value `2.0` -> ownership change must sync & trigger #SPILL!
        let out = host
            .execute_cell_batch_tx_detailed(
                CellBatchIntent {
                    sheet: 0,
                    writes: vec![CellWrite::cell(
                        1,
                        0,
                        Cell {
                            value: Value::Number(2.0),
                            formula: None,
                        },
                    )],
                },
                Some("覆盖溢出尾格".into()),
                (0, 1, 0),
                false,
                true,
            )
            .unwrap();
        assert!(out.entry_id > 0);
        assert_eq!(out.collab_sync.cells, vec![(0, 1, 0)]);
        assert_eq!(out.collab_sync.overwritten_spills, vec![(0, 1, 0)]);
        assert!(matches!(host.wb.sheet(0).value(0, 0), Value::Error(_)));
        assert!(!host.wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));

        until(&mut host, &mut guest, |_, g| {
            matches!(g.wb.sheet(0).value(0, 0), Value::Error(_))
                && g.wb.sheet(0).value(1, 0) == Value::Number(2.0)
                && !g.wb.sheet(0).spilled.contains(&CellRef::new(1, 0))
        });

        // Undo on host restores dynamic-array spill ownership and full output.
        assert!(host.apply_undo(false), "{}", host.status);
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(2.0));
        assert_eq!(host.wb.sheet(0).value(2, 0), Value::Number(3.0));
        assert!(host.wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(0, 0) == Value::Number(1.0)
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 0))
                && g.wb.sheet(0).value(2, 0) == Value::Number(3.0)
        });
        assert!(host.apply_undo(true), "{}", host.status);
        until(&mut host, &mut guest, |_, g| {
            sheetcore::formula::is_cached_spill_error(&g.wb.sheet(0).value(0, 0))
                && !g.wb.sheet(0).spilled.contains(&CellRef::new(1, 0))
                && g.wb.sheet(0).value(1, 0) == Value::Number(2.0)
        });
    }

    #[test]
    fn m3b_collab_lock_conflict_rejects_without_confirmed_undo_for_ordinary_and_ai_batches() {
        use crate::ai_agent::ToolCallSpec;
        use crate::ai_sandbox::host_ops::WorkbookBridge;
        use crate::ai_sandbox::{HostRequest, SandboxHost};
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use serde_json::json;
        use sheetcore::tx::{CellBatchIntent, CellWrite, TxError};
        use sheetcore::{Cell, Value};

        let env = crate::test_env::TestEnv::new("m3b-lock-conflict-reject");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

        // Guest acquires edit lock on B2 (row=1, col=1).
        guest.editor.edit_sel = Some((1, 1));
        guest.doc.collab.pending_edit = Some("2".into());
        guest.net.as_ref().unwrap().request_lock(0, 1, 1, "G");
        until(&mut host, &mut guest, |h, g| {
            h.lock_holder_on(0, 1, 1).is_some()
                && h.net
                    .as_ref()
                    .unwrap()
                    .host_lock_conflict_cells(0, &[(1, 1)])
                    .is_some()
                && g.doc.collab.my_lock == Some((0, 1, 1))
        });

        host.wb.dirty = false;
        let undo0 = host.undo.depth();
        let gen0 = host.doc_gen;

        // 1. Ordinary execute_cell_batch_tx_opts rejected before mutating wb or pushing undo
        let err = host
            .execute_cell_batch_tx_opts(
                CellBatchIntent {
                    sheet: 0,
                    writes: vec![CellWrite::cell(
                        1,
                        1,
                        Cell {
                            value: Value::Number(999.0),
                            formula: None,
                        },
                    )],
                },
                Some("冲突写入".into()),
                (0, 1, 1),
                false,
                true,
            )
            .unwrap_err();
        assert_eq!(err, TxError::CollabRejected);

        // 2. AI set_cells rejected without mutating wb or pushing undo
        let ai_set = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({"edits": [{"cell": "B2", "value": 888}]}),
        };
        assert!(host.apply_ai_write_tool_for_test(&ai_set, true).is_err());

        // 3. AI fill_formula_range overlapping locked B2 rejected cleanly
        let ai_fill = ToolCallSpec {
            name: "fill_formula_range".into(),
            arguments: json!({"range": "A1:C3", "top_left_formula": "=1+1"}),
        };
        assert!(host.apply_ai_write_tool_for_test(&ai_fill, true).is_err());

        // 4. AI Python sandbox StagedWorkbookPatch rejected cleanly on commit_to_app
        let mut bridge = WorkbookBridge::from_app(&host, &[], None).unwrap();
        let resp = bridge.handle_call(HostRequest {
            name: "wb_set_cells".into(),
            args: vec![json!([{"cell": "B2", "value": 777}])],
            kwargs: Default::default(),
        });
        assert!(
            matches!(resp, crate::ai_sandbox::HostResponse::Ok { .. }),
            "{resp:?}"
        );
        assert!(bridge.into_patch().commit_to_app(&mut host).is_err());

        // All 4 rejected attempts left workbook, dirty bit, doc_gen, and UndoStack 100% clean!
        assert_eq!(host.undo.depth(), undo0);
        assert!(!host.wb.dirty);
        assert_eq!(host.doc_gen, gen0);
        assert_eq!(host.wb.sheet(0).value(1, 1), Value::Empty);
        assert_eq!(guest.wb.sheet(0).value(1, 1), Value::Empty);
    }

    #[test]
    fn m3b_ordinary_batch_ai_set_cells_ai_sandbox_and_ctrl_enter_produce_equivalent_undo_and_broadcast()
    {
        use crate::ai_agent::ToolCallSpec;
        use crate::ai_sandbox::host_ops::WorkbookBridge;
        use crate::ai_sandbox::{HostRequest, SandboxHost};
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use serde_json::json;
        use sheetcore::tx::{CellBatchIntent, CellWrite};
        use sheetcore::{Cell, Value};

        let env = crate::test_env::TestEnv::new("m3b-ordinary-vs-ai-equiv");

        // Room 1: Ordinary execute_cell_batch_tx_detailed
        let (mut h1, mut g1) = sort_apps_with_baseline(&env, |_| {});

        let mut expected_c_style = h1.wb.styles.get(0).clone();
        expected_c_style.bold = true;
        expected_c_style.fill = Some([0xDD, 0xF5, 0xDD]);
        expected_c_style.format = "0.00".into();

        let mut expected_d_style = h1.wb.styles.get(0).clone();
        expected_d_style.bold = true;
        expected_d_style.fill = Some([0xDD, 0xF5, 0xDD]);

        let undo1_0 = h1.undo.depth();
        let c_sid = h1.wb.styles.intern(expected_c_style.clone());
        let d_sid = h1.wb.styles.intern(expected_d_style.clone());
        let out1 = h1
            .execute_cell_batch_tx_detailed(
                CellBatchIntent {
                    sheet: 0,
                    writes: vec![
                        CellWrite::cell_and_style(
                            0,
                            2,
                            Cell { value: Value::Number(10.0), formula: None },
                            c_sid,
                        ),
                        CellWrite::cell_and_style(
                            1,
                            2,
                            Cell { value: Value::Empty, formula: Some("=C1*5".into()) },
                            c_sid,
                        ),
                        CellWrite::style(0, 3, d_sid),
                    ],
                },
                Some("普通批量写入".into()),
                (0, 0, 2),
                false,
                true,
            )
            .unwrap();
        assert!(out1.entry_id > 0);
        assert_eq!(out1.collab_sync.cells, vec![(0, 0, 2), (0, 1, 2)]);
        assert_eq!(out1.collab_sync.styles.len(), 3);

        // Room 2: AI set_cells (defer_recalc = true + batched fast_recalc_cells)
        let (mut h2, mut g2) = sort_apps_with_baseline(&env, |_| {});
        let undo2_0 = h2.undo.depth();
        let ai_tc = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({
                "edits": [
                    {"cell": "C1", "value": 10, "bold": true, "fill_hex": "#DDF5DD", "format": "0.00"},
                    {"cell": "C2", "formula": "=C1*5", "bold": true, "fill_hex": "#DDF5DD", "format": "0.00"},
                    {"cell": "D1", "bold": true, "fill_hex": "#DDF5DD"}
                ]
            }),
        };
        let touched2 = h2.apply_ai_write_tool_for_test(&ai_tc, true).unwrap();
        assert_eq!(touched2, vec![(0, 0, 2), (0, 1, 2)], "pure-style D1 excluded from recalc seeds");
        h2.fast_recalc_cells(&touched2);

        // Room 3: AI Python sandbox StagedWorkbookPatch::commit_to_app
        let (mut h3, mut g3) = sort_apps_with_baseline(&env, |_| {});
        let undo3_0 = h3.undo.depth();
        let mut bridge = WorkbookBridge::from_app(&h3, &[], None).unwrap();
        let resp = bridge.handle_call(HostRequest {
            name: "wb_set_cells".into(),
            args: vec![json!([
                {"cell": "C1", "value": 10, "bold": true, "fill_hex": "#DDF5DD", "format": "0.00"},
                {"cell": "C2", "formula": "=C1*5", "bold": true, "fill_hex": "#DDF5DD", "format": "0.00"},
                {"cell": "D1", "bold": true, "fill_hex": "#DDF5DD"}
            ])],
            kwargs: Default::default(),
        });
        assert!(
            matches!(resp, crate::ai_sandbox::HostResponse::Ok { .. }),
            "{resp:?}"
        );
        let receipt = bridge.into_patch().commit_to_app(&mut h3).unwrap();
        assert_eq!(receipt.undo_ids.len(), 1);

        // Verify ALL 3 rooms produce identical Host state, Guest live broadcast, and Undo/Redo behavior!
        for (name, h, g, undo0) in [
            ("ordinary", &mut h1, &mut g1, undo1_0),
            ("ai_set_cells", &mut h2, &mut g2, undo2_0),
            ("ai_sandbox", &mut h3, &mut g3, undo3_0),
        ] {
            assert_eq!(h.wb.sheet(0).value(0, 2), Value::Number(10.0), "{name} host C1");
            assert_eq!(h.wb.sheet(0).value(1, 2), Value::Number(50.0), "{name} host C2");
            assert_eq!(h.wb.sheet(0).value(0, 3), Value::Empty, "{name} host D1 value");
            assert_eq!(h.wb.styles.get(h.wb.sheet(0).style_of(0, 2)), &expected_c_style, "{name} host C1 style");
            assert_eq!(h.wb.styles.get(h.wb.sheet(0).style_of(1, 2)), &expected_c_style, "{name} host C2 style");
            assert_eq!(h.wb.styles.get(h.wb.sheet(0).style_of(0, 3)), &expected_d_style, "{name} host D1 style");
            assert_eq!(h.undo.depth(), (undo0.0 + 1, 0), "{name} single undo entry");

            until(h, g, |_, guest| {
                let sh = guest.wb.sheet(0);
                sh.value(0, 2) == Value::Number(10.0)
                    && sh.value(1, 2) == Value::Number(50.0)
                    && sh.value(0, 3) == Value::Empty
                    && guest.wb.styles.get(sh.style_of(0, 2)) == &expected_c_style
                    && guest.wb.styles.get(sh.style_of(1, 2)) == &expected_c_style
                    && guest.wb.styles.get(sh.style_of(0, 3)) == &expected_d_style
            });

            // Undo & Redo roundtrip equivalence
            assert!(h.apply_undo(false), "{name} undo failed: {}", h.status);
            assert_eq!(h.wb.sheet(0).value(0, 2), Value::Empty, "{name} undo C1");
            assert_eq!(h.wb.sheet(0).value(1, 2), Value::Empty, "{name} undo C2");
            assert!(!h.wb.styles.get(h.wb.sheet(0).style_of(0, 3)).bold, "{name} undo D1 style");

            assert!(h.apply_undo(true), "{name} redo failed: {}", h.status);
            assert_eq!(h.wb.sheet(0).value(1, 2), Value::Number(50.0), "{name} redo C2");
            assert_eq!(h.wb.styles.get(h.wb.sheet(0).style_of(0, 3)), &expected_d_style, "{name} redo D1 style");
        }

        // Also verify Ctrl+Enter (commit_edit_fill_selection) flows through unified tx_exec & broadcasts live!
        h1.sel = (0, 4);
        h1.sel_end = (1, 4);
        h1.editing = Some(crate::EditState::new("=A1*10".into()));
        let undo_before_ctrl_enter = h1.undo.depth();
        assert!(h1.commit_edit_fill_selection(), "{}", h1.status);
        assert_eq!(h1.undo.depth(), (undo_before_ctrl_enter.0 + 1, 0));
        assert_eq!(h1.wb.sheet(0).value(0, 4), Value::Number(20.0));
        assert_eq!(h1.wb.sheet(0).value(1, 4), Value::Number(10.0));
        until(&mut h1, &mut g1, |_, guest| {
            guest.wb.sheet(0).value(0, 4) == Value::Number(20.0)
                && guest.wb.sheet(0).value(1, 4) == Value::Number(10.0)
        });
    }

    #[test]
    fn m3b_remote_payload_replay_is_idempotent_and_never_pushes_undo() {
        use sheetcore::style::CellStyle;
        use sheetcore::tx::{CellWrite, TxDeliveryState, TxIntent, WorkbookTx};
        use sheetcore::{Cell, Value};

        let _env = crate::test_env::TestEnv::new("m3b-remote-replay-app");
        let ctx = eframe::egui::Context::default();
        let mut src = crate::SheetApp::new_with_context(&ctx, None);
        let mut dst = crate::SheetApp::new_with_context(&ctx, None);

        let mut st = CellStyle::default();
        st.bold = true;
        st.fill = Some([240, 248, 255]);
        let sid = src.wb.styles.intern(st.clone());

        let commit = WorkbookTx::execute_with_label(
            &mut src.wb,
            TxIntent::from_cell_batch(
                0,
                vec![
                    CellWrite::cell_and_style(
                        0,
                        0,
                        Cell { value: Value::Number(12.0), formula: None },
                        sid,
                    ),
                    CellWrite::cell(
                        0,
                        1,
                        Cell { value: Value::Empty, formula: Some("=A1*4".into()) },
                    ),
                    CellWrite::style(2, 2, sid),
                ],
            ),
            Some("源端编辑".into()),
            (0, 0, 0),
        )
        .unwrap();
        let payload = commit.build_collab_payload(&src.wb);

        // First replay updates dst, calculates formula, and NEVER records local undo.
        dst.wb.dirty = false;
        let r1 = dst.apply_remote_tx_payload(&payload).unwrap();
        assert_eq!(r1.delivery, TxDeliveryState::RemoteApplied);
        assert!(!r1.is_noop());
        assert_eq!(dst.undo.depth(), (0, 0));
        assert_eq!(dst.wb.sheet(0).value(0, 0), Value::Number(12.0));
        assert_eq!(dst.wb.sheet(0).value(0, 1), Value::Number(48.0));
        assert_eq!(dst.wb.styles.get(dst.wb.sheet(0).style_of(2, 2)), &st);

        // Second replay of the exact same payload is a strict no-op (dirty & doc_gen untouched).
        dst.wb.dirty = false;
        let gen_after_1 = dst.doc_gen;
        let r2 = dst.apply_remote_tx_payload(&payload).unwrap();
        assert_eq!(r2.delivery, TxDeliveryState::RemoteApplied);
        assert!(r2.is_noop());
        assert!(!dst.wb.dirty);
        assert_eq!(dst.doc_gen, gen_after_1);
        assert_eq!(dst.undo.depth(), (0, 0));
    }

    #[test]
    fn m3b_remote_payload_replay_clearing_spill_blocker_is_strictly_idempotent() {
        use sheetcore::tx::{CellWrite, TxDeliveryState, TxIntent, WorkbookTx};
        use sheetcore::{Cell, CellRef, Value};

        let _env = crate::test_env::TestEnv::new("m3b-remote-spill-blocker-idempotent");
        let ctx = eframe::egui::Context::default();
        let mut src = crate::SheetApp::new_with_context(&ctx, None);
        let mut dst = crate::SheetApp::new_with_context(&ctx, None);

        // Both replicas start with =SEQUENCE(3,1) in A1 blocked by literal 99 in A2 -> #SPILL!.
        for app in [&mut src, &mut dst] {
            app.wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=SEQUENCE(3,1)".into()),
                },
            );
            app.wb.sheet_mut(0).set(
                1,
                0,
                Cell {
                    value: Value::Number(99.0),
                    formula: None,
                },
            );
            app.recalc_all_and_deps_adaptive();
            assert!(matches!(app.wb.sheet(0).value(0, 0), Value::Error(_)));
            assert!(!app.wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
            app.wb.dirty = false;
        }

        // Source clears blocker A2 and recalculates -> A2 is now spilled with derived value 2.0,
        // so build_collab_payload encodes (0, 1, 0, Cell::default()).
        let commit = WorkbookTx::execute_with_label(
            &mut src.wb,
            TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 0, Cell::default())]),
            Some("清除溢出阻塞格".into()),
            (0, 1, 0),
        )
        .unwrap();
        src.apply_tx_effects(&commit.label, &commit.effects);
        assert_eq!(src.wb.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(src.wb.sheet(0).value(1, 0), Value::Number(2.0));
        assert_eq!(src.wb.sheet(0).value(2, 0), Value::Number(3.0));
        assert!(src.wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));

        let payload = commit.build_collab_payload(&src.wb);
        assert_eq!(payload.cells.len(), 1);
        assert!(payload.cells[0].3.is_blank());

        // First replay clears blocker on dst and resolves #SPILL! into full spilled array.
        dst.wb.dirty = false;
        let r1 = dst.apply_remote_tx_payload(&payload).unwrap();
        assert_eq!(r1.delivery, TxDeliveryState::RemoteApplied);
        assert!(!r1.is_noop());
        assert_eq!(dst.undo.depth(), (0, 0));
        assert_eq!(dst.wb.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(dst.wb.sheet(0).value(1, 0), Value::Number(2.0));
        assert_eq!(dst.wb.sheet(0).value(2, 0), Value::Number(3.0));
        assert!(dst.wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
        assert!(dst.wb.sheet(0).spilled.contains(&CellRef::new(2, 0)));

        // Duplicate replay of the exact same blank-blocker payload must be a strict no-op:
        // must NOT strip A2 from `spilled`, dirty wb, or bump doc_gen.
        dst.wb.dirty = false;
        let gen_after_1 = dst.doc_gen;
        let r2 = dst.apply_remote_tx_payload(&payload).unwrap();
        assert_eq!(r2.delivery, TxDeliveryState::RemoteApplied);
        assert!(r2.is_noop(), "duplicate replay of blank cell over spilled cell must be no-op");
        assert!(!dst.wb.dirty, "duplicate replay must not dirty workbook");
        assert_eq!(dst.doc_gen, gen_after_1, "duplicate replay must not bump doc_gen");
        assert_eq!(dst.undo.depth(), (0, 0));
        assert_eq!(dst.wb.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(dst.wb.sheet(0).value(1, 0), Value::Number(2.0));
        assert_eq!(dst.wb.sheet(0).value(2, 0), Value::Number(3.0));
        assert!(dst.wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
        assert!(dst.wb.sheet(0).spilled.contains(&CellRef::new(2, 0)));

        // Contrast: replaying a remote NON-BLANK literal `2.0` onto spilled A2 still takes
        // ownership and triggers #SPILL!, and its duplicate replay is also strictly idempotent.
        let overwrite_commit = WorkbookTx::execute_with_label(
            &mut src.wb,
            TxIntent::from_cell_batch(
                0,
                vec![CellWrite::cell(
                    1,
                    0,
                    Cell { value: Value::Number(2.0), formula: None },
                )],
            ),
            Some("覆盖溢出尾格".into()),
            (0, 1, 0),
        )
        .unwrap();
        let overwrite_payload = overwrite_commit.build_collab_payload(&src.wb);
        dst.wb.dirty = false;
        let o1 = dst.apply_remote_tx_payload(&overwrite_payload).unwrap();
        assert!(!o1.is_noop());
        assert!(matches!(dst.wb.sheet(0).value(0, 0), Value::Error(_)));
        assert_eq!(dst.wb.sheet(0).value(1, 0), Value::Number(2.0));
        assert!(!dst.wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));

        dst.wb.dirty = false;
        let gen_after_o1 = dst.doc_gen;
        let o2 = dst.apply_remote_tx_payload(&overwrite_payload).unwrap();
        assert!(o2.is_noop());
        assert!(!dst.wb.dirty);
        assert_eq!(dst.doc_gen, gen_after_o1);
    }

    /// M5.2 prototype: batch trim in <= 5 lines of business logic built on the unified
    /// `PreparedEdit` + `finalize_local_commit` spine.
    fn trim_rect_prototype(
        app: &mut crate::SheetApp,
        sheet: usize,
        rect: (u32, u32, u32, u32),
    ) -> Result<super::TxBatchOutcome, sheetcore::tx::TxError> {
        app.execute_text_transform_in_rect(sheet, rect, "批量去首尾空格", |s| {
            let trimmed = s.trim();
            (trimmed != s).then(|| trimmed.to_owned())
        })
    }

    #[test]
    fn m52_trim_prototype_protected_sheet_rejection_and_access_requirements_leave_zero_residue() {
        use super::AccessRequirements;
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::protection::SheetProtection;
        use sheetcore::tx::{CellBatchIntent, CellWrite, TxError};
        use sheetcore::{Cell, Value};

        let env = crate::test_env::TestEnv::new("m52-trim-protected-reject");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

        let mut unlocked_st = host.wb.styles.get(0).clone();
        unlocked_st.locked = false;
        let unlocked_sid = host.wb.styles.intern(unlocked_st.clone());
        let mut unlocked_bold = unlocked_st;
        unlocked_bold.bold = true;
        let unlocked_bold_sid = host.wb.styles.intern(unlocked_bold);

        host.execute_cell_batch_edit(
            CellBatchIntent::new(
                0,
                vec![
                    CellWrite::cell(
                        0,
                        0,
                        Cell { value: Value::Text("  Alpha  ".into()), formula: None },
                    ),
                    CellWrite::cell_and_style(
                        0,
                        1,
                        Cell { value: Value::Text("  Beta  ".into()), formula: None },
                        unlocked_sid,
                    ),
                ],
            ),
            "准备受保护测试数据",
            (0, 0, 0),
        )
        .unwrap();
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(0, 0) == Value::Text("  Alpha  ".into())
                && g.wb.sheet(0).value(0, 1) == Value::Text("  Beta  ".into())
        });

        host.wb.sheet_mut(0).protection = Some(SheetProtection {
            sheet: true,
            ..Default::default()
        });
        host.wb.dirty = false;
        let undo0 = host.undo.depth();
        let gen0 = host.doc_gen;
        let styles0 = host.wb.styles.len();

        // 1. Value rejection: rect includes locked A1 alongside unlocked B1 -> atomic reject.
        assert_eq!(
            trim_rect_prototype(&mut host, 0, (0, 0, 0, 1)).unwrap_err(),
            TxError::WriteBlocked
        );
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Text("  Alpha  ".into()));
        assert_eq!(host.wb.sheet(0).value(0, 1), Value::Text("  Beta  ".into()));
        assert_eq!(host.wb.styles.len(), styles0);
        assert_eq!(host.undo.depth(), undo0);
        assert!(!host.wb.dirty);
        assert_eq!(host.doc_gen, gen0);

        // 2. Format rejection: B1 is unlocked for values, but FormatCells is denied.
        assert_eq!(
            host.execute_cell_batch_edit(
                CellBatchIntent::new(
                    0,
                    vec![CellWrite::cell_and_style(
                        0,
                        1,
                        Cell { value: Value::Text("Beta".into()), formula: None },
                        unlocked_bold_sid,
                    )],
                ),
                "混合改值与格式",
                (0, 0, 1),
            )
            .unwrap_err(),
            TxError::WriteBlocked
        );
        assert_eq!(host.wb.sheet(0).value(0, 1), Value::Text("  Beta  ".into()));
        assert_eq!(host.wb.sheet(0).style_of(0, 1), unlocked_sid);
        assert_eq!(host.wb.styles.len(), styles0);
        assert_eq!(host.undo.depth(), undo0);
        assert!(!host.wb.dirty);
        assert_eq!(host.doc_gen, gen0);
        host.poll_net();
        guest.poll_net();
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Text("  Alpha  ".into()));
        assert_eq!(guest.wb.sheet(0).value(0, 1), Value::Text("  Beta  ".into()));

        // 3. Lightweight AccessRequirements on million-row ranges + sheet-wide ops (zero expansion).
        let huge_content = AccessRequirements::for_sheet(0).with_content_rect((0, 0, 1_000_000, 3));
        assert_eq!(host.preflight_access(&huge_content, "大范围写").unwrap_err(), TxError::WriteBlocked);
        let fmt_cells = AccessRequirements::for_sheet(0).with_format_cells();
        assert_eq!(host.preflight_access(&fmt_cells, "改格式").unwrap_err(), TxError::WriteBlocked);
        let huge_fmt = AccessRequirements::for_sheet(0).with_format_rect((0, 0, 1_000_000, 3));
        assert_eq!(host.preflight_access(&huge_fmt, "大范围格式").unwrap_err(), TxError::WriteBlocked);
        let fmt_rows = AccessRequirements::for_sheet(0).with_format_rows();
        assert_eq!(host.preflight_access(&fmt_rows, "改行高").unwrap_err(), TxError::WriteBlocked);
        let fmt_cols = AccessRequirements::for_sheet(0).with_format_cols();
        assert_eq!(host.preflight_access(&fmt_cols, "改列宽").unwrap_err(), TxError::WriteBlocked);
        let edit_objs = AccessRequirements::for_sheet(0).with_edit_objects();
        assert_eq!(host.preflight_access(&edit_objs, "改对象").unwrap_err(), TxError::WriteBlocked);
        let src_clear_fmt =
            AccessRequirements::for_sheet(0).with_source_clear(0, vec![(0, 1)], Vec::new(), true);
        assert_eq!(
            host.preflight_access(&src_clear_fmt, "剪切清源格式").unwrap_err(),
            TxError::WriteBlocked
        );
        let src_clear_val_only =
            AccessRequirements::for_sheet(0).with_source_clear(0, vec![(0, 1)], Vec::new(), false);
        assert!(host.preflight_access(&src_clear_val_only, "剪切清源值").is_ok());
        let src_clear_locked_rect = AccessRequirements::for_sheet(0)
            .with_source_clear(0, Vec::new(), vec![(0, 0, 500_000, 0)], false);
        assert_eq!(
            host.preflight_access(&src_clear_locked_rect, "剪切清锁定源区").unwrap_err(),
            TxError::WriteBlocked
        );

        // 4. Trimming ONLY unlocked B1 succeeds and converges live on guest.
        let ok = trim_rect_prototype(&mut host, 0, (0, 1, 0, 1)).unwrap();
        assert!(ok.entry_id > 0);
        assert_eq!(host.wb.sheet(0).value(0, 1), Value::Text("Beta".into()));
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(0, 1) == Value::Text("Beta".into())
                && g.wb.sheet(0).value(0, 0) == Value::Text("  Alpha  ".into())
        });
    }

    #[test]
    fn m52_trim_prototype_collab_lock_conflict_rejects_with_zero_residue() {
        use super::AccessRequirements;
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::tx::{CellBatchIntent, CellWrite, TxError};
        use sheetcore::{Cell, Value};

        let env = crate::test_env::TestEnv::new("m52-trim-lock-conflict");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

        host.execute_cell_batch_edit(
            CellBatchIntent::new(
                0,
                vec![
                    CellWrite::cell(
                        0,
                        0,
                        Cell { value: Value::Text("  Keep  ".into()), formula: None },
                    ),
                    CellWrite::cell(
                        1,
                        1,
                        Cell { value: Value::Text("  Locked  ".into()), formula: None },
                    ),
                ],
            ),
            "准备协作锁数据",
            (0, 0, 0),
        )
        .unwrap();
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(0, 0) == Value::Text("  Keep  ".into())
                && g.wb.sheet(0).value(1, 1) == Value::Text("  Locked  ".into())
        });

        // Guest locks B2 (1, 1).
        guest.editor.edit_sel = Some((1, 1));
        guest.doc.collab.pending_edit = Some("  Locked  ".into());
        guest.net.as_ref().unwrap().request_lock(0, 1, 1, "G");
        until(&mut host, &mut guest, |h, g| {
            h.lock_holder_on(0, 1, 1).is_some()
                && h.net
                    .as_ref()
                    .unwrap()
                    .host_lock_conflict_cells(0, &[(1, 1)])
                    .is_some()
                && g.doc.collab.my_lock == Some((0, 1, 1))
        });

        host.wb.dirty = false;
        let undo0 = host.undo.depth();
        let gen0 = host.doc_gen;
        let styles0 = host.wb.styles.len();

        // Trim rect overlapping locked B2 rejects atomically with zero residue.
        assert_eq!(
            trim_rect_prototype(&mut host, 0, (0, 0, 2, 2)).unwrap_err(),
            TxError::CollabRejected
        );
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Text("  Keep  ".into()));
        assert_eq!(host.wb.sheet(0).value(1, 1), Value::Text("  Locked  ".into()));
        assert_eq!(host.undo.depth(), undo0);
        assert!(!host.wb.dirty);
        assert_eq!(host.doc_gen, gen0);
        assert_eq!(host.wb.styles.len(), styles0);
        host.poll_net();
        guest.poll_net();
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Text("  Keep  ".into()));

        // Million-row AccessRequirements rect detects the active lock in O(active_locks).
        let huge_rect = AccessRequirements::for_sheet(0).with_content_rect((0, 0, 1_000_000, 5));
        assert_eq!(
            host.preflight_access(&huge_rect, "大选区协作锁检查").unwrap_err(),
            TxError::CollabRejected
        );
    }

    #[test]
    fn m52_trim_prototype_noop_leaves_dirty_undo_doc_gen_and_peer_untouched() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::tx::{CellBatchIntent, CellWrite, RecalcScope};
        use sheetcore::{Cell, Value};

        let env = crate::test_env::TestEnv::new("m52-trim-noop");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

        host.execute_cell_batch_edit(
            CellBatchIntent::new(
                0,
                vec![
                    CellWrite::cell(
                        0,
                        0,
                        Cell { value: Value::Text("already_clean".into()), formula: None },
                    ),
                    CellWrite::cell(
                        0,
                        1,
                        Cell { value: Value::Number(42.0), formula: None },
                    ),
                    CellWrite::cell(
                        0,
                        2,
                        Cell { value: Value::Empty, formula: Some("=A1&\"!\"".into()) },
                    ),
                ],
            ),
            "准备无变更数据",
            (0, 0, 0),
        )
        .unwrap();
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(0, 0) == Value::Text("already_clean".into())
                && g.wb.sheet(0).value(0, 2) == Value::Text("already_clean!".into())
        });

        host.wb.dirty = false;
        let undo0 = host.undo.depth();
        let gen0 = host.doc_gen;
        let clock0 = host.doc.collab.peer.as_ref().unwrap().clock;

        let out = trim_rect_prototype(&mut host, 0, (0, 0, 3, 3)).unwrap();
        assert_eq!(out.entry_id, 0);
        assert!(out.collab_sync.is_empty());
        assert_eq!(out.effects.recalc, RecalcScope::None);
        assert!(!host.wb.dirty);
        assert_eq!(host.doc_gen, gen0);
        assert_eq!(host.undo.depth(), undo0);
        assert_eq!(
            host.doc.collab.peer.as_ref().unwrap().clock,
            clock0,
            "strict no-op must not emit any outbound collaboration ops"
        );
    }

    #[test]
    fn m52_trim_prototype_dynamic_array_undo_redo_and_live_tcp_convergence() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::tx::{CellBatchIntent, CellWrite};
        use sheetcore::{Cell, CellRef, Value};

        let env = crate::test_env::TestEnv::new("m52-trim-dyn-array-live");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

        host.execute_cell_batch_edit(
            CellBatchIntent::new(
                0,
                vec![
                    CellWrite::cell(
                        0,
                        0,
                        Cell { value: Value::Text("  Revenue  ".into()), formula: None },
                    ),
                    CellWrite::cell(
                        1,
                        0,
                        Cell { value: Value::Text("  Cost  ".into()), formula: None },
                    ),
                    CellWrite::cell(
                        0,
                        1,
                        Cell { value: Value::Empty, formula: Some("=LEN(A1)".into()) },
                    ),
                    CellWrite::cell(
                        0,
                        2,
                        Cell {
                            value: Value::Empty,
                            formula: Some("=IF(SEQUENCE(3)>0,\"  spill  \",\"\")".into()),
                        },
                    ),
                    CellWrite::cell(1, 2, Cell::default()),
                    CellWrite::cell(2, 2, Cell::default()),
                ],
            ),
            "准备动态数组与文本",
            (0, 0, 0),
        )
        .unwrap();

        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 1) == Value::Number(11.0)
                && h.wb.sheet(0).spilled.contains(&CellRef::new(1, 2))
                && h.wb.sheet(0).spilled.contains(&CellRef::new(2, 2))
                && g.wb.sheet(0).value(0, 1) == Value::Number(11.0)
                && g.wb.sheet(0).value(1, 2) == Value::Text("  spill  ".into())
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 2))
                && g.wb.sheet(0).spilled.contains(&CellRef::new(2, 2))
        });

        // Part A: Trim over A1:C3 trims ONLY authored A1/A2 and NEVER corrupts spill tails C2/C3!
        let out = trim_rect_prototype(&mut host, 0, (0, 0, 2, 2)).unwrap();
        assert!(out.entry_id > 0);
        assert_eq!(out.collab_sync.cells, vec![(0, 0, 0), (0, 1, 0)]);
        assert!(out.collab_sync.overwritten_spills.is_empty());
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Text("Revenue".into()));
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Text("Cost".into()));
        assert_eq!(host.wb.sheet(0).value(0, 1), Value::Number(7.0));
        assert_eq!(host.wb.sheet(0).value(0, 2), Value::Text("  spill  ".into()));
        assert!(host.wb.sheet(0).spilled.contains(&CellRef::new(1, 2)));
        assert!(host.wb.sheet(0).spilled.contains(&CellRef::new(2, 2)));

        until(&mut host, &mut guest, |_, g| {
            let sh = g.wb.sheet(0);
            sh.value(0, 0) == Value::Text("Revenue".into())
                && sh.value(1, 0) == Value::Text("Cost".into())
                && sh.value(0, 1) == Value::Number(7.0)
                && sh.value(0, 2) == Value::Text("  spill  ".into())
                && sh.spilled.contains(&CellRef::new(1, 2))
                && sh.spilled.contains(&CellRef::new(2, 2))
        });

        // Undo / Redo roundtrip with live TCP peer convergence.
        assert!(host.apply_undo(false), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 0) == Value::Text("  Revenue  ".into())
                && h.wb.sheet(0).value(0, 1) == Value::Number(11.0)
                && g.wb.sheet(0).value(0, 0) == Value::Text("  Revenue  ".into())
                && g.wb.sheet(0).value(1, 0) == Value::Text("  Cost  ".into())
                && g.wb.sheet(0).value(0, 1) == Value::Number(11.0)
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 2))
        });

        assert!(host.apply_undo(true), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 0) == Value::Text("Revenue".into())
                && h.wb.sheet(0).value(0, 1) == Value::Number(7.0)
                && g.wb.sheet(0).value(0, 0) == Value::Text("Revenue".into())
                && g.wb.sheet(0).value(1, 0) == Value::Text("Cost".into())
                && g.wb.sheet(0).value(0, 1) == Value::Number(7.0)
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 2))
        });

        // Part B: Explicit same-value authored overwrite of spill tail C2 takes ownership,
        // triggers #SPILL! on both peers, and roundtrips cleanly through Undo/Redo.
        let overwrite = host
            .execute_cell_batch_edit(
                CellBatchIntent::new(
                    0,
                    vec![CellWrite::cell(
                        1,
                        2,
                        Cell { value: Value::Text("  spill  ".into()), formula: None },
                    )],
                ),
                "同值覆写动态数组尾格",
                (0, 1, 2),
            )
            .unwrap();
        assert!(overwrite.entry_id > 0);
        assert_eq!(overwrite.collab_sync.overwritten_spills, vec![(0, 1, 2)]);
        assert!(overwrite.collab_sync.overwritten_spills_covered_by_cells());
        until(&mut host, &mut guest, |h, g| {
            sheetcore::formula::is_cached_spill_error(&h.wb.sheet(0).value(0, 2))
                && !h.wb.sheet(0).spilled.contains(&CellRef::new(1, 2))
                && sheetcore::formula::is_cached_spill_error(&g.wb.sheet(0).value(0, 2))
                && g.wb.sheet(0).value(1, 2) == Value::Text("  spill  ".into())
                && !g.wb.sheet(0).spilled.contains(&CellRef::new(1, 2))
        });

        assert!(host.apply_undo(false), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 2) == Value::Text("  spill  ".into())
                && h.wb.sheet(0).spilled.contains(&CellRef::new(1, 2))
                && g.wb.sheet(0).value(0, 2) == Value::Text("  spill  ".into())
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 2))
        });

        assert!(host.apply_undo(true), "{}", host.status);
        until(&mut host, &mut guest, |_, g| {
            sheetcore::formula::is_cached_spill_error(&g.wb.sheet(0).value(0, 2))
                && !g.wb.sheet(0).spilled.contains(&CellRef::new(1, 2))
        });

        // Part C: Generic `execute_cell_value_transform` transforms authored numbers while
        // skipping derived numeric spill tails (D1=`=SEQUENCE(2)`, D2 spilled `2.0`, E1=`5.0`).
        host.execute_cell_batch_edit(
            CellBatchIntent::new(
                0,
                vec![
                    CellWrite::cell(
                        0,
                        3,
                        Cell { value: Value::Empty, formula: Some("=SEQUENCE(2)".into()) },
                    ),
                    CellWrite::cell(1, 3, Cell::default()),
                    CellWrite::cell(
                        0,
                        4,
                        Cell { value: Value::Number(5.0), formula: None },
                    ),
                ],
            ),
            "准备数值变换数据",
            (0, 0, 3),
        )
        .unwrap();
        assert!(host.wb.sheet(0).spilled.contains(&CellRef::new(1, 3)));
        let num_tx = host
            .execute_cell_value_transform(0, (0, 3, 2, 4), "数值翻倍", |_, _, cell| {
                if cell.formula.is_none()
                    && let Value::Number(n) = cell.value
                {
                    Some(Cell { value: Value::Number(n * 2.0), formula: None })
                } else {
                    None
                }
            })
            .unwrap();
        assert!(num_tx.entry_id > 0);
        assert_eq!(num_tx.collab_sync.cells, vec![(0, 0, 4)]);
        assert_eq!(host.wb.sheet(0).value(0, 4), Value::Number(10.0));
        assert!(host.wb.sheet(0).spilled.contains(&CellRef::new(1, 3)));
        assert_eq!(host.wb.sheet(0).value(1, 3), Value::Number(2.0));
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(0, 4) == Value::Number(10.0)
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 3))
        });
    }

    #[test]
    fn m52_commit_guard_rejects_doc_switch_and_sheet_identity_drift_without_side_effects() {
        use sheetcore::tx::{CellBatchIntent, CellWrite, SheetTabIntent, TxError, TxIntent};
        use sheetcore::{Cell, Sheet, Value};

        let _env = crate::test_env::TestEnv::new("m52-commit-guard-drift");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;

        // Part A: Cross-document tab switch drift is rejected with zero side effects on doc B.
        let doc_a = app.doc_uid;
        let prepared_a = app
            .prepare_cell_batch_edit(
                CellBatchIntent::new(
                    0,
                    vec![CellWrite::cell(
                        0,
                        0,
                        Cell { value: Value::Text("doc-a-payload".into()), formula: None },
                    )],
                ),
                "文档A编辑",
            )
            .unwrap();

        app.open_in_new_tab(std::path::PathBuf::new());
        assert_ne!(app.doc_uid, doc_a);
        app.wb.dirty = false;
        let doc_b_gen = app.doc_gen;
        let doc_b_undo = app.undo.depth();

        assert_eq!(
            app.commit_prepared_edit(prepared_a, Some("跨文档漂移".into()), (0, 0, 0), false, true)
                .unwrap_err(),
            TxError::InvalidSheet
        );
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, doc_b_gen);
        assert_eq!(app.undo.depth(), doc_b_undo);

        // Part B: Same doc_uid, but sheet at index 1 is deleted and replaced with a new identity.
        app.switch_tab(0);
        assert_eq!(app.doc_uid, doc_a);
        app.execute_local_tx(
            TxIntent::from_sheet_tab(SheetTabIntent::Append {
                sheet: Box::new(Sheet::new("Target")),
            }),
            None,
            (0, 0, 0),
        )
        .unwrap();
        let old_identity = app.wb.sheet(1).identity;
        let prepared_sheet = app
            .prepare_cell_batch_edit(
                CellBatchIntent::new(
                    1,
                    vec![CellWrite::cell(
                        0,
                        0,
                        Cell { value: Value::Text("stale-sheet-write".into()), formula: None },
                    )],
                ),
                "Target编辑",
            )
            .unwrap();

        app.execute_local_tx(
            TxIntent::from_sheet_tab(SheetTabIntent::Delete { index: 1 }),
            None,
            (0, 0, 0),
        )
        .unwrap();
        app.execute_local_tx(
            TxIntent::from_sheet_tab(SheetTabIntent::Append {
                sheet: Box::new(Sheet::new("Replacement")),
            }),
            None,
            (0, 0, 0),
        )
        .unwrap();
        assert_ne!(app.wb.sheet(1).identity, old_identity);

        app.wb.dirty = false;
        let gen_before = app.doc_gen;
        let undo_before = app.undo.depth();
        assert_eq!(
            app.commit_prepared_edit(
                prepared_sheet,
                Some("表身份漂移".into()),
                (1, 0, 0),
                false,
                true
            )
            .unwrap_err(),
            TxError::InvalidSheet
        );
        assert_eq!(app.wb.sheet(1).value(0, 0), Value::Empty);
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen_before);
        assert_eq!(app.undo.depth(), undo_before);
    }

    #[test]
    fn m52_tx_collab_sync_exhaustive_consumption_and_remote_applied_zero_echo() {
        use super::LocalCommitOptions;
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::richtext::RichRun;
        use sheetcore::style::CellStyle;
        use sheetcore::sync::SheetMetaKind;
        use sheetcore::tx::{
            CellRichDelta, CellWrite, TxCollabSync, TxDeliveryState, TxIntent, TxStyleSyncItem,
            WorkbookTx,
        };
        use sheetcore::{Cell, Value};

        let env = crate::test_env::TestEnv::new("m52-collab-sync-exhaustive");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

        // Seed rich text on both host and guest at D1 (0, 3) so we verify stripped-rich broadcast clears guest's rich runs.
        let mut bold_run = RichRun::plain("rich-before");
        bold_run.bold = true;
        for app in [&mut host, &mut guest] {
            app.wb.sheet_mut(0).set(
                0,
                3,
                Cell { value: Value::Text("rich-before".into()), formula: None },
            );
            app.wb.sheet_mut(0).rich.insert((0, 3), vec![bold_run.clone()]);
        }

        let mut accent = CellStyle::default();
        accent.bold = true;
        accent.fill = Some([225, 240, 255]);
        let accent_sid = host.wb.styles.intern(accent.clone());

        // Apply state changes on host workbook, then construct a TxCollabSync exercising ALL 5 fields,
        // intentionally omitting `overwritten_spills` and stripped `rich` coords from `cells` to prove
        // exhaustive destructuring actively consumes every field rather than silently ignoring them.
        host.wb.sheet_mut(0).set_style(0, 4, accent_sid);
        host.wb.sheet_mut(0).set(
            1,
            4,
            Cell { value: Value::Text("cell-direct".into()), formula: None },
        );
        host.wb.sheet_mut(0).set(
            2,
            4,
            Cell { value: Value::Text("spill-tail-sync".into()), formula: None },
        );
        host.wb.sheet_mut(0).set(
            0,
            3,
            Cell { value: Value::Text("plain-now".into()), formula: None },
        );
        host.wb.sheet_mut(0).cols.set(4, 155.0);

        let full_sync = TxCollabSync {
            cells: vec![(0, 1, 4)],
            styles: vec![TxStyleSyncItem {
                sheet: 0,
                row: 0,
                col: 4,
                style_id: accent_sid,
            }],
            meta: vec![(0, SheetMetaKind::ColWidths(vec![(4, 155.0)]))],
            rich: vec![CellRichDelta {
                sheet: 0,
                row: 0,
                col: 3,
                before_cell: Cell { value: Value::Text("rich-before".into()), formula: None },
                after_cell: Cell { value: Value::Text("plain-now".into()), formula: None },
                before_runs: Some(vec![bold_run.clone()]),
                after_runs: None,
            }],
            overwritten_spills: vec![(0, 2, 4)],
        };
        host.broadcast_tx_collab_sync(&full_sync, TxDeliveryState::HostConfirmed);

        until(&mut host, &mut guest, |_, g| {
            let sh = g.wb.sheet(0);
            g.wb.styles.get(sh.style_of(0, 4)) == &accent
                && sh.value(1, 4) == Value::Text("cell-direct".into())
                && sh.value(2, 4) == Value::Text("spill-tail-sync".into())
                && sh.value(0, 3) == Value::Text("plain-now".into())
                && !sh.rich.contains_key(&(0, 3))
                && (sh.cols.size(4) - 155.0).abs() < 0.5
        });

        // Styled rich-run additions on the cell-op channel are surfaced explicitly (never silently dropped).
        host.status.clear();
        let rich_add_sync = TxCollabSync {
            rich: vec![CellRichDelta {
                sheet: 0,
                row: 0,
                col: 3,
                before_cell: Cell { value: Value::Text("plain-now".into()), formula: None },
                after_cell: Cell { value: Value::Text("plain-now".into()), formula: None },
                before_runs: None,
                after_runs: Some(vec![bold_run]),
            }],
            ..TxCollabSync::default()
        };
        host.broadcast_tx_collab_sync(&rich_add_sync, TxDeliveryState::HostConfirmed);
        assert!(
            host.status.contains("富文本"),
            "expected explicit status when rich run additions hit cell-op channel, got: {}",
            host.status
        );

        // RemoteApplied commits must NEVER push local undo or echo outbound collaboration ops.
        let undo0 = host.undo.depth();
        let clock0 = host.doc.collab.peer.as_ref().unwrap().clock;
        let remote_commit = WorkbookTx::execute_with_label(
            &mut host.wb,
            TxIntent::from_cell_batch(
                0,
                vec![CellWrite::cell(
                    5,
                    5,
                    Cell { value: Value::Number(321.0), formula: None },
                )],
            ),
            Some("远端回放测试".into()),
            (0, 5, 5),
        )
        .unwrap()
        .with_delivery(TxDeliveryState::RemoteApplied);
        let outcome = host.finalize_local_commit(
            remote_commit,
            LocalCommitOptions {
                broadcast_collab: true,
                ..LocalCommitOptions::local_only()
            },
        );
        assert_eq!(outcome.entry_id, 0);
        assert!(outcome.collab_sync.is_empty());
        assert_eq!(host.undo.depth(), undo0);
        assert_eq!(host.doc.collab.peer.as_ref().unwrap().clock, clock0);

        // Direct call to broadcast_tx_collab_sync with RemoteApplied also emits zero ops.
        let echo_probe = TxCollabSync {
            cells: vec![(0, 5, 5)],
            styles: vec![TxStyleSyncItem {
                sheet: 0,
                row: 5,
                col: 5,
                style_id: accent_sid,
            }],
            meta: vec![(0, SheetMetaKind::ColWidths(vec![(5, 200.0)]))],
            ..TxCollabSync::default()
        };
        host.broadcast_tx_collab_sync(&echo_probe, TxDeliveryState::RemoteApplied);
        assert_eq!(host.doc.collab.peer.as_ref().unwrap().clock, clock0);
        host.poll_net();
        guest.poll_net();
        assert_eq!(guest.wb.sheet(0).value(5, 5), Value::Empty);
    }

    #[test]
    fn check_content_coverage_multi_pivot_and_cse_arrays_equivalence_and_complexity() {
        use sheetcore::pivot_parse::external::ExternalPivot;

        let _env = crate::test_env::TestEnv::new("coverage-sweep-index");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let sid = app.wb.sheet(0).identity;

        // Add 100 disjoint short pivots + 1 tall column-spanning pivot + 1 inverted external pivot.
        for i in 0..100u32 {
            app.wb.external_pivots.push(ExternalPivot::stub_for_test(
                sid,
                format!("P{i}"),
                format!("xl/pivotTables/pt{i}.xml"),
                (i * 10 + 2, 20, i * 10 + 4, 22),
            ));
        }
        app.wb.external_pivots.push(ExternalPivot::stub_for_test(
            sid,
            "Tall".into(),
            "xl/pivotTables/tall.xml".into(),
            (0, 50, 100_000, 51),
        ));
        app.wb.external_pivots.push(ExternalPivot::stub_for_test(
            sid,
            "Inverted".into(),
            "xl/pivotTables/inv.xml".into(),
            (3005, 32, 3000, 30),
        ));

        // Add 100 disjoint 2x2 CSE arrays at cols 60..61.
        for i in 0..100u32 {
            let r1 = i * 10 + 1;
            app.wb
                .sheet_mut(0)
                .arrays
                .push((sheetcore::CellRef::new(r1, 60), (r1, 60, r1 + 1, 61)));
        }

        // 1) Multi-column sorted points (50,000 points across cols 0..10, missing all pivots & arrays)
        let mut pts = Vec::with_capacity(50_000);
        for r in 0..5_000u32 {
            for c in 0..10u32 {
                pts.push((r, c));
            }
        }
        let started = std::time::Instant::now();
        assert!(app.check_content_coverage(0, &pts, &[], "全部替换").is_ok());

        // Single pivot hit appended at the end (sorted & unsorted) must reject.
        pts.push((3002, 31));
        assert!(app.check_content_coverage(0, &pts, &[], "全部替换").is_err());
        assert!(app.status.contains("数据透视表"), "{}", app.status);
        pts.pop();

        // Unsorted points with a hit inside the tall pivot must reject.
        pts.reverse();
        assert!(app.check_content_coverage(0, &pts, &[], "全部替换").is_ok());
        pts.push((50_000, 51));
        assert!(app.check_content_coverage(0, &pts, &[], "全部替换").is_err());
        pts.pop();

        // Rect vs pivot checks: disjoint passes; overlapping tall or short pivot rejects.
        assert!(app
            .check_content_coverage(0, &[], &[(0, 0, 5000, 19), (0, 23, 5000, 29)], "填充")
            .is_ok());
        assert!(app
            .check_content_coverage(0, &[], &[(500, 19, 505, 20)], "填充")
            .is_err());
        assert!(app
            .check_content_coverage(0, &[], &[(50_000, 49, 50_000, 50)], "填充")
            .is_err());
        // Query rect completely containing a small pivot must reject (Pass 2 of sweep).
        assert!(app
            .check_content_coverage(0, &[], &[(0, 19, 20, 25)], "填充")
            .is_err());

        // 2) CSE arrays: partial hit fails, exact full coverage (with duplicates or mixed rects) passes.
        // Array #5 is (51, 60, 52, 61) (4 cells).
        assert!(app
            .check_content_coverage(0, &[(51, 60), (51, 61), (52, 60)], &[], "全部替换")
            .is_err());
        assert!(app.status.contains("数组公式"), "{}", app.status);
        // Duplicate point still leaves (52, 61) uncovered -> must reject!
        assert!(app
            .check_content_coverage(
                0,
                &[(51, 60), (51, 60), (51, 61), (52, 60)],
                &[],
                "全部替换"
            )
            .is_err());
        // Full 4 distinct points (unsorted) -> must pass!
        assert!(app
            .check_content_coverage(
                0,
                &[(52, 61), (51, 60), (52, 60), (51, 61), (51, 60)],
                &[],
                "全部替换"
            )
            .is_ok());
        // Rect covers top row (51, 60..=61), points cover bottom row (52, 60..=61) -> must pass!
        assert!(app
            .check_content_coverage(0, &[(52, 61), (52, 60)], &[(51, 60, 51, 61)], "全部替换")
            .is_ok());
        // Rect covers top row, points duplicate top row (leaving bottom row uncovered) -> must reject!
        assert!(app
            .check_content_coverage(0, &[(51, 60), (51, 61)], &[(51, 60, 51, 61)], "全部替换")
            .is_err());

        let elapsed = started.elapsed();
        let budget = if cfg!(debug_assertions) {
            std::time::Duration::from_secs(5)
        } else {
            std::time::Duration::from_secs(1)
        };
        assert!(
            elapsed < budget,
            "multi-pivot/array coverage sweep must stay O((P+K) log P), took {elapsed:?}"
        );
    }

    #[test]
    fn c8_app_break_link_undo_redo_restores_links_spills_names_and_resets_xlink_tracking() {
        let _env = crate::test_env::TestEnv::new("c8-break-link-undo-redo");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let mut link_a = sheetcore::xlinks::ExternalBook {
            index: 1,
            target: "A.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        link_a.cache.insert((0, 0, 0), sheetcore::Value::Number(100.0));
        link_a.cache.insert((0, 1, 0), sheetcore::Value::Number(101.0));
        link_a.cache.insert((0, 2, 0), sheetcore::Value::Number(102.0));
        let mut link_b = sheetcore::xlinks::ExternalBook {
            index: 2,
            target: "B.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        link_b.cache.insert((0, 0, 0), sheetcore::Value::Number(200.0));
        app.wb.links = vec![link_a, link_b];
        app.wb.names = vec![("ExtRate".into(), None, "=[1]Sheet1!A1".into())];
        app.wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Empty,
                formula: Some("=[1]Sheet1!A1".into()),
            },
        );
        app.wb.sheet_mut(0).set(
            0,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::Empty,
                formula: Some("=[2]Sheet1!A1".into()),
            },
        );
        app.wb.sheet_mut(0).set(
            0,
            2,
            sheetcore::Cell {
                value: sheetcore::Value::Empty,
                formula: Some("=[1]Sheet1!A1:A3".into()),
            },
        );
        app.wb.sheet_mut(0).set(
            0,
            3,
            sheetcore::Cell {
                value: sheetcore::Value::Empty,
                formula: Some("=ExtRate".into()),
            },
        );
        sheetcore::formula::recalc_all_force(&mut app.wb);
        assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::Value::Number(100.0));
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(200.0));
        assert_eq!(app.wb.sheet(0).value(0, 2), sheetcore::Value::Number(100.0));
        assert_eq!(app.wb.sheet(0).value(1, 2), sheetcore::Value::Number(101.0));
        assert_eq!(app.wb.sheet(0).value(2, 2), sheetcore::Value::Number(102.0));
        assert_eq!(app.wb.sheet(0).value(0, 3), sheetcore::Value::Number(100.0));
        assert!(app.wb.sheet(0).spilled.contains(&sheetcore::CellRef::new(1, 2)));
        assert!(app.wb.sheet(0).spilled.contains(&sheetcore::CellRef::new(2, 2)));

        let uid = app.doc_uid;
        app.app.xlink_stamps.insert((uid, 1), None);
        app.app.xlink_stamps.insert((uid, 2), None);
        app.app.xlink_resolved.insert((uid, 1), Some(std::path::PathBuf::from("A.xlsx")));
        app.app.xlink_resolved.insert((uid, 2), Some(std::path::PathBuf::from("B.xlsx")));

        // 1. Break link [1] (A.xlsx)
        let (lbl, converted) = app.execute_break_link_tx(0).expect("break link [1] must succeed");
        assert_eq!(lbl, "A.xlsx");
        assert_eq!(converted, 2, "A1 and C1 formulas should be converted to static values");
        assert_eq!(app.wb.links.len(), 1);
        assert_eq!(app.wb.links[0].target, "B.xlsx");
        assert_eq!(app.wb.links[0].index, 1);
        assert!(app.wb.links_removed);
        assert_eq!(
            app.app.xlink_resolved.get(&(uid, 1)),
            Some(&Some(std::path::PathBuf::from("B.xlsx")))
        );
        assert!(!app.app.xlink_resolved.contains_key(&(uid, 2)));

        // Recalc after breaking link: frozen spilled tails C2/C3 MUST survive!
        sheetcore::formula::recalc_all_force(&mut app.wb);
        assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::Value::Number(100.0));
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(200.0));
        assert_eq!(app.wb.sheet(0).value(0, 2), sheetcore::Value::Number(100.0));
        assert_eq!(app.wb.sheet(0).value(1, 2), sheetcore::Value::Number(101.0));
        assert_eq!(app.wb.sheet(0).value(2, 2), sheetcore::Value::Number(102.0));
        assert_eq!(app.wb.sheet(0).value(0, 3), sheetcore::Value::Number(100.0));
        assert!(!app.wb.sheet(0).spilled.contains(&sheetcore::CellRef::new(1, 2)));
        assert!(!app.wb.sheet(0).spill_shapes.contains_key(&sheetcore::CellRef::new(0, 2)));
        assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("=[1]Sheet1!A1"));

        // 2. Undo (Ctrl+Z): links, formulas, dynamic spill, defined name restored; xlink maps reset!
        app.do_undo(false);
        assert_eq!(app.wb.links.len(), 2);
        assert_eq!(app.wb.links[0].target, "A.xlsx");
        assert_eq!(app.wb.links[0].index, 1);
        assert_eq!(app.wb.links[1].target, "B.xlsx");
        assert_eq!(app.wb.links[1].index, 2);
        assert!(!app.wb.links_removed);
        assert_eq!(app.wb.names, vec![("ExtRate".into(), None, "=[1]Sheet1!A1".into())]);
        assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some("=[1]Sheet1!A1"));
        assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("=[2]Sheet1!A1"));
        assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=[1]Sheet1!A1:A3"));
        assert!(app.app.xlink_stamps.keys().all(|&(d, _)| d != uid));
        assert!(app.app.xlink_resolved.keys().all(|&(d, _)| d != uid));
        sheetcore::formula::recalc_all_force(&mut app.wb);
        assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::Value::Number(100.0));
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(200.0));
        assert_eq!(app.wb.sheet(0).value(0, 2), sheetcore::Value::Number(100.0));
        assert_eq!(app.wb.sheet(0).value(1, 2), sheetcore::Value::Number(101.0));
        assert_eq!(app.wb.sheet(0).value(2, 2), sheetcore::Value::Number(102.0));
        assert_eq!(app.wb.sheet(0).value(0, 3), sheetcore::Value::Number(100.0));
        assert!(app.wb.sheet(0).spilled.contains(&sheetcore::CellRef::new(1, 2)));
        assert_eq!(
            app.wb.sheet(0).spill_shapes.get(&sheetcore::CellRef::new(0, 2)),
            Some(&(3, 1))
        );

        // 3. Redo (Ctrl+Y): breaks link [1] cleanly again and keeps static frozen values!
        app.do_undo(true);
        assert_eq!(app.wb.links.len(), 1);
        assert_eq!(app.wb.links[0].target, "B.xlsx");
        assert!(app.wb.links_removed);
        assert_eq!(app.wb.sheet(0).formula_of(0, 0), None);
        assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("=[1]Sheet1!A1"));
        assert_eq!(app.wb.sheet(0).formula_of(0, 2), None);
        sheetcore::formula::recalc_all_force(&mut app.wb);
        assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::Value::Number(100.0));
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(200.0));
        assert_eq!(app.wb.sheet(0).value(0, 2), sheetcore::Value::Number(100.0));
        assert_eq!(app.wb.sheet(0).value(1, 2), sheetcore::Value::Number(101.0));
        assert_eq!(app.wb.sheet(0).value(2, 2), sheetcore::Value::Number(102.0));
        assert_eq!(app.wb.sheet(0).value(0, 3), sheetcore::Value::Number(100.0));
    }

    #[test]
    fn execute_data_table_tx_checks_target_sheet_protection_pivots_merges_hidden_and_rich() {
        use sheetcore::model::{Cell, CellRef, Sheet, Value};
        use sheetcore::pivot_parse::external::ExternalPivot;
        use sheetcore::protection::SheetProtection;
        use sheetcore::richtext::RichRun;

        let _env = crate::test_env::TestEnv::new("h2-data-table-tx");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Sheet2"));
        app.sheet_idx = 0; // Active sheet is 0 (unprotected); target is sheet 1!

        // Seed real 1-variable column data table inputs on sheet 1:
        // A1 = col input (2), A2:A3 = input values (10, 20), B1 = "=A1*3", out_rect = B2:B3 (1,1,2,1).
        {
            let sh = app.wb.sheet_mut(1);
            sh.set(0, 0, Cell { value: Value::Number(2.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*3".into()) });
        }
        sheetcore::formula::recalc_all_force(&mut app.wb);
        let dt_cells = sheetcore::formula::compute_data_table_snapshot(
            &app.wb,
            1,
            (1, 1, 2, 1),
            "=TABLE(,A1)",
        );

        // 1) Locked target sheet 1 must reject even though active sheet 0 is unprotected!
        let mut prot = SheetProtection::default();
        prot.sheet = true;
        app.wb.sheet_mut(1).protection = Some(prot);
        assert!(
            app.execute_data_table_tx(1, (1, 1, 2, 1), dt_cells.clone(), "模拟运算表")
                .is_err()
        );
        assert!(app.wb.sheet(1).arrays.is_empty());
        app.wb.sheet_mut(1).protection = None;

        // 2) Pivot overlap on sheet 1 rejected cleanly.
        let sid1 = app.wb.sheet(1).identity;
        app.wb.external_pivots.push(ExternalPivot::stub_for_test(
            sid1,
            "P1".into(),
            "xl/pivotTables/p1.xml".into(),
            (1, 1, 3, 2),
        ));
        assert!(
            app.execute_data_table_tx(1, (1, 1, 2, 1), dt_cells.clone(), "模拟运算表")
                .is_err()
        );
        app.wb.external_pivots.clear();

        // 3) Partial CSE array overlap on sheet 1 rejected cleanly.
        app.wb.sheet_mut(1).arrays.push((CellRef::new(1, 1), (1, 1, 2, 2)));
        assert!(
            app.execute_data_table_tx(1, (1, 1, 2, 1), dt_cells.clone(), "模拟运算表")
                .is_err()
        );
        app.wb.sheet_mut(1).arrays.clear();

        // 4) Merge & hidden row overlap on sheet 1 rejected cleanly.
        app.wb.sheet_mut(1).merges.push((2, 1, 2, 2));
        assert!(
            app.execute_data_table_tx(1, (1, 1, 2, 1), dt_cells.clone(), "模拟运算表")
                .is_err()
        );
        app.wb.sheet_mut(1).merges.clear();
        app.wb.sheet_mut(1).hidden_rows.insert(1);
        assert!(
            app.execute_data_table_tx(1, (1, 1, 2, 1), dt_cells.clone(), "模拟运算表")
                .is_err()
        );
        app.wb.sheet_mut(1).hidden_rows.clear();

        // 5) Commit captures sh.rich and restores it on Undo; NoOp keeps sh.edited == false.
        let runs = vec![RichRun {
            bold: true,
            ..RichRun::plain("rich")
        }];
        app.wb.sheet_mut(1).set(1, 1, Cell { value: Value::Text("rich".into()), formula: None });
        app.wb.sheet_mut(1).rich.insert((1, 1), runs.clone());
        assert_eq!(
            app.execute_data_table_tx(1, (1, 1, 2, 1), dt_cells.clone(), "模拟运算表")
                .unwrap(),
            true
        );
        assert!(app.wb.sheet(1).rich.is_empty());
        assert_eq!(app.wb.sheet(1).arrays.len(), 1);

        app.wb.sheet_mut(1).edited = false;
        assert_eq!(
            app.execute_data_table_tx(1, (1, 1, 2, 1), dt_cells, "模拟运算表")
                .unwrap(),
            false
        );
        assert!(!app.wb.sheet(1).edited);

        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(1).rich.get(&(1, 1)), Some(&runs));
        assert!(app.wb.sheet(1).arrays.is_empty());
        assert!(app.apply_undo(true));
        assert!(app.wb.sheet(1).rich.is_empty());
        assert_eq!(app.wb.sheet(1).arrays.len(), 1);
    }

    #[test]
    fn diagonal_header_works_in_an_edit_range_unlocked_with_its_password() {
        use sheetcore::model::Value;
        use sheetcore::protection::{ProtectedRange, SheetProtection};

        let _env = crate::test_env::TestEnv::new("diag-header-range-grant");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let anchor_style = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).clone();
        let plan = sheetcore::diagonal_header::DiagonalHeaderPlan {
            rect: (0, 0, 0, 0),
            anchor: (0, 0),
            is_clear: false,
            cell_text: Some("项目 / 金额".into()),
            anchor_style,
            col_width: None,
            row_height: None,
            next_textboxes: None,
            effective_size_px: (140.0, 52.0),
        };
        let mut protection = SheetProtection::default();
        protection.perms.format_cells = true;
        let range = ProtectedRange::new("表头", vec![(0, 0, 0, 0)], "pw");
        app.wb.sheets[0].protection = Some(protection);
        app.wb.sheets[0].protected_ranges.push(range.clone());
        assert!(app.execute_diagonal_header_tx(0, plan.clone()).is_err());
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.undo.depth(), (0, 0));

        let identity = app.wb.sheet(0).identity;
        app.doc.analysis.range_grants.push((app.doc_uid, identity, range));
        app.execute_diagonal_header_tx(0, plan).unwrap();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("项目 / 金额"));
        assert!(app.apply_undo(false), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    }

    #[test]
    fn execute_diagonal_header_tx_enforces_offline_guards_and_online_row_height_and_spill_guard() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::diagonal_header::DiagonalHeaderPlan;
        use sheetcore::model::{CellRef, Value};
        use sheetcore::pivot_parse::external::ExternalPivot;
        use sheetcore::protection::SheetProtection;
        use sheetcore::style::CellStyle;

        let env = crate::test_env::TestEnv::new("h3-diag-header-tx");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);

        let make_plan = |row_height: Option<(u32, f32)>| DiagonalHeaderPlan {
            rect: (0, 0, 0, 0),
            anchor: (0, 0),
            is_clear: false,
            cell_text: Some("项目 / 金额".into()),
            anchor_style: CellStyle::default(),
            col_width: Some((0, 140.0)),
            row_height,
            next_textboxes: None,
            effective_size_px: (140.0, 52.0),
        };

        // 1) Offline deps_pending -> rejected cleanly.
        app.doc.calc.deps_pending = true;
        assert!(app.execute_diagonal_header_tx(0, make_plan(Some((0, 52.0)))).is_err());
        app.doc.calc.deps_pending = false;

        // 2) Offline pivot overlap -> rejected cleanly.
        let sid = app.wb.sheet(0).identity;
        app.wb.external_pivots.push(ExternalPivot::stub_for_test(
            sid,
            "P".into(),
            "xl/pivotTables/p.xml".into(),
            (0, 0, 2, 2),
        ));
        assert!(app.execute_diagonal_header_tx(0, make_plan(Some((0, 52.0)))).is_err());
        app.wb.external_pivots.clear();

        // 3) Offline CSE array overlap -> rejected cleanly.
        app.wb.sheet_mut(0).arrays.push((CellRef::new(0, 0), (0, 0, 1, 0)));
        assert!(app.execute_diagonal_header_tx(0, make_plan(Some((0, 52.0)))).is_err());
        app.wb.sheet_mut(0).arrays.clear();

        // 4) Online collab path: guards spill tails, enforces FormatRows, and preserves row_height!
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        host.wb.sheet_mut(0).spilled.insert(CellRef::new(0, 0));
        assert!(
            host.execute_diagonal_header_tx(0, make_plan(Some((0, 52.0))))
                .is_err(),
            "online diagonal header must guard spill tail"
        );
        host.wb.sheet_mut(0).spilled.clear();

        // Protected sheet with unlocked A1 + format_cells + format_columns, but format_rows=false:
        let unlocked = host.wb.styles.intern(CellStyle {
            locked: false,
            ..Default::default()
        });
        host.wb.sheet_mut(0).set_style(0, 0, unlocked);
        let mut prot = SheetProtection::default();
        prot.sheet = true;
        prot.perms.format_cells = true;
        prot.perms.format_columns = true;
        prot.perms.format_rows = false;
        host.wb.sheet_mut(0).protection = Some(prot.clone());
        assert!(
            host.execute_diagonal_header_tx(0, make_plan(Some((0, 52.0))))
                .is_err(),
            "online diagonal header with row_height must require ProtOp::FormatRows"
        );
        host.wb.sheet_mut(0).protection = None;

        // Applying online with row_height must apply and sync row_height to guest too!
        host.execute_diagonal_header_tx(0, make_plan(Some((0, 58.0))))
            .expect("online diagonal header with row_height");
        until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|a| {
                (a.wb.sheet(0).rows.size(0) - 58.0).abs() < 0.05
                    && a.wb.sheet(0).value(0, 0) == Value::Text("项目 / 金额".into())
            })
        });
    }

    #[test]
    fn room_diagonal_header_is_one_undo_step_and_leaves_no_height_when_refused() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::model::{Cell, Value};
        let plan = || sheetcore::diagonal_header::DiagonalHeaderPlan {
            rect: (0, 0, 0, 0),
            anchor: (0, 0),
            is_clear: false,
            cell_text: Some("项目 / 金额".into()),
            anchor_style: Default::default(),
            col_width: Some((0, 140.0)),
            row_height: Some((0, 58.0)),
            next_textboxes: None,
            effective_size_px: (140.0, 58.0),
        };
        let env = crate::test_env::TestEnv::new("room-diagonal-single-step");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        let height = |a: &crate::SheetApp| a.wb.sheet(0).rows.size(0);
        let original = height(&guest);

        // The host's copy of A1 has moved on, so it refuses the guest's request.
        host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(77.0), formula: None });
        guest.execute_diagonal_header_tx(0, plan()).expect("submitted");
        assert_eq!(height(&guest), original, "nothing may change before the host confirms");
        until(&mut host, &mut guest, |_, g| {
            !g.net.as_ref().is_some_and(crate::net::Net::pending_structure)
        });
        // A refused edit stays queued until the user retries or drops it. Drop it here.
        assert_eq!(guest.doc.collab.shift_intro.conditional_queue.len(), 1);
        guest.doc.collab.shift_intro.conditional_queue.clear();
        assert_eq!(height(&guest), original);
        assert_eq!(height(&host), original);
        assert_eq!(guest.undo.depth(), (0, 0));

        host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        guest.execute_diagonal_header_tx(0, plan()).expect("submitted");
        until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|a| (height(a) - 58.0).abs() < 0.05)
        });
        assert_eq!(guest.undo.depth(), (1, 0));
        assert!(guest.apply_undo(false), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|a| {
                (height(a) - original).abs() < 0.05 && a.wb.sheet(0).value(0, 0) == Value::Number(2.0)
            })
        });
        assert_eq!(guest.undo.depth(), (0, 1));
    }

    #[test]
    fn replacing_text_in_a_single_cell_array_formula_keeps_the_array() {
        use sheetcore::model::{Cell, CellRef, Value};
        let _env = crate::test_env::TestEnv::new("replace-keeps-single-cse");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        for r in 0..4u32 {
            app.wb.sheet_mut(0).set(r, 0, Cell { value: Value::Number(f64::from(r + 1)), formula: None });
        }
        let array = vec![(CellRef::new(0, 2), (0, 2, 0, 2))];
        app.wb.sheet_mut(0).set(0, 2, Cell { value: Value::Empty, formula: Some("=SUM(A1:A3*2)".into()) });
        app.wb.sheet_mut(0).arrays = array.clone();
        sheetcore::formula::recalc_all_force(&mut app.wb);
        app.sel = (0, 2);
        app.sel_end = app.sel;
        app.find = crate::find_replace::FindState {
            open: true,
            tab: 1,
            find: "A3".into(),
            replace: "A4".into(),
            in_formula: true,
            ..Default::default()
        };

        app.replace_current();
        assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=SUM(A1:A4*2)"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).arrays, array, "Replace must keep the braces");
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(20.0));
        assert_eq!(app.undo.depth(), (1, 0));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=SUM(A1:A3*2)"));

        app.start_replace_scan();
        let start = std::time::Instant::now();
        while app.wb.sheet(0).formula_of(0, 2) != Some("=SUM(A1:A4*2)") {
            app.poll_find_scan();
            assert!(start.elapsed().as_secs() < 10, "{}", app.status);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(app.wb.sheet(0).arrays, array, "Replace All must keep the braces");
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).arrays, array);
    }

    #[test]
    fn full_coverage_cse_array_cleared_with_undo_redo_across_batch_paste_and_replace_all() {
        use sheetcore::model::{Cell, CellRef, Value};
        use sheetcore::tx::{CellBatchIntent, CellWrite, PasteCellWrite, PasteRichWrite, SheetPasteIntent};

        let _env = crate::test_env::TestEnv::new("h15-full-cse-clear");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);

        // 1) execute_cell_batch_edit covering entire CSE array A1:A2 clears sh.arrays + undo/redo.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 2, Cell { value: Value::Number(10.0), formula: None });
            sh.set(1, 2, Cell { value: Value::Number(20.0), formula: None });
            sh.set(0, 0, Cell { value: Value::Empty, formula: Some("=C1:C2".into()) });
            sh.arrays.push((CellRef::new(0, 0), (0, 0, 1, 0)));
        }
        sheetcore::formula::recalc_all_force(&mut app.wb);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(20.0));
        app.execute_cell_batch_edit(
            CellBatchIntent::new(
                0,
                vec![
                    CellWrite::cell(0, 0, Cell { value: Value::Number(1.0), formula: None }),
                    CellWrite::cell(1, 0, Cell { value: Value::Number(2.0), formula: None }),
                ],
            ),
            "覆盖数组",
            (0, 0, 0),
        )
        .expect("full-coverage cell batch");
        assert!(app.wb.sheet(0).arrays.is_empty());
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).arrays, vec![(CellRef::new(0, 0), (0, 0, 1, 0))]);
        assert!(app.apply_undo(true));
        assert!(app.wb.sheet(0).arrays.is_empty());

        // 2) execute_sheet_paste_edit (compound) covering entire CSE array B1:B2 clears sh.arrays + undo/redo.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 3, Cell { value: Value::Number(30.0), formula: None });
            sh.set(1, 3, Cell { value: Value::Number(40.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Empty, formula: Some("=D1:D2".into()) });
            sh.arrays.push((CellRef::new(0, 1), (0, 1, 1, 1)));
        }
        sheetcore::formula::recalc_all_force(&mut app.wb);
        let mut paste = SheetPasteIntent::new(0);
        paste.writes.push(PasteCellWrite {
            row: 0,
            col: 1,
            cell: Some(Cell { value: Value::Text("p1".into()), formula: None }),
            dynamic: None,
            style: None,
            rich: PasteRichWrite::Clear,
        });
        paste.writes.push(PasteCellWrite {
            row: 1,
            col: 1,
            cell: Some(Cell { value: Value::Text("p2".into()), formula: None }),
            dynamic: None,
            style: None,
            rich: PasteRichWrite::Clear,
        });
        paste.col_widths.push((1, 130.0));
        let req = super::AccessRequirements::for_sheet(0)
            .with_content_rect((0, 1, 1, 1))
            .with_format_cols();
        app.execute_sheet_paste_edit(paste, &req, "复合粘贴", (0, 0, 1))
            .expect("full-coverage compound paste");
        assert!(app.wb.sheet(0).arrays.is_empty());
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).arrays, vec![(CellRef::new(0, 1), (0, 1, 1, 1))]);
        assert!(app.apply_undo(true));
        assert!(app.wb.sheet(0).arrays.is_empty());

        // 3) commit_prepared_replacement_tx covering entire 2x1 Data Table CSE array F2:F3 clears sh.arrays + undo/redo.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 6, Cell { value: Value::Number(2.0), formula: None }); // G1 col input
            sh.set(1, 4, Cell { value: Value::Number(10.0), formula: None }); // E2 input
            sh.set(2, 4, Cell { value: Value::Number(20.0), formula: None }); // E3 input
            sh.set(0, 5, Cell { value: Value::Empty, formula: Some("=G1*2".into()) }); // F1 formula
            sh.set(1, 5, Cell { value: Value::Empty, formula: Some("=TABLE(,G1)".into()) });
            sh.set(2, 5, Cell { value: Value::Empty, formula: Some("=TABLE(,G1)".into()) });
            sh.arrays.push((CellRef::new(1, 5), (1, 5, 2, 5)));
        }
        sheetcore::formula::recalc_all_force(&mut app.wb);
        let guard = app.capture_replacement_guard(Some(0));
        let before_wb = std::sync::Arc::new(app.wb.clone());
        let mut staged = app.wb.sheet(0).clone();
        let keys = vec![(1, 5), (2, 5)];
        let mut deltas = Vec::new();
        for &(r, c) in &keys {
            let before_c = staged.get(r, c).unwrap().into_owned();
            let after_c = Cell { value: Value::Text("bar".into()), formula: None };
            let sid = staged.style_of(r, c);
            staged.set(r, c, after_c.clone());
            deltas.push(sheetcore::undo::CellDelta {
                sheet: 0,
                row: r,
                col: c,
                dynamic: None,
                before: before_c,
                after: after_c,
                before_style: sid,
                after_style: sid,
            });
        }
        let action = sheetcore::undo::Action {
            label: "全部替换".into(),
            merges: None,
            deltas: deltas.clone(),
            focus: (0, 1, 5),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            pictures: None,
            shapes: None,
            refresh_sizes: None,
        };
        let history = action.prepare();
        let mut sheets = std::collections::BTreeMap::new();
        sheets.insert(0, (staged, keys));
        let prepared = app
            .prepare_replacement_tx(
                &guard,
                false,
                before_wb,
                sheets,
                Some(history),
                deltas,
                2,
                false,
                None,
                "已替换 2 处".into(),
            )
            .expect("prepare replacement over full CSE");
        app.commit_prepared_replacement_tx(prepared)
            .expect("commit replacement over full CSE");
        assert!(app.wb.sheet(0).arrays.is_empty());
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).arrays, vec![(CellRef::new(1, 5), (1, 5, 2, 5))]);
        assert!(app.apply_undo(true));
        assert!(app.wb.sheet(0).arrays.is_empty());
    }

    #[test]
    fn h11_sheet_tab_patch_local_clears_selected_sheets_and_flags_vba_and_xls_bounds() {
        use sheetcore::model::{Cell, Sheet, Value};
        use sheetcore::room_tx::SheetTabPatch;
        use sheetcore::tx::{SheetTabIntent, SheetTabOp, TxError, TxIntent};

        let _env = crate::test_env::TestEnv::new("h11-sheet-tab-patch-local");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Sheet2"));
        app.wb.sheets.push(Sheet::new("Sheet3"));
        app.wb.biff8_source = Some([3u8; 32]);
        app.wb.has_vba = true;
        app.interaction.selected_sheets = [0, 1].into_iter().collect();

        let move_patch =
            SheetTabPatch::prepare_ops(&app.wb, vec![SheetTabOp::Move { from: 0, to: 2 }]).unwrap();
        app.execute_local_tx(
            TxIntent::from_local_sheet_tab_patch(std::sync::Arc::new(move_patch)),
            Some("排序工作表".into()),
            (0, 0, 0),
        )
        .expect("local sheet tab patch commits in memory");
        assert!(
            app.interaction.selected_sheets.is_empty(),
            "SheetTabPatchLocal must clear selected_sheets just like SheetTab"
        );
        assert!(
            app.doc
                .load
                .notice
                .iter()
                .chain(app.doc.load.notice_queue.iter())
                .any(|n| n.tag == Some("biff8_struct_ceiling")),
            "VBA .xls SheetTabPatchLocal must trigger biff8_struct_ceiling notice"
        );

        // AppendMany with out-of-bounds `.xls` row (> 65536) must be blocked cleanly.
        let mut tall = Sheet::new("TallOut");
        tall.set(
            crate::doc_io::xls_bounds_guard::XLS_MAX_ROWS,
            0,
            Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        let sheet_count_before = app.wb.sheets.len();
        let err = app
            .execute_local_tx(
                TxIntent::from_sheet_tab(SheetTabIntent::AppendMany { sheets: vec![tall] }),
                Some("追加越界表".into()),
                (0, 0, 0),
            )
            .unwrap_err();
        assert_eq!(err, TxError::WriteBlocked);
        assert_eq!(app.wb.sheets.len(), sheet_count_before);
        assert!(
            app.doc
                .load
                .notice
                .iter()
                .chain(app.doc.load.notice_queue.iter())
                .any(|n| n.tag == Some("xls_bounds_limit"))
        );
    }

    #[test]
    fn h9_batch_tab_colors_undo_respects_collab_room_lost_and_gen6_meta_guard() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::model::Sheet;

        let env = crate::test_env::TestEnv::new("h9-batch-tab-colors-undo-guard");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            wb.sheets.push(Sheet::new("Sheet2"));
        });

        let c0 = Some([68, 114, 196]);
        let c1 = Some([192, 0, 0]);
        assert_eq!(
            host.commit_batch_tab_colors(&[(0, c0), (1, c1)], "批量标签颜色")
                .unwrap(),
            2
        );
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].tab_color == c0
                && h.wb.sheets[1].tab_color == c1
                && g.wb.sheets[0].tab_color == c0
                && g.wb.sheets[1].tab_color == c1
        });
        assert!(host.undo.next_changes_peer_eq_meta(false));
        assert!(host.undo.next_changes_gen6_meta(false));

        // While disconnected (`room_lost`), undo MUST be refused with zero local divergence.
        host.doc.collab.room_lost = true;
        assert!(!host.apply_undo(false), "room_lost must block batch tab color undo");
        assert_eq!(host.wb.sheets[0].tab_color, c0);
        assert_eq!(host.wb.sheets[1].tab_color, c1);

        // Once connected again, undo reverts both peers, and redo is likewise guarded under `room_lost`.
        host.doc.collab.room_lost = false;
        assert!(host.apply_undo(false), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].tab_color.is_none()
                && h.wb.sheets[1].tab_color.is_none()
                && g.wb.sheets[0].tab_color.is_none()
                && g.wb.sheets[1].tab_color.is_none()
        });
        assert!(host.undo.next_changes_peer_eq_meta(true));
        assert!(host.undo.next_changes_gen6_meta(true));

        host.doc.collab.room_lost = true;
        assert!(!host.apply_undo(true), "room_lost must block batch tab color redo");
        assert_eq!(host.wb.sheets[0].tab_color, None);
    }

    #[test]
    fn h8_collab_replace_sheet_in_place_preserves_identity_cross_sheet_formulas_and_single_undo() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use sheetcore::model::{Cell, Sheet, Value};
        use sheetcore::tx::{SheetTabIntent, TxError, TxIntent};

        let env = crate::test_env::TestEnv::new("h8-collab-replace-in-place");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            wb.sheets[0].name = "工作表目录".into();
            wb.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::text("序号"),
                    formula: None,
                },
            );
            wb.sheets[0].set(
                1,
                1,
                Cell {
                    value: Value::text("旧目录"),
                    formula: None,
                },
            );
            wb.sheets[0].set(
                9,
                0,
                Cell {
                    value: Value::text("旧残留行"),
                    formula: None,
                },
            );
            wb.sheets[0].freeze = Some((1, 0));

            let mut s1 = Sheet::new("一月");
            s1.set(
                0,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=工作表目录!B2".into()),
                },
            );
            wb.sheets.push(s1);
            wb.sheets.push(Sheet::new("二月"));
        });

        sheetcore::formula::recalc_all_force(&mut host.wb);
        sheetcore::formula::recalc_all_force(&mut guest.wb);
        assert_eq!(host.wb.sheets[1].value(0, 0), Value::text("旧目录"));
        let host_dir_id = host.wb.sheets[0].identity;
        let guest_dir_id = guest.wb.sheets[0].identity;

        // Switch active tab to Sheet 1 so target sheet != active sheet.
        host.switch_sheet_view(1);
        let all_ids: Vec<u64> = host.wb.sheets.iter().map(|s| s.identity).collect();
        let built = sheetcore::sheet_manage::build_directory(
            &host.wb,
            &all_ids,
            &sheetcore::sheet_manage::DirectoryOptions::default(),
        )
        .unwrap();
        assert_eq!(built.replace_index, Some(0));
        let mut repl = built.sheet;
        let prev_styles = host.wb.styles.clone();
        host.wb.remap_sheet_styles_from(&mut repl, &built.styles);
        let (entry_id, _) = host
            .execute_local_tx(
                TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                    index: 0,
                    sheet: Box::new(repl),
                }),
                Some("更新工作表目录".into()),
                (1, 0, 0),
            )
            .expect("collab in-place replace queued");
        assert_eq!(entry_id, 0);
        host.wb.styles = prev_styles;

        until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 1) == Value::text("一月")
                && g.wb.sheets[0].value(1, 1) == Value::text("一月")
        });

        for (label, app, expected_id) in [
            ("host", &mut host, host_dir_id),
            ("guest", &mut guest, guest_dir_id),
        ] {
            sheetcore::formula::recalc_all_force(&mut app.wb);
            assert_eq!(
                app.wb.sheets[0].identity, expected_id,
                "{label}: identity must stay intact"
            );
            assert_eq!(
                app.wb.sheets[0].value(9, 0),
                Value::Empty,
                "{label}: stale trailing directory row must be cleared"
            );
            assert!(
                app.wb.sheets[0].hyperlinks.contains_key(&(1, 1)),
                "{label}: directory hyperlink must sync"
            );
            assert_eq!(
                app.wb.sheets[1].formula_of(0, 0),
                Some("=工作表目录!B2"),
                "{label}: cross-sheet formula must NEVER become #REF!"
            );
            assert_eq!(
                app.wb.sheets[1].value(0, 0),
                Value::text("一月"),
                "{label}: cross-sheet formula must recalculate to new directory entry"
            );
        }

        // 1-step Undo in collaboration room restores old directory AND preserves cross-sheet formula!
        assert!(host.apply_undo(false), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheets[0].value(1, 1) == Value::text("旧目录")
                && g.wb.sheets[0].value(1, 1) == Value::text("旧目录")
        });
        for app in [&mut host, &mut guest] {
            sheetcore::formula::recalc_all_force(&mut app.wb);
            assert_eq!(app.wb.sheets[0].value(9, 0), Value::text("旧残留行"));
            assert_eq!(app.wb.sheets[1].formula_of(0, 0), Some("=工作表目录!B2"));
            assert_eq!(app.wb.sheets[1].value(0, 0), Value::text("旧目录"));
        }

        // Protected-sheet Replace sets a clear non-empty status in both collab and offline modes,
        // and deps_pending rejects cleanly in collab mode.
        host.doc.calc.deps_pending = true;
        host.status.clear();
        let deps_err = host
            .execute_local_tx(
                TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                    index: 0,
                    sheet: Box::new(Sheet::new("工作表目录")),
                }),
                Some("更新工作表目录".into()),
                (1, 0, 0),
            )
            .unwrap_err();
        assert_eq!(deps_err, TxError::CollabRejected);
        assert!(host.status.contains("依赖图"), "status={}", host.status);
        host.doc.calc.deps_pending = false;

        host.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection::default());
        host.status.clear();
        let collab_prot_err = host
            .execute_local_tx(
                TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                    index: 0,
                    sheet: Box::new(Sheet::new("工作表目录")),
                }),
                Some("更新工作表目录".into()),
                (1, 0, 0),
            )
            .unwrap_err();
        assert_eq!(collab_prot_err, TxError::WriteBlocked);
        assert!(
            host.status.contains("受保护"),
            "collab protected Replace must set clear status, got: {}",
            host.status
        );

        let mut offline = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        offline.wb.sheets[0].name = "工作表目录".into();
        offline.wb.sheets.push(Sheet::new("一月"));
        offline.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection::default());
        offline.status.clear();
        let offline_prot_err = offline
            .execute_local_tx(
                TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                    index: 0,
                    sheet: Box::new(Sheet::new("工作表目录")),
                }),
                Some("更新工作表目录".into()),
                (0, 0, 0),
            )
            .unwrap_err();
        assert_eq!(offline_prot_err, TxError::WriteBlocked);
        assert!(
            offline.status.contains("受保护"),
            "offline protected Replace must set clear status, got: {}",
            offline.status
        );
    }

    #[test]
    fn m9_diagonal_header_apply_undo_checks_lock_on_moved_sheet_index() {
        use sheetcore::diagonal_header::DiagonalHeaderPlan;
        use sheetcore::model::{Cell, Sheet, Value};
        use sheetcore::protection::SheetProtection;

        let _env = crate::test_env::TestEnv::new("m9-diag-apply-undo-moved-sheet");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::text("旧"),
                formula: None,
            },
        );
        let plan = DiagonalHeaderPlan {
            anchor: (0, 0),
            rect: (0, 0, 0, 0),
            anchor_style: sheetcore::style::CellStyle::default(),
            cell_text: Some("新斜线".into()),
            col_width: None,
            row_height: None,
            next_textboxes: None,
            effective_size_px: (80.0, 40.0),
            is_clear: false,
        };
        app.execute_diagonal_header_tx(0, plan)
            .expect("offline diagonal header succeeds");
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::text("新斜线"));

        // Insert a front sheet referencing `=Sheet1!A1` so the original target sheet moves to index 1!
        let mut front = Sheet::new("Front");
        front.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=Sheet1!A1".into()),
            },
        );
        app.wb.sheets.insert(0, front);
        sheetcore::formula::recalc_all_force(&mut app.wb);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::text("新斜线"));
        app.switch_sheet_view(0);

        // 1) Transient lock check via workbook-aware API resolves sheet 1 (NOT stale sheet 0).
        assert_eq!(
            app.undo.next_transient_lock_conflict_in(
                &app.wb,
                false,
                |si, r, c| (si, r, c) == (1, 0, 0),
                |_, _| None
            ),
            Some((1, 0, 0))
        );
        assert_eq!(
            app.undo.next_transient_lock_conflict_in(
                &app.wb,
                false,
                |si, r, c| (si, r, c) == (0, 0, 0),
                |_, _| None
            ),
            None
        );

        // 2) Protecting moved sheet 1 MUST block production `apply_undo`; protecting stale sheet 0 MUST NOT.
        app.wb.sheets[1].protection = Some(SheetProtection::default());
        assert!(
            !app.apply_undo(false),
            "protection on moved sheet 1 must block DiagonalHeader undo"
        );
        assert_eq!(app.wb.sheets[1].value(0, 0), Value::text("新斜线"));

        app.wb.sheets[1].protection = None;
        app.wb.sheets[0].protection = Some(SheetProtection::default());
        assert!(
            app.apply_undo(false),
            "stale sheet 0 protection must not block moved sheet 1 undo: {}",
            app.status
        );
        assert_eq!(app.sheet_idx, 1, "apply_undo must focus resolved sheet 1");
        assert_eq!(app.wb.sheets[1].value(0, 0), Value::text("旧"));
        assert_eq!(
            app.wb.sheets[0].value(0, 0),
            Value::text("旧"),
            "cross-sheet formula on Front!A1 must recalculate via resolved touched (1, 0, 0)"
        );

        // 3) Redo likewise targets moved sheet 1 and restores both value and dependent formula.
        assert!(app.apply_undo(true), "redo failed: {}", app.status);
        assert_eq!(app.sheet_idx, 1);
        assert_eq!(app.wb.sheets[1].value(0, 0), Value::text("新斜线"));
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::text("新斜线"));
    }
}
