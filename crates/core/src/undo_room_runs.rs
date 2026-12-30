//! Local steps that give character formats back to cells while the workbook is shared.
//! Cell messages carry plain content only, so such a step has to reach the other members as
//! one room edit.
use super::{Entry, NoteUndoEdit, UndoStack};
use crate::cell_shift_patch::ConditionalPastePatch;
use crate::model::{Cell, Workbook};
use crate::sync::SheetMetaKind;
use crate::tx::{CellRichDelta, TxDelta};

impl Entry {
    fn gives_runs(&self, redo: bool) -> bool {
        let cells = |deltas: &[CellRichDelta]| {
            deltas.iter().any(|d| if redo { d.after_runs.is_some() } else { d.before_runs.is_some() })
        };
        let notes = |edit: Option<&NoteUndoEdit>| {
            edit.is_some_and(|n| {
                n.rich.iter().any(|(_, _, before, after)| if redo { after.is_some() } else { before.is_some() })
            })
        };
        match self {
            Entry::Tx(_, tx) => match &tx.delta {
                TxDelta::CellBatch { rich, .. } | TxDelta::DataTable { rich, .. } => cells(rich),
                TxDelta::Meta(edit) => edit
                    .rich
                    .iter()
                    .any(|(_, _, _, before, after)| if redo { after.is_some() } else { before.is_some() }),
                _ => false,
            },
            Entry::Cells(_, c) => notes(c.notes.as_ref()),
            Entry::CowBatch(_, c) => {
                c.iter_sheets().any(|part| cells(&part.cell_rich) || notes(part.notes.as_ref()))
            }
            Entry::NumericSort(_, s) => notes(s.notes.as_ref()),
            _ => false,
        }
    }
}

impl UndoStack {
    /// Whether replaying the next step puts character formats into a cell.
    pub fn next_gives_runs(&self, redo: bool) -> bool {
        let stack: &[Entry] = if redo { &self.undone } else { &self.done };
        stack.last().is_some_and(|entry| entry.gives_runs(redo))
    }

    /// The next step as one room edit, with the number of cells that `guard` kept out of it.
    /// The step stays in the history until [`Self::confirm_step_from_room`]. `None` when it
    /// also changes something that a room edit cannot carry, or cannot be replayed now.
    pub fn next_step_for_room(
        &self,
        wb: &Workbook,
        redo: bool,
        granted: impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
        guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<(ConditionalPastePatch, usize)> {
        let stack: &[Entry] = if redo { &self.undone } else { &self.done };
        let entry = stack.last()?;
        let stamp = entry.stamp();
        if stamp.added_images.is_some() || stamp.link_source.is_some() || stamp.move_refs.is_some() {
            return None;
        }
        let copy = entry.clone_group_step()?;
        let mut one = UndoStack { site: self.site, ..UndoStack::default() };
        let mut after = wb.clone();
        let applied = if redo {
            one.undone.push(copy);
            one.redo_workbook_with_access(&mut after, granted, guard)
        } else {
            one.done.as_mut_vec().push(copy);
            one.undo_workbook_with_access(&mut after, granted, guard)
        }?;
        if applied.merge_conflict || applied.structural || applied.refresh_sizes.is_some() || one.last_atomic_refused {
            return None;
        }
        let sheet = applied.focus.0;
        let mut rows = Vec::new();
        for (si, kind) in one.take_meta_sync() {
            match kind {
                SheetMetaKind::RowHeightsAuto(items) if si == sheet => rows.extend(items.iter().map(|i| i.0)),
                _ => return None,
            }
        }
        let patch = ConditionalPastePatch::between(wb, &after, sheet, false, true)?
            .with_row_heights(wb, &after, &rows)?;
        (!patch.is_empty()).then_some((patch, applied.skipped))
    }

    /// The room accepted [`Self::next_step_for_room`]: move the step across without applying it.
    /// `false` when something was recorded in the meantime and the step is no longer the next one.
    pub fn confirm_step_from_room(&mut self, entry: u64, redo: bool) -> bool {
        let next = if redo { self.top_redo_id() } else { self.top_undo_id() };
        if next != Some(entry) {
            return false;
        }
        if redo {
            let step = self.pop_undone();
            self.commit_redo_entry(step);
        } else {
            let step = self.pop_done();
            self.commit_undo_entry(step);
        }
        true
    }
}
