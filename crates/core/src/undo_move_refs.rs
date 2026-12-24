//! Individual workbook references changed by a cut, kept with the cell action.
use crate::{charts::ChartFormula, dv::DataValidation, model::{Sheet, Workbook}};

impl Workbook {
    /// Apply the dependents already checked and captured by a cut or drag transaction.
    /// Keep each formula's cached result and declaration while invalidating old spill tails.
    pub fn apply_move_formula_rewrites(&mut self, rewrites: &[(usize, u32, u32, String)]) {
        for &(sheet, row, col, ref formula) in rewrites {
            let sh = self.sheet_mut(sheet);
            let state = sh.input_state(row, col);
            let Some(input) = state.input.filter(|cell| cell.formula.is_some()) else {
                continue;
            };
            let mut cell = input.into_owned();
            cell.formula = Some(formula.as_str().into());
            sh.set_with_dynamic_declaration(row, col, cell, state.declared_dynamic);
        }
    }

    /// Replace a sheet's conditional formatting state during an active cut/paste move
    /// transaction and bump its dirty/style-display revisions.
    pub fn apply_move_cf_update(&mut self, sheet: usize, cf: crate::cf::CfSheet) {
        if let Some(sh) = self.sheets.get_mut(sheet) {
            sh.cf = cf;
            sh.cf_dirty = true;
            sh.bump_display_style_revision();
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct PastedValidation {
    sheet_id: u64,
    before: Vec<DataValidation>,
    after: Vec<DataValidation>,
}

impl PastedValidation {
    pub(super) fn new(sheet: &Sheet, before: Vec<DataValidation>) -> Self {
        Self { sheet_id: sheet.identity, before, after: sheet.dv.clone() }
    }

    pub(super) fn matches(&self, sheet: &Sheet, redo: bool) -> bool {
        self.sheet_id == sheet.identity
            && sheet.protection.as_ref().is_none_or(|p| !p.sheet)
            && &sheet.dv == if redo { &self.before } else { &self.after }
    }

    pub(super) fn apply(&self, sheet: &mut Sheet, redo: bool) {
        sheet.dv.clone_from(if redo { &self.after } else { &self.before });
        sheet.dv_dirty = true;
    }

    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + super::estimate_dv_slice_bytes(&self.before)
            + super::estimate_dv_slice_bytes(&self.after)
    }
}

#[derive(Clone, Debug, Default)]
pub struct MoveReferences {
    names: Vec<(String, Option<usize>, String, String)>,
    cut_rich: Vec<(u64,crate::tx::CellRichDelta)>,
    table: Option<(u64, crate::table::Table, crate::table::Table, bool)>,
    table_calc_cols: Vec<(u64, String, String, String, String)>,
    pasted_cf: Vec<(u64, crate::cf::CfSheet, crate::cf::CfSheet)>,
    pasted_dv: Vec<PastedValidation>,
    charts: Vec<(u64, u64, ChartFormula, String, String)>,
}

impl MoveReferences {
    pub fn plan(wb: &Workbook, rewrite: impl Fn(&str, &str) -> String) -> Self {
        let mut edits = Self::default();
        for (name, scope, text) in &wb.names {
            let own = scope
                .and_then(|i| wb.sheets.get(i))
                .map_or("", |s| s.name.as_str());
            let new = rewrite(text, own);
            if new != *text {
                edits.names.push((name.clone(), *scope, text.clone(), new));
            }
        }
        for sh in &wb.sheets {
            for chart in sh.charts.iter() {
                for field in ChartFormula::fields(chart) {
                    let Some(text) = field.get(chart).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let new = rewrite(text, &sh.name);
                    if new != text {
                        edits.charts.push((
                            sh.identity,
                            chart.uid.raw(),
                            field,
                            text.to_owned(),
                            new,
                        ));
                    }
                }
            }
            if !sh.cf.blocks.is_empty() {
                let mut next_cf = sh.cf.clone();
                let mut changed = false;
                for blk in &mut next_cf.blocks {
                    for rule in &mut blk.rules {
                        changed |= rule.kind.rewrite_formulas(|f| rewrite(f, &sh.name));
                    }
                }
                if changed {
                    edits.pasted_cf.push((sh.identity, sh.cf.clone(), next_cf));
                }
            }
            if !sh.dv.is_empty() && sh.protection.as_ref().is_none_or(|p| !p.sheet) {
                let mut next_dv = sh.dv.clone();
                let mut changed = false;
                for dv in &mut next_dv {
                    let inline_list = dv.kind == crate::dv::DvKind::List
                        && crate::dv::inline_list_literal(&dv.f1).is_some();
                    if !inline_list && !dv.f1.is_empty() {
                        let f1 = rewrite(&dv.f1, &sh.name);
                        if dv.f1 != f1 {
                            dv.f1 = f1;
                            changed = true;
                        }
                    }
                    if !dv.f2.is_empty() {
                        let f2 = rewrite(&dv.f2, &sh.name);
                        if dv.f2 != f2 {
                            dv.f2 = f2;
                            changed = true;
                        }
                    }
                }
                if changed {
                    edits.pasted_dv.push(PastedValidation {
                        sheet_id: sh.identity,
                        before: sh.dv.clone(),
                        after: next_dv,
                    });
                }
            }
            for table in &sh.tables {
                if table.calculated_columns.is_empty() {
                    continue;
                }
                for col in &table.columns {
                    let Some(formula) = table.calculated_columns.get(col) else {
                        continue;
                    };
                    let new = rewrite(formula, &sh.name);
                    if new != *formula {
                        edits.table_calc_cols.push((
                            sh.identity,
                            table.name.clone(),
                            col.clone(),
                            formula.clone(),
                            new,
                        ));
                    }
                }
            }
        }
        edits
    }

    pub fn original_cf(&self, sheet_id: u64) -> Option<&crate::cf::CfSheet> {
        self.pasted_cf
            .iter()
            .find(|(id, _, _)| *id == sheet_id)
            .map(|(_, before, _)| before)
    }

    pub fn original_dv(&self, sheet_id: u64) -> Option<&[DataValidation]> {
        self.pasted_dv
            .iter()
            .find(|e| e.sheet_id == sheet_id)
            .map(|e| e.before.as_slice())
    }

    /// Restore `sheet.dv` to the pre-replay snapshot recorded by [`Self::plan`], if any,
    /// so partial-cut source removal and anchor rebasing operate on unrewritten formulas.
    pub fn restore_original_dv(&self, sheet: &mut Sheet) {
        if let Some(orig) = self.original_dv(sheet.identity) {
            sheet.dv = orig.to_vec();
            sheet.dv_dirty = true;
        }
    }

    /// Rewrite surviving conditional-formatting formulas in `cf` for a range move.
    pub fn rewrite_cf_sheet(
        cf: &mut crate::cf::CfSheet,
        own_sheet: &str,
        change: &crate::xlinks::ExternalRefChange,
    ) -> bool {
        let crate::xlinks::ExternalRefChange::MoveRange {
            src_sheet,
            src_rect,
            dst_sheet,
            dr,
            dc,
            rows,
            dest_rows,
        } = change
        else {
            return false;
        };
        let mut changed = false;
        for blk in &mut cf.blocks {
            for rule in &mut blk.rules {
                changed |= rule.kind.rewrite_formulas(|f| {
                    crate::refs::relocate_mapped_rows(
                        f,
                        own_sheet,
                        src_sheet,
                        *src_rect,
                        dst_sheet,
                        *dr,
                        *dc,
                        rows.as_deref(),
                        dest_rows.as_deref(),
                        false,
                        true,
                    )
                });
            }
        }
        changed
    }

    /// Rewrite surviving conditional-formatting formulas on `sheet` for a range move.
    pub fn rewrite_sheet_cf(sheet: &mut Sheet, change: &crate::xlinks::ExternalRefChange) -> bool {
        let own = sheet.name.clone();
        let changed = Self::rewrite_cf_sheet(&mut sheet.cf, &own, change);
        if changed {
            sheet.cf_dirty = true;
            sheet.bump_display_style_revision();
        }
        changed
    }

    /// Rewrite surviving data-validation formulas on `sheet` for a range move
    /// (skipping inline `DvKind::List` literals).
    pub fn rewrite_sheet_dv(sheet: &mut Sheet, change: &crate::xlinks::ExternalRefChange) -> bool {
        let crate::xlinks::ExternalRefChange::MoveRange {
            src_sheet,
            src_rect,
            dst_sheet,
            dr,
            dc,
            rows,
            dest_rows,
        } = change
        else {
            return false;
        };
        let own = sheet.name.clone();
        let mut changed = false;
        for dv in &mut sheet.dv {
            let inline_list = dv.kind == crate::dv::DvKind::List
                && crate::dv::inline_list_literal(&dv.f1).is_some();
            if !inline_list && !dv.f1.is_empty() {
                let f1 = crate::refs::relocate_mapped_rows(
                    &dv.f1,
                    &own,
                    src_sheet,
                    *src_rect,
                    dst_sheet,
                    *dr,
                    *dc,
                    rows.as_deref(),
                    dest_rows.as_deref(),
                    false,
                    true,
                );
                if dv.f1 != f1 {
                    dv.f1 = f1;
                    changed = true;
                }
            }
            if !dv.f2.is_empty() {
                let f2 = crate::refs::relocate_mapped_rows(
                    &dv.f2,
                    &own,
                    src_sheet,
                    *src_rect,
                    dst_sheet,
                    *dr,
                    *dc,
                    rows.as_deref(),
                    dest_rows.as_deref(),
                    false,
                    true,
                );
                if dv.f2 != f2 {
                    dv.f2 = f2;
                    changed = true;
                }
            }
        }
        if changed {
            sheet.dv_dirty = true;
        }
        changed
    }

    pub fn record_pasted_cf(&mut self, sheet: &crate::Sheet, before: crate::cf::CfSheet) {
        if let Some(pos) = self
            .pasted_cf
            .iter()
            .position(|(id, _, _)| *id == sheet.identity)
        {
            if self.pasted_cf[pos].1 == sheet.cf {
                self.pasted_cf.remove(pos);
            } else {
                self.pasted_cf[pos].2 = sheet.cf.clone();
            }
        } else if before != sheet.cf {
            self.pasted_cf
                .push((sheet.identity, before, sheet.cf.clone()));
        }
    }

    /// Sheets whose rules changed in more than the formulas that follow moved cells.
    pub(super) fn sheets_with_pasted_cf(&self) -> impl Iterator<Item = u64> + '_ {
        let shape = |cf: &crate::cf::CfSheet| {
            let mut blocks = cf.blocks.clone();
            for rule in blocks.iter_mut().flat_map(|b| &mut b.rules) {
                rule.kind.rewrite_formulas(|_| "=0".into());
            }
            blocks
        };
        self.pasted_cf
            .iter()
            .filter(move |(_, before, after)| shape(before) != shape(after))
            .map(|(id, _, _)| *id)
    }

    /// Validation counterpart of [`Self::sheets_with_pasted_cf`].
    pub(super) fn sheets_with_pasted_dv(&self) -> impl Iterator<Item = u64> + '_ {
        let shape = |rules: &[DataValidation]| {
            let mut rules = rules.to_vec();
            for rule in &mut rules {
                let inline = rule.kind == crate::dv::DvKind::List
                    && crate::dv::inline_list_literal(&rule.f1).is_some();
                if !inline && !rule.f1.is_empty() {
                    rule.f1 = "=0".into();
                }
                if !rule.f2.is_empty() {
                    rule.f2 = "=0".into();
                }
            }
            rules
        };
        self.pasted_dv
            .iter()
            .filter(move |e| shape(&e.before) != shape(&e.after))
            .map(|e| e.sheet_id)
    }

    pub(super) fn changes_conditional_formats(&self) -> bool {
        !self.pasted_cf.is_empty()
    }

    pub fn record_pasted_dv(&mut self, sheet: &Sheet, before: Vec<DataValidation>) {
        if let Some(pos) = self
            .pasted_dv
            .iter()
            .position(|e| e.sheet_id == sheet.identity)
        {
            if self.pasted_dv[pos].before == sheet.dv {
                self.pasted_dv.remove(pos);
            } else {
                self.pasted_dv[pos].after = sheet.dv.clone();
            }
        } else if before != sheet.dv {
            self.pasted_dv.push(PastedValidation::new(sheet, before));
        }
    }

    pub(super) fn changes_pasted_validation(&self) -> bool {
        !self.pasted_dv.is_empty()
    }

    /// Install rich text after all cell writes, then retain the before/after states with the cut.
    pub fn install_cut_rich(&mut self, wb: &mut Workbook, edits: Vec<crate::tx::CellRichDelta>) {
        for mut edit in edits {
            let sh=wb.sheet_mut(edit.sheet);
            edit.after_cell=sh.get(edit.row,edit.col).map(|c|c.into_owned()).unwrap_or_default();
            Self::set_runs(sh,&edit,true);
            if edit.before_runs!=edit.after_runs || !edit.before_cell.same_input(&edit.after_cell) {
                self.cut_rich.push((sh.identity,edit));
            }
        }
    }

    fn set_runs(sh: &mut crate::Sheet, edit: &crate::tx::CellRichDelta, forward: bool) {
        let key=(edit.row,edit.col);
        let runs=if forward { &edit.after_runs } else { &edit.before_runs };
        if sh.rich.get(&key) == runs.as_ref() { return; }
        match runs {
            Some(runs) => {sh.rich.insert(key,runs.clone());}
            None => {sh.rich.remove(&key);}
        }
        sh.rich_dirty=true;
        sh.bump_display_style_revision();
    }

    pub fn record_table(&mut self, sheet: u64, before: crate::table::Table, after: crate::table::Table, resize_filter: bool) {
        self.table = Some((sheet, before, after, resize_filter));
    }

    pub fn names_changed(&self) -> bool {
        !self.names.is_empty()
    }
    pub fn name_edits(&self) -> &[(String, Option<usize>, String, String)] {
        &self.names
    }
    pub fn chart_edits(&self) -> &[(u64, u64, ChartFormula, String, String)] {
        &self.charts
    }
    pub fn is_empty(&self) -> bool {
        self.table.is_none()
            && self.table_calc_cols.is_empty()
            && self.names.is_empty()
            && self.charts.is_empty()
            && self.pasted_cf.is_empty()
            && self.pasted_dv.is_empty()
            && self.cut_rich.is_empty()
    }
    pub(super) fn bytes(&self) -> usize {
        let table_bytes = self.table.as_ref().map_or(0, |(_, before, after, _)| {
            std::mem::size_of::<(u64, crate::table::Table, crate::table::Table, bool)>()
                + super::estimate_table_bytes(before)
                + super::estimate_table_bytes(after)
        });
        let cf_bytes: usize = self
            .pasted_cf
            .iter()
            .map(|(_, before, after)| {
                std::mem::size_of::<(u64, crate::cf::CfSheet, crate::cf::CfSheet)>()
                    + super::estimate_cf_sheet_bytes(before)
                    + super::estimate_cf_sheet_bytes(after)
            })
            .sum();
        let mut arcs = super::ArcHeapCounter::default();
        let mut cut_rich_runs = 0usize;
        for (_, d) in &self.cut_rich {
            arcs.add_cell_pair(&d.before_cell, &d.after_cell);
            cut_rich_runs = cut_rich_runs
                .saturating_add(super::estimate_rich_runs_opt_bytes(&d.before_runs))
                .saturating_add(super::estimate_rich_runs_opt_bytes(&d.after_runs));
        }
        table_bytes
            + cf_bytes
            + cut_rich_runs
            + arcs.bytes()
            + self.pasted_dv.iter().map(PastedValidation::bytes).sum::<usize>()
            + self.cut_rich.capacity()*std::mem::size_of::<(u64,crate::tx::CellRichDelta)>()
            + self.names.capacity() * std::mem::size_of::<(String, Option<usize>, String, String)>()
            + self
                .names
                .iter()
                .map(|(n, _, a, b)| n.len() + a.len() + b.len())
                .sum::<usize>()
            + self.table_calc_cols.capacity()
                * std::mem::size_of::<(u64, String, String, String, String)>()
            + self
                .table_calc_cols
                .iter()
                .map(|(_, t, c, a, b)| t.len() + c.len() + a.len() + b.len())
                .sum::<usize>()
            + self.charts.capacity()
                * std::mem::size_of::<(u64, u64, ChartFormula, String, String)>()
            + self
                .charts
                .iter()
                .map(|(_, _, _, a, b)| a.len() + b.len())
                .sum::<usize>()
    }

    fn apply_charts(&mut self, wb: &mut Workbook, redo: bool) {
        self.charts.retain(|(sheet, chart, field, before, after)| {
            let Some(sh) = wb.sheets.iter_mut().find(|sh| sh.identity == *sheet) else {
                return false;
            };
            let Some(ch) = sh.charts.iter_mut().find(|ch| ch.uid.raw() == *chart) else {
                return false;
            };
            let (expected, new) = if redo {
                (before, after)
            } else {
                (after, before)
            };
            if field.get(ch) != Some(expected.as_str()) || field.set(ch, new).is_none() {
                return false;
            }
            sh.charts_dirty = true;
            true
        });
    }

    pub(super) fn matches(&self, wb: &Workbook, redo: bool) -> bool {
        self.table.as_ref().is_none_or(|(id,before,after,filter)| {
            let expected = if redo { before } else { after };
            wb.sheets.iter().find(|sh| sh.identity == *id).is_some_and(|sh|
                sh.tables.iter().any(|t| t == expected)
                    && (!*filter || sh.filter.as_ref().is_some_and(|f| f.range == expected.range)))
        }) && self.cut_rich.iter().all(|(id,d)| {
            let Some(sh)=wb.sheets.iter().find(|sh|sh.identity==*id) else { return false; };
            let cell=sh.get(d.row,d.col);
            let (value,runs)=if redo {(&d.before_cell,&d.before_runs)} else {(&d.after_cell,&d.after_runs)};
            cell.as_deref().map_or_else(||value.is_blank(),|c| c.same_input(value))
                && sh.rich.get(&(d.row,d.col))==runs.as_ref()
        }) &&
        self.pasted_cf.iter().all(|(id, before, after)| {
            wb.sheets
                .iter()
                .find(|s| s.identity == *id)
                .is_some_and(|s| &s.cf == if redo { before } else { after })
        }) && self.pasted_dv.iter().all(|edit| {
            wb.sheets.iter().any(|sh| edit.matches(sh, redo))
        }) && self.names.iter().all(|(key, scope, before, after)| {
            wb.names.iter().any(|(n, s, text)| {
                n == key && s == scope && text == if redo { before } else { after }
            })
        }) && self
            .table_calc_cols
            .iter()
            .all(|(id, table, col, before, after)| {
                wb.sheets
                    .iter()
                    .find(|sh| sh.identity == *id)
                    .and_then(|sh| sh.tables.iter().find(|t| t.name == *table))
                    .and_then(|t| t.calculated_columns.get(col))
                    .map(String::as_str)
                    == Some(if redo { before.as_str() } else { after.as_str() })
            })
            && self
            .charts
            .iter()
            .all(|(sheet, chart, field, before, after)| {
                wb.sheets
                    .iter()
                    .find(|sh| sh.identity == *sheet)
                    .and_then(|sh| sh.charts.iter().find(|ch| ch.uid.raw() == *chart))
                    .and_then(|ch| field.get(ch))
                    == Some(if redo {
                        before.as_str()
                    } else {
                        after.as_str()
                    })
            })
    }

    pub fn replay(&mut self, wb: &mut Workbook, redo: bool) -> bool {
        self.names.retain(|(key, scope, before, after)| {
            let Some((_, _, text)) = wb
                .names
                .iter_mut()
                .find(|(name, local, _)| name == key && local == scope)
            else {
                return false;
            };
            let (expected, new) = if redo {
                (before, after)
            } else {
                (after, before)
            };
            if text != expected {
                return false;
            }
            text.clone_from(new);
            wb.names_dirty = true;
            true
        });
        for (id, before, after) in &self.pasted_cf {
            if let Some(sh) = wb.sheets.iter_mut().find(|s| s.identity == *id) {
                sh.cf.clone_from(if redo { after } else { before });
                sh.cf_dirty = true;
                sh.bump_display_style_revision();
            }
        }
        for edit in &self.pasted_dv {
            if let Some(sh) = wb.sheets.iter_mut().find(|s| s.identity == edit.sheet_id) {
                edit.apply(sh, redo);
            }
        }
        for (id,d) in &self.cut_rich {
            if let Some(sh)=wb.sheets.iter_mut().find(|sh|sh.identity==*id) {
                Self::set_runs(sh,d,redo);
            }
        }
        for (id, table, col, before, after) in &self.table_calc_cols {
            if let Some(sh) = wb.sheets.iter_mut().find(|s| s.identity == *id)
                && let Some(t) = sh.tables.iter_mut().find(|t| t.name == *table)
                && let Some(slot) = t.calculated_columns.get_mut(col)
            {
                slot.clone_from(if redo { after } else { before });
                sh.tables_dirty = true;
            }
        }
        self.apply_charts(wb, redo);
        if let Some((id, before, after, filter)) = &self.table {
            let wanted = if redo { after } else { before };
            if let Some(si) = wb.sheets.iter().position(|s| s.identity == *id) {
                let needs_filter_rebuild = {
                    let sh = &mut wb.sheets[si];
                    if let Some(t) = sh.tables.iter_mut().find(|t| t.name == wanted.name) {
                        t.clone_from(wanted);
                        sh.tables_dirty = true;
                        if *filter && let Some(f) = &mut sh.filter { f.range = wanted.range; }
                        let rebuild = *filter || wanted.filter.is_some();
                        if rebuild {
                            sh.filter_dirty = true;
                        }
                        sh.bump_display_style_revision();
                        rebuild
                    } else {
                        false
                    }
                };
                if needs_filter_rebuild {
                    let hidden = wb.filtered_rows_for_sheet(si);
                    wb.sheets[si].hidden_rows = hidden;
                }
            }
        }
        self.names_changed() || self.table.is_some() || !self.table_calc_cols.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cf::{CfBlock, CfKind, CfRule};
    use crate::dv::{DataValidation, DvKind};
    use crate::table::Table;

    #[test]
    fn ocr_m4_move_references_rewrites_and_undoes_cf_dv_and_table_calc_cols() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Src".into();
        let mut ext = Sheet::new("Ext");
        ext.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 2, 0)],
            rules: vec![CfRule {
                kind: CfKind::Expr { formula: "=SUM(Src!$A$1:$A$3)>0".into(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        ext.dv.push(DataValidation {
            ranges: vec![(0, 1, 2, 1)],
            kind: DvKind::Custom,
            f1: "=Src!$A$1>0".into(),
            ..Default::default()
        });
        ext.dv.push(DataValidation {
            ranges: vec![(0, 2, 2, 2)],
            kind: DvKind::List,
            f1: "\"Src!$A$1,Other\"".into(),
            ..Default::default()
        });
        let mut calc = std::collections::BTreeMap::new();
        calc.insert("Total".into(), "SUM(Src!$A$1:$A$3)".into());
        ext.tables.push(Table {
            name: "ExtTbl".into(),
            display: "ExtTbl".into(),
            range: (5, 0, 7, 0),
            columns: vec!["Total".into()],
            column_ids: vec![1],
            header_row: true,
            calculated_columns: calc,
            ..Default::default()
        });
        wb.sheets.push(ext);

        let mut refs = MoveReferences::plan(&wb, |f, own| {
            crate::refs::relocate_moved_rect(f, own, "Src", (0, 0, 2, 0), "Src", 0, 3)
        });
        assert!(!refs.is_empty());
        assert!(refs.matches(&wb, true));
        assert!(refs.replay(&mut wb, true));
        assert_eq!(
            wb.sheets[1].cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=SUM(Src!$D$1:$D$3)>0".into(), dxf: 0 }
        );
        assert_eq!(wb.sheets[1].dv[0].f1, "=Src!$D$1>0");
        assert_eq!(wb.sheets[1].dv[1].f1, "\"Src!$A$1,Other\"");
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Total"], "SUM(Src!$D$1:$D$3)");

        // Merging record_pasted_cf on the same sheet preserves original `before` without duplicating entries.
        let mid_cf = wb.sheets[1].cf.clone();
        wb.sheets[1].cf.blocks[0].ranges = vec![(0, 0, 4, 0)];
        refs.record_pasted_cf(&wb.sheets[1], mid_cf);
        assert_eq!(refs.pasted_cf.len(), 1);
        assert!(refs.matches(&wb, false));
        refs.replay(&mut wb, false);
        assert_eq!(wb.sheets[1].cf.blocks[0].ranges, vec![(0, 0, 2, 0)]);
        assert_eq!(
            wb.sheets[1].cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=SUM(Src!$A$1:$A$3)>0".into(), dxf: 0 }
        );
        assert_eq!(wb.sheets[1].dv[0].f1, "=Src!$A$1>0");
        assert_eq!(wb.sheets[1].tables[0].calculated_columns["Total"], "SUM(Src!$A$1:$A$3)");
    }
}
