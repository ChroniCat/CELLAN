//! Large structural edits reserve their stack position before their immutable snapshots are
//! compressed. A single worker and one queued job bound transient retention across workbooks.
use super::{ArcHeapCounter, StructureSnapshot, structural_cells::CellHistory};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak, mpsc};

const ASYNC_CELLS: usize = 16_384;

pub(crate) struct Snapshots {
    before: StructureSnapshot,
    after: StructureSnapshot,
}

impl Snapshots {
    // Compaction releases the target's cell stores, but retains both copies of
    // the sheet rules and any affected references on other sheets.
    fn metadata_bytes(&self) -> usize {
        use super::{
            estimate_cf_sheet_bytes, estimate_dv_slice_bytes, estimate_filter_bytes,
            estimate_hyperlink_bytes, estimate_note_bytes, estimate_page_setup_bytes,
            estimate_sparkline_bytes, estimate_table_bytes, estimate_thread_bytes,
        };

        let mut layout = crate::layout::LayoutBytes::default();
        let mut total = 0usize;
        for side in [&self.before, &self.after] {
            for sheet in std::iter::once(&side.target).chain(side.extra_sheets.iter().map(|(_, sh)| sh)) {
                total += estimate_dv_slice_bytes(&sheet.dv)
                    + estimate_cf_sheet_bytes(&sheet.cf).saturating_sub(std::mem::size_of_val(&sheet.cf))
                    + estimate_page_setup_bytes(&sheet.page).saturating_sub(std::mem::size_of_val(&sheet.page))
                    + sheet.tables.iter().map(estimate_table_bytes).sum::<usize>()
                    + sheet.sparklines.iter().map(estimate_sparkline_bytes).sum::<usize>()
                    + sheet.filter.as_ref().map_or(0, estimate_filter_bytes)
                    + layout.axis(&sheet.rows)
                    + layout.axis(&sheet.cols)
                    + layout.indices(&sheet.auto_row_heights)
                    + layout.indices(&sheet.hidden_rows)
                    + layout.indices(&sheet.hidden_rows_user)
                    + layout.indices(&sheet.hidden_cols);
            }
            for refs in &side.foreign {
                if let Some(dv) = &refs.dv {
                    total += estimate_dv_slice_bytes(dv);
                }
                if let Some(cf) = &refs.cf {
                    total += estimate_cf_sheet_bytes(cf);
                }
                if let Some(tables) = &refs.tables {
                    total += tables.iter().map(estimate_table_bytes).sum::<usize>();
                }
                if let Some(sparks) = &refs.sparklines {
                    total += sparks.iter().map(estimate_sparkline_bytes).sum::<usize>();
                }
            }
        }
        let (before, after) = (&self.before.target, &self.after.target);
        total += before.styles.forked_payload_bytes(&after.styles);
        for (b, a) in [(&before.row_styles, &after.row_styles), (&before.col_styles, &after.col_styles)] {
            if !b.ptr_eq(a) {
                total += b.heap_bytes() + a.heap_bytes();
            }
        }
        // Untouched CoW maps are also held by the live workbook.
        if !before.notes.ptr_eq(&after.notes) {
            total += before.notes.values().chain(after.notes.values()).map(estimate_note_bytes).sum::<usize>();
        }
        if !before.threads.ptr_eq(&after.threads) {
            total += before.threads.values().chain(after.threads.values()).map(estimate_thread_bytes).sum::<usize>();
        }
        if !before.hyperlinks.ptr_eq(&after.hyperlinks) {
            total += before.hyperlinks.values().chain(after.hyperlinks.values()).map(estimate_hyperlink_bytes).sum::<usize>();
        }
        total
    }

    fn compact(&mut self) -> usize {
        let metadata = self.metadata_bytes();
        let (before, after) = (&mut self.before, &mut self.after);
        // Structure edits update source definitions in place. Keep only the bindings
        // this edit changed so history can coexist with independently added sources.
        let mut before_sources = Vec::new();
        let mut after_sources = Vec::new();
        for (old, new) in std::mem::take(&mut before.sources).into_iter().zip(std::mem::take(&mut after.sources)) {
            if old != new {
                before_sources.push(old);
                after_sources.push(new);
            }
        }
        before.sources = before_sources;
        after.sources = after_sources;
        let (undo, redo) =
            CellHistory::pair(&before.target, &after.target, &before.storage_shift(), &after.storage_shift());
        let mut arcs = ArcHeapCounter::default();
        let foreign_slice_bytes = before
            .foreign
            .iter()
            .chain(&after.foreign)
            .fold(0usize, |acc, f| {
                for (_, c, _) in &f.cells {
                    arcs.add_cell(c);
                }
                acc.saturating_add(std::mem::size_of_val(f.cells.as_slice()))
            });
        let undo_bytes = undo.structural_bytes(&mut arcs);
        let redo_bytes = redo.structural_bytes(&mut arcs);
        let bytes = undo_bytes
            .saturating_add(redo_bytes)
            .saturating_add(arcs.bytes())
            .saturating_add(before.reference_uses.bytes())
            .saturating_add(after.reference_uses.bytes())
            .saturating_add(std::mem::size_of_val(before.sources.as_slice()))
            .saturating_add(std::mem::size_of_val(after.sources.as_slice()))
            .saturating_add(foreign_slice_bytes)
            .saturating_add(metadata);
        before.compact = Some(undo);
        after.compact = Some(redo);
        for side in [before, after] {
            side.target.replace_cell_store(Default::default());
            side.target.source_cells = None;
            side.target.saved_cells = None;
            side.target.shared_lookup = Default::default();
            side.after_scan = None;
        }
        bytes
    }
}

impl Snapshots {
    /// Cheap (no cell scan) conservative lower bound on the memory held by a `Pending`
    /// structural snapshot before the worker finishes `compact()`:
    /// - `retained_cells`: every cell without a preimage under the injective axis map
    ///   (`|before.len - after.len|`) must become a `(CellRef, Cell)` exception after
    ///   compaction.
    /// - `in_flight_slabs`: while `Pending`, `before.target` pins every `Page`/`ColSlab`
    ///   that is not CoW-shared with `after.target` (important for `InsertRows`/moves where
    ///   `before.len == after.len` yet tens of MiB of unshared pages remain live until
    ///   `compact()` drops the raw stores).
    /// - Reference uses, foreign cell slices and changed source bindings are kept verbatim.
    ///
    /// `settle()` replaces this estimate with the exact post-compaction retained byte count.
    fn pending_lower_bound(&self) -> usize {
        let (before, after) = (&self.before, &self.after);
        let lost_cells = before.target.len().abs_diff(after.target.len());
        let retained_cell_bytes =
            lost_cells.saturating_mul(std::mem::size_of::<(crate::CellRef, crate::Cell)>());
        let in_flight_slab_bytes = before
            .target
            .cells()
            .unshared_slab_bytes(after.target.cells());
        let changed_sources = before
            .sources
            .iter()
            .zip(&after.sources)
            .filter(|(old, new)| old != new)
            .count();
        let foreign_slice_bytes = before
            .foreign
            .iter()
            .chain(&after.foreign)
            .fold(0usize, |acc, f| acc.saturating_add(std::mem::size_of_val(f.cells.as_slice())));
        retained_cell_bytes
            .max(in_flight_slab_bytes)
            .saturating_add(before.reference_uses.bytes())
            .saturating_add(after.reference_uses.bytes())
            .saturating_add(changed_sources.saturating_mul(2 * std::mem::size_of::<crate::external::Source>()))
            .saturating_add(foreign_slice_bytes)
            .saturating_add(self.metadata_bytes())
    }
}

#[cfg(test)]
pub(crate) struct CompactionPauseGate {
    state: Mutex<(bool, bool)>, // (worker_entered, released)
    cv: Condvar,
}

#[cfg(test)]
impl CompactionPauseGate {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, false)),
            cv: Condvar::new(),
        }
    }

    fn wait_until_released(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.0 = true;
        self.cv.notify_all();
        let _guard = self
            .cv
            .wait_while(st, |s| !s.1)
            .unwrap_or_else(|e| e.into_inner());
    }

    pub(crate) fn wait_worker_entered(&self) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = self
            .cv
            .wait_while(st, |s| !s.0)
            .unwrap_or_else(|e| e.into_inner());
    }

    pub(crate) fn release(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.1 = true;
        self.cv.notify_all();
    }
}

#[cfg(test)]
std::thread_local! {
    static NEXT_JOB_PAUSE: std::cell::RefCell<Option<Arc<CompactionPauseGate>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct CompactionPauseGuard {
    gate: Arc<CompactionPauseGate>,
    _serial: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl CompactionPauseGuard {
    /// Deterministically pause the next background structural compaction job created on this thread
    /// before it executes `Snapshots::compact()`, eliminating worker-vs-push scheduling races in tests.
    pub(crate) fn arm() -> Self {
        static SERIAL: OnceLock<Mutex<()>> = OnceLock::new();
        let serial = SERIAL
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let gate = Arc::new(CompactionPauseGate::new());
        NEXT_JOB_PAUSE.with(|slot| {
            *slot.borrow_mut() = Some(Arc::clone(&gate));
        });
        Self {
            gate,
            _serial: serial,
        }
    }

    pub(crate) fn wait_worker_entered(&self) {
        self.gate.wait_worker_entered();
    }

    pub(crate) fn release(&self) {
        NEXT_JOB_PAUSE.with(|slot| {
            let _ = slot.borrow_mut().take();
        });
        self.gate.release();
    }
}

#[cfg(test)]
impl Drop for CompactionPauseGuard {
    fn drop(&mut self) {
        self.release();
    }
}

pub(crate) struct Job {
    snapshots: Mutex<Option<Box<Snapshots>>>,
    bytes: OnceLock<usize>,
    finished: Condvar,
    #[cfg(test)]
    pause_gate: Option<Arc<CompactionPauseGate>>,
}

impl Job {
    fn run(&self) {
        #[cfg(test)]
        if let Some(gate) = &self.pause_gate {
            gate.wait_until_released();
        }
        self.run_inner();
    }

    fn run_inner(&self) {
        let mut slot = self.snapshots.lock().unwrap_or_else(|e| e.into_inner());
        // `Snapshots::compact` operates solely on owned in-memory stores with checked iteration
        // and saturating accounting, so it never relies on unwinding. Still guard the slot with
        // an explicit `Option` check so waiting undo callers can never be stranded.
        let bytes = match slot.as_mut() {
            Some(snapshots) => snapshots.compact(),
            None => usize::MAX,
        };
        let _ = self.bytes.set(bytes);
        self.finished.notify_all();
    }

    fn result(&self, wait: bool) -> Option<(Box<Snapshots>, usize)> {
        if !wait && self.bytes.get().is_none() {
            return None;
        }
        let slot = self.snapshots.lock().unwrap_or_else(|e| e.into_inner());
        let mut slot = self
            .finished
            .wait_while(slot, |_| self.bytes.get().is_none())
            .unwrap_or_else(|e| e.into_inner());
        Some((slot.take()?, *self.bytes.get()?))
    }
}

pub(crate) enum History {
    Ready(Box<Snapshots>),
    Pending(Arc<Job>),
}

impl History {
    pub fn record(before: StructureSnapshot, after: StructureSnapshot) -> (Self, usize) {
        let foreign_cells: usize = before
            .foreign
            .iter()
            .chain(&after.foreign)
            .map(|f| f.cells.len())
            .sum();
        let cells = before
            .target
            .len()
            .max(after.target.len())
            .saturating_add(foreign_cells);
        let mut snapshots = Box::new(Snapshots { before, after });
        if cells < ASYNC_CELLS {
            let bytes = snapshots.compact();
            return (Self::Ready(snapshots), bytes);
        }
        // Account a pending job immediately so budget trimming sees in-flight memory before
        // the worker finishes. `settle()` replaces this with the exact retained size.
        let estimate = snapshots.pending_lower_bound();
        type Queue = mpsc::SyncSender<Weak<Job>>;
        static WORKER: OnceLock<Option<Queue>> = OnceLock::new();
        let queue = WORKER.get_or_init(|| {
            let (send, recv) = mpsc::sync_channel::<Weak<Job>>(1);
            std::thread::Builder::new()
                .name("structural-undo".into())
                .spawn(move || {
                    for ticket in recv {
                        if let Some(job) = ticket.upgrade() {
                            job.run();
                        }
                    }
                })
                .ok()
                .map(|_| send)
        });
        #[cfg(test)]
        let pause_gate = NEXT_JOB_PAUSE.with(|slot| slot.borrow_mut().take());
        let job = Arc::new(Job {
            snapshots: Mutex::new(Some(snapshots)),
            bytes: OnceLock::new(),
            finished: Condvar::new(),
            #[cfg(test)]
            pause_gate,
        });
        // A burst beyond the bounded queue applies backpressure instead of retaining
        // indefinitely many large pre/post-edit grids. Evicted jobs have only weak tickets.
        if !queue
            .as_ref()
            .is_some_and(|q| q.send(Arc::downgrade(&job)).is_ok())
        {
            job.run_inner(); // Also preserve undo if the OS cannot start a worker (never deadlock on test gate).
            if let Some((snapshots, bytes)) = job.result(false) {
                return (Self::Ready(snapshots), bytes);
            }
        }
        (Self::Pending(job), estimate)
    }

    #[cfg(test)]
    pub(crate) fn wait_worker_done(&self) {
        if let Self::Pending(job) = self {
            let slot = job.snapshots.lock().unwrap_or_else(|e| e.into_inner());
            let _guard = job
                .finished
                .wait_while(slot, |_| job.bytes.get().is_none())
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn pending(&self) -> bool {
        matches!(self, Self::Pending(_))
    }

    pub fn settle(&mut self, wait: bool) -> Option<usize> {
        let Self::Pending(job) = self else {
            return None;
        };
        let (snapshots, bytes) = job.result(wait)?;
        *self = Self::Ready(snapshots);
        Some(bytes)
    }

    pub fn snapshots(&self) -> Option<(&StructureSnapshot, &StructureSnapshot)> {
        match self {
            Self::Ready(s) => Some((&s.before, &s.after)),
            Self::Pending(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Cell, Value, Workbook,
        structural::{Structural, apply_structural_wb},
        undo::{UndoStack, snapshot_structure},
    };

    fn record(stack: &mut UndoStack, wb: &mut Workbook, op: Structural) {
        let before = snapshot_structure(wb, 0, &op);
        apply_structural_wb(wb, 0, &op);
        let after = before.capture_after(wb);
        stack.push_structure(op.label(), before, after, (0, 0, 0));
    }

    #[test]
    fn pending_lower_bound_covers_delete_exceptions_and_in_flight_insert_slabs() {
        let mut wb = Workbook::new_blank();
        for row in 0..=ASYNC_CELLS as u32 {
            for col in 0..2 {
                wb.sheets[0].set(row, col, Cell { value: Value::Number(f64::from(row)), formula: None });
            }
        }

        // 1) InsertRows shifts existing pages: `before.len == after.len`, so a deleted-cell-only
        //    bound would be 0, but `pending_lower_bound` accounts the unshared in-flight slabs.
        let ins = Structural::InsertRows { at: 3, n: 7 };
        let mut wb_ins = wb.clone();
        let before = snapshot_structure(&wb_ins, 0, &ins);
        apply_structural_wb(&mut wb_ins, 0, &ins);
        let after = before.capture_after(&wb_ins);
        let unshared = before.target.cells().unshared_slab_bytes(after.target.cells());
        let mut snaps = Snapshots { before, after };
        let ins_est = snaps.pending_lower_bound();
        assert!(unshared >= 100_000, "shifted sheet must hold substantial unshared slabs, got {unshared}");
        assert!(ins_est >= unshared, "insert pending estimate {ins_est} must cover unshared slabs {unshared}");
        let ins_exact = snaps.compact();
        assert!(ins_exact < ins_est, "compaction drops raw stores so settled bytes {ins_exact} < in-flight {ins_est}");

        // 2) DeleteRows: pending bound covers both deleted-cell exceptions and unshared slabs,
        //    and settles to exact post-compaction bytes on UndoStack.
        let del = Structural::DeleteRows { at: 10, n: 4_000 };
        let mut wb_del = wb.clone();
        let before_del = snapshot_structure(&wb_del, 0, &del);
        apply_structural_wb(&mut wb_del, 0, &del);
        let after_del = before_del.capture_after(&wb_del);
        let mut del_snaps = Snapshots { before: before_del.clone(), after: after_del.clone() };
        let del_est = del_snaps.pending_lower_bound();
        let min_lost = 8_000 * std::mem::size_of::<(crate::CellRef, Cell)>();
        assert!(del_est >= min_lost, "delete estimate {del_est} must cover lost cells >= {min_lost}");
        let del_exact = del_snaps.compact();
        assert!(del_exact >= min_lost, "settled delete bytes {del_exact} must cover lost cells");

        // 3) End-to-end UndoStack: pending accounting is non-zero before settlement and
        //    backfills the exact compacted byte count once `poll_compaction()` completes.
        let mut stack = UndoStack::new();
        stack.push_structure(del.label(), before_del, after_del, (0, 0, 0));
        let initial = stack.total_payload_bytes();
        assert!(initial >= min_lost, "initial accounted bytes {initial} must not be 0");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while stack.poll_compaction() {
            assert!(std::time::Instant::now() < deadline, "background compression did not complete");
            std::thread::yield_now();
        }
        assert_eq!(stack.total_payload_bytes(), del_exact);

        // 4) InsertRows below all occupied cells shares 100% of pages with live workbook -> 0 extra RAM.
        let tail_ins = Structural::InsertRows { at: ASYNC_CELLS as u32 + 1_000, n: 5 };
        let mut wb_tail = wb.clone();
        let b_tail = snapshot_structure(&wb_tail, 0, &tail_ins);
        apply_structural_wb(&mut wb_tail, 0, &tail_ins);
        let a_tail = b_tail.capture_after(&wb_tail);
        let tail_snaps = Snapshots { before: b_tail, after: a_tail };
        assert_eq!(tail_snaps.pending_lower_bound(), 0);

        // 5) Pushing a pending InsertRows onto a stack near HISTORY_PAYLOAD_BUDGET trims old
        //    history immediately using its non-zero pending estimate instead of counting it as 0.
        let mut budget_stack = UndoStack::new();
        let old_action = super::super::Action {
            label: "old".into(),
            deltas: Vec::new(),
            focus: (0, 0, 0),
            by_site: 0,
            snap_before: None,
            snap_after: None,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        };
        budget_stack.done.push(super::super::Entry::cells(
            super::super::next_entry(super::super::HISTORY_PAYLOAD_BUDGET - 1_024),
            old_action,
            None,
            None,
            None,
        ));
        let mut wb_b = wb;
        let b_ins = snapshot_structure(&wb_b, 0, &ins);
        apply_structural_wb(&mut wb_b, 0, &ins);
        let a_ins = b_ins.capture_after(&wb_b);
        budget_stack.push_structure(ins.label(), b_ins, a_ins, (0, 0, 0));
        assert_eq!(
            budget_stack.depth(),
            (1, 0),
            "pending InsertRows lower bound must push total over 256 MiB and evict the old entry"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while budget_stack.poll_compaction() {
            assert!(std::time::Instant::now() < deadline, "background compression did not complete");
            std::thread::yield_now();
        }
        assert_eq!(budget_stack.total_payload_bytes(), ins_exact);
    }

    #[test]
    fn large_consecutive_edits_replay_in_stack_order_and_evicted_jobs_stay_evicted() {
        let mut wb = Workbook::new_blank();
        for row in 0..=ASYNC_CELLS as u32 {
            wb.sheets[0].set(
                row,
                0,
                Cell {
                    value: Value::Number(f64::from(row)),
                    formula: None,
                },
            );
        }
        let mut stack = UndoStack::new();
        stack.limit = 2;
        record(&mut stack, &mut wb, Structural::InsertRows { at: 1, n: 1 });
        record(&mut stack, &mut wb, Structural::DeleteRows { at: 3, n: 1 });
        record(&mut stack, &mut wb, Structural::InsertCols { at: 0, n: 1 });
        let allow = |_: usize, _: u32, _: u32, _: &Cell| true;
        assert_eq!(stack.depth(), (2, 0));
        stack.undo_workbook(&mut wb, allow).unwrap();
        assert_eq!(wb.sheets[0].value(3, 0), Value::Number(3.));
        stack.undo_workbook(&mut wb, allow).unwrap();
        assert_eq!(wb.sheets[0].value(3, 0), Value::Number(2.));
        assert!(wb.sheets[0].get(1, 0).is_none());
        assert!(!stack.can_undo());
        stack.redo_workbook(&mut wb, allow).unwrap();
        stack.redo_workbook(&mut wb, allow).unwrap();
        assert_eq!(wb.sheets[0].value(3, 1), Value::Number(3.));
        record(&mut stack, &mut wb, Structural::DeleteRows { at: 0, n: 2 });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while stack.poll_compaction() {
            assert!(
                std::time::Instant::now() < deadline,
                "background compression did not complete"
            );
            std::thread::yield_now();
        }
        let retained = stack.done.last().unwrap().stamp().payload_bytes;
        assert!(retained >= std::mem::size_of::<(crate::CellRef, Cell)>());
        stack.trim_history(retained - 1);
        assert_eq!(stack.depth(), (1, 0)); // Keep the newest action, now using its actual retained payload.
        record(&mut stack, &mut wb, Structural::InsertRows { at: 1, n: 1 });
        stack.set_site(42);
        assert!(!stack.poll_compaction());
        assert_eq!(stack.depth(), (0, 0));
    }
}

#[cfg(test)]
#[path = "undo_structural_history/m5p2b_history.rs"]
mod m5p2b_history;
