//! Resolve worksheet and ListObject filters without copying or swapping their criteria.
use crate::{
    Sheet, cell_shift_patch::OverlayFilter, layout::HiddenIndices, model::DateSystem,
    protection::ProtOp, sort_filter::{AdvFilterReport, Filter}, style::StyleTable,
    sync::SheetMetaKind,
};

type Rect = (u32, u32, u32, u32);

/// Pure row-range heuristic for inferring an in-place Advanced Filter when no explicit flag
/// is present (e.g. XLSX load or legacy wire frames).
///
/// Only returns `true` when `ordinary_filter().is_none()`, `hidden_rows` is non-empty, and
/// either no active table filters exist or at least one hidden row lies outside the merged
/// data-row union of all active table filters. When every hidden row lies inside active
/// table filter ranges, a mismatch with `filtered_rows` reflects a stale (un-reapplied)
/// Table filter rather than an in-place Advanced Filter.
fn has_in_place_advanced_filter_by_rows_sheet(sh: &Sheet) -> bool {
    if sh.ordinary_filter().is_some() || sh.hidden_rows.is_empty() {
        return false;
    }
    let mut active_ranges: Vec<(u32, u32)> = Vec::new();
    for f in sh.filters() {
        if f.has_any_active() {
            let data_start = f.range.0.saturating_add(1);
            if data_start <= f.range.2 {
                active_ranges.push((data_start, f.range.2));
            }
        }
    }
    if active_ranges.is_empty() {
        return true;
    }
    active_ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(active_ranges.len());
    for (a, b) in active_ranges {
        if let Some(last) = merged.last_mut()
            && a <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(b);
        } else {
            merged.push((a, b));
        }
    }
    sh.hidden_rows.intervals().iter().any(|&(lo, hi)| {
        let idx = merged.partition_point(|&(a, _)| a <= lo);
        !idx.checked_sub(1)
            .and_then(|i| merged.get(i))
            .is_some_and(|&(a, b)| lo >= a && hi <= b)
    })
}

impl Sheet {
    pub fn filters(&self) -> impl Iterator<Item = &Filter> {
        let primary = self.filter.as_ref().map(|f| f.range);
        self.filter
            .iter()
            .chain(self.tables.iter().filter_map(move |t| {
                let filter = t.filter.as_deref()?;
                (Some(filter.range) != primary && t.filter_range() == Some(filter.range))
                    .then_some(filter)
            }))
    }

    pub fn filter_at(&self, row: u32, col: u32) -> Option<&Filter> {
        self.filters().find(|f| {
            let (top, left, bottom, right) = f.range;
            (top..=bottom).contains(&row) && (left..=right).contains(&col)
        })
    }

    pub fn filter_for_range(&self, range: Rect) -> Option<&Filter> {
        self.filters().find(|f| f.range == range)
    }

    /// Returns the ordinary worksheet AutoFilter (`self.filter`), excluding any
    /// ListObject filter that still occupies the legacy single-table slot.
    pub fn ordinary_filter(&self) -> Option<&Filter> {
        self.filter
            .as_ref()
            .filter(|f| !self.tables.iter().any(|t| t.filter_range() == Some(f.range)))
    }

    pub fn overlaps_any_table(&self, range: Rect) -> bool {
        self.tables.iter().any(|t| {
            let (a, b, d, e) = t.range;
            a <= range.2 && b <= range.3 && d >= range.0 && e >= range.1
        })
    }

    /// Install or remove the ordinary worksheet AutoFilter without clobbering any
    /// ListObject filter sitting in the legacy `self.filter` slot. Rejects ranges
    /// that overlap any existing table or exceed Excel bounds.
    pub fn set_ordinary_filter(&mut self, filter: Option<Filter>) -> bool {
        if let Some(ref f) = filter {
            if f.range.0 > f.range.2
                || f.range.1 > f.range.3
                || f.range.2 >= crate::sync::MAX_ROWS
                || f.range.3 >= crate::sync::MAX_COLS
                || self.overlaps_any_table(f.range)
            {
                return false;
            }
        }
        self.separate_table_filter();
        if filter.is_some() {
            self.in_place_advanced_filter = false;
        }
        self.filter = filter;
        self.filter_dirty = true;
        self.bump_display_style_revision();
        true
    }

    /// Fast O(1) check for an explicitly active in-place Advanced Filter on this sheet.
    /// Automatically false when an ordinary AutoFilter is active or no filter-hidden rows exist.
    #[inline]
    pub fn has_active_in_place_advanced_filter(&self) -> bool {
        self.in_place_advanced_filter
            && self.ordinary_filter().is_none()
            && !self.hidden_rows.is_empty()
    }

    /// True when the sheet currently has filter-hidden rows without an ordinary
    /// worksheet AutoFilter that are not explained by active table filters alone
    /// (i.e. an active in-place Advanced Filter).
    pub fn has_in_place_advanced_filter(&self, styles: &StyleTable, sys: DateSystem) -> bool {
        if self.has_active_in_place_advanced_filter() {
            return true;
        }
        self.has_in_place_advanced_filter_by_rows(styles, sys)
    }

    fn has_in_place_advanced_filter_by_rows(&self, _styles: &StyleTable, _sys: DateSystem) -> bool {
        has_in_place_advanced_filter_by_rows_sheet(self)
    }

    pub fn filter_for_range_mut(&mut self, range: Rect) -> Option<&mut Filter> {
        if self.filter.as_ref().is_some_and(|f| f.range == range) {
            return self.filter.as_mut();
        }
        self.tables
            .iter_mut()
            .find(|t| t.filter_range() == Some(range))?
            .filter
            .as_deref_mut()
            .filter(|f| f.range == range)
    }

    /// Free the worksheet slot without disabling a table created by an older version.
    pub fn separate_table_filter(&mut self) {
        if let Some(f) = &self.filter
            && let Some(t) = self
                .tables
                .iter_mut()
                .find(|t| t.filter_range() == Some(f.range))
        {
            t.filter = self.filter.take().map(Box::new);
        }
    }

    /// Reject stale menu and collaboration actions after a rename, move or resize.
    pub fn set_table_filter(&mut self, name: &str, range: Rect, filter: Option<Filter>) -> bool {
        if filter.as_ref().is_some_and(|f| f.range != range) {
            return false;
        }
        let single = self.tables.len() == 1;
        let Some(table) = self
            .tables
            .iter_mut()
            .find(|t| t.name == name && t.filter_range() == Some(range))
        else {
            return false;
        };
        if self.filter.as_ref().is_some_and(|f| f.range == range)
            || (single && table.filter.is_none() && self.filter.is_none())
        {
            self.filter = filter;
            table.filter = None;
        } else {
            table.filter = filter.map(Box::new);
        }
        if self.hidden_rows.is_empty() {
            self.in_place_advanced_filter = false;
        }
        self.filter_dirty = true;
        true
    }

    /// Hidden rows are sheet-wide. Manual hiding remains in hidden_rows_user.
    pub fn filtered_rows(&self, styles: &StyleTable, sys: DateSystem) -> HiddenIndices {
        let mut active = self.filters().filter(|f| f.has_any_active());
        let Some(first) = active.next() else {
            return HiddenIndices::default();
        };
        let first = first.hidden_row_intervals_with_styles(self, styles, sys);
        let Some(second) = active.next() else {
            return first;
        };
        let mut intervals = first.intervals().to_vec();
        for f in std::iter::once(second).chain(active) {
            intervals.extend_from_slice(
                f.hidden_row_intervals_with_styles(self, styles, sys)
                    .intervals(),
            );
        }
        HiddenIndices::from_intervals(intervals)
    }
}

impl crate::table::Table {
    /// Column metadata is reordered before the table's new coordinates are installed.
    pub(crate) fn remap_filter_columns(&mut self, order: &[Option<usize>]) {
        if let Some(f) = self.filter.as_deref_mut() {
            let left = f.range.1;
            let mut positions = vec![None; self.columns.len()];
            for (dest, source) in order.iter().enumerate() {
                if let Some(&old) = source.as_ref()
                    && let Some(slot) = positions.get_mut(old)
                {
                    *slot = Some(left + dest as u32);
                }
            }
            f.remap_criteria(|col| {
                positions
                    .get(col.checked_sub(left)? as usize)
                    .copied()
                    .flatten()
            });
        }
    }

    pub fn sync_filter_bounds(&mut self) -> bool {
        let range = self.filter_range();
        let Some(f) = self.filter.as_deref_mut() else {
            return false;
        };
        let Some(range) = range else {
            self.filter = None;
            return true;
        };
        if f.range == range {
            return false;
        }
        if (f.range.1, f.range.3) != (range.1, range.3) {
            let old_left = f.range.1;
            f.remap_criteria(|c| {
                range
                    .1
                    .checked_add(c.checked_sub(old_left)?)
                    .filter(|&x| x <= range.3)
            });
        }
        f.range = range;
        true
    }
}

impl Filter {
    fn remap_criteria(&mut self, map: impl Fn(u32) -> Option<u32>) {
        macro_rules! remap {
            ($field:ident) => {
                if !self.$field.is_empty() {
                    self.$field = std::mem::take(&mut self.$field)
                        .into_iter()
                        .filter_map(|(c, v)| Some((map(c)?, v)))
                        .collect();
                }
            };
        }
        remap!(allows);
        remap!(criteria);
        remap!(date_groups);
        remap!(color_filters);
        remap!(multi_color_filters);
        remap!(top_filters);
        remap!(dynamic_filters);
    }
}

impl crate::Workbook {
    /// Compute all filter-hidden rows on `sheet` in full workbook context
    /// (so conditional formatting color filters can evaluate cross-sheet formulas and defined names).
    pub fn filtered_rows_for_sheet(&self, sheet: usize) -> HiddenIndices {
        let Some(sh) = self.sheets.get(sheet) else {
            return HiddenIndices::default();
        };
        let mut active = sh.filters().filter(|f| f.has_any_active());
        let Some(first) = active.next() else {
            return HiddenIndices::default();
        };
        let first = first.hidden_row_intervals_in_workbook(self, sheet);
        let Some(second) = active.next() else {
            return first;
        };
        let mut intervals = first.intervals().to_vec();
        for f in std::iter::once(second).chain(active) {
            intervals.extend_from_slice(
                f.hidden_row_intervals_in_workbook(self, sheet).intervals(),
            );
        }
        HiddenIndices::from_intervals(intervals)
    }

    /// Refresh after moving cells and table columns, including dropping the last
    /// filtered column. A manual hide belongs to a separate set of rows.
    /// Preserves any explicitly active in-place Advanced Filter hidden rows without
    /// misidentifying stale ordinary filtered Excel Table rows as an Advanced Filter.
    pub fn refresh_table_filter_rows(&mut self, sheet: usize) {
        if self
            .sheets
            .get(sheet)
            .is_some_and(Sheet::has_active_in_place_advanced_filter)
        {
            return;
        }
        self.refresh_table_filter_rows_unchecked(sheet);
    }

    /// Evaluate new formulas before filtering the appended row. Redo must see
    /// the same values, even when the workbook is in manual calculation mode.
    pub fn prepare_table_filter_values(
        &mut self,
        sheet: usize,
        edits: &mut [crate::undo::CellDelta],
    ) -> bool {
        let seeds: Vec<_> = edits.iter()
            .filter(|edit| edit.sheet == sheet && edit.after.formula.is_some())
            .map(|edit| (sheet, edit.row, edit.col))
            .collect();
        if !crate::formula::eval_new_formulas(self, &seeds) {
            return false;
        }
        for edit in edits {
            if edit.sheet == sheet && edit.after.formula.is_some() {
                edit.after.value = self.sheet(sheet).value(edit.row, edit.col);
            }
        }
        true
    }

    /// Table growth can only add filtered rows. Retain the pre-growth mask
    /// even for a row hidden simultaneously by a separate advanced list.
    pub fn merge_table_filter_rows(&mut self, sheet: usize, prior: &HiddenIndices) -> bool {
        let filtered = self.filtered_rows_for_sheet(sheet);
        let combined = HiddenIndices::from_intervals(
            prior.intervals().iter().chain(filtered.intervals()).copied(),
        );
        let Some(sh) = self.sheets.get_mut(sheet) else { return false };
        if sh.hidden_rows == combined { return false; }
        sh.hidden_rows = combined;
        sh.filter_dirty = true;
        true
    }

    pub(crate) fn refresh_table_filter_rows_unchecked(&mut self, sheet: usize) {
        let needs_refresh = self.sheets.get(sheet).is_some_and(|sh| {
            sh.tables.iter().any(|t| {
                t.filter.is_some()
                    || sh
                        .filter
                        .as_ref()
                        .is_some_and(|f| t.filter_range() == Some(f.range))
            }) || (sh.tables_dirty && sh.filter_dirty && !sh.hidden_rows.is_empty())
        });
        if needs_refresh {
            let hidden = self.filtered_rows_for_sheet(sheet);
            if let Some(sh) = self.sheets.get_mut(sheet) {
                sh.in_place_advanced_filter = false;
                if sh.hidden_rows != hidden {
                    sh.hidden_rows = hidden;
                    sh.filter_dirty = true;
                }
            }
        }
    }

    /// Recompute `hidden_rows` unconditionally after an undo/redo when no in-place
    /// Advanced Filter was active prior to the replay. Returns `true` if visibility changed.
    pub fn refresh_table_filter_rows_for_undo(&mut self, sheet: usize) -> bool {
        let hidden = self.filtered_rows_for_sheet(sheet);
        if let Some(sh) = self.sheets.get_mut(sheet) {
            sh.in_place_advanced_filter = false;
            if sh.hidden_rows != hidden {
                sh.hidden_rows = hidden;
                sh.filter_dirty = true;
                return true;
            }
        }
        false
    }

    /// Recompute filter-hidden rows on `sheet` across both ordinary worksheet AutoFilter
    /// and ListObject table filters while preserving any explicitly active in-place
    /// Advanced Filter. Returns `true` if `hidden_rows` changed.
    pub fn refresh_sheet_filter_rows(&mut self, sheet: usize) -> bool {
        let Some(sh) = self.sheets.get(sheet) else {
            return false;
        };
        if (sh.filters().next().is_none() && sh.hidden_rows.is_empty())
            || sh.has_active_in_place_advanced_filter()
        {
            return false;
        }
        let hidden = self.filtered_rows_for_sheet(sheet);
        let Some(sh) = self.sheets.get_mut(sheet) else {
            return false;
        };
        sh.in_place_advanced_filter = false;
        if sh.hidden_rows != hidden {
            sh.hidden_rows = hidden;
            sh.filter_dirty = true;
            return true;
        }
        false
    }

    pub fn has_in_place_advanced_filter(&self, sheet: usize) -> bool {
        if self
            .sheets
            .get(sheet)
            .is_some_and(Sheet::has_active_in_place_advanced_filter)
        {
            return true;
        }
        self.has_in_place_advanced_filter_by_rows(sheet)
    }

    /// Reconcile `Sheet::in_place_advanced_filter` from the sheet's current `ordinary_filter`,
    /// table filters, and `hidden_rows` (used after XLSX load, snapshot overlay, and filter undo/redo).
    pub fn sync_in_place_advanced_filter_flag(&mut self, sheet: usize) {
        let active = self.has_in_place_advanced_filter_by_rows(sheet);
        if let Some(sh) = self.sheets.get_mut(sheet) {
            sh.in_place_advanced_filter = active;
        }
    }

    fn has_in_place_advanced_filter_by_rows(&self, sheet: usize) -> bool {
        self.sheets
            .get(sheet)
            .is_some_and(has_in_place_advanced_filter_by_rows_sheet)
    }

    /// Host-side CAS precondition check for incoming Gen 6 `SheetMetaKind::SheetFilter`.
    pub fn check_sheet_filter_cas(
        &self,
        sheet: usize,
        before: Option<&OverlayFilter>,
        after: Option<&OverlayFilter>,
        before_hidden: Option<&[(u32, u32)]>,
    ) -> bool {
        let Some(sh) = self.sheets.get(sheet) else {
            return false;
        };
        if sh
            .protection
            .as_ref()
            .is_some_and(|p| !p.can(ProtOp::AutoFilter))
        {
            return false;
        }
        if sh.ordinary_filter().map(OverlayFilter::capture).as_ref() != before {
            return false;
        }
        if after.is_some_and(|f| sh.overlaps_any_table(f.range())) {
            return false;
        }
        if let Some(expected_hidden) = before_hidden {
            if sh.hidden_rows.intervals() != expected_hidden {
                return false;
            }
        } else if self.has_in_place_advanced_filter(sheet) {
            // A non-explicit `SheetFilter` request did not observe the host's active
            // in-place Advanced Filter and must not silently wipe its hidden rows.
            return false;
        }
        true
    }

    /// Build an authoritative host rollback correction frame for `SheetMetaKind::SheetFilter`.
    /// Carries `after_hidden` whenever the host's current `hidden_rows` differs from
    /// `filtered_rows()` (e.g. active in-place Advanced Filter or un-reapplied rows).
    pub fn capture_sheet_filter_correction(&self, sheet: usize) -> Option<SheetMetaKind> {
        let sh = self.sheets.get(sheet)?;
        let cur = sh.ordinary_filter();
        let expected_hidden = self.filtered_rows_for_sheet(sheet);
        let after_hidden = (sh.has_active_in_place_advanced_filter()
            || sh.hidden_rows != expected_hidden)
            .then_some(&sh.hidden_rows);
        Some(SheetMetaKind::sheet_filter_with_hidden(
            None,
            cur,
            None,
            after_hidden,
        )
        .with_after_adv(Some(sh.has_active_in_place_advanced_filter())))
    }

    /// Apply a local ordinary worksheet AutoFilter change and recompute `hidden_rows`.
    /// Returns `Some(visibility_changed)`, or `None` if sheet missing / overlaps a table.
    pub fn apply_ordinary_filter(&mut self, sheet: usize, after: Option<Filter>) -> Option<bool> {
        if !self.sheets.get_mut(sheet)?.set_ordinary_filter(after) {
            return None;
        }
        let hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        sh.in_place_advanced_filter = false;
        let vis_changed = sh.hidden_rows != hidden;
        if vis_changed {
            sh.hidden_rows = hidden;
        }
        Some(vis_changed)
    }

    /// Apply an authoritative remote or rollback `SheetMetaKind::SheetFilter` payload.
    /// Preserves `hidden_rows_user` and all independent ListObject table filters.
    /// Returns `Some(visibility_changed)` when accepted, or `None` if invalid/overlapping.
    pub fn apply_sheet_filter_wire(
        &mut self,
        sheet: usize,
        after: Option<&OverlayFilter>,
        after_hidden: Option<&[(u32, u32)]>,
        after_adv: Option<bool>,
    ) -> Option<bool> {
        let target = after.map(OverlayFilter::to_filter);
        if !self.sheets.get_mut(sheet)?.set_ordinary_filter(target) {
            return None;
        }
        let new_hidden = match after_hidden {
            Some(ivs) => HiddenIndices::from_intervals(ivs.iter().copied()),
            None => self.filtered_rows_for_sheet(sheet),
        };
        let vis_changed = {
            let sh = self.sheets.get_mut(sheet)?;
            let vis_changed = sh.hidden_rows != new_hidden;
            if vis_changed {
                sh.hidden_rows = new_hidden;
            }
            sh.in_place_advanced_filter = false;
            vis_changed
        };
        if after.is_none() && after_hidden.is_some() {
            if let Some(adv) = after_adv {
                let sh = self.sheets.get_mut(sheet)?;
                sh.in_place_advanced_filter = adv && !sh.hidden_rows.is_empty();
            } else {
                self.sync_in_place_advanced_filter_flag(sheet);
            }
        }
        Some(vis_changed)
    }

    /// Apply a remote or rollback `SheetMetaKind::TableFilter` payload and recompute
    /// `hidden_rows` across all active worksheet and table filters.
    pub fn apply_table_filter_with_visibility(
        &mut self,
        sheet: usize,
        name: &str,
        range: Rect,
        after: Option<&OverlayFilter>,
        visibility: Option<Box<crate::sync::TableFilterVisibility>>,
    ) -> Option<bool> {
        // Once there is no explicit mask, derive rows from live data and all
        // current table filters, including independent edits made on other tables.
        let Some(v) = visibility.filter(|v| v.after_adv) else {
            return self.apply_table_filter_wire(sheet, name, range, after);
        };
        let sh = self.sheets.get_mut(sheet)?;
        if !sh.set_table_filter(name, range, after.map(OverlayFilter::to_filter)) {
            return None;
        }
        sh.bump_display_style_revision();
        let rows = HiddenIndices::from_intervals(v.after_rows);
        let changed = sh.hidden_rows != rows;
        sh.in_place_advanced_filter = v.after_adv;
        sh.hidden_rows = rows;
        Some(changed)
    }

    pub fn apply_table_filter_wire(
        &mut self,
        sheet: usize,
        name: &str,
        range: Rect,
        after: Option<&OverlayFilter>,
    ) -> Option<bool> {
        {
            let sh = self.sheets.get_mut(sheet)?;
            if !sh.set_table_filter(name, range, after.map(OverlayFilter::to_filter)) {
                return None;
            }
            sh.bump_display_style_revision();
        }
        let new_hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        sh.in_place_advanced_filter = false;
        let vis_changed = sh.hidden_rows != new_hidden;
        if vis_changed {
            sh.hidden_rows = new_hidden;
        }
        Some(vis_changed)
    }

    /// Authoritative apply of a legacy `SheetMetaKind::AutoFilter` frame.
    /// Keeps any table filter sharing the primary slot and returns `Some(vis_changed)`.
    pub fn apply_legacy_autofilter_wire(
        &mut self,
        sheet: usize,
        range: Option<Rect>,
    ) -> Option<bool> {
        {
            let sh = self.sheets.get_mut(sheet)?;
            sh.separate_table_filter();
            if !sh
                .tables
                .iter()
                .any(|t| range.is_some() && t.filter_range() == range)
            {
                sh.filter = range.map(|(r1, c1, r2, c2)| Filter::new(r1, c1, r2, c2));
            }
            sh.filter_dirty = true;
            sh.layout_dirty = true;
        }
        let new_hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        sh.in_place_advanced_filter = false;
        let vis_changed = sh.hidden_rows != new_hidden;
        if vis_changed {
            sh.hidden_rows = new_hidden;
        }
        Some(vis_changed)
    }

    /// Local rollback for a failed ordinary/advanced filter send before recording history.
    /// Restores the prior `sh.filter_dirty` state so failed sends on a clean sheet never
    /// poison delegated save coverage. Returns `visibility_changed`.
    pub fn restore_sheet_filter(
        &mut self,
        sheet: usize,
        before: Option<Filter>,
        before_hidden: HiddenIndices,
        before_filter_dirty: bool,
    ) -> bool {
        let vis_changed = {
            let Some(sh) = self.sheets.get_mut(sheet) else {
                return false;
            };
            sh.separate_table_filter();
            sh.filter = before;
            let vis_changed = sh.hidden_rows != before_hidden;
            sh.hidden_rows = before_hidden;
            sh.filter_dirty = before_filter_dirty;
            sh.bump_display_style_revision();
            vis_changed
        };
        self.sync_in_place_advanced_filter_flag(sheet);
        vis_changed
    }

    /// Local rollback for a failed ordinary/advanced filter send before recording history,
    /// explicitly restoring `before_adv` so overlapping in-place Advanced Filters and stale
    /// Table filters round-trip without heuristic misclassification.
    pub fn restore_sheet_filter_with_adv(
        &mut self,
        sheet: usize,
        before: Option<Filter>,
        before_hidden: HiddenIndices,
        before_filter_dirty: bool,
        before_adv: bool,
    ) -> bool {
        let Some(sh) = self.sheets.get_mut(sheet) else {
            return false;
        };
        sh.separate_table_filter();
        sh.filter = before;
        let vis_changed = sh.hidden_rows != before_hidden;
        sh.hidden_rows = before_hidden;
        sh.filter_dirty = before_filter_dirty;
        sh.in_place_advanced_filter =
            before_adv && sh.ordinary_filter().is_none() && !sh.hidden_rows.is_empty();
        sh.bump_display_style_revision();
        vis_changed
    }

    /// Local rollback for a failed table filter send before recording history.
    /// Restores the prior `sh.filter_dirty` state so failed sends on a clean sheet never
    /// poison delegated save coverage. Returns `visibility_changed`.
    pub fn restore_table_filter_with_visibility(
        &mut self, sheet: usize, name: &str, range: Rect,
        before: Option<Filter>, before_hidden: HiddenIndices,
        before_filter_dirty: bool, was_adv: bool,
    ) {
        self.restore_table_filter(sheet, name, range, before, before_hidden, before_filter_dirty);
        if let Some(sh) = self.sheets.get_mut(sheet) {
            sh.in_place_advanced_filter = was_adv;
        }
    }

    pub fn restore_table_filter(
        &mut self,
        sheet: usize,
        name: &str,
        range: Rect,
        before: Option<Filter>,
        before_hidden: HiddenIndices,
        before_filter_dirty: bool,
    ) -> bool {
        let vis_changed = {
            let Some(sh) = self.sheets.get_mut(sheet) else {
                return false;
            };
            sh.set_table_filter(name, range, before);
            let vis_changed = sh.hidden_rows != before_hidden;
            sh.hidden_rows = before_hidden;
            sh.filter_dirty = before_filter_dirty;
            sh.bump_display_style_revision();
            vis_changed
        };
        self.sync_in_place_advanced_filter_flag(sheet);
        vis_changed
    }

    /// Execute in-place Advanced Filter atomically: preserves `hidden_rows_user` and all
    /// active `sh.tables[*].filter` rows, clears any ordinary worksheet AutoFilter so it
    /// cannot contradict the advanced row mask, and leaves `sheet` untouched on error.
    pub fn run_in_place_advanced_filter(
        &mut self,
        sheet: usize,
        list_rect: Rect,
        crit_rect: Option<Rect>,
        unique_only: bool,
    ) -> Result<(AdvFilterReport, bool), String> {
        let sh = self.sheets.get(sheet).ok_or_else(|| "工作表不存在".to_string())?;
        let found = crate::sort_filter::compute_advanced_filter_hidden(sh, list_rect, crit_rect, unique_only)?;
        self.apply_advanced_filter_hidden(sheet, found)
    }

    /// [`Self::run_in_place_advanced_filter`] for matches that were found earlier.
    pub fn apply_advanced_filter_matches(
        &mut self,
        sheet: usize,
        list_rect: Rect,
        matches: &crate::sort_filter::AdvancedFilterMatches,
    ) -> Result<(AdvFilterReport, bool), String> {
        self.apply_advanced_filter_hidden(sheet, crate::sort_filter::advanced_filter_hidden(matches, list_rect))
    }

    fn apply_advanced_filter_hidden(
        &mut self,
        sheet: usize,
        (rep, adv_hidden): (AdvFilterReport, HiddenIndices),
    ) -> Result<(AdvFilterReport, bool), String> {
        let sh = self.sheets.get_mut(sheet).ok_or_else(|| "工作表不存在".to_string())?;
        sh.separate_table_filter();
        sh.filter = None;
        let adv_hid_any = !adv_hidden.is_empty();
        let table_hidden = self.filtered_rows_for_sheet(sheet);
        let final_hidden = if table_hidden.is_empty() {
            adv_hidden
        } else if adv_hidden.is_empty() {
            table_hidden
        } else {
            let mut ivs = adv_hidden.intervals().to_vec();
            ivs.extend_from_slice(table_hidden.intervals());
            HiddenIndices::from_intervals(ivs)
        };
        let sh = self
            .sheets
            .get_mut(sheet)
            .ok_or_else(|| "工作表不存在".to_string())?;
        let vis_changed = sh.hidden_rows != final_hidden;
        sh.hidden_rows = final_hidden;
        sh.in_place_advanced_filter = adv_hid_any;
        sh.filter_dirty = true;
        sh.bump_display_style_revision();
        Ok((rep, vis_changed))
    }

    /// Clear an active in-place Advanced Filter while preserving `hidden_rows_user` and
    /// any active ListObject table filters. Returns `Some(visibility_changed)`.
    pub fn clear_in_place_advanced_filter(&mut self, sheet: usize) -> Option<bool> {
        if !self.has_in_place_advanced_filter(sheet) {
            return None;
        }
        let new_hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        let vis_changed = sh.hidden_rows != new_hidden;
        sh.hidden_rows = new_hidden;
        sh.in_place_advanced_filter = false;
        sh.filter_dirty = true;
        sh.bump_display_style_revision();
        Some(vis_changed)
    }

    /// Compute the effective ordinary AutoFilter range on `sheet`, expanding downward across
    /// contiguous non-empty rows while avoiding tables, pivots, and trailing `SUBTOTAL`/`AGGREGATE` rows.
    pub fn expanded_ordinary_autofilter_range(&self, sheet: usize, range: Rect) -> Rect {
        let Some(sh) = self.sheets.get(sheet) else {
            return range;
        };
        let mut pivot_rects: Vec<Rect> = self
            .pivots
            .iter()
            .filter(|p| p.target_sheet == sheet)
            .map(|p| p.rect)
            .collect();
        for ep in &self.external_pivots {
            if ep.sheet_id == sh.identity {
                pivot_rects.push(ep.rect);
            }
        }
        crate::sort_filter::expanded_ordinary_autofilter_range(sh, range, &pivot_rects)
    }

    /// Re-evaluate all active worksheet/table filters against current cell values/styles.
    /// Returns `Some((hidden_row_count, changed))`, or `None` if no filter exists.
    /// Leaves `filter_dirty` untouched when neither the ordinary filter range nor visibility changes.
    pub fn reapply_sheet_filters(&mut self, sheet: usize) -> Option<(usize, bool)> {
        if self.sheets.get(sheet)?.filters().next().is_none() {
            return None;
        }
        let expanded_ord = self
            .sheets
            .get(sheet)
            .and_then(|sh| sh.ordinary_filter())
            .filter(|f| f.has_any_active())
            .map(|f| {
                let expanded = self.expanded_ordinary_autofilter_range(sheet, f.range);
                (f.range, expanded)
            });
        let mut filter_changed = self.sheets[sheet].in_place_advanced_filter;
        if let Some((old_range, expanded)) = expanded_ord
            && expanded != old_range
        {
            let sh = self.sheets.get_mut(sheet)?;
            if let Some(f) = sh.filter.as_mut()
                && f.range == old_range
            {
                f.range = expanded;
                sh.filter_dirty = true;
                sh.bump_display_style_revision();
                filter_changed = true;
            }
        }
        let new_hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        sh.in_place_advanced_filter = false;
        let vis_changed = sh.hidden_rows != new_hidden;
        if vis_changed || filter_changed {
            sh.hidden_rows = new_hidden;
            sh.filter_dirty = true;
            sh.bump_display_style_revision();
        }
        Some((sh.hidden_rows.len(), vis_changed || filter_changed))
    }

    /// Enable an ordinary worksheet AutoFilter on `range`. Rejects overlaps with tables.
    /// Returns `Some((before_ordinary_filter, before_hidden, visibility_changed))`.
    pub fn start_ordinary_filter(
        &mut self,
        sheet: usize,
        range: Rect,
    ) -> Option<(Option<Filter>, HiddenIndices, bool)> {
        let (before_filter, before_hidden) = {
            let sh = self.sheets.get_mut(sheet)?;
            if sh.overlaps_any_table(range) {
                return None;
            }
            sh.separate_table_filter();
            let before_filter = sh.ordinary_filter().cloned();
            let before_hidden = sh.hidden_rows.clone();
            if !sh.set_ordinary_filter(Some(Filter::new(range.0, range.1, range.2, range.3))) {
                return None;
            }
            (before_filter, before_hidden)
        };
        let hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        sh.in_place_advanced_filter = false;
        let vis_changed = sh.hidden_rows != hidden;
        if vis_changed {
            sh.hidden_rows = hidden;
        }
        Some((before_filter, before_hidden, vis_changed))
    }

    /// Enable a ListObject table filter on `range`. Returns `Some(before_hidden)`.
    pub fn start_table_filter(
        &mut self,
        sheet: usize,
        name: &str,
        range: Rect,
    ) -> Option<HiddenIndices> {
        let sh = self.sheets.get_mut(sheet)?;
        let before_hidden = sh.hidden_rows.clone();
        let f = Filter::new(range.0, range.1, range.2, range.3);
        if !sh.set_table_filter(name, range, Some(f)) {
            return None;
        }
        sh.bump_display_style_revision();
        Some(before_hidden)
    }

    /// Clear all criteria on the filter (ordinary or table) owning `range`, keeping its arrows.
    /// Returns `Some((before_filter, before_hidden, visibility_changed))`.
    pub fn clear_filter_criteria_for_range(
        &mut self,
        sheet: usize,
        range: Rect,
    ) -> Option<(Filter, HiddenIndices, bool)> {
        let (before_filter, before_hidden) = {
            let sh = self.sheets.get_mut(sheet)?;
            let before_hidden = sh.hidden_rows.clone();
            let filter = sh.filter_for_range_mut(range)?;
            let before_filter = filter.clone();
            filter.clear_all_criteria();
            sh.filter_dirty = true;
            sh.bump_display_style_revision();
            (before_filter, before_hidden)
        };
        let new_hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        sh.in_place_advanced_filter = false;
        let vis_changed = sh.hidden_rows != new_hidden;
        if vis_changed {
            sh.hidden_rows = new_hidden;
        }
        Some((before_filter, before_hidden, vis_changed))
    }

    /// Disable the filter (ordinary or table) owning `range` and recompute `hidden_rows`.
    /// Returns `Some((before_filter, before_hidden, visibility_changed))`.
    pub fn disable_filter_for_range(
        &mut self,
        sheet: usize,
        range: Rect,
    ) -> Option<(Filter, HiddenIndices, bool)> {
        let (before_filter, before_hidden) = {
            let sh = self.sheets.get_mut(sheet)?;
            let before_filter = sh.filter_for_range(range)?.clone();
            let before_hidden = sh.hidden_rows.clone();
            if let Some(name) = sh
                .tables
                .iter()
                .find(|t| t.filter_range() == Some(range))
                .map(|t| t.name.clone())
            {
                if !sh.set_table_filter(&name, range, None) {
                    return None;
                }
                sh.bump_display_style_revision();
            } else if !sh.set_ordinary_filter(None) {
                return None;
            }
            (before_filter, before_hidden)
        };
        let new_hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        sh.in_place_advanced_filter = false;
        let vis_changed = sh.hidden_rows != new_hidden;
        if vis_changed {
            sh.hidden_rows = new_hidden;
        }
        Some((before_filter, before_hidden, vis_changed))
    }

    /// Replace the filter (ordinary or table) owning `range` (used by AI `set_filter`).
    /// Returns `Some((before_filter, before_hidden, visibility_changed))`.
    pub fn apply_filter_for_range(
        &mut self,
        sheet: usize,
        range: Rect,
        next: Option<Filter>,
    ) -> Option<(Option<Filter>, HiddenIndices, bool)> {
        let (before_filter, before_hidden) = {
            let sh = self.sheets.get_mut(sheet)?;
            let before_hidden = sh.hidden_rows.clone();
            let before_filter = if let Some(name) = sh
                .tables
                .iter()
                .find(|t| t.filter_range() == Some(range))
                .map(|t| t.name.clone())
            {
                let before = sh.filter_for_range(range).cloned();
                if !sh.set_table_filter(&name, range, next) {
                    return None;
                }
                sh.bump_display_style_revision();
                before
            } else {
                let before = sh.ordinary_filter().cloned();
                if !sh.set_ordinary_filter(next) {
                    return None;
                }
                before
            };
            (before_filter, before_hidden)
        };
        let new_hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        sh.in_place_advanced_filter = false;
        let vis_changed = sh.hidden_rows != new_hidden;
        if vis_changed {
            sh.hidden_rows = new_hidden;
        }
        Some((before_filter, before_hidden, vis_changed))
    }

    /// Mutate an existing filter (ordinary or table) owning `range` and recompute `hidden_rows`.
    /// Returns `Some((before_filter, before_hidden, visibility_changed))`.
    pub fn edit_filter_for_range<F>(
        &mut self,
        sheet: usize,
        range: Rect,
        edit: F,
    ) -> Option<(Filter, HiddenIndices, bool)>
    where
        F: FnOnce(&mut Filter),
    {
        let (before_filter, before_hidden) = {
            let sh = self.sheets.get_mut(sheet)?;
            let before_hidden = sh.hidden_rows.clone();
            let filter = sh.filter_for_range_mut(range)?;
            let before_filter = filter.clone();
            edit(filter);
            sh.filter_dirty = true;
            sh.bump_display_style_revision();
            (before_filter, before_hidden)
        };
        let new_hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        sh.in_place_advanced_filter = false;
        let vis_changed = sh.hidden_rows != new_hidden;
        if vis_changed {
            sh.hidden_rows = new_hidden;
        }
        Some((before_filter, before_hidden, vis_changed))
    }

    /// Apply a cell-context filter (by value / fill color / font color) on `range`,
    /// implicitly enabling the filter if absent, clearing prior criteria on `col`,
    /// running `apply`, and recomputing `hidden_rows`.
    pub fn apply_cell_filter_for_range<F>(
        &mut self,
        sheet: usize,
        range: Rect,
        table_name: Option<&str>,
        col: u32,
        apply: F,
    ) -> Option<(Option<Filter>, HiddenIndices, bool)>
    where
        F: FnOnce(&mut Filter),
    {
        let (before_filter, before_hidden) = {
            let sh = self.sheets.get_mut(sheet)?;
            if table_name.is_none() {
                if sh.overlaps_any_table(range) {
                    return None;
                }
                sh.separate_table_filter();
            }
            let before_filter = if table_name.is_some() {
                sh.filter_for_range(range).cloned()
            } else {
                sh.ordinary_filter().cloned()
            };
            let before_hidden = sh.hidden_rows.clone();
            let needs_new = before_filter.as_ref().is_none_or(|f| f.range != range);
            if needs_new {
                let f = match (table_name, before_filter.as_ref()) {
                    (None, Some(existing))
                        if existing.range.0 == range.0
                            && existing.range.1 == range.1
                            && existing.range.3 == range.3
                            && range.2 > existing.range.2 =>
                    {
                        let mut expanded = existing.clone();
                        expanded.range = range;
                        expanded
                    }
                    _ => Filter::new(range.0, range.1, range.2, range.3),
                };
                if let Some(name) = table_name {
                    if !sh.set_table_filter(name, range, Some(f)) {
                        return None;
                    }
                } else if !sh.set_ordinary_filter(Some(f)) {
                    return None;
                }
            }
            let filter = sh.filter_for_range_mut(range)?;
            filter.clear_col_all(col);
            apply(filter);
            sh.filter_dirty = true;
            sh.bump_display_style_revision();
            (before_filter, before_hidden)
        };
        let new_hidden = self.filtered_rows_for_sheet(sheet);
        let sh = self.sheets.get_mut(sheet)?;
        sh.in_place_advanced_filter = false;
        let vis_changed = sh.hidden_rows != new_hidden;
        if vis_changed {
            sh.hidden_rows = new_hidden;
        }
        Some((before_filter, before_hidden, vis_changed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Cell, Value, Workbook,
        protection::SheetProtection,
        sort_filter::{CmpOp, Criterion},
        table::Table,
        undo::{MetaEdit, UndoStack},
    };

    fn text(s: &str) -> Cell {
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        }
    }

    fn num(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }

    fn sample_table_and_ordinary_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        // Legacy single table at A1:A4 whose filter starts in `sh.filter` (legacy single slot).
        let tbl_range = (0, 0, 3, 0);
        let mut tbl_filter = Filter::new(0, 0, 3, 0);
        tbl_filter.allows.insert(0, ["Keep".into()].into_iter().collect());
        sh.tables.push(Table {
            name: "TblLeft".into(),
            display: "TblLeft".into(),
            range: tbl_range,
            columns: vec!["Tag".into()],
            column_ids: vec![1],
            header_row: true,
            ..Default::default()
        });
        sh.filter = Some(tbl_filter);
        for (r, v) in [(0, "Tag"), (1, "Keep"), (2, "Drop"), (3, "Keep")] {
            sh.set(r, 0, text(v));
        }
        // Ordinary data region at C1:D4.
        sh.set(0, 2, text("Region"));
        sh.set(0, 3, text("Amount"));
        sh.set(1, 2, text("East"));
        sh.set(1, 3, num(100.0));
        sh.set(2, 2, text("West"));
        sh.set(2, 3, num(200.0));
        sh.set(3, 2, text("East"));
        sh.set(3, 3, num(50.0));
        // Criteria area for Advanced Filter at F1:F2: Amount > 80.
        sh.set(0, 5, text("Amount"));
        sh.set(1, 5, text(">80"));
        sh.hidden_rows_user.insert(9);
        sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
        wb
    }

    #[test]
    fn gen6_sheet_filter_coexists_with_legacy_table_slot_and_rejects_overlap() {
        let mut wb = sample_table_and_ordinary_wb();
        // Table filter sits in legacy `sh.filter`, so ordinary_filter() MUST be None!
        assert!(wb.sheets[0].ordinary_filter().is_none());
        assert!(wb.sheets[0].hidden_rows.contains(&2));
        assert!(wb.sheets[0].hidden_rows_user.contains(&9));

        // Overlapping table range is rejected without mutating sheet.
        assert!(wb.start_ordinary_filter(0, (0, 0, 3, 2)).is_none());
        let overlap_f = OverlayFilter::capture(&Filter::new(0, 0, 3, 2));
        assert!(!wb.check_sheet_filter_cas(0, None, Some(&overlap_f), None));

        // Enabling ordinary filter separates the legacy table filter into `tables[0].filter`.
        let mut ord = Filter::new(0, 2, 3, 3);
        ord.criteria.insert(3, Criterion::new(CmpOp::Gt, "80"));
        let ord_ov = OverlayFilter::capture(&ord);
        assert!(wb.check_sheet_filter_cas(0, None, Some(&ord_ov), None));
        assert_eq!(wb.apply_sheet_filter_wire(0, Some(&ord_ov), None, None), Some(true));
        assert_eq!(wb.sheets[0].ordinary_filter(), Some(&ord));
        assert!(
            wb.sheets[0].tables[0].filter.is_some(),
            "legacy single-table filter must relocate into table.filter"
        );
        // Union of table filter (row 2) and ordinary filter (row 3) is hidden; manual row 9 stays separate.
        assert!(wb.sheets[0].hidden_rows.contains(&2));
        assert!(wb.sheets[0].hidden_rows.contains(&3));
        assert!(!wb.sheets[0].hidden_rows.contains(&1));
        assert!(wb.sheets[0].hidden_rows_user.contains(&9));

        // Stale CAS (`before: None`) is rejected now that ordinary filter is active.
        assert!(!wb.check_sheet_filter_cas(0, None, None, None));
        // Matching CAS passes unless sheet protection forbids AutoFilter.
        assert!(wb.check_sheet_filter_cas(0, Some(&ord_ov), None, None));
        wb.sheets[0].protection = Some(SheetProtection {
            sheet: true,
            perms: crate::protection::ProtPerms {
                auto_filter: false,
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(!wb.check_sheet_filter_cas(0, Some(&ord_ov), None, None));
        wb.sheets[0].protection = None;

        // Switching ordinary filter to another range via `apply_cell_filter_for_range` returns prior ordinary filter.
        let (before_f, _, _) = wb
            .apply_cell_filter_for_range(0, (5, 2, 7, 2), None, 2, |f| {
                f.allows.insert(2, ["A".into()].into_iter().collect());
            })
            .expect("cell filter switch");
        assert_eq!(before_f.as_ref(), Some(&ord));
        assert!(wb.sheets[0].tables[0].filter.is_some());
    }

    #[test]
    fn gen6_in_place_advanced_filter_reapply_clear_and_correction() {
        let mut wb = sample_table_and_ordinary_wb();
        // Error case leaves sheet completely untouched.
        assert!(wb.run_in_place_advanced_filter(0, (0, 2, 0, 3), None, false).is_err());
        assert!(!wb.has_in_place_advanced_filter(0));

        // Install an ordinary filter first, then run in-place Advanced Filter (Amount > 80 -> hides row 3).
        let mut ord = Filter::new(0, 2, 3, 3);
        ord.allows.insert(2, ["East".into()].into_iter().collect());
        wb.apply_ordinary_filter(0, Some(ord));
        assert!(wb.sheets[0].ordinary_filter().is_some());

        let (rep, vis_changed) = wb
            .run_in_place_advanced_filter(0, (0, 2, 3, 3), Some((0, 5, 1, 5)), false)
            .expect("in-place advanced filter");
        assert_eq!((rep.matched, rep.total), (2, 3));
        assert!(vis_changed);
        assert!(wb.sheets[0].ordinary_filter().is_none(), "ordinary AutoFilter cleared by Advanced Filter");
        assert!(wb.has_in_place_advanced_filter(0));
        // Both table filter row 2 AND advanced filter row 3 are hidden; row 1 visible; manual row 9 preserved.
        assert!(wb.sheets[0].hidden_rows.contains(&2));
        assert!(wb.sheets[0].hidden_rows.contains(&3));
        assert!(!wb.sheets[0].hidden_rows.contains(&1));
        assert!(wb.sheets[0].hidden_rows_user.contains(&9));

        // Host correction must carry explicit `after_hidden` while in-place Advanced Filter is active.
        match wb.capture_sheet_filter_correction(0).unwrap() {
            SheetMetaKind::SheetFilter {
                before: None,
                after: None,
                before_hidden: None,
                after_hidden: Some(ivs),
                after_adv: Some(true),
            } => assert_eq!(ivs, vec![(2, 3)]),
            other => panic!("expected explicit correction, got {other:?}"),
        }

        // Bug C2: non-explicit SheetFilter (`before_hidden: None`) MUST fail CAS when host has an
        // active in-place Advanced Filter, whereas an explicit request carrying the current hidden rows passes.
        let new_ord = OverlayFilter::capture(&Filter::new(0, 2, 3, 3));
        assert!(
            !wb.check_sheet_filter_cas(0, None, Some(&new_ord), None),
            "stale non-explicit SheetFilter must not silently clobber active in-place Advanced Filter"
        );
        assert!(
            wb.check_sheet_filter_cas(0, None, Some(&new_ord), Some(&[(2, 3)])),
            "explicit SheetFilter proving observation of active Advanced Filter hidden rows must pass CAS"
        );
        assert!(
            !wb.check_sheet_filter_cas(0, None, Some(&new_ord), Some(&[(2, 2)])),
            "mismatched before_hidden must fail CAS"
        );

        // Clearing in-place Advanced Filter restores table-only hidden row 2 and omits `after_hidden` on correction.
        assert_eq!(wb.clear_in_place_advanced_filter(0), Some(true));
        assert!(!wb.has_in_place_advanced_filter(0));
        assert!(wb.sheets[0].hidden_rows.contains(&2));
        assert!(!wb.sheets[0].hidden_rows.contains(&3));
        match wb.capture_sheet_filter_correction(0).unwrap() {
            SheetMetaKind::SheetFilter { after_hidden: None, .. } => {}
            other => panic!("expected non-explicit correction after clear, got {other:?}"),
        }

        // Bug C3: pre-history rollback after failed send restores exact `before_filter_dirty` (clean stays clean).
        wb.sheets[0].filter_dirty = false;
        let clean_hidden = wb.sheets[0].hidden_rows.clone();
        wb.apply_ordinary_filter(0, Some(Filter::new(0, 2, 3, 3)));
        assert!(wb.sheets[0].filter_dirty);
        wb.restore_sheet_filter(0, None, clean_hidden.clone(), false);
        assert!(!wb.sheets[0].filter_dirty, "rollback on clean sheet must restore filter_dirty = false");
        assert!(wb.sheets[0].ordinary_filter().is_none());
        assert_eq!(wb.sheets[0].hidden_rows, clean_hidden);

        // Table filter rollback also restores exact `before_filter_dirty`.
        let before_tbl = wb.sheets[0].filter_for_range((0, 0, 3, 0)).cloned();
        wb.sheets[0].set_table_filter("TblLeft", (0, 0, 3, 0), None);
        assert!(wb.sheets[0].filter_dirty);
        wb.restore_table_filter(0, "TblLeft", (0, 0, 3, 0), before_tbl.clone(), clean_hidden.clone(), false);
        assert!(!wb.sheets[0].filter_dirty);
        assert_eq!(wb.sheets[0].filter_for_range((0, 0, 3, 0)), before_tbl.as_ref());

        // Reapply on unchanged cells is a clean no-op without dirtying `filter_dirty`.
        wb.sheets[0].filter_dirty = false;
        assert_eq!(wb.reapply_sheet_filters(0), Some((1, false)));
        assert!(!wb.sheets[0].filter_dirty);

        // Editing table cell A2 from "Keep" -> "Drop" and calling reapply hides row 1 too.
        wb.sheets[0].set(1, 0, text("Drop"));
        assert_eq!(wb.reapply_sheet_filters(0), Some((2, true)));
        assert!(wb.sheets[0].hidden_rows.contains(&1) && wb.sheets[0].hidden_rows.contains(&2));
        assert!(wb.sheets[0].filter_dirty);
    }

    #[test]
    fn gen6_sheet_filter_undo_redo_cas_and_table_filter_independence() {
        let mut wb = sample_table_and_ordinary_wb();
        let mut undo = UndoStack::new();
        undo.site = 2;

        // 1. Apply ordinary filter and record MetaEdit.
        let mut ord = Filter::new(0, 2, 3, 3);
        ord.criteria.insert(3, Criterion::new(CmpOp::Gt, "80"));
        let before_h = wb.sheets[0].hidden_rows.clone();
        wb.apply_ordinary_filter(0, Some(ord.clone()));
        let after_h = wb.sheets[0].hidden_rows.clone();
        undo.push_meta(
            "按条件筛选",
            (0, 0, 2),
            MetaEdit {
                sheet: 0,
                filter: Some((None, Some(ord.clone()), before_h.clone(), after_h.clone())),
                ..Default::default()
            },
        );
        assert!(undo.next_changes_sheet_filter(false));
        assert!(!undo.next_changes_table_filter(false));

        // 2. Concurrent peer modifies Table1's filter to keep "Drop" (so table now hides rows 1 & 3, NOT row 2).
        let mut new_tbl = Filter::new(0, 0, 3, 0);
        new_tbl.allows.insert(0, ["Drop".into()].into_iter().collect());
        assert!(wb.sheets[0].set_table_filter("TblLeft", (0, 0, 3, 0), Some(new_tbl.clone())));
        wb.sheets[0].hidden_rows = wb.sheets[0].filtered_rows(&wb.styles, wb.date_system);

        // 3. Undo ordinary filter: emits SheetFilter (after_hidden: None) AND keeps concurrent table filter rows!
        let applied = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ordinary filter");
        assert_eq!(applied.label, "按条件筛选");
        assert!(wb.sheets[0].ordinary_filter().is_none());
        assert_eq!(wb.sheets[0].filter_for_range((0, 0, 3, 0)), Some(&new_tbl));
        assert!(wb.sheets[0].hidden_rows.contains(&1) && wb.sheets[0].hidden_rows.contains(&3));
        assert!(!wb.sheets[0].hidden_rows.contains(&2));
        let syncs = undo.take_meta_sync();
        assert!(matches!(
            syncs.as_slice(),
            [(0, SheetMetaKind::SheetFilter { before: Some(_), after: None, before_hidden: None, after_hidden: None, .. })]
        ));

        // 4. Stale redo is refused if a peer changed the ordinary filter concurrently.
        let peer_ord = Filter::new(0, 2, 3, 3);
        wb.apply_ordinary_filter(0, Some(peer_ord));
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_none());

        // Restore ordinary filter to None, then redo succeeds and emits SheetFilter.
        wb.apply_ordinary_filter(0, None);
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].ordinary_filter(), Some(&ord));

        // 5. In-place Advanced Filter undo/redo preserves explicit hidden intervals & CAS-checks hidden_rows.
        let adv_before_f = wb.sheets[0].ordinary_filter().cloned();
        let adv_before_h = wb.sheets[0].hidden_rows.clone();
        wb.run_in_place_advanced_filter(0, (0, 2, 3, 3), Some((0, 5, 1, 5)), false).unwrap();
        let adv_after_h = wb.sheets[0].hidden_rows.clone();
        undo.push_meta(
            "高级筛选",
            (0, 0, 2),
            MetaEdit {
                sheet: 0,
                filter: Some((adv_before_f.clone(), None, adv_before_h.clone(), adv_after_h.clone())),
                filter_hidden_explicit: true,
                ..Default::default()
            },
        );
        assert!(undo.next_changes_sheet_filter(false));
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].ordinary_filter(), adv_before_f.as_ref());
        assert_eq!(wb.sheets[0].hidden_rows, adv_before_h);
        let adv_syncs = undo.take_meta_sync();
        assert!(matches!(
            adv_syncs.as_slice(),
            [(0, SheetMetaKind::SheetFilter { before_hidden: Some(_), after_hidden: Some(_), .. })]
        ));
        // If a peer alters hidden_rows before redo, redo CAS refuses cleanly.
        wb.sheets[0].hidden_rows.insert(7);
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_none());

        // Replacing an active in-place Advanced Filter with an ordinary filter (`filter_hidden_explicit: true`)
        // restores the exact Advanced Filter hidden rows on Undo and emits explicit before/after hidden intervals.
        wb.sheets[0].set_ordinary_filter(None);
        // Criteria `<150` hides row 2 (Amount=200), which is NOT hidden by `TblLeft` ({1, 3}).
        wb.sheets[0].set(1, 5, text("<150"));
        wb.run_in_place_advanced_filter(0, (0, 2, 3, 3), Some((0, 5, 1, 5)), false).unwrap();
        assert!(wb.has_in_place_advanced_filter(0));
        let prev_adv_hidden = wb.sheets[0].hidden_rows.clone();
        let replacement = Filter::new(0, 2, 3, 3);
        wb.apply_ordinary_filter(0, Some(replacement.clone()));
        let after_replace_hidden = wb.sheets[0].hidden_rows.clone();
        undo.push_meta(
            "启用自动筛选",
            (0, 0, 2),
            MetaEdit {
                sheet: 0,
                filter: Some((None, Some(replacement), prev_adv_hidden.clone(), after_replace_hidden)),
                filter_hidden_explicit: true,
                filter_adv_flags: Some((true, false)),
                ..Default::default()
            },
        );
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.sheets[0].ordinary_filter().is_none());
        assert_eq!(wb.sheets[0].hidden_rows, prev_adv_hidden);
        assert!(wb.has_in_place_advanced_filter(0));
        let replace_syncs = undo.take_meta_sync();
        assert!(matches!(
            replace_syncs.as_slice(),
            [(0, SheetMetaKind::SheetFilter { before: Some(_), after: None, before_hidden: Some(_), after_hidden: Some(_), .. })]
        ));
    }

    #[test]
    fn in_place_advanced_filter_preserved_by_refresh_table_filter_rows_band_delete_and_table_sync() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            // Table1 in A1:B4 with default unfiltered dropdown
            sh.set(0, 0, text("Dept"));
            sh.set(0, 1, text("Amt"));
            sh.set(1, 0, text("A"));
            sh.set(1, 1, num(10.0));
            sh.set(2, 0, text("B"));
            sh.set(2, 1, num(20.0));
            sh.set(3, 0, text("A"));
            sh.set(3, 1, num(30.0));
            let mut tbl = Table {
                name: "Table1".into(),
                display: "Table1".into(),
                range: (0, 0, 3, 1),
                header_row: true,
                columns: vec!["Dept".into(), "Amt".into()],
                ..Default::default()
            };
            tbl.filter = Some(Box::new(Filter::new(0, 0, 3, 1)));
            sh.tables.push(tbl);

            // Separate data block in D1:E4 + criteria in G1:G2 (Score > 15 -> hides row 1)
            sh.set(0, 3, text("Item"));
            sh.set(0, 4, text("Score"));
            sh.set(1, 3, text("x"));
            sh.set(1, 4, num(10.0));
            sh.set(2, 3, text("y"));
            sh.set(2, 4, num(25.0));
            sh.set(3, 3, text("z"));
            sh.set(3, 4, num(5.0));
            sh.set(0, 6, text("Score"));
            sh.set(1, 6, text(">15"));
        }

        wb.run_in_place_advanced_filter(0, (0, 3, 3, 4), Some((0, 6, 1, 6)), false)
            .unwrap();
        assert!(wb.has_in_place_advanced_filter(0));
        let adv_hidden = wb.sheets[0].hidden_rows.clone();
        assert!(adv_hidden.contains(&1) && adv_hidden.contains(&3) && !adv_hidden.contains(&2));

        // 1. Direct refresh_table_filter_rows must NOT wipe active in-place advanced filter.
        wb.refresh_table_filter_rows(0);
        assert_eq!(wb.sheets[0].hidden_rows, adv_hidden);
        assert!(wb.has_in_place_advanced_filter(0));

        // 2. Table sync (RenameColumn) must NOT wipe active in-place advanced filter.
        let patch = crate::table_sync::TablePatch::prepare(
            &wb,
            &crate::table_sync::TableIntent::RenameColumn {
                sheet: 0,
                table_name: "Table1".into(),
                col_index: 1,
                new_name: "Amount".into(),
                header_style: None,
            },
        )
        .expect("rename table col patch");
        assert!(patch.apply(&mut wb, true));
        assert_eq!(wb.sheets[0].hidden_rows, adv_hidden);
        assert!(wb.has_in_place_advanced_filter(0));

        // 3. Band delete on an unrelated band must NOT wipe active in-place advanced filter.
        let bands = crate::band_delete::BandRowIntervals::from_rects(&[(2, 8, 2, 8)]);
        crate::band_delete::preflight(&wb, 0, &bands).expect("band preflight");
        crate::band_delete::apply(&mut wb, 0, &bands);
        assert_eq!(wb.sheets[0].hidden_rows, adv_hidden);
        assert!(wb.has_in_place_advanced_filter(0));

        // 4. Coexisting active filtered Table + overlapping in-place Advanced Filter (adv hidden
        // rows completely inside table's row range) survives refresh, CellShift, move_cols_wb,
        // TablePatch, BandDelete, and ConditionalPastePatch — and clearing restores normal refresh.
        let mut co = Workbook::new_blank();
        {
            let sh = co.sheet_mut(0);
            sh.set(0, 0, text("Tag"));
            for (r, tag) in [(1, "skip"), (2, "keep"), (3, "skip"), (4, "keep")] {
                sh.set(r, 0, text(tag));
            }
            let mut tf = Filter::new(0, 0, 4, 0);
            tf.allows.insert(0, ["keep".to_string()].into_iter().collect());
            sh.tables.push(Table {
                name: "Tbl1".into(),
                display: "Tbl1".into(),
                range: (0, 0, 4, 0),
                header_row: true,
                columns: vec!["Tag".into()],
                column_ids: vec![1],
                filter: Some(Box::new(tf)),
                ..Default::default()
            });
            // Data D1:D5 + criteria F1:F2 (Area = East -> hides rows 2 & 3, both inside Tbl1 1..=4!)
            sh.set(0, 3, text("Area"));
            for (r, area) in [(1, "East"), (2, "West"), (3, "West"), (4, "East")] {
                sh.set(r, 3, text(area));
            }
            sh.set(0, 5, text("Area"));
            sh.set(1, 5, text("East"));
        }
        co.refresh_table_filter_rows(0);
        assert_eq!(co.sheets[0].hidden_rows.intervals(), &[(1, 1), (3, 3)]);
        assert!(!co.sheets[0].in_place_advanced_filter);

        co.run_in_place_advanced_filter(0, (0, 3, 4, 3), Some((0, 5, 1, 5)), false)
            .unwrap();
        assert!(co.sheets[0].in_place_advanced_filter);
        assert!(co.has_in_place_advanced_filter(0));
        let co_adv = co.sheets[0].hidden_rows.clone();
        assert_eq!(co_adv.intervals(), &[(1, 3)]);

        co.refresh_table_filter_rows(0);
        assert_eq!(co.sheets[0].hidden_rows, co_adv);

        assert!(
            crate::structural::CellShift::new((1, 8, 1, 8), crate::cells::Shift::Vertical, true)
                .apply(&mut co, 0)
        );
        assert_eq!(co.sheets[0].hidden_rows, co_adv);

        crate::structural::move_cols_wb(&mut co, 0, 8, 1, 10);
        assert_eq!(co.sheets[0].hidden_rows, co_adv);

        // ConditionalPastePatch table growth (triggers `table_edit` + `filter_dirty` in `apply_metadata`)
        // must also preserve the coexisting overlapping in-place Advanced Filter!
        let mut cp_draft = co.clone();
        cp_draft.sheets[0].set(5, 0, text("keep"));
        cp_draft.sheets[0].tables[0].range = (0, 0, 5, 0);
        cp_draft.sheets[0]
            .filter_for_range_mut((0, 0, 4, 0))
            .unwrap()
            .range = (0, 0, 5, 0);
        let cp = crate::cell_shift_patch::ConditionalPastePatch::between(
            &co, &cp_draft, 0, false, false,
        )
        .expect("conditional paste patch");
        assert!(cp.apply(&mut co, true));
        assert_eq!(co.sheets[0].tables[0].range, (0, 0, 5, 0));
        assert_eq!(co.sheets[0].hidden_rows, co_adv);
        assert!(co.sheets[0].in_place_advanced_filter);

        // Clearing in-place Advanced Filter resets the flag so ordinary table refreshes work again.
        assert_eq!(co.clear_in_place_advanced_filter(0), Some(true));
        assert!(!co.sheets[0].in_place_advanced_filter);
        assert!(!co.has_in_place_advanced_filter(0));
        assert_eq!(co.sheets[0].hidden_rows.intervals(), &[(1, 1), (3, 3)]);
        co.sheets[0].set(1, 0, text("keep"));
        co.refresh_table_filter_rows(0);
        assert_eq!(co.sheets[0].hidden_rows.intervals(), &[(3, 3)]);
    }

    #[test]
    fn ordinary_filtered_table_refreshes_when_starting_with_non_empty_hidden_rows() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, text("Status"));
            sh.set(0, 1, text("Val"));
            for (r, (st, v)) in [
                (1, ("keep", 10.0)),
                (2, ("drop", 20.0)),
                (3, ("drop", 30.0)),
                (4, ("keep", 40.0)),
            ] {
                sh.set(r, 0, text(st));
                sh.set(r, 1, num(v));
            }
            let mut f = Filter::new(0, 0, 4, 1);
            f.allows.insert(0, ["keep".to_string()].into_iter().collect());
            sh.tables.push(Table {
                name: "Orders".into(),
                display: "Orders".into(),
                range: (0, 0, 4, 1),
                header_row: true,
                columns: vec!["Status".into(), "Val".into()],
                filter: Some(Box::new(f)),
                ..Default::default()
            });
            sh.tables_dirty = true;
        }

        // Initial refresh hides rows 2 and 3.
        wb.refresh_table_filter_rows(0);
        assert!(wb.sheets[0].ordinary_filter().is_none());
        assert!(!wb.sheets[0].in_place_advanced_filter);
        assert_eq!(wb.sheets[0].hidden_rows.intervals(), &[(2, 3)]);

        // 1. Cell edit shrinks hidden set {2, 3} -> {3}: refresh_table_filter_rows MUST unhide row 2.
        wb.sheets[0].set(2, 0, text("keep"));
        wb.refresh_table_filter_rows(0);
        assert_eq!(
            wb.sheets[0].hidden_rows.intervals(),
            &[(3, 3)],
            "row 2 now matches and must be unhidden"
        );

        // 2. move_rows_wb shifts hidden row 3 -> row 1: refresh MUST update hidden_rows to {1}.
        crate::structural::move_rows_wb(&mut wb, 0, 3, 1, 1);
        assert_eq!(
            wb.sheets[0].hidden_rows.intervals(),
            &[(1, 1)],
            "moved non-matching row must be hidden at row 1 and row 3 unhidden"
        );

        // 3. CellShift (invoking `CoordTransform::apply_workbook_references -> refresh_table_filter_rows`)
        //    after editing row 1 to "keep" must update stale non-empty `hidden_rows = {1}` -> `{}`!
        wb.sheets[0].set(1, 0, text("keep"));
        assert!(
            crate::structural::CellShift::new((1, 5, 1, 5), crate::cells::Shift::Vertical, true)
                .apply(&mut wb, 0)
        );
        assert!(
            wb.sheets[0].hidden_rows.is_empty(),
            "CellShift refresh after row 1 becomes matching must clear hidden_rows: {:?}",
            wb.sheets[0].hidden_rows.intervals()
        );

        // 3b. Re-hide {2, 3}, then `insert_rows_at_positions` inside table shifts & refreshes rows!
        wb.sheets[0].set(2, 0, text("drop"));
        wb.sheets[0].set(3, 0, text("drop"));
        wb.refresh_table_filter_rows(0);
        assert_eq!(wb.sheets[0].hidden_rows.intervals(), &[(2, 3)]);
        wb.sheets[0]
            .filter_for_range_mut((0, 0, 4, 1))
            .unwrap()
            .allows
            .get_mut(&0)
            .unwrap()
            .insert(String::new());
        crate::structural::insert_rows_at_positions(&mut wb, 0, &[2], false);
        assert_eq!(
            wb.sheets[0].hidden_rows.intervals(),
            &[(3, 4)],
            "insert_rows_at_positions must refresh shifted hidden rows to {{3, 4}}"
        );
        // Delete row 2 back so table returns to 0..=4 with hidden rows {2, 3}
        crate::structural::apply_structural_wb(
            &mut wb,
            0,
            &crate::structural::Structural::DeleteRows { at: 2, n: 1 },
        );
        assert_eq!(wb.sheets[0].hidden_rows.intervals(), &[(2, 3)]);

        // 4. Clear criteria directly and call refresh_table_filter_rows -> {}!
        wb.sheets[0]
            .filter_for_range_mut((0, 0, 4, 1))
            .unwrap()
            .clear_all_criteria();
        wb.refresh_table_filter_rows(0);
        assert!(
            wb.sheets[0].hidden_rows.is_empty(),
            "clearing last active table filter criteria must unhide all rows"
        );

        // 5. Re-hide {2, 3}, then drop the last filtered column (DeleteCols col 0) -> {}!
        wb.sheets[0]
            .filter_for_range_mut((0, 0, 4, 1))
            .unwrap()
            .allows
            .insert(0, ["keep".to_string()].into_iter().collect());
        wb.refresh_table_filter_rows(0);
        assert_eq!(wb.sheets[0].hidden_rows.intervals(), &[(2, 3)]);
        crate::structural::apply_structural_wb(
            &mut wb,
            0,
            &crate::structural::Structural::DeleteCols { at: 0, n: 1 },
        );
        assert!(
            wb.sheets[0].hidden_rows.is_empty(),
            "dropping the last filtered column of a table must clear hidden_rows"
        );
    }

    #[test]
    fn advanced_filter_flag_reaches_peers_when_a_filtered_table_covers_the_same_rows() {
        let mut host = sample_table_and_ordinary_wb();
        let mut guest = sample_table_and_ordinary_wb();
        // Both the table filter and the Advanced Filter hide rows inside 1..=3, so the row
        // positions alone look like an ordinary table filter.
        guest.sheets[0].in_place_advanced_filter = true;
        guest.sheets[0].hidden_rows = HiddenIndices::from_intervals([(2, 3)]);

        let frame = guest.capture_sheet_filter_correction(0).unwrap();
        let SheetMetaKind::SheetFilter { after, after_hidden, after_adv, .. } = &frame else {
            panic!("expected SheetFilter")
        };
        assert_eq!(*after_adv, Some(true));
        host.apply_sheet_filter_wire(0, after.as_deref(), after_hidden.as_deref(), *after_adv)
            .unwrap();
        assert!(host.has_in_place_advanced_filter(0));
        host.refresh_table_filter_rows(0);
        assert_eq!(host.sheets[0].hidden_rows.intervals(), &[(2, 3)]);

        // A member joining later gets the same flag from the snapshot.
        let mut late = sample_table_and_ordinary_wb();
        assert!(crate::cell_shift_patch::CellShiftOverlay::capture(&host).apply_to(&mut late));
        assert!(late.sheets[0].in_place_advanced_filter);
        assert_eq!(late.sheets[0].hidden_rows.intervals(), &[(2, 3)]);
    }

    #[test]
    fn c2_stale_table_filter_not_misclassified_as_in_place_advanced_filter() {
        let mut wb = sample_table_and_ordinary_wb();
        // Table `TblLeft` at A1:A4 filters Tag == "Keep", hiding row 2 ("Drop").
        assert_eq!(wb.sheets[0].hidden_rows.intervals(), &[(2, 2)]);
        assert!(!wb.sheets[0].in_place_advanced_filter);
        assert!(!wb.has_in_place_advanced_filter(0));

        // Edit A3 (row 2) from "Drop" -> "Keep" WITHOUT reapplying the table filter.
        // `sh.hidden_rows` ({2}) now differs from `filtered_rows_for_sheet` ({}),
        // yet row 2 lies inside the active Table filter range 1..=3.
        wb.sheets[0].set(2, 0, text("Keep"));
        assert_ne!(wb.sheets[0].hidden_rows, wb.filtered_rows_for_sheet(0));

        // 1. Must NOT be misclassified as an in-place Advanced Filter.
        assert!(!wb.has_in_place_advanced_filter(0));
        assert!(!wb.sheets[0].has_in_place_advanced_filter(&wb.styles, wb.date_system));

        // 2. `sync_in_place_advanced_filter_flag` and `apply_sheet_filter_wire` (e.g. Reapply -> Undo)
        //    must NEVER latch `in_place_advanced_filter = true`.
        wb.sync_in_place_advanced_filter_flag(0);
        assert!(!wb.sheets[0].in_place_advanced_filter);
        assert_eq!(wb.apply_sheet_filter_wire(0, None, Some(&[(2, 2)]), Some(false)), Some(false));
        assert!(!wb.sheets[0].in_place_advanced_filter);
        assert!(!wb.has_in_place_advanced_filter(0));

        // 3. Collab CAS for enabling an ordinary AutoFilter alongside the stale table filter succeeds.
        let ord = OverlayFilter::capture(&Filter::new(0, 2, 3, 3));
        assert!(wb.check_sheet_filter_cas(0, None, Some(&ord), None));

        // 4. Reapply -> Undo via `MetaEdit` with explicit `filter_adv_flags: Some((false, false))`
        //    keeps `in_place_advanced_filter == false` so subsequent table refreshes work cleanly.
        let mut undo = UndoStack::new();
        let before_h = wb.sheets[0].hidden_rows.clone();
        assert_eq!(wb.reapply_sheet_filters(0), Some((0, true)));
        let after_h = wb.sheets[0].hidden_rows.clone();
        undo.push_meta(
            "重新应用筛选",
            (0, 0, 0),
            MetaEdit {
                sheet: 0,
                filter: Some((None, None, before_h.clone(), after_h)),
                filter_hidden_explicit: true,
                filter_adv_flags: Some((false, false)),
                ..Default::default()
            },
        );
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].hidden_rows, before_h);
        assert!(!wb.sheets[0].in_place_advanced_filter);
        assert!(!wb.has_in_place_advanced_filter(0));
        // Ordinary table refresh still runs cleanly (not blocked by a latched adv flag).
        wb.refresh_table_filter_rows(0);
        assert!(wb.sheets[0].hidden_rows.is_empty());

        // 5. Conversely, a hidden row OUTSIDE every active table filter range (row 6) IS detected.
        wb.sheets[0].hidden_rows.insert(6);
        assert!(wb.has_in_place_advanced_filter(0));
        wb.sync_in_place_advanced_filter_flag(0);
        assert!(wb.sheets[0].in_place_advanced_filter);
    }
}
