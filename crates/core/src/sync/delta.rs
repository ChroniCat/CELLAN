//! Delta join uses the guest's existing cells as its base. Never clear the
//! workbook as a full snapshot would. Only sheet cell data is prepared here.
use super::{Cell, CellOps, Peer, Sheet, Value};
use crate::model::{CellJournal, Workbook};
use crate::store::CellVersion;

type Key = (usize, u32, u32);

#[derive(Clone)]
struct StagedSheet {
    index: usize,
    identity: u64,
    version: CellVersion,
    formula_revision: u64,
    cleared: CellJournal,
    grid: Sheet,
    touched: bool,
}

fn plain(sh: &Sheet) -> bool {
    !sh.loading
        && sh.spilled.is_empty()
        && sh.declared_dynamic_formulas.is_empty()
        && sh.rich.is_empty()
}

/// A short-lived CoW fork. Never send file paths, undo state or a mutable
/// handle to the live document to the connection reader.
#[derive(Clone, Default)]
pub struct DeltaBase(Vec<StagedSheet>);

impl DeltaBase {
    pub fn capture(wb: &Workbook) -> Self {
        Self(
            wb.sheets
                .iter()
                .enumerate()
                .filter(|(_, sh)| plain(sh))
                .map(|(index, sh)| {
                    let mut grid = Sheet::new("");
                    grid.cells = sh.cells.clone();
                    grid.cleared = sh.cleared.clone();
                    grid.formula_revision = sh.formula_revision;
                    StagedSheet {
                        index,
                        identity: sh.identity,
                        version: sh.cell_version().clone(),
                        formula_revision: sh.formula_revision,
                        cleared: sh.cleared.clone(),
                        grid,
                        touched: false,
                    }
                })
                .collect(),
        )
    }
}

/// Carries the exact LWW winners, including deletions, in the same FIFO
/// event as the end of the snapshot. Never reuse a slot between connections.
#[derive(Clone)]
pub struct PreparedDelta {
    cells: CellOps,
    clock: u64,
    keys: Vec<Key>,
    sheets: DeltaBase,
}

impl std::fmt::Debug for PreparedDelta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedDelta")
            .field("count", &self.keys.len())
            .finish()
    }
}

impl PreparedDelta {
    /// Called off the UI thread after the last chunk. Replay each winning
    /// input exactly once, in the same order as the synchronous path.
    pub fn build(peer: Peer, mut base: DeltaBase) -> Self {
        let mut keys = Vec::with_capacity(peer.cells.len());
        let mut pages = base.0.iter_mut().peekable();
        for (&(si, r, c), op) in peer.cells.iter() {
            while pages.peek().is_some_and(|p| p.index < si) {
                pages.next();
            }
            let Some(page) = pages.peek_mut().filter(|p| p.index == si) else {
                keys.clear();
                break;
            };
            let cell = Cell {
                value: Value::from(&op.value),
                formula: op.formula.clone(),
            };
            page.grid.apply_collab_cell(r, c, cell);
            page.touched = true;
            keys.push((si, r, c));
        }
        // A locally supplied BIFF literal can introduce character-level
        // formatting. Only the normal setter can project it onto the live sheet.
        if keys.is_empty() || base.0.iter().any(|p| !plain(&p.grid)) {
            keys.clear();
            base.0.clear();
        }
        base.0.retain(|p| p.touched);
        Self {
            cells: peer.cells,
            clock: peer.clock,
            keys,
            sheets: base,
        }
    }

    /// Called after the authoritative overlay. Check every sheet before the
    /// first swap. Keep the overlay's layout, styles, and all other metadata.
    /// Return the discarded stores for background disposal.
    pub fn install(mut self, peer: &mut Peer, wb: &mut Workbook) -> (Vec<Key>, DeltaBase) {
        peer.clock = peer.clock.max(self.clock);
        if !peer.cells.is_empty() || peer.cells.baseline().is_some() {
            for op in self.cells.values() {
                peer.apply_shared(op.clone());
            }
            return (peer.apply_delta_to_workbook(wb), self.sheets);
        }
        peer.cells = self.cells;
        let valid = !self.keys.is_empty()
            && self.sheets.0.iter().all(|p| {
                wb.sheets.get(p.index).is_some_and(|sh| {
                    plain(sh)
                        && sh.identity == p.identity
                        && sh.cell_version() == &p.version
                        && sh.cleared == p.cleared
                        && sh.formula_revision == p.formula_revision
                })
            });
        if !valid {
            return (peer.apply_delta_to_workbook(wb), self.sheets);
        }
        for page in &mut self.sheets.0 {
            let sh = &mut wb.sheets[page.index];
            std::mem::swap(&mut sh.cells, &mut page.grid.cells);
            std::mem::swap(&mut sh.cleared, &mut page.grid.cleared);
            sh.formula_revision = page.grid.formula_revision;
            sh.edited = true;
        }
        (self.keys, self.sheets)
    }
}

impl Workbook {
    /// Commit an initial incremental snapshot, after the accompanying
    /// structural overlay. Legacy senders may already have populated the peer.
    pub fn install_collab_delta(
        &mut self,
        peer: &mut Peer,
        prepared: Option<Box<PreparedDelta>>,
    ) -> (Vec<Key>, DeltaBase) {
        match prepared {
            Some(delta) => delta.install(peer, self),
            None => (peer.apply_delta_to_workbook(self), DeltaBase::default()),
        }
    }
}

impl Peer {
    /// Same semantics as apply_list_to_workbook over all overlay keys, without
    /// looking each key up again in the peer's tree.
    fn apply_delta_to_workbook(&self, wb: &mut Workbook) -> Vec<Key> {
        self.cells
            .iter()
            .map(|(&(si, r, c), op)| {
                if let Some(sh) = wb.sheets.get_mut(si) {
                    sh.apply_collab_cell(
                        r,
                        c,
                        Cell {
                            value: Value::from(&op.value),
                            formula: op.formula.clone(),
                        },
                    );
                }
                (si, r, c)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::CellRef,
        sync::{Op, ValueWire},
    };

    fn edit(row: u32, ts: u64, value: ValueWire) -> Op {
        Op {
            sheet: 0,
            row,
            col: 0,
            value,
            formula: None,
            ts,
            site: 1,
        }
    }

    #[test]
    fn delta_page_swap_preserves_lww_deletions_and_overlay() {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Number(4.0),
                formula: None,
            },
        );
        let mut source = Peer::new(2);
        source.apply(edit(0, 1, ValueWire::Number(10.0)));
        source.apply(edit(1, 9, ValueWire::Empty));
        source.apply(edit(1, 8, ValueWire::Number(99.0)));
        let mut f = edit(2, 7, ValueWire::Number(20.0));
        f.formula = Some("=A1*2".into());
        source.apply(f);
        let pending = PreparedDelta::build(source, DeltaBase::capture(&wb));
        assert_eq!(pending.keys.len(), 3);
        assert_eq!(wb.sheet(0).value(1, 0), Value::Number(4.0));
        wb.sheet_mut(0).name = "new overlay".into();
        let mut dst = Peer::new(3);
        dst.clock = 45;
        let (keys, old) = pending.install(&mut dst, &mut wb);
        assert_eq!(keys, [(0, 0, 0), (0, 1, 0), (0, 2, 0)]);
        assert_eq!(old.0[0].grid.value(1, 0), Value::Number(4.0));
        assert_eq!(wb.sheet(0).name, "new overlay");
        assert!(wb.sheet(0).cleared.contains(&CellRef::new(1, 0)));
        assert_eq!(wb.sheet(0).value(1, 0), Value::Empty);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(wb.sheet(0).formula_of(2, 0), Some("=A1*2"));
        assert_eq!((dst.site, dst.clock), (3, 45));
    }

    #[test]
    fn delta_new_rich_projection_uses_normal_setter() {
        let mut wb = Workbook::new_blank();
        let mut source = Peer::new(1);
        let runs = vec![crate::richtext::RichRun::plain("rich")];
        let text = crate::model::CellText::with_biff_text(
            "rich".into(),
            std::sync::Arc::new(crate::biff_text::BiffText {
                runs: Vec::new(),
                phonetics: None,
                projection: runs.clone(),
            }),
        );
        source.apply(edit(3, 1, ValueWire::Text(text)));
        let prepared = PreparedDelta::build(source, DeltaBase::capture(&wb));
        assert!(prepared.sheets.0.is_empty());
        let (keys, _) = wb.install_collab_delta(&mut Peer::new(2), Some(Box::new(prepared)));
        assert_eq!(keys, [(0, 3, 0)]);
        assert_eq!(wb.sheet(0).rich.get(&(3, 0)), Some(&runs));
        assert!(wb.sheet(0).rich_dirty);
    }

    #[test]
    fn delta_stale_base_and_spill_overlay_preserve_local_state() {
        for spill in [false, true] {
            let mut wb = Workbook::new_blank();
            wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::Number(5.0),
                    formula: None,
                },
            );
            let mut source = Peer::new(1);
            source.apply(edit(0, 1, ValueWire::Empty));
            source.apply(edit(4, 5, ValueWire::Number(9.0)));
            let pending = PreparedDelta::build(source, DeltaBase::capture(&wb));
            if spill {
                wb.sheet_mut(0).spilled.insert(CellRef::new(0, 0));
            } else {
                wb.sheet_mut(0).set(
                    3,
                    0,
                    Cell {
                        value: Value::Number(42.0),
                        formula: None,
                    },
                );
            }
            pending.install(&mut Peer::new(2), &mut wb);
            assert_eq!(wb.sheet(0).value(4, 0), Value::Number(9.0));
            if spill {
                assert_eq!(wb.sheet(0).value(0, 0), Value::Number(5.0));
            } else {
                assert_eq!(wb.sheet(0).value(3, 0), Value::Number(42.0));
            }
        }
    }
}
