use crate::SheetApp;
use sheetcore::{Cell, Workbook};

/// Guard both BIFF character resources and standalone OOXML runs. A paste
/// can change only these runs, even when the cell text and style ID match.
#[derive(Clone, Default)]
pub(crate) struct PasteRunHistory {
    cells: Vec<sheetcore::tx::CellRichDelta>,
    native: Vec<sheetcore::undo::VmChange>,
    original_runs: std::collections::HashMap<
        usize,
        sheetcore::model::CellMetadata<(u32, u32), Vec<sheetcore::richtext::RichRun>>,
    >,
}

impl PasteRunHistory {
    pub(crate) fn has_runs(&self) -> bool {
        !self.cells.is_empty()
    }

    pub(crate) fn capture<'a>(
        wb: &Workbook,
        cells: impl Iterator<Item = &'a sheetcore::undo::CellDelta>,
    ) -> Self {
        Self::at(wb, cells.map(|d| (d.sheet, d.row, d.col)))
    }

    pub(crate) fn at(wb: &Workbook, cells: impl Iterator<Item = (usize, u32, u32)>) -> Self {
        let mut history = Self::default();
        for (si, row, col) in cells {
            let sheet = wb.sheet(si);
            if let Some(vm) = sheetcore::undo::NoteUndoEdit::vm_before(sheet, si, row, col) {
                history.native.push(vm);
            }
            if !sheet.rich.is_empty() {
                history
                    .original_runs
                    .entry(si)
                    .or_insert_with(|| sheet.rich.clone());
            }
            if sheet.rich.contains_key(&(row, col)) || sheet.has_source_character_data(row, col) {
                history.cells.push(Self::snapshot(wb, si, row, col));
            }
        }
        history
    }

    fn snapshot(wb: &Workbook, si: usize, row: u32, col: u32) -> sheetcore::tx::CellRichDelta {
        let sheet = wb.sheet(si);
        sheetcore::tx::CellRichDelta {
            sheet: si,
            row,
            col,
            before_cell: sheet
                .get(row, col)
                .map(|c| c.into_owned())
                .unwrap_or_default(),
            after_cell: Cell::default(),
            before_runs: sheet.rich.get(&(row, col)).cloned(),
            after_runs: None,
        }
    }

    /// Add destinations that acquired a source literal. Their previous inputs
    /// are already in the transaction; the temporary COW map supplies their
    /// exact previous runs even if they used ordinary SpreadsheetML formatting.
    pub(crate) fn complete<'a>(
        &mut self,
        wb: &Workbook,
        cells: impl Iterator<Item = (usize, u32, u32, Option<&'a Cell>)>,
    ) {
        let mut known = None;
        for (si, row, col, before) in cells {
            if !wb.sheet(si).rich.contains_key(&(row, col)) && !wb.sheet(si).has_source_character_data(row, col) {
                continue;
            }
            let known = known.get_or_insert_with(|| {
                self.cells
                    .iter()
                    .map(|d| (d.sheet, d.row, d.col))
                    .collect::<std::collections::HashSet<_>>()
            });
            if known.insert((si, row, col)) {
                self.cells.push(sheetcore::tx::CellRichDelta {
                    sheet: si,
                    row,
                    col,
                    before_cell: before.cloned().unwrap_or_default(),
                    after_cell: Cell::default(),
                    before_runs: self
                        .original_runs
                        .get(&si)
                        .and_then(|runs| runs.get(&(row, col)))
                        .cloned(),
                    after_runs: None,
                });
            }
        }
        self.original_runs.clear();
    }

    pub(crate) fn complete_deltas<'a>(
        &mut self,
        wb: &Workbook,
        cells: impl Iterator<Item = &'a sheetcore::undo::CellDelta>,
    ) {
        self.complete(wb, cells.map(|d| (d.sheet, d.row, d.col, Some(&d.before))));
    }

    fn changes(&self, wb: &Workbook) -> Vec<sheetcore::tx::CellRichDelta> {
        self.cells
            .iter()
            .filter_map(|before| {
                let sheet = wb.sheet(before.sheet);
                let after = sheet.get(before.row, before.col);
                let after_runs = sheet.rich.get(&(before.row, before.col));
                if after_runs == before.before_runs.as_ref()
                    && after
                        .as_deref()
                        .is_some_and(|cell| cell.same_input(&before.before_cell))
                {
                    return None;
                }
                Some(sheetcore::tx::CellRichDelta {
                    after_cell: after.map(|v| v.into_owned()).unwrap_or_default(),
                    after_runs: after_runs.cloned(),
                    ..before.clone()
                })
            })
            .collect()
    }

    // capture() sees Some -> * bindings only. Include None -> Some here so
    // even two identical error placeholders can produce a single sparse edit.
    pub(super) fn include_new_native(&mut self, placement: &sheetcore::transfer::NativePlacement) {
        self.native.extend(placement.new_bindings());
    }

    pub(super) fn finish_native(&mut self, wb: &Workbook) -> Vec<sheetcore::undo::VmChange> {
        sheetcore::undo::NoteUndoEdit::finish_vm_in(std::mem::take(&mut self.native), wb)
    }

    pub(crate) fn attach(
        &self,
        wb: &mut Workbook,
        refs: &mut sheetcore::undo::MoveReferences,
        mut cut: Vec<sheetcore::tx::CellRichDelta>,
    ) {
        let mut changes = self.changes(wb);
        if !cut.is_empty() && !changes.is_empty() {
            let covered: std::collections::HashSet<_> =
                cut.iter().map(|d| (d.sheet, d.row, d.col)).collect();
            changes.retain(|d| !covered.contains(&(d.sheet, d.row, d.col)));
        }
        cut.extend(changes);
        refs.install_cut_rich(wb, cut);
    }

    pub(super) fn restores_outside(&self, sheet: &sheetcore::Sheet, plan: Option<&sheetcore::transfer::CellTransferPlan>) -> bool {
        self.cells.iter().any(|edit| {
            let overwritten = plan.is_some_and(|plan| {
                plan.dst_rows.contains(edit.row) && edit.col >= plan.dst_col
                    && edit.col - plan.dst_col < plan.dest_width()
            });
            !overwritten && sheet.rich.get(&(edit.row, edit.col)) != edit.before_runs.as_ref()
        })
    }

    pub(crate) fn restore(&self, wb: &mut Workbook) {
        for edit in &self.cells {
            let sheet = wb.sheet_mut(edit.sheet);
            let key = (edit.row, edit.col);
            if sheet.rich.get(&key) != edit.before_runs.as_ref() {
                if let Some(runs) = &edit.before_runs {
                    sheet.rich.insert(key, runs.clone());
                } else {
                    sheet.rich.remove(&key);
                }
                sheet.rich_dirty = true;
                sheet.bump_display_style_revision();
            }
        }
    }

    pub(crate) fn record(
        self,
        app: &mut SheetApp,
        label: &str,
        deltas: Vec<sheetcore::undo::CellDelta>,
    ) {
        self.record_with_merges(app, label, deltas, None);
    }

    pub(super) fn record_with_merges(
        mut self,
        app: &mut SheetApp,
        label: &str,
        deltas: Vec<sheetcore::undo::CellDelta>,
        merges: Option<sheetcore::undo::MergeEdit>,
    ) {
        self.complete_deltas(&app.wb, deltas.iter());
        let changes = self.changes(&app.wb);
        let vm = self.finish_native(&app.wb);
        if changes.is_empty() && vm.is_empty() {
            app.record_deltas_and_merges(label, deltas, merges);
        } else if merges.is_none() && vm.is_empty() {
            app.record_rich_edit(label, deltas, changes);
        } else {
            let mut refs = sheetcore::undo::MoveReferences::default();
            refs.install_cut_rich(&mut app.wb, changes);
            app.commit_move_references_tx(
                sheetcore::undo::Action {
                    label: label.into(),
                    deltas,
                    merges,
                    focus: (app.sheet_idx, app.sel.0, app.sel.1),
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    pictures: None,
                    shapes: None,
                    refresh_sizes: None,
                },
                (!vm.is_empty()).then_some(sheetcore::undo::NoteUndoEdit { vm, ..Default::default() }),
                refs,
                true,
                sheetcore::tx::RecalcScope::None,
                true,
            );
        }
    }
}
