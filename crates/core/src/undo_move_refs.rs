//! Individual workbook references changed by a cut, kept with the cell action.
use crate::{charts::ChartFormula, dv::DataValidation, model::{Sheet, Workbook}, pivot_sync::MovedSheetRules};

impl Sheet {
    pub(crate) fn apply_moved_formula(&mut self, row: u32, col: u32, formula: &str) {
        let state = self.input_state(row, col);
        let Some(input) = state.input.filter(|cell| cell.formula.is_some()) else {
            return;
        };
        let mut cell = input.into_owned();
        cell.formula = Some(formula.into());
        self.set_with_dynamic_declaration(row, col, cell, state.declared_dynamic);
    }
}

impl Workbook {
    /// A delta records a change in effective style. Do not silently pin an
    /// identical inherited format after clearing the destination for pasting.
    pub fn apply_paste_style(
        &mut self, sheet: usize, row: u32, col: u32, style: u16, refs: &MoveReferences,
    ) {
        if style != 0
            && !refs.inherited_before.is_empty()
            && refs.inherited_before.iter().any(|(si, cells)| {
                *si == sheet && cells.contains(&crate::CellRef::new(row, col))
            })
            && self.sheet(sheet).style_of(row, col) == style
        {
            return;
        }
        self.sheet_mut(sheet).set_style(row, col, style);
    }

    /// Compute cell-formula observers in sheet order. A move considers every formula on
    /// the source sheet, but on other sheets only formulas mentioning that source.
    /// The caller chooses the coordinate frame (before clear or after installing the band).
    pub(crate) fn moved_observers(
        sheets: &[Sheet],
        source: usize,
        mut rewrite: impl FnMut(usize, crate::CellRef, &str, &str) -> Option<String>,
    ) -> Vec<(usize, u32, u32, String)> {
        let source_name = &sheets[source].name;
        let mut changes = Vec::new();
        for (index, sh) in sheets.iter().enumerate() {
            if !sh.has_formulas() {
                continue;
            }
            let mut visit = |(key, view): (crate::CellRef, crate::store::CellView<'_>)| {
                let Some(fr) = view.formula_ref() else {
                    return;
                };
                let text = fr.as_cow();
                if let Some(new) = rewrite(index, key, &text, &sh.name)
                    && new != text.as_ref()
                {
                    changes.push((index, key.row, key.col, new));
                }
            };
            if index == source {
                sh.formula_cells().for_each(&mut visit);
            } else {
                sh.foreign_formula_cells(source_name).for_each(&mut visit);
            }
        }
        changes
    }

    /// Apply the dependents already checked and captured by a cut or drag transaction.
    /// Keep each formula's cached result and declaration while invalidating old spill tails.
    pub fn apply_move_formula_rewrites(&mut self, rewrites: &[(usize, u32, u32, String)]) {
        for &(sheet, row, col, ref formula) in rewrites {
            self.sheet_mut(sheet).apply_moved_formula(row, col, formula);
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

    /// Move `(old cell, new cell, value)` error flags during an active move transaction.
    /// `settled` cells already hold their final flag and are not cleared.
    pub fn apply_move_error_flags(
        &mut self,
        sheet: usize,
        moved: &[((u32, u32), Option<(u32, u32)>, bool)],
        settled: impl Fn((u32, u32)) -> bool,
    ) {
        let Some(sh) = self.sheets.get_mut(sheet) else { return };
        for (old, _, _) in moved.iter().filter(|m| !settled(m.0)) {
            sh.ignored_errors.remove_if_present(old);
        }
        for &(_, new, on) in moved {
            let Some(at) = new else { continue };
            if on {
                sh.ignored_errors.insert(at);
            } else {
                sh.ignored_errors.remove_if_present(&at);
            }
        }
        sh.ignored_errors_dirty = true;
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
        self.matches_rules(sheet, redo) && sheet.protection.as_ref().is_none_or(|p| !p.sheet)
    }

    fn matches_rules(&self, sheet: &Sheet, redo: bool) -> bool {
        self.sheet_id == sheet.identity
            && &sheet.dv == if redo { &self.before } else { &self.after }
    }

    /// Whether more changed than the formulas that follow moved cells.
    fn changes_shape(&self) -> bool {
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
        shape(&self.before) != shape(&self.after)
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

pub type Area = (u32, u32, u32, u32);

/// Whether a filtered row list leaves gaps, so a rectangle no longer moves as one block.
pub fn has_row_gaps(rows: Option<&[u32]>) -> bool {
    rows.is_some_and(|rows| rows.windows(2).any(|w| w[1] != w[0] + 1))
}

/// Move the references of one formula text shared by every cell of `areas` (each paired with
/// the cell the text is written for). The text is only replaced when it still means the moved
/// target for all of those cells. A relative reference that leaves the moved block for some of
/// them has no single correct text, so `None` keeps the original.
///
/// The cells whose reference falls inside the moved block form a rectangle, so agreement at the
/// four corners of an area covers its interior. Row gaps break that, hence `split_rows`.
fn relocate_shared_formula(
    text: &str,
    areas: &[((u32, u32), Area)],
    split_rows: bool,
    rewrite: &dyn Fn(&str) -> String,
) -> Option<String> {
    let moved = rewrite(text);
    if moved == text {
        return None;
    }
    let shift = |f: &str, dr: i64, dc: i64| crate::refs::translate(f, dr, dc, "");
    let mut offsets = std::collections::BTreeSet::new();
    for &((ar, ac), (r1, c1, r2, c2)) in areas {
        for r in [r1, r2] {
            for c in [c1, c2] {
                offsets.insert((i64::from(r) - i64::from(ar), i64::from(c) - i64::from(ac)));
            }
        }
    }
    offsets.remove(&(0, 0));
    if split_rows && offsets.iter().any(|&(dr, _)| dr != 0) && shift(text, 1, 0) != text {
        return None;
    }
    offsets
        .iter()
        .all(|&(dr, dc)| shift(&moved, dr, dc) == rewrite(&shift(text, dr, dc)))
        .then_some(moved)
}

fn relocate_cf_rules(
    cf: &mut crate::cf::CfSheet,
    split_rows: bool,
    rewrite: &dyn Fn(&str) -> String,
) -> bool {
    let mut changed = false;
    for block in &mut cf.blocks {
        // Evaluation anchors every range of a block at the first one.
        let Some(&(ar, ac, _, _)) = block.ranges.first() else { continue };
        let areas: Vec<_> = block.ranges.iter().map(|&range| ((ar, ac), range)).collect();
        for rule in &mut block.rules {
            changed |= rule.kind.rewrite_formulas(|f| {
                relocate_shared_formula(f, &areas, split_rows, rewrite)
                    .unwrap_or_else(|| f.to_string())
            });
        }
    }
    changed
}

fn relocate_dv_rules(
    rules: &mut [DataValidation],
    split_rows: bool,
    rewrite: &dyn Fn(&str) -> String,
) -> bool {
    let mut changed = false;
    for dv in rules {
        // Unlike conditional formats, each validation range is its own anchor.
        let areas: Vec<_> = dv.ranges.iter().map(|&range| ((range.0, range.1), range)).collect();
        let inline_list = dv.kind == crate::dv::DvKind::List
            && crate::dv::inline_list_literal(&dv.f1).is_some();
        for (text, literal) in [(&mut dv.f1, inline_list), (&mut dv.f2, false)] {
            if !literal
                && !text.is_empty()
                && let Some(next) = relocate_shared_formula(text, &areas, split_rows, rewrite)
            {
                *text = next;
                changed = true;
            }
        }
    }
    changed
}

/// `(column, before, after)` for every calculated column definition that follows the move.
fn relocate_table_columns(
    table: &crate::table::Table,
    split_rows: bool,
    rewrite: &dyn Fn(&str) -> String,
) -> Vec<(String, String, String)> {
    if table.calculated_columns.is_empty() {
        return Vec::new();
    }
    let (top, left, bottom, _) = table.range;
    let first = top + u32::from(table.header_row);
    let last = bottom.saturating_sub(u32::from(table.totals_row)).max(first);
    let mut out = Vec::new();
    for (offset, col) in table.columns.iter().enumerate() {
        let Some(formula) = table.calculated_columns.get(col) else { continue };
        let c = left + offset as u32;
        let areas = [((first, c), (first, c, last, c))];
        if let Some(new) = relocate_shared_formula(formula, &areas, split_rows, rewrite) {
            out.push((col.clone(), formula.clone(), new));
        }
    }
    out
}

fn move_rewriter<'a>(
    own_sheet: &'a str,
    change: &'a crate::xlinks::ExternalRefChange,
) -> Option<(bool, impl Fn(&str) -> String + 'a)> {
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
        return None;
    };
    let (rows, dest_rows) = (rows.as_deref(), dest_rows.as_deref());
    let split_rows = has_row_gaps(rows) || has_row_gaps(dest_rows);
    Some((split_rows, move |f: &str| {
        crate::refs::relocate_mapped_rows(
            f, own_sheet, src_sheet, *src_rect, dst_sheet, *dr, *dc, rows, dest_rows, false, true,
        )
    }))
}

/// Where a pivot report moves.
#[derive(Clone, Debug)]
pub struct ReportMove {
    pub source_sheet: String,
    pub source: Area,
    pub target_sheet: String,
    pub rows: i64,
    pub cols: i64,
}

impl ReportMove {
    /// The move that brings the report back from `area` on the target sheet.
    pub(crate) fn back(&self, area: Area) -> Self {
        Self {
            source_sheet: self.target_sheet.clone(),
            source: area,
            target_sheet: self.source_sheet.clone(),
            rows: -self.rows,
            cols: -self.cols,
        }
    }

    fn rewrite(&self, formula: &str, own_sheet: &str) -> String {
        crate::refs::relocate_pivot_report(
            formula,
            own_sheet,
            &self.source_sheet,
            self.source,
            &self.target_sheet,
            self.rows,
            self.cols,
            false,
            true,
        )
    }
}

/// Authored deltas intentionally omit generated values. Remember the
/// actual (not bounding-box) participants for a manual-calc cell action.
/// Large snapshot pastes use the existing CoW representation instead.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PasteResults(Vec<PasteOwner>);

#[derive(Clone, Debug, PartialEq)]
struct PasteOwner {
    si: usize,
    identity: u64,
    group: crate::transfer::CopiedGroup,
    declared: bool,
    input: crate::model::Cell,
    tails: Vec<crate::model::Value>,
}

impl PasteResults {
    pub fn capture(wb: &Workbook, written: &[(usize, Vec<super::CellDelta>)]) -> Self {
        let mut saved = Self::default();
        for (si, cells) in written {
            let sheet = wb.sheet(*si);
            if cells.len() < 2 || sheet.spill_shapes.is_empty() || sheet.spilled.is_empty() {
                continue;
            }
            let mut keys = crate::model::CellJournal::default();
            let mut bounds = (u32::MAX, u32::MAX, 0, 0);
            for delta in cells {
                let (r, c) = (delta.row, delta.col);
                keys.insert(crate::CellRef::new(r, c));
                bounds = (
                    bounds.0.min(r),
                    bounds.1.min(c),
                    bounds.2.max(r),
                    bounds.3.max(c),
                );
            }
            let groups = crate::transfer::CopiedSpills::capture(sheet, bounds, |r, c| {
                let k = crate::CellRef::new(r, c);
                if !keys.contains(&k) {
                    return false;
                }
                let (h, w) = sheet.spill_shapes[&k];
                u64::from(h) * u64::from(w) <= cells.len() as u64
            });
            for group in groups.0 {
                if !group.tails().all(|k| keys.contains(&k)) {
                    continue;
                }
                saved.save(*si, sheet, group);
            }
        }
        saved
    }

    fn save(&mut self, si: usize, sheet: &Sheet, group: crate::transfer::CopiedGroup) {
        let a = group.anchor();
        let Some(input) = sheet.get(a.row, a.col) else { return };
        self.0.push(PasteOwner {
            si,
            identity: sheet.identity,
            group,
            declared: sheet.is_declared_dynamic_formula(a.row, a.col),
            input: input.into_owned(),
            tails: group.tails().map(|k| sheet.value(k.row, k.col)).collect(),
        });
    }

    /// Replacing an anchor can retire its derived cells *outside* the edit.
    /// Keep the old cache for manual calculation without synthesizing inputs.
    pub fn for_registration(si: usize, sh: &Sheet, rect: crate::transfer::Rect) -> Self {
        let mut saved = Self::default();
        if sh.spill_shapes.is_empty() && sh.arrays.is_empty() {
            return saved;
        }
        let (r, c, b, d) = rect;
        let groups = crate::transfer::CopiedSpills::capture_for_copy(
            sh,
            (r, c, crate::sync::MAX_ROWS - 1, crate::sync::MAX_COLS - 1),
            |y, x, _, _| y <= b && x <= d,
        );
        for group in groups.0 {
            saved.save(si, sh, group);
        }
        saved
    }

    fn bytes(&self, arcs: &mut super::ArcHeapCounter) -> usize {
        let mut total = self.0.capacity() * std::mem::size_of::<PasteOwner>();
        for owner in &self.0 {
            total += owner.tails.capacity() * std::mem::size_of::<crate::model::Value>();
            arcs.add_cell(&owner.input);
            for value in &owner.tails {
                arcs.add_value(value);
            }
        }
        total
    }

    pub fn option_geometry(&self, si: usize) -> crate::transfer::PasteSpills {
        crate::transfer::PasteSpills(
            self.0.iter().filter(|o| o.si == si).map(|o| o.group).collect()
        )
    }

    pub fn restore_option_results(&self, si: usize, sheet: &mut Sheet) {
        for owner in &self.0 {
            if owner.si == si {
                owner.restore(sheet, false);
            }
        }
    }

    fn restore(&self, wb: &mut Workbook, source: &Self) {
        // Only remove tails checked by allows_paste_results on the source
        // side of this operation. Never enumerate an empty pending area.
        let cached = self.0.iter().any(|o| !o.group.cached).then(|| {
            source.0.iter()
                .filter(|o| o.group.cached && o.group.fixed)
                .map(|o| (o.identity, o.group.rect))
                .collect::<std::collections::HashSet<_>>()
        });
        for owner in &self.0 {
            let clear = !owner.group.cached && owner.group.fixed
                && cached.as_ref().is_some_and(|set| set.contains(&(owner.identity, owner.group.rect)));
            owner.restore(wb.sheet_mut(owner.si), clear);
        }
    }
}

impl PasteOwner {
    fn restore(&self, sh: &mut Sheet, clear: bool) {
        if !self.group.cached && !clear {
            return;
        }
        let anchor = self.group.anchor();
        // Never recreate a result over a newer authored input.
        if sh.identity != self.identity
            || sh.formula_of(anchor.row, anchor.col) != self.input.formula.as_deref()
            || !self.group.tails().all(|k| sh.authored_input(k.row, k.col)
                .as_deref().is_none_or(crate::model::Cell::is_blank))
        {
            return;
        }
        if sh.value(anchor.row, anchor.col) != self.input.value {
            sh.restore_cell_from_history(anchor.row, anchor.col, Some(self.input.clone()), None);
        }
        if clear {
            sh.restore_pending_array(self.group);
            return;
        }
        for (key, value) in self.group.tails().zip(&self.tails) {
            let cell = crate::model::Cell {
                value: value.clone(),
                formula: None,
            };
            sh.restore_cell_from_history(key.row, key.col, Some(cell), Some(true));
        }
        sh.spill_shapes.insert(anchor, self.group.shape());
    }
}

#[derive(Clone, Debug, Default)]
pub struct MoveReferences {
    pub(super) array_edits: Vec<super::ArrayEdit>,
    pub(super) inherited_before: Vec<(usize, crate::model::CellJournal)>,
    cached_paste: Option<Box<(PasteResults, PasteResults)>>,
    names: Vec<(String, Option<usize>, String, String)>,
    cut_rich: Vec<(u64,crate::tx::CellRichDelta)>,
    /// `(sheet, cell, before, after)` for pictures placed in cells.
    cut_vm: Vec<(u64, (u32, u32), Option<u32>, Option<u32>)>,
    cut_assets: crate::transfer::NativeAssets,
    table: Option<(u64, crate::table::Table, crate::table::Table, bool)>,
    /// Visibility already present when the table grew (including overlapping advanced rows).
    table_prior_visibility: Option<crate::layout::HiddenIndices>,
    table_calc_cols: Vec<(u64, String, String, String, String)>,
    pasted_cf: Vec<(u64, crate::cf::CfSheet, crate::cf::CfSheet)>,
    pasted_dv: Vec<PastedValidation>,
    charts: Vec<(u64, u64, ChartFormula, String, String)>,
    textboxes: Vec<(u64, usize, u32, String, String)>,
}

impl MoveReferences {
    /// CellDelta stores effective styles. Remember which nonzero IDs came
    /// from an axis, so undo can restore inheritance instead of pinning the ID.
    /// Value-only changes are filtered out when committing the actual deltas.
    pub fn capture_inherited_styles(
        &mut self,
        wb: &Workbook,
        before: &[(usize, Vec<super::CellDelta>)],
    ) {
        for (si, cells) in before {
            let sheet = wb.sheet(*si);
            if sheet.row_styles.is_empty() && sheet.col_styles.is_empty() {
                continue;
            }
            let mut inherited = crate::model::CellJournal::default();
            for d in cells {
                if d.before_style != 0 && sheet.explicit_style_of(d.row, d.col).is_none() {
                    inherited.insert(crate::CellRef::new(d.row, d.col));
                }
            }
            if !inherited.is_empty() {
                self.inherited_before.push((*si, inherited));
            }
        }
    }

    pub fn has_inherited_styles(&self) -> bool {
        !self.inherited_before.is_empty()
    }

    pub fn record_paste_results(&mut self, before: PasteResults, after: PasteResults) {
        if before != after {
            self.cached_paste = Some(Box::new((before, after)));
        }
    }

    pub(super) fn has_paste_results(&self) -> bool {
        self.cached_paste.is_some()
    }

    /// Image redo can transport pasted rules, but not references rewritten by a cut.
    pub(super) fn can_replay_in_image_paste(&self) -> bool {
        self.names.is_empty() && self.cut_rich.is_empty() && self.cut_vm.is_empty()
            && self.table.is_none() && self.table_calc_cols.is_empty()
            && self.charts.is_empty() && self.textboxes.is_empty()
    }

    pub(super) fn pasted_result_rects(
        &self,
    ) -> impl Iterator<Item = (usize, crate::transfer::Rect)> + '_ {
        self.cached_paste.iter().flat_map(|pair| {
            pair.0
                .0
                .iter()
                .chain(&pair.1.0)
                .map(|o| (o.si, o.group.rect))
        })
    }

    /// Run from Entry::can_replay_move, before changing the first input.
    /// Neither a newly authored equal number nor a different spill may be
    /// erased just because the original destination had no input there.
    pub(super) fn allows_paste_results(
        &self,
        wb: &Workbook,
        redo: bool,
        deltas: &[super::CellDelta],
        guard: &mut impl FnMut(usize, u32, u32, &crate::model::Cell) -> bool,
    ) -> bool {
        use crate::model::{Cell, CellJournal};
        use crate::transfer::{RegionCoverage, region_coverage};
        use std::collections::{HashMap, HashSet};
        let Some(pair) = self.cached_paste.as_deref() else { return true };
        let (live, wanted) = if redo { (&pair.0, &pair.1) } else { (&pair.1, &pair.0) };
        let mut changed = HashMap::<usize, CellJournal>::new();
        let mut expected = HashMap::<usize, CellJournal>::new();
        let mut bounds = HashMap::<usize, Vec<crate::transfer::Rect>>::new();
        let mut declarations = HashSet::new();
        for delta in deltas {
            changed
                .entry(delta.sheet)
                .or_default()
                .insert(crate::CellRef::new(delta.row, delta.col));
        }
        for o in &live.0 {
            let Some(sh) = wb.sheets.get(o.si) else { return false };
            let a = o.group.anchor();
            if sh.identity != o.identity
                || sh.formula_of(a.row, a.col) != o.input.formula.as_deref()
                || sh.is_declared_dynamic_formula(a.row, a.col) != o.declared
                || (o.group.cached && sh.spill_shapes.get(&a) != Some(&o.group.shape()))
                || (!o.group.cached
                    && sh
                        .spill_shapes
                        .get(&a)
                        .is_some_and(|shape| *shape != o.group.shape()))
                || !o.group.tails().all(|k| sh.spilled.contains(&k))
            {
                return false;
            }
            if o.group.fixed {
                declarations.insert((o.si, a, o.group.rect));
            }
            let (r, c, b, d) = o.group.rect;
            let mask = expected.entry(o.si).or_default();
            if o.group.cached || sh.spill_shapes.contains_key(&a) {
                mask.insert_rect(r, c, b, d);
            } else {
                mask.insert(a);
            }
        }
        let blank = Cell::default();
        for o in live.0.iter().chain(&wanted.0) {
            let Some(sh) = wb.sheets.get(o.si) else { return false };
            if sh.identity != o.identity { return false; }
            bounds.entry(o.si).or_default().push(o.group.rect);
            let seen = changed.entry(o.si).or_default();
            let current = expected.get(&o.si);
            for k in std::iter::once(o.group.anchor()).chain(o.group.tails()) {
                let old_owner = current.is_some_and(|mask| mask.contains(&k));
                if !old_owner && (sh.spilled.contains(&k) || sh.spill_shapes.contains_key(&k)) {
                    return false;
                }
                // Deltas have their own exact input and permission guard.
                if !seen.insert(k) {
                    continue;
                }
                let input = sh.authored_input(k.row, k.col);
                let cell = input.as_deref().unwrap_or(&blank);
                if (!old_owner && !cell.is_blank())
                    || sh.rich.contains_key(&(k.row, k.col))
                    || sh.rich_vm.contains_key(&k)
                    || !guard(o.si, k.row, k.col, cell)
                {
                    return false;
                }
            }
        }
        for (si, ranges) in bounds {
            let arrays = &wb.sheet(si).arrays;
            if arrays.is_empty() {
                continue;
            }
            let rects: Vec<_> = arrays.iter().map(|&(_, rect)| rect).collect();
            let hits = region_coverage(&rects, &[], &ranges);
            for (&(anchor, rect), hit) in arrays.iter().zip(hits) {
                if hit != RegionCoverage::Disjoint && !declarations.remove(&(si, anchor, rect)) {
                    return false;
                }
            }
        }
        declarations.is_empty()
    }

    /// Carry the fixed-array region changes through the same transfer commit.
    pub fn record_arrays(&mut self, edits: impl IntoIterator<Item = super::ArrayEdit>) {
        self.array_edits.extend(edits);
    }

    pub fn changes_arrays(&self) -> bool {
        !self.array_edits.is_empty()
    }

    /// `split_rows` says that the moved rows do not map as one block (a filtered cut).
    /// Rule and calculated column texts follow the cells on protected sheets too, as in Excel.
    /// `follow_protected` is false only for a room whose host still refuses such a patch.
    pub fn plan(
        wb: &Workbook,
        split_rows: bool,
        follow_protected: bool,
        rewrite: impl Fn(&str, &str) -> String,
    ) -> Self {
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
            for (ti, tb) in sh.textboxes.iter().enumerate() {
                if tb.textlink.is_empty() {
                    continue;
                }
                let new = rewrite(&tb.textlink, &sh.name);
                if new != tb.textlink {
                    edits.textboxes.push((
                        sh.identity,
                        ti,
                        tb.id,
                        tb.textlink.clone(),
                        new,
                    ));
                }
            }
            if !follow_protected && sh.protection.as_ref().is_some_and(|p| p.sheet) {
                continue;
            }
            let rewrite_own = |f: &str| rewrite(f, &sh.name);
            if !sh.cf.blocks.is_empty() {
                let mut next_cf = sh.cf.clone();
                if relocate_cf_rules(&mut next_cf, split_rows, &rewrite_own) {
                    edits.pasted_cf.push((sh.identity, sh.cf.clone(), next_cf));
                }
            }
            if !sh.dv.is_empty() {
                let mut next_dv = sh.dv.clone();
                if relocate_dv_rules(&mut next_dv, split_rows, &rewrite_own) {
                    edits.pasted_dv.push(PastedValidation {
                        sheet_id: sh.identity,
                        before: sh.dv.clone(),
                        after: next_dv,
                    });
                }
            }
            for table in &sh.tables {
                for (col, before, after) in
                    relocate_table_columns(table, split_rows, &rewrite_own)
                {
                    edits.table_calc_cols.push((
                        sh.identity,
                        table.name.clone(),
                        col,
                        before,
                        after,
                    ));
                }
            }
        }
        edits
    }

    /// Whether the edit rewrites conditional formats, validations or calculated columns.
    pub fn changes_rules(&self) -> bool {
        !(self.pasted_cf.is_empty() && self.pasted_dv.is_empty() && self.table_calc_cols.is_empty())
    }

    /// The rule changes in wire form, by the sheet positions in `wb`.
    pub fn portable_rules(&self, wb: &Workbook, forward: bool) -> Vec<MovedSheetRules> {
        fn pair<T: Clone>(before: &T, after: &T, forward: bool) -> (T, T) {
            if forward { (before.clone(), after.clone()) } else { (after.clone(), before.clone()) }
        }
        let mut out = Vec::new();
        for (sheet, sh) in wb.sheets.iter().enumerate() {
            let id = sh.identity;
            let formats = self
                .pasted_cf
                .iter()
                .find(|(s, _, _)| *s == id)
                .map(|(_, a, b)| Box::new(pair(a, b, forward)));
            let validations = self
                .pasted_dv
                .iter()
                .find(|e| e.sheet_id == id)
                .map(|e| pair(&e.before, &e.after, forward));
            let columns: Vec<_> = self
                .table_calc_cols
                .iter()
                .filter(|(s, ..)| *s == id)
                .map(|(_, table, column, a, b)| {
                    let (before, after) = pair(a, b, forward);
                    (table.clone(), column.clone(), before, after)
                })
                .collect();
            if formats.is_some() || validations.is_some() || !columns.is_empty() {
                out.push(MovedSheetRules { sheet, formats, validations, columns });
            }
        }
        out
    }

    /// Whether `rules` is exactly what the move makes of the texts on `sheet`.
    pub(crate) fn rules_follow(sheet: &Sheet, rules: &MovedSheetRules, to: &ReportMove) -> bool {
        let rewrite = |f: &str| to.rewrite(f, &sheet.name);
        rules.formats.as_ref().is_none_or(|formats| {
            let mut cf = formats.0.clone();
            relocate_cf_rules(&mut cf, false, &rewrite);
            cf == formats.1
        }) && rules.validations.as_ref().is_none_or(|(before, after)| {
            let mut dv = before.clone();
            relocate_dv_rules(&mut dv, false, &rewrite);
            dv == *after
        }) && rules.columns.iter().all(|(table, column, before, after)| {
            sheet.tables.iter().find(|t| t.name == *table).is_some_and(|t| {
                let mut probe = t.clone();
                probe.calculated_columns = [(column.clone(), before.clone())].into();
                relocate_table_columns(&probe, false, &rewrite)
                    .iter()
                    .any(|(_, _, new)| new == after)
            })
        })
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
        let Some((split_rows, rewrite)) = move_rewriter(own_sheet, change) else {
            return false;
        };
        relocate_cf_rules(cf, split_rows, &rewrite)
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
        let own = sheet.name.clone();
        let changed = Self::rewrite_dv_rules(&mut sheet.dv, &own, change);
        if changed {
            sheet.dv_dirty = true;
        }
        changed
    }

    pub(crate) fn rewrite_dv_rules(
        rules: &mut [DataValidation],
        own_sheet: &str,
        change: &crate::xlinks::ExternalRefChange,
    ) -> bool {
        move_rewriter(own_sheet, change)
            .is_some_and(|(split_rows, rewrite)| relocate_dv_rules(rules, split_rows, &rewrite))
    }

    /// Whether `after` is exactly what the move makes of the `before` text of a calculated column.
    pub(crate) fn column_follows_move(
        table: &crate::table::Table,
        own_sheet: &str,
        column: &str,
        (before, after): (&str, &str),
        change: &crate::xlinks::ExternalRefChange,
    ) -> bool {
        let mut probe = table.clone();
        probe.calculated_columns = [(column.to_owned(), before.to_owned())].into();
        move_rewriter(own_sheet, change).is_some_and(|(split_rows, rewrite)| {
            relocate_table_columns(&probe, split_rows, &rewrite)
                .iter()
                .any(|(col, _, new)| col == column && new == after)
        })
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
        self.pasted_dv.iter().filter(|e| e.changes_shape()).map(|e| e.sheet_id)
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

    /// Pictures placed in cells follow a cut. Plan before any cell is written: `dest` maps a moved
    /// source cell to its target, `overwritten` tells whether a destination cell is replaced.
    pub fn plan_cut_pictures(
        &mut self,
        source: &Sheet,
        destination: &Sheet,
        dest: impl Fn(u32, u32) -> Option<(u32, u32)>,
        overwritten: impl Fn(u32, u32) -> bool,
    ) {
        let mut after = std::collections::BTreeMap::new();
        let mut incoming = Vec::new();
        for (key, &vm) in source.rich_vm.iter() {
            if let Some(to) = dest(key.row, key.col) {
                after.insert((source.identity, (key.row, key.col)), None);
                if source.identity != destination.identity {
                    self.cut_assets.capture(source, vm);
                }
                incoming.push(((destination.identity, to), Some(vm)));
            }
        }
        for key in destination.rich_vm.keys() {
            if overwritten(key.row, key.col) {
                after.insert((destination.identity, (key.row, key.col)), None);
            }
        }
        after.extend(incoming);
        self.cut_vm.extend(after.into_iter().map(|((sheet, pos), next)| {
            let sh = if sheet == source.identity { source } else { destination };
            let before = sh.rich_vm.get(&crate::CellRef::new(pos.0, pos.1)).copied();
            (sheet, pos, before, next)
        }));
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

    pub fn record_table_prior_visibility(&mut self, prior: Option<crate::layout::HiddenIndices>) {
        self.table_prior_visibility = prior;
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
    pub fn textbox_edits(&self) -> &[(u64, usize, u32, String, String)] {
        &self.textboxes
    }
    pub fn is_empty(&self) -> bool {
        self.array_edits.is_empty()
            && self.cached_paste.is_none()
            && self.table.is_none()
            && self.table_calc_cols.is_empty()
            && self.names.is_empty()
            && self.charts.is_empty()
            && self.textboxes.is_empty()
            && self.pasted_cf.is_empty()
            && self.pasted_dv.is_empty()
            && self.cut_rich.is_empty()
            && self.cut_vm.is_empty()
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
        let cached = self.cached_paste.as_deref().map_or(0, |pair| {
            std::mem::size_of_val(pair) + pair.0.bytes(&mut arcs) + pair.1.bytes(&mut arcs)
        });
        table_bytes
            + cached
            + cf_bytes
            + cut_rich_runs
            + arcs.bytes()
            + self.pasted_dv.iter().map(PastedValidation::bytes).sum::<usize>()
            + self.cut_rich.capacity()*std::mem::size_of::<(u64,crate::tx::CellRichDelta)>()
            + self.cut_vm.capacity()
                * std::mem::size_of::<(u64, (u32, u32), Option<u32>, Option<u32>)>()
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
            + self.textboxes.capacity()
                * std::mem::size_of::<(u64, usize, u32, String, String)>()
            + self
                .textboxes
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

    fn apply_textboxes(&mut self, wb: &mut Workbook, redo: bool) {
        self.textboxes.retain(|(sheet, idx, tb_id, before, after)| {
            let Some(sh) = wb.sheets.iter_mut().find(|sh| sh.identity == *sheet) else {
                return false;
            };
            let pos = sh
                .textboxes
                .get(*idx)
                .is_some_and(|t| *tb_id == 0 || t.id == *tb_id)
                .then_some(*idx)
                .or_else(|| {
                    (*tb_id != 0)
                        .then(|| sh.textboxes.iter().position(|t| t.id == *tb_id))
                        .flatten()
                });
            let Some(tb) = pos.and_then(|i| sh.textboxes.get_mut(i)) else {
                return false;
            };
            let (expected, new) = if redo {
                (before, after)
            } else {
                (after, before)
            };
            if tb.textlink != *expected {
                return false;
            }
            tb.textlink.clone_from(new);
            sh.textboxes_dirty = true;
            true
        });
    }

    pub(super) fn matches(&self, wb: &Workbook, redo: bool) -> bool {
        self.table.as_ref().is_none_or(|(id,before,after,filter)| {
            let expected = if redo { before } else { after };
            wb.sheets.iter().find(|sh| sh.identity == *id).is_some_and(|sh|
                sh.tables.iter().any(|t| t == expected)
                    && (!*filter || sh.filter.as_ref().is_some_and(|f| f.range == expected.range)))
        }) && self.cut_vm.iter().all(|&(id, pos, before, after)| {
            wb.sheets.iter().find(|sh| sh.identity == id).is_some_and(|sh| {
                sh.rich_vm.get(&crate::CellRef::new(pos.0, pos.1)).copied()
                    == if redo { before } else { after }
            })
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
            wb.sheets.iter().any(|sh| {
                edit.matches(sh, redo) || (edit.matches_rules(sh, redo) && !edit.changes_shape())
            })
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
            && self
            .textboxes
            .iter()
            .all(|(sheet, idx, tb_id, before, after)| {
                wb.sheets
                    .iter()
                    .find(|sh| sh.identity == *sheet)
                    .and_then(|sh| {
                        sh.textboxes
                            .get(*idx)
                            .filter(|t| *tb_id == 0 || t.id == *tb_id)
                            .or_else(|| {
                                (*tb_id != 0)
                                    .then(|| sh.textboxes.iter().find(|t| t.id == *tb_id))
                                    .flatten()
                            })
                    })
                    .map(|tb| tb.textlink.as_str())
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
        // Both sheets retain assets for undo/redo. Only the live binding is
        // serialized, so the history entry need not keep a third copy.
        let assets = std::mem::take(&mut self.cut_assets);
        for &(id, pos, before, after) in &self.cut_vm {
            if let Some(sh) = wb.sheets.iter_mut().find(|sh| sh.identity == id) {
                let slot = if redo { after } else { before };
                assets.install(sh, slot);
                super::NoteUndoEdit::apply_vm(sh, pos, slot);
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
        self.apply_textboxes(wb, redo);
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
                    if wb.sheets[si].has_active_in_place_advanced_filter() {
                        let prior = self.table_prior_visibility.clone().unwrap_or_else(|| wb.sheets[si].hidden_rows.clone());
                        wb.merge_table_filter_rows(si, &prior);
                    } else {
                        wb.sheets[si].hidden_rows = wb.filtered_rows_for_sheet(si);
                    }
                }
            }
        }
        if let Some(pair) = self.cached_paste.as_deref() {
            if redo {
                pair.1.restore(wb, &pair.0);
            } else {
                pair.0.restore(wb, &pair.1);
            }
        }
        self.cached_paste.is_some()
            || self.names_changed()
            || self.table.is_some()
            || !self.table_calc_cols.is_empty()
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

        let mut refs = MoveReferences::plan(&wb, false, true, |f, own| {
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

    fn shared_rules_book() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Src".into();
        let sh = wb.sheet_mut(0);
        let expr = |formula: &str| CfRule {
            kind: CfKind::Expr { formula: formula.into(), dxf: 0 },
            stop: false,
            priority: 1,
        };
        // B1:B3 and C1:C3 share one text that is anchored at B1.
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 1, 2, 1), (0, 2, 2, 2)],
            rules: vec![expr("=$A1>10"), expr("=$A$1>10")],
            pivot: false,
        });
        // The text restarts at the corner of each range, so both ranges read A1:A3.
        sh.dv.push(DataValidation {
            ranges: vec![(0, 1, 2, 1), (0, 4, 2, 4)],
            kind: DvKind::Custom,
            f1: "=A1>0".into(),
            f2: "=$A$1".into(),
            ..Default::default()
        });
        sh.tables.push(Table {
            name: "T".into(),
            display: "T".into(),
            range: (9, 5, 12, 5),
            columns: vec!["Calc".into()],
            column_ids: vec![1],
            header_row: true,
            calculated_columns: [("Calc".to_string(), "A11*2".to_string())].into(),
            ..Default::default()
        });
        wb
    }

    fn move_cells(wb: &mut Workbook, src: (u32, u32, u32, u32), rows: Option<Vec<u32>>) -> MoveReferences {
        let mut refs = MoveReferences::plan(wb, has_row_gaps(rows.as_deref()), true, |f, own| {
            crate::refs::relocate_mapped_rows(
                f, own, "Src", src, "Src", 0, 10, rows.as_deref(), None, false, false,
            )
        });
        refs.replay(wb, true);
        refs
    }

    fn cf_text(wb: &Workbook, rule: usize) -> &str {
        match &wb.sheet(0).cf.blocks[0].rules[rule].kind {
            CfKind::Expr { formula, .. } => formula,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn v216_shared_relative_rules_move_only_with_their_whole_reference_area() {
        // One cell leaves the area that the shared texts read: relative texts stay.
        let mut wb = shared_rules_book();
        let mut refs = move_cells(&mut wb, (0, 0, 0, 0), None);
        assert_eq!(cf_text(&wb, 0), "=$A1>10");
        assert_eq!(cf_text(&wb, 1), "=$K$1>10");
        assert_eq!((wb.sheet(0).dv[0].f1.as_str(), wb.sheet(0).dv[0].f2.as_str()), ("=A1>0", "=$K$1"));
        assert!(refs.matches(&wb, false));
        refs.replay(&mut wb, false);
        assert_eq!(cf_text(&wb, 1), "=$A$1>10");
        move_cells(&mut wb, (10, 0, 10, 0), None);
        assert_eq!(wb.sheet(0).tables[0].calculated_columns["Calc"], "A11*2");

        // The whole area moves: every cell of a rule agrees on the new text.
        let mut wb = shared_rules_book();
        move_cells(&mut wb, (0, 0, 12, 0), None);
        assert_eq!(cf_text(&wb, 0), "=$K1>10");
        assert_eq!(wb.sheet(0).tables[0].calculated_columns["Calc"], "K11*2");
        assert_eq!(wb.sheet(0).dv[0].f1, "=K1>0");
    }

    #[test]
    fn v216_shared_relative_rules_stay_when_a_filtered_cut_splits_rows() {
        let mut wb = shared_rules_book();
        // Rows 1 and 3 move, hidden row 2 stays behind.
        move_cells(&mut wb, (0, 0, 2, 0), Some(vec![0, 2]));
        assert_eq!(cf_text(&wb, 0), "=$A1>10");
        assert_eq!(cf_text(&wb, 1), "=$K$1>10");
        assert!(!has_row_gaps(Some(&[4, 5, 6])));
    }

    #[test]
    fn v216_move_leaves_rules_and_calculated_columns_of_protected_sheets() {
        // Only for rooms whose host is older than protocol generation 13.
        let mut wb = shared_rules_book();
        let plan = |wb: &Workbook| {
            MoveReferences::plan(wb, false, false, |f, _| f.replace('A', "K"))
        };
        assert!(!plan(&wb).is_empty());
        wb.sheet_mut(0).protection =
            Some(crate::protection::SheetProtection::new_with_password("pw"));
        assert!(plan(&wb).is_empty());
    }

    #[test]
    fn v217_move_updates_rules_and_calculated_columns_of_protected_sheets() {
        let mut wb = shared_rules_book();
        wb.sheet_mut(0).protection =
            Some(crate::protection::SheetProtection::new_with_password("pw"));
        let mut refs = move_cells(&mut wb, (0, 0, 12, 0), None);
        assert_eq!((cf_text(&wb, 0), cf_text(&wb, 1)), ("=$K1>10", "=$K$1>10"));
        assert_eq!(wb.sheet(0).dv[0].f1, "=K1>0");
        assert_eq!(wb.sheet(0).tables[0].calculated_columns["Calc"], "K11*2");
        assert!(refs.matches(&wb, false));
        refs.replay(&mut wb, false);
        assert_eq!((cf_text(&wb, 1), wb.sheet(0).dv[0].f1.as_str()), ("=$A$1>10", "=A1>0"));
        assert_eq!(wb.sheet(0).tables[0].calculated_columns["Calc"], "A11*2");
        assert!(refs.matches(&wb, true));

        // Replaying a rule that was itself pasted still needs an unprotected sheet.
        let before = wb.sheet(0).dv.clone();
        wb.sheet_mut(0).dv[0].ranges.pop();
        let mut pasted = MoveReferences::default();
        pasted.record_pasted_dv(wb.sheet(0), before);
        assert!(!pasted.matches(&wb, false));
    }
}
