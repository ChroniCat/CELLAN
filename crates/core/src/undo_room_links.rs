//! Broken links in the local history that remain undoable after sharing starts.
use super::{Entry, UndoStack};
use crate::cell_shift_patch::ConditionalPastePatch;
use crate::model::Workbook;
use crate::tx::{TxDelta, TxPatch};
use std::sync::Arc;

/// A local step that became a room transaction. The host has to know it before it can replay it.
#[derive(Clone, Debug)]
pub struct CarriedRoomStep {
    pub transaction: u64,
    pub patch: Arc<TxPatch>,
    /// The step is already undone and waits for a redo.
    pub undone: bool,
}

impl UndoStack {
    /// Start the history of a room hosted from this workbook. Sharing drops the local steps,
    /// because replaying them would change the workbook without telling the members. Links
    /// broken right before sharing stay: each becomes a room transaction with an id from
    /// `new_id`. Steps below any other edit are dropped, since they cannot be undone first.
    pub fn begin_host_history_with_links(
        &mut self,
        site: u32,
        wb: &Workbook,
        mut new_id: impl FnMut() -> Option<u64>,
    ) -> Vec<CarriedRoomStep> {
        let mut carried = Vec::new();
        let done = Self::broken_link_steps(&self.done, wb, false, &mut new_id);
        let undone = Self::broken_link_steps(&self.undone, wb, true, &mut new_id);
        self.begin_host_history(site);
        // Pushing a step clears the redo stack.
        let mut redo_stack = std::mem::take(&mut self.undone);
        for (steps, is_undone) in [(done, false), (undone, true)] {
            // Collected from the top of the stack down.
            for (transaction, patch) in steps.into_iter().rev() {
                self.push_room_tx_patch(transaction, patch.clone(), wb);
                if is_undone {
                    redo_stack.extend(self.done.pop());
                }
                carried.push(CarriedRoomStep { transaction, patch, undone: is_undone });
            }
        }
        self.undone = redo_stack;
        carried
    }

    fn broken_link_steps(
        stack: &[Entry],
        wb: &Workbook,
        redo: bool,
        new_id: &mut impl FnMut() -> Option<u64>,
    ) -> Vec<(u64, Arc<TxPatch>)> {
        let mut steps = Vec::new();
        let mut live: Option<Workbook> = None;
        for entry in stack.iter().rev() {
            let Entry::Tx(_, tx) = entry else { break };
            let TxDelta::BreakLink(edit) = &tx.delta else { break };
            let now = live.unwrap_or_else(|| wb.clone());
            if !edit.matches_and_guards(&now, redo, &mut |_, _, _, _| true) {
                break;
            }
            let mut next = now.clone();
            edit.apply(&mut next, redo);
            let (before, after) = if redo { (&now, &next) } else { (&next, &now) };
            let Some(patch) = ConditionalPastePatch::between_broken_link(
                before,
                after,
                tx.focus.0,
                edit.link_idx,
            ) else {
                break;
            };
            let Some(id) = new_id() else { break };
            steps.push((id, Arc::new(TxPatch::ConditionalPaste(Box::new(patch)))));
            live = Some(next);
        }
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Value};
    use crate::xlinks::ExternalBook;

    #[test]
    fn v217_links_broken_before_sharing_become_room_steps_in_order() {
        let mut wb = Workbook::new_blank();
        for (i, target) in ["A.xlsx", "B.xlsx"].into_iter().enumerate() {
            let mut link = ExternalBook {
                index: i + 1,
                target: target.into(),
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            };
            link.cache.insert((0, 0, 0), Value::Number(5.0));
            wb.links.push(link);
            wb.names.push((format!("Rate{i}"), None, format!("=[{}]Sheet1!$A$1", i + 1)));
            let text = format!("=[{}]Sheet1!A1", i + 1);
            wb.sheet_mut(0).set(0, i as u32, Cell { value: Value::Empty, formula: Some(text.into()) });
        }
        crate::formula::recalc_all_force(&mut wb);
        let texts = |wb: &Workbook| {
            let cells: Vec<_> =
                (0..2).map(|c| wb.sheet(0).formula_of(0, c).map(str::to_owned)).collect();
            (wb.links.clone(), wb.names.clone(), cells)
        };
        for undone in 0..=2 {
            let mut wb = wb.clone();
            let mut undo = UndoStack::new();
            let mut states = vec![texts(&wb)];
            for _ in 0..2 {
                let commit = crate::tx::WorkbookTx::execute(
                    &mut wb,
                    crate::tx::TxIntent::BreakLink { link_idx: 0 },
                    (0, 0, 0),
                )
                .expect("link");
                undo.push_tx(commit);
                states.push(texts(&wb));
            }
            for _ in 0..undone {
                assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
            }
            let mut at = 2 - undone;
            assert_eq!(texts(&wb), states[at]);
            let mut next = 0;
            let carried = undo.begin_host_history_with_links(7, &wb, || {
                next += 1;
                Some(next)
            });
            assert_eq!(undo.depth(), (2 - undone, undone));
            assert_eq!(carried.iter().filter(|s| s.undone).count(), undone);
            // Replay the whole history the way the room does.
            let forward: Vec<_> = carried.iter().filter(|s| !s.undone).rev().collect();
            for step in &forward {
                assert_eq!(undo.next_room_tx_patch(false).unwrap().0, forward[0].transaction);
                assert!(room_patch(step).apply(&mut wb, false), "undone={undone} at={at}");
                at -= 1;
                assert_eq!(texts(&wb), states[at]);
            }
            for step in forward.iter().rev() {
                assert!(room_patch(step).apply(&mut wb, true), "undone={undone} at={at}");
                at += 1;
                assert_eq!(texts(&wb), states[at]);
            }
            for step in carried.iter().filter(|s| s.undone).rev() {
                assert!(room_patch(step).apply(&mut wb, true), "undone={undone} at={at}");
                at += 1;
                assert_eq!(texts(&wb), states[at]);
            }
            assert_eq!(at, 2);
        }
    }

    fn room_patch(step: &CarriedRoomStep) -> &ConditionalPastePatch {
        match &*step.patch {
            TxPatch::ConditionalPaste(patch) => patch,
            other => panic!("unexpected {}", other.label()),
        }
    }
}
