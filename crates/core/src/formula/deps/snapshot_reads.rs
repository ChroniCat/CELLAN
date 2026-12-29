//! Read barrier for private workbook copies on the comparison and script workers.
//! These copies own their caches. They never publish derived cells as user edits.

use super::{CellKey, Deps, OpenRecalc};
use crate::Workbook;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub struct SnapshotReads {
    changed: Vec<CellKey>,
    full: bool,
    deps: Option<Box<Deps>>,
}

impl SnapshotReads {
    /// Bound the edit log. A larger batch requires a complete calculation.
    pub const MAX_EDIT_KEYS: usize = 16_384;

    /// Apply the producer's cache declaration without refreshing any linked files.
    /// Only the private copy may see temporary binary workbook inputs.
    pub fn comparison(
        mut wb: Workbook,
        diag: crate::xlsx::LoadDiag,
        allow_cached_open: bool,
    ) -> anyhow::Result<Workbook> {
        // This specific BIFF warning protects original-container saves. As on
        // normal open, it permits a read-only view with verified offline inputs.
        let binary = crate::xlsx::is_preserved_biff_reference_warning(&wb, &diag);
        anyhow::ensure!(binary || !diag.has_fatal(), "{}", diag.summary());
        if wb.calc_manual || !wb.sheets.iter().any(|sheet| sheet.has_formulas()) {
            return Ok(wb);
        }
        let completed = !wb.calc_pending
            && diag.open_formula_cache.declared_current
            && (binary || (!wb.load_incomplete && allow_cached_open));
        let cache = diag.open_formula_cache;
        if binary {
            anyhow::ensure!(
                !cache.uses_biff_addin_operand
                    && (!cache.uses_biff_external_operand || !cache.offline_biff_inputs.is_empty()),
                "比较文件缺少公式输入，无法更新结果"
            );
        }
        let mut reads = Self::default();
        if completed {
            let (deps, plan) = Deps::plan_loaded_formula_cache(&wb, cache.dirty_formulas);
            match plan {
                OpenRecalc::Reuse => return Ok(wb),
                OpenRecalc::Dirty(seeds) => {
                    reads.changed = seeds;
                    reads.deps = Some(Box::new(deps));
                }
                OpenRecalc::Full => reads.invalidate(),
            }
        } else {
            reads.invalidate();
        }
        let original_links = if binary {
            (!cache.offline_biff_inputs.is_empty())
                .then(|| std::mem::replace(&mut wb.links, cache.offline_biff_inputs))
        } else {
            None
        };
        anyhow::ensure!(
            reads.prepare(&mut wb, &false.into()),
            "比较文件尚未完成公式计算"
        );
        if let Some(links) = original_links {
            wb.links = links;
        }
        Ok(wb)
    }

    pub fn record(&mut self, key: CellKey) {
        if !self.full {
            if self.changed.len() < Self::MAX_EDIT_KEYS {
                self.changed.push(key);
            } else {
                self.invalidate();
            }
        }
    }

    pub fn invalidate(&mut self) {
        self.full = true;
        self.changed.clear();
        self.deps = None;
    }

    /// Run after a batch of writes, at the first value consumer only. The caller
    /// retains the manual cache or discards the whole snapshot on cancellation.
    pub fn prepare(&mut self, wb: &mut Workbook, cancel: &AtomicBool) -> bool {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        if wb.calc_manual || (!self.full && !wb.calc_pending && self.changed.is_empty()) {
            return true;
        }
        let can_replay = !self.full
            && !wb.calc_pending
            && !wb.calc_iterate
            && !wb.precision_as_displayed
            && !wb.sheets.iter().any(|s| {
                !s.spill_shapes.is_empty() || !s.spilled.is_empty() || !s.arrays.is_empty()
            });
        let ready = if can_replay && wb.sheets.iter().any(|s| s.has_formulas()) {
            self.changed.sort_unstable();
            self.changed.dedup();
            let graph = if let Some(graph) = &mut self.deps {
                graph.catch_up(wb, self.changed.iter().copied());
                graph
            } else {
                let Some(graph) = Deps::build_cancellable(wb, cancel) else {
                    return false;
                };
                self.deps.insert(Box::new(graph))
            };
            crate::formula::recalc_dirty_cancelable(wb, graph, &self.changed, cancel)
        } else {
            self.deps = None;
            can_replay || crate::formula::recalc_all_force_impl(wb, Some(cancel), None)
        };
        // The worker is shared. Do not attribute cycles from a temporary copy to a later document.
        let _ = crate::formula::take_cycle_cells();
        if !ready || cancel.load(Ordering::Relaxed) {
            return false;
        }
        self.changed.clear();
        self.full = false;
        true
    }
}

impl Deps {
    /// Reindex only changed dependencies on a uniquely owned worker graph.
    pub fn catch_up(&mut self, wb: &Workbook, edits: impl IntoIterator<Item = CellKey>) {
        let mut keys: Vec<_> = edits
            .into_iter()
            .filter(|&key| self.cell_needs_update(wb, key))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        self.update_cells_batch(wb, &keys);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Value};

    #[test]
    fn staged_reads_follow_replaced_formulas_and_bound_the_replay_log() {
        let mut wb = Workbook::new_blank();
        let mut reads = SnapshotReads::default();
        let cancel = AtomicBool::new(false);
        let val = |x| Cell {
            value: Value::Number(x),
            formula: None,
        };
        let table = &mut wb.sheets[0];
        table.set(0, 0, val(3.));
        table.set(
            0,
            1,
            Cell {
                formula: Some("=A1*2".into()),
                ..val(0.)
            },
        );
        table.set(0, 2, val(4.));
        // A cached unrelated sentinel distinguishes a partial replay from a full one.
        table.set(
            0,
            3,
            Cell {
                formula: Some("=6+1".into()),
                ..val(11.)
            },
        );
        reads.record((0, 0, 0));
        assert!(reads.prepare(&mut wb, &cancel));
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(6.));
        wb.sheets[0].set(
            0,
            1,
            Cell {
                formula: Some("=C1*2".into()),
                ..val(0.)
            },
        );
        reads.record((0, 0, 1));
        assert!(reads.prepare(&mut wb, &cancel));
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(8.));
        wb.sheets[0].set(0, 2, val(5.));
        for _ in 0..SnapshotReads::MAX_EDIT_KEYS {
            reads.record((0, 0, 2));
        }
        assert!(!reads.full);
        assert!(reads.prepare(&mut wb, &cancel));
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(10.));
        assert_eq!(wb.sheet(0).value(0, 3), Value::Number(11.));
        for _ in 0..=SnapshotReads::MAX_EDIT_KEYS {
            reads.record((0, 0, 2));
        }
        assert!(reads.full && reads.changed.is_empty() && reads.deps.is_none());
        cancel.store(true, Ordering::Relaxed);
        assert!(!reads.prepare(&mut wb, &cancel));
        assert!(reads.full);
        cancel.store(false, Ordering::Relaxed);
        assert!(reads.prepare(&mut wb, &cancel));
        assert_eq!(wb.sheet(0).value(0, 3), Value::Number(7.));
        assert!(!reads.full && reads.changed.is_empty());
    }
}
