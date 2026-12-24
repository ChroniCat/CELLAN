//! References entered outside undo history can otherwise silently change their
//! referent when an older structural snapshot restores different coordinates.
use crate::{
    CellRef, Workbook,
    refs::{Axis, AxisMove, Shift},
    sort_filter::FxHashMap,
    store::FormulaRef,
    transform::CoordTransform,
};
use std::sync::Arc;

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
enum Location {
    Cell(u64, CellRef),
    Name(Option<usize>, String),
    Validation(u64, usize, usize),
    Condition(u64, usize, usize, usize),
    TableCalcCol(u64, usize, String),
    Chart(u64, usize, usize, usize),
    ChartSource(u64, usize),
    ChartTitle(u64, usize, u8),
    ChartExtraRef(u64, usize, usize),
    ChartRawErrBar(u64, usize, usize, usize, usize),
    ChartRawExt(u64, usize, usize, usize),
    TextBoxLink(u64, usize),
    Hyperlink(u64, u32, u32),
    Spark(u64, u32, u32, (u32, u32, u32, u32)),
    Source((u32, u32, u32, u32)),
    SourceDestination((u32, u32), u32, u32),
    PivotModel {
        id: u64,
        target_sheet: usize,
        anchor: (u32, u32),
        rect: (u32, u32, u32, u32),
        source: (u32, u32, u32, u32),
        field_cols: Box<[u32]>,
    },
}

/// Reference text as seen by `visit`, borrowed from the workbook. Collecting turns it
/// into an `Arc<str>` (an `Arc::clone` for stored formulas); checking coverage compares
/// it in place, so shared formulas and metadata strings need no temporary allocation.
#[derive(Clone, Copy)]
enum RefText<'a> {
    Formula(FormulaRef<'a>),
    Str(&'a str),
}

impl RefText<'_> {
    #[inline]
    fn to_arc(self) -> Arc<str> {
        match self {
            Self::Formula(f) => f.to_arc(),
            Self::Str(s) => s.into(),
        }
    }

    #[inline]
    fn matches(self, other: &str) -> bool {
        match self {
            Self::Formula(f) => f.matches_str(other),
            Self::Str(s) => s == other,
        }
    }
}

/// Texts recorded for one location. A location almost always has one text, but several
/// sources (or duplicate names) may share a key, so keep the set semantics exactly.
#[derive(Clone, Debug)]
enum Texts {
    One(Arc<str>),
    Many(Vec<Arc<str>>),
}

impl Texts {
    #[inline]
    fn iter(&self) -> std::slice::Iter<'_, Arc<str>> {
        match self {
            Self::One(t) => std::slice::from_ref(t).iter(),
            Self::Many(v) => v.iter(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Uses {
    entries: FxHashMap<Location, Texts>,
    extra_bytes: usize,
}

impl Uses {
    #[inline]
    fn entry_extra_bytes(loc: &Location, text: &str) -> usize {
        text.len()
            + match loc {
                Location::Name(_, name) => name.len(),
                Location::TableCalcCol(_, _, col) => col.len(),
                Location::PivotModel { field_cols, .. } => field_cols.len() * size_of::<u32>(),
                _ => 0,
            }
    }

    #[inline]
    fn insert(&mut self, loc: Location, text: RefText<'_>) {
        use std::collections::hash_map::Entry;
        match self.entries.entry(loc) {
            Entry::Vacant(slot) => {
                let text = text.to_arc();
                let extra = Self::entry_extra_bytes(slot.key(), &text);
                slot.insert(Texts::One(text));
                self.extra_bytes = self.extra_bytes.saturating_add(extra);
            }
            Entry::Occupied(mut slot) => {
                if slot.get().iter().any(|t| text.matches(t)) {
                    return;
                }
                let text = text.to_arc();
                let texts = slot.get_mut();
                let extra = text.len().saturating_add(match texts {
                    Texts::One(_) => 2 * size_of::<Arc<str>>(),
                    Texts::Many(_) => size_of::<Arc<str>>(),
                });
                match texts {
                    Texts::One(first) => *texts = Texts::Many(vec![first.clone(), text]),
                    Texts::Many(v) => v.push(text),
                }
                self.extra_bytes = self.extra_bytes.saturating_add(extra);
            }
        }
    }

    #[inline]
    fn contains(&self, loc: &Location, text: RefText<'_>) -> bool {
        self.entries
            .get(loc)
            .is_some_and(|texts| texts.iter().any(|t| text.matches(t)))
    }

    pub(super) fn covers(&self, wb: &Workbook, target: usize, op: &Shift, movement: Option<AxisMove>) -> bool {
        let mut covered = true;
        visit(wb, target, op, movement, None, None, |loc, text| {
            if !self.contains(&loc, text) {
                covered = false;
                false
            } else {
                true
            }
        });
        covered
    }

    #[inline]
    pub(super) fn bytes(&self) -> usize {
        self.entries
            .capacity()
            .saturating_mul(size_of::<(Location, Texts)>())
            .saturating_add(self.extra_bytes)
    }
}

#[inline]
fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    let first_lo = first.to_ascii_lowercase();
    let first_hi = first.to_ascii_uppercase();
    let end = haystack.len() - needle.len();
    let mut i = 0;
    while i <= end {
        let b = haystack[i];
        if (b == first_lo || b == first_hi)
            && haystack[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            return true;
        }
        i += 1;
    }
    false
}

#[inline]
fn may_mention_foreign_sheet(text: &str, target_name: &str, fast_byte_filter_ok: bool) -> bool {
    if !text.contains('!') {
        return false;
    }
    if fast_byte_filter_ok {
        contains_ascii_ci(text.as_bytes(), target_name.as_bytes())
    } else {
        true
    }
}

#[cfg(test)]
thread_local! {
    static FOREIGN_PAGE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_foreign_page_scans(count: usize) {
    FOREIGN_PAGE_SCANS.with(|c| c.set(c.get() + count));
}

#[cfg(not(test))]
#[inline]
fn note_foreign_page_scans(_count: usize) {}

/// Compact side-channel captured during `snapshot_with_mapping`'s single foreign scan so
/// `capture_after` can derive `after.reference_uses` from `after.foreign` + rare
/// inverse-only cells (such as clamped `=SUM(Sheet1!A1:A1048576)` ranges) without
/// rescanning all foreign worksheet pages a second time.
#[derive(Clone, Debug)]
pub(super) struct AfterScanHint {
    target_name: String,
    sheet_input_versions: Vec<(u64, crate::store::CellVersion)>,
    after_only_cells: Vec<(usize, u64, CellRef)>,
}

pub(super) fn collect(wb: &Workbook, target: usize, op: &Shift, movement: Option<AxisMove>) -> Uses {
    let mut uses = Uses::default();
    visit(wb, target, op, movement, None, None, |loc, text| {
        uses.insert(loc, text);
        true
    });
    uses
}

/// Single-pass foreign reference + `Uses` + inverse-candidate collector for
/// `snapshot_with_mapping`, merging the pre-edit and post-edit foreign cell scans.
pub(super) fn collect_with_foreign_and_after_hint(
    wb: &Workbook,
    target: usize,
    op: &Shift,
    movement: Option<AxisMove>,
) -> (Uses, Vec<super::ForeignReferences>, Option<Box<AfterScanHint>>) {
    let mut uses = Uses::default();
    let mut foreign = Vec::new();
    let can_hint = op.row_filter.is_none() && op.col_filter.is_none() && op.translate.is_none();
    let mut after_only_cells = Vec::new();
    let inv_spec = can_hint.then(|| {
        let mut inv_shift = op.clone();
        inv_shift.delete = !inv_shift.delete;
        let inv_movement = movement.map(AxisMove::inverse);
        let inv_tx = CoordTransform::from_shift_and_move(target, &inv_shift, inv_movement);
        (inv_shift, inv_movement, inv_tx)
    });
    let inv_arg = inv_spec
        .as_ref()
        .filter(|(_, _, tx)| !tx.is_noop())
        .map(|(sh, mv, tx)| (sh, *mv, tx, &mut after_only_cells));
    visit(wb, target, op, movement, Some(&mut foreign), inv_arg, |loc, text| {
        uses.insert(loc, text);
        true
    });
    let hint = can_hint.then(|| {
        Box::new(AfterScanHint {
            target_name: wb.sheets[target].name.clone(),
            sheet_input_versions: wb
                .sheets
                .iter()
                .map(|s| (s.identity, s.cells().input_version.clone()))
                .collect(),
            after_only_cells,
        })
    });
    (uses, foreign, hint)
}

/// Build `after.reference_uses` by reusing the foreign cells already captured in
/// `snapshot_with_mapping` (`after_foreign` + rare `after_only_cells`), falling back to a
/// full page scan only when boundaries changed (e.g. subtotals), band shifts apply, or an
/// untracked foreign sheet had its formulas mutated outside `before.foreign`.
pub(super) fn collect_after_merged(
    wb: &Workbook,
    target: usize,
    before_shift: &Shift,
    after_shift: &Shift,
    after_movement: Option<AxisMove>,
    after_foreign: &[super::ForeignReferences],
    hint: Option<&AfterScanHint>,
) -> Uses {
    let tx = CoordTransform::from_shift_and_move(target, after_shift, after_movement);
    if tx.is_noop() {
        return Uses::default();
    }
    let Some(hint) = hint else {
        return collect(wb, target, after_shift, after_movement);
    };
    let hint_valid = after_shift.at == before_shift.at
        && after_shift.row_filter.is_none()
        && after_shift.col_filter.is_none()
        && after_shift.translate.is_none()
        && wb.sheets.len() == hint.sheet_input_versions.len()
        && wb.sheets[target].name == hint.target_name
        && wb
            .sheets
            .iter()
            .zip(&hint.sheet_input_versions)
            .all(|(s, (id, _))| s.identity == *id);
    if !hint_valid {
        return collect(wb, target, after_shift, after_movement);
    }

    let mut uses = Uses::default();
    let target_name = &wb.sheets[target].name;
    let target_sid = wb.sheets[target].identity;
    let fast_filter_ok = is_fast_filter_ok(target_name);
    let mut render_buf = String::new();
    let mut rewrite_buf = Vec::new();
    let mut emit = |loc: Location, text: RefText<'_>| -> bool {
        uses.insert(loc, text);
        true
    };

    for (index, sheet) in wb.sheets.iter().enumerate() {
        if index == target {
            continue;
        }
        let own_name = sheet.name.as_str();
        let id = sheet.identity;
        let hoisted_shift = after_movement.is_none().then(|| {
            let mut sh = after_shift.clone();
            sh.target_sheet = target_name.clone();
            sh.own_sheet = sheet.name.clone();
            sh
        });
        let hoisted_ref = hoisted_shift.as_ref();

        let scope = after_foreign
            .iter()
            .find(|f| f.sheet == index && f.identity == id);
        let untracked_formula_edit = scope.is_none_or(|s| s.cells.is_empty())
            && sheet.cells().input_version != hint.sheet_input_versions[index].1;
        if untracked_formula_edit {
            let _ = scan_foreign_sheet_pages(
                sheet,
                target_name,
                own_name,
                fast_filter_ok,
                &tx,
                hoisted_ref,
                None,
                None,
                &mut emit,
            );
        } else {
            if let Some(scope) = scope {
                for (key, cell, _) in &scope.cells {
                    let Some(f_arc) = cell.formula.as_ref() else {
                        continue;
                    };
                    let text = f_arc.as_ref();
                    if may_mention_foreign_sheet(text, target_name, fast_filter_ok)
                        && tx.formula_may_be_affected(text)
                        && formula_changes_with_hoisted(
                            &tx,
                            hoisted_ref,
                            text,
                            target_name,
                            own_name,
                            &mut rewrite_buf,
                        )
                    {
                        emit(
                            Location::Cell(id, *key),
                            RefText::Formula(FormulaRef::Arc(f_arc)),
                        );
                    }
                }
            }
            for &(s_idx, s_id, key) in &hint.after_only_cells {
                if s_idx != index || s_id != id {
                    continue;
                }
                let Some(fr) = sheet.cells().formula_ref_of(key.row, key.col) else {
                    continue;
                };
                if !fr.contains_bang() {
                    continue;
                }
                let text = formula_ref_str(fr, &mut render_buf);
                if may_mention_foreign_sheet(text, target_name, fast_filter_ok)
                    && tx.formula_may_be_affected(text)
                    && formula_changes_with_hoisted(
                        &tx,
                        hoisted_ref,
                        text,
                        target_name,
                        own_name,
                        &mut rewrite_buf,
                    )
                {
                    emit(Location::Cell(id, key), RefText::Formula(fr));
                }
            }
        }

        let _ = visit_foreign_sheet_metadata(
            sheet,
            id,
            target_name,
            own_name,
            fast_filter_ok,
            &tx,
            hoisted_ref,
            &mut rewrite_buf,
            &mut emit,
        );
    }

    visit_workbook_metadata(wb, target, target_name, target_sid, &tx, &mut emit);
    uses
}

#[inline]
fn is_fast_filter_ok(target_name: &str) -> bool {
    !target_name.contains('\'')
        && target_name
            .chars()
            .all(|c| c.is_ascii() || (!c.is_uppercase() && !c.is_lowercase()))
}

#[inline]
fn formula_ref_str<'a>(fr: FormulaRef<'a>, buf: &'a mut String) -> &'a str {
    match fr {
        FormulaRef::Arc(a) => a.as_ref(),
        FormulaRef::Shared { .. } => {
            fr.render_into(buf);
            buf.as_str()
        }
    }
}

#[inline]
fn formula_changes_with_hoisted(
    tx: &CoordTransform,
    hoisted_shift: Option<&Shift>,
    text: &str,
    target_name: &str,
    own_name: &str,
    scratch: &mut Vec<u8>,
) -> bool {
    if let Some(sh) = hoisted_shift {
        let mapped = crate::refs::MappedShift {
            shift: sh,
            insertions: &[],
        };
        crate::refs::rewrite_mapped_cell_for_source_into(text, &mapped, false, scratch)
            && scratch.as_slice() != text.as_bytes()
    } else {
        tx.rewrite_formula(text, target_name, own_name) != text
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_foreign_page_cells<'p>(
    pi: u32,
    page: &'p crate::store::Page,
    target_name: &str,
    own_name: &str,
    fast_filter_ok: bool,
    tx: &CoordTransform,
    hoisted_shift: Option<&Shift>,
    inv_check: Option<(&CoordTransform, Option<&Shift>)>,
    capture_foreign: bool,
    render_buf: &mut String,
    rewrite_buf: &mut Vec<u8>,
    out: &mut Vec<(CellRef, FormulaRef<'p>, Option<crate::Cell>)>,
    after_only_out: &mut Vec<CellRef>,
) {
    for (key, view) in page.formula_cells(pi) {
        let Some(fr) = view.formula_ref() else {
            continue;
        };
        if !fr.contains_bang() {
            continue;
        }
        let text = formula_ref_str(fr, render_buf);
        if !may_mention_foreign_sheet(text, target_name, fast_filter_ok) {
            continue;
        }
        if tx.formula_may_be_affected(text)
            && formula_changes_with_hoisted(tx, hoisted_shift, text, target_name, own_name, rewrite_buf)
        {
            out.push((key, fr, capture_foreign.then(|| view.to_cell())));
        } else if let Some((inv_tx, inv_hoisted)) = inv_check
            && inv_tx.formula_may_be_affected(text)
            && formula_changes_with_hoisted(
                inv_tx,
                inv_hoisted,
                text,
                target_name,
                own_name,
                rewrite_buf,
            )
        {
            after_only_out.push(key);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_foreign_sheet_pages<'w>(
    sheet: &'w crate::Sheet,
    target_name: &str,
    own_name: &str,
    fast_filter_ok: bool,
    tx: &CoordTransform,
    hoisted_ref: Option<&Shift>,
    inv_check: Option<(&CoordTransform, Option<&Shift>, &mut Vec<CellRef>)>,
    mut foreign_cells_out: Option<&mut Vec<(CellRef, crate::Cell, bool)>>,
    emit: &mut impl FnMut(Location, RefText<'_>) -> bool,
) -> bool {
    let id = sheet.identity;
    let capture_foreign = foreign_cells_out.is_some();
    let cand_pages: Vec<(u32, &Arc<crate::store::Page>)> = sheet
        .cells()
        .iter_pages()
        .filter(|(_, p)| p.may_have_formula && p.may_have_qualified_formula)
        .collect();
    if cand_pages.is_empty() {
        return true;
    }
    note_foreign_page_scans(cand_pages.len());
    let (inv_pair, mut after_only_dst) = match inv_check {
        Some((inv_tx, inv_hoisted, dst)) => (Some((inv_tx, inv_hoisted)), Some(dst)),
        None => (None, None),
    };
    if cand_pages.len() >= 16 {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
            .min(cand_pages.len() / 4);
        let chunk_size = cand_pages.len().div_ceil(workers);
        let mut parts: Vec<Vec<(CellRef, FormulaRef<'w>, Option<crate::Cell>)>> =
            vec![Vec::new(); workers];
        let mut after_parts: Vec<Vec<CellRef>> = vec![Vec::new(); workers];
        std::thread::scope(|s| {
            for ((chunk, dst), after_dst) in cand_pages
                .chunks(chunk_size)
                .zip(parts.iter_mut())
                .zip(after_parts.iter_mut())
            {
                s.spawn(move || {
                    let mut render_buf = String::new();
                    let mut rewrite_buf = Vec::new();
                    for &(pi, page) in chunk {
                        scan_foreign_page_cells(
                            pi,
                            page,
                            target_name,
                            own_name,
                            fast_filter_ok,
                            tx,
                            hoisted_ref,
                            inv_pair,
                            capture_foreign,
                            &mut render_buf,
                            &mut rewrite_buf,
                            dst,
                            after_dst,
                        );
                    }
                });
            }
        });
        for part in parts {
            for (key, text, cell_opt) in part {
                if !emit(Location::Cell(id, key), RefText::Formula(text)) {
                    return false;
                }
                if let Some(cell) = cell_opt
                    && let Some(fc) = foreign_cells_out.as_deref_mut()
                {
                    let dyn_decl = sheet.is_declared_dynamic_formula(key.row, key.col);
                    fc.push((key, cell, dyn_decl));
                }
            }
        }
        if let Some(dst) = after_only_dst.as_deref_mut() {
            for ap in after_parts {
                dst.extend(ap);
            }
        }
    } else {
        let mut render_buf = String::new();
        let mut rewrite_buf = Vec::new();
        let mut buf = Vec::new();
        let mut after_buf = Vec::new();
        for &(pi, page) in &cand_pages {
            buf.clear();
            after_buf.clear();
            scan_foreign_page_cells(
                pi,
                page,
                target_name,
                own_name,
                fast_filter_ok,
                tx,
                hoisted_ref,
                inv_pair,
                capture_foreign,
                &mut render_buf,
                &mut rewrite_buf,
                &mut buf,
                &mut after_buf,
            );
            for (key, text, cell_opt) in buf.drain(..) {
                if !emit(Location::Cell(id, key), RefText::Formula(text)) {
                    return false;
                }
                if let Some(cell) = cell_opt
                    && let Some(fc) = foreign_cells_out.as_deref_mut()
                {
                    let dyn_decl = sheet.is_declared_dynamic_formula(key.row, key.col);
                    fc.push((key, cell, dyn_decl));
                }
            }
            if let Some(dst) = after_only_dst.as_deref_mut() {
                dst.extend(after_buf.drain(..));
            }
        }
    }
    true
}

struct ForeignMetaFlags {
    dv: bool,
    cf: bool,
    tables: bool,
    charts: bool,
    textboxes: bool,
    hyperlinks: bool,
    sparklines: bool,
}

#[allow(clippy::too_many_arguments)]
fn visit_foreign_sheet_metadata(
    sheet: &crate::Sheet,
    id: u64,
    target_name: &str,
    own_name: &str,
    fast_filter_ok: bool,
    tx: &CoordTransform,
    hoisted_ref: Option<&Shift>,
    rewrite_buf: &mut Vec<u8>,
    emit: &mut impl FnMut(Location, RefText<'_>) -> bool,
) -> Option<ForeignMetaFlags> {
    let mut changes = |text: &str| {
        may_mention_foreign_sheet(text, target_name, fast_filter_ok)
            && tx.formula_may_be_affected(text)
            && formula_changes_with_hoisted(tx, hoisted_ref, text, target_name, own_name, rewrite_buf)
    };
    let mut dv_changed = false;
    for (i, dv) in sheet.dv.iter().enumerate() {
        if changes(&dv.f1) {
            if !emit(Location::Validation(id, i, 0), RefText::Str(&dv.f1)) {
                return None;
            }
            dv_changed = true;
        }
        if changes(&dv.f2) {
            if !emit(Location::Validation(id, i, 1), RefText::Str(&dv.f2)) {
                return None;
            }
            dv_changed = true;
        }
    }
    let mut cf_changed = false;
    let mut aborted = false;
    for (i, block) in sheet.cf.blocks.iter().enumerate() {
        for (j, rule) in block.rules.iter().enumerate() {
            rule.kind.visit_formulas(|slot, text| {
                if !aborted && changes(text) {
                    if !emit(Location::Condition(id, i, j, slot), RefText::Str(text)) {
                        aborted = true;
                    } else {
                        cf_changed = true;
                    }
                }
            });
            if aborted {
                return None;
            }
        }
    }
    let mut tables_changed = false;
    for (ti, table) in sheet.tables.iter().enumerate() {
        for (col, formula) in &table.calculated_columns {
            if changes(formula) {
                if !emit(Location::TableCalcCol(id, ti, col.clone()), RefText::Str(formula)) {
                    return None;
                }
                tables_changed = true;
            }
        }
    }
    let mut charts_changed = false;
    for (i, chart) in sheet.charts.iter().enumerate() {
        for (j, series) in chart.series.iter().enumerate() {
            for (k, text) in [
                &series.name_ref,
                &series.cat_ref,
                &series.val_ref,
                &series.size_ref,
            ]
            .into_iter()
            .enumerate()
            {
                if !text.is_empty() && changes(text) {
                    if !emit(Location::Chart(id, i, j, k), RefText::Str(text)) {
                        return None;
                    }
                    charts_changed = true;
                }
            }
            for (ei, raw) in series.raw_custom_err_bars.iter().enumerate() {
                if may_mention_foreign_sheet(raw, target_name, fast_filter_ok) {
                    for (fi, f) in
                        crate::charts::extract_xml_fragment_formulas(raw, "numRef")
                            .into_iter()
                            .enumerate()
                    {
                        if changes(&f) {
                            if !emit(
                                Location::ChartRawErrBar(id, i, j, ei, fi),
                                RefText::Str(&f),
                            ) {
                                return None;
                            }
                            charts_changed = true;
                        }
                    }
                }
            }
            if !series.raw_ser_ext.is_empty()
                && series.raw_ser_ext.contains("datalabelsRange")
                && may_mention_foreign_sheet(&series.raw_ser_ext, target_name, fast_filter_ok)
            {
                for (fi, f) in crate::charts::extract_xml_fragment_formulas(
                    &series.raw_ser_ext,
                    "datalabelsRange",
                )
                .into_iter()
                .enumerate()
                {
                    if changes(&f) {
                        if !emit(Location::ChartRawExt(id, i, j, fi), RefText::Str(&f)) {
                            return None;
                        }
                        charts_changed = true;
                    }
                }
            }
        }
        if !chart.source_range.is_empty() && changes(&chart.source_range) {
            if !emit(Location::ChartSource(id, i), RefText::Str(&chart.source_range)) {
                return None;
            }
            charts_changed = true;
        }
        for (slot, text) in [
            (0u8, &chart.title_ref),
            (1u8, &chart.x_axis.title_ref),
            (2u8, &chart.y_axis.title_ref),
            (3u8, &chart.y2_axis.title_ref),
        ] {
            if !text.is_empty() && changes(text) {
                if !emit(Location::ChartTitle(id, i, slot), RefText::Str(text)) {
                    return None;
                }
                charts_changed = true;
            }
        }
        for (ei, text) in chart.extra_refs.iter().enumerate() {
            if !text.is_empty() && changes(text) {
                if !emit(Location::ChartExtraRef(id, i, ei), RefText::Str(text)) {
                    return None;
                }
                charts_changed = true;
            }
        }
    }
    let mut textboxes_changed = false;
    for (ti, tb) in sheet.textboxes.iter().enumerate() {
        if !tb.textlink.is_empty() && changes(&tb.textlink) {
            if !emit(Location::TextBoxLink(id, ti), RefText::Str(&tb.textlink)) {
                return None;
            }
            textboxes_changed = true;
        }
    }
    let mut hyperlinks_changed = false;
    if tx.band().is_none() {
        for (&(row, col), link) in sheet.hyperlinks.iter() {
            if !link.external
                && link.target.is_empty()
                && !link.location.is_empty()
                && crate::transform::internal_link_location_affected_for_target(
                    &link.location,
                    target_name,
                    false,
                    tx,
                )
            {
                if !emit(Location::Hyperlink(id, row, col), RefText::Str(&link.location)) {
                    return None;
                }
                hyperlinks_changed = true;
            }
        }
    }
    let mut sparklines_ref_target = false;
    for sp in &sheet.sparklines {
        let same_source = sp
            .source_sheet
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(target_name));
        if same_source && tx.rect_changes(sp.rect) {
            sparklines_ref_target = true;
            if !emit(Location::Spark(id, sp.r, sp.c, sp.rect), RefText::Str("")) {
                return None;
            }
        }
    }
    Some(ForeignMetaFlags {
        dv: dv_changed,
        cf: cf_changed,
        tables: tables_changed,
        charts: charts_changed,
        textboxes: textboxes_changed,
        hyperlinks: hyperlinks_changed,
        sparklines: sparklines_ref_target,
    })
}

fn visit_workbook_metadata(
    wb: &Workbook,
    target: usize,
    target_name: &str,
    target_sid: u64,
    tx: &CoordTransform,
    emit: &mut impl FnMut(Location, RefText<'_>) -> bool,
) {
    let axis = tx.axis();
    let whole_axis_col = axis == Axis::Col && tx.band().is_none();
    let index_changes = |pos: u32| tx.map_index(pos) != Some(pos);
    for (name, scope, text) in &wb.names {
        let own_name = scope
            .and_then(|i| wb.sheets.get(i))
            .map(|s| s.name.as_str())
            .unwrap_or("");
        if tx.rewrite_formula(text, target_name, own_name) != *text
            && !emit(Location::Name(*scope, name.clone()), RefText::Str(text))
        {
            return;
        }
    }
    for p in &wb.pivots {
        let is_src = p.source_sheet_id == Some(target_sid)
            || p.source_sheet.eq_ignore_ascii_case(target_name);
        let is_tgt = p.target_sheet == target;
        if !is_src && !is_tgt {
            continue;
        }
        let src_changes = is_src
            && (tx.rect_changes(p.spec.source)
                || (whole_axis_col
                    && (p.spec.rows.iter().any(|f| index_changes(f.col))
                        || p.spec.cols.iter().any(|f| index_changes(f.col))
                        || p.spec.values.iter().any(|f| {
                            index_changes(f.col)
                                || f.base.as_ref().is_some_and(|(bc, _)| index_changes(*bc))
                        })
                        || p.spec.filters.iter().any(|f| index_changes(f.col))
                        || p.options.slicers.iter().any(|s| index_changes(s.col)))));
        let tgt_changes = is_tgt
            && (tx.rect_changes(p.rect) || tx.map_cell(p.anchor.0, p.anchor.1) != Some(p.anchor));
        if src_changes || tgt_changes {
            let mut field_cols = Vec::new();
            if whole_axis_col && is_src {
                field_cols.extend(p.spec.rows.iter().map(|f| f.col));
                field_cols.extend(p.spec.cols.iter().map(|f| f.col));
                for v in &p.spec.values {
                    field_cols.push(v.col);
                    if let Some((bc, _)) = &v.base {
                        field_cols.push(*bc);
                    }
                }
                field_cols.extend(p.spec.filters.iter().map(|f| f.col));
                field_cols.extend(p.options.slicers.iter().map(|s| s.col));
            }
            if !emit(
                Location::PivotModel {
                    id: p.id,
                    target_sheet: p.target_sheet,
                    anchor: p.anchor,
                    rect: p.rect,
                    source: p.spec.source,
                    field_cols: field_cols.into_boxed_slice(),
                },
                RefText::Str(&p.source_sheet),
            ) {
                return;
            }
        }
    }
    for source in &wb.sources {
        if matches!(source.kind, crate::external::Kind::Unbound(_)) {
            continue;
        }
        if source
            .target_sheet
            .as_ref()
            .is_none_or(|name| name.eq_ignore_ascii_case(target_name))
            && tx.rect_changes(source.destination_rect())
            && !emit(
                Location::SourceDestination(source.at, source.rows, source.cols),
                RefText::Str(&source.name),
            )
        {
            return;
        }
        if let crate::external::Kind::Internal { sheet, rect } = &source.kind
            && sheet.eq_ignore_ascii_case(target_name)
            && tx.rect_changes(*rect)
            && !emit(Location::Source(*rect), RefText::Str(&source.name))
        {
            return;
        }
    }
}

fn visit<'w>(
    wb: &'w Workbook,
    target: usize,
    op: &Shift,
    movement: Option<AxisMove>,
    mut foreign_out: Option<&mut Vec<super::ForeignReferences>>,
    mut inv_after: Option<(
        &Shift,
        Option<AxisMove>,
        &CoordTransform,
        &mut Vec<(usize, u64, CellRef)>,
    )>,
    mut emit: impl FnMut(Location, RefText<'_>) -> bool,
) {
    let tx = CoordTransform::from_shift_and_move(target, op, movement);
    if tx.is_noop() {
        return;
    }
    let target_name = &wb.sheets[target].name;
    let target_sid = wb.sheets[target].identity;
    let fast_filter_ok = is_fast_filter_ok(target_name);
    let mut rewrite_buf = Vec::new();
    let mut sheet_after_only = Vec::new();

    for (index, sheet) in wb.sheets.iter().enumerate() {
        if index == target {
            continue;
        }
        let own_name = sheet.name.as_str();
        let id = sheet.identity;
        // Hoist `Shift` once per foreign sheet when `movement.is_none()` to eliminate
        // 2 heap `String` allocations (`target_sheet`/`own_sheet`) per formula!
        let hoisted_shift = movement.is_none().then(|| {
            let mut sh = op.clone();
            sh.target_sheet = target_name.clone();
            sh.own_sheet = sheet.name.clone();
            sh
        });
        let hoisted_ref = hoisted_shift.as_ref();
        let hoisted_inv = inv_after.as_ref().and_then(|(inv_sh, inv_mv, _, _)| {
            inv_mv.is_none().then(|| {
                let mut sh = (*inv_sh).clone();
                sh.target_sheet = target_name.clone();
                sh.own_sheet = sheet.name.clone();
                sh
            })
        });
        sheet_after_only.clear();
        let mut foreign_cells = Vec::new();
        let inv_check = inv_after
            .as_ref()
            .map(|(_, _, inv_tx, _)| (*inv_tx, hoisted_inv.as_ref(), &mut sheet_after_only));
        if !scan_foreign_sheet_pages(
            sheet,
            target_name,
            own_name,
            fast_filter_ok,
            &tx,
            hoisted_ref,
            inv_check,
            foreign_out.is_some().then_some(&mut foreign_cells),
            &mut emit,
        ) {
            return;
        }
        if let Some((_, _, _, all_after_only)) = inv_after.as_mut() {
            for key in sheet_after_only.drain(..) {
                all_after_only.push((index, id, key));
            }
        }
        let Some(meta) = visit_foreign_sheet_metadata(
            sheet,
            id,
            target_name,
            own_name,
            fast_filter_ok,
            &tx,
            hoisted_ref,
            &mut rewrite_buf,
            &mut emit,
        ) else {
            return;
        };
        if let Some(out) = foreign_out.as_deref_mut() {
            let cf = meta.cf.then(|| sheet.cf.clone());
            let dv = meta.dv.then(|| sheet.dv.clone());
            let tables = meta.tables.then(|| sheet.tables.clone());
            let charts = meta.charts.then(|| sheet.charts.clone());
            let textboxes = meta.textboxes.then(|| sheet.textboxes.clone());
            let sparklines = meta.sparklines.then(|| sheet.sparklines.clone());
            let hyperlinks = meta.hyperlinks.then(|| sheet.hyperlinks.clone());
            if !foreign_cells.is_empty()
                || cf.is_some()
                || dv.is_some()
                || tables.is_some()
                || charts.is_some()
                || textboxes.is_some()
                || sparklines.is_some()
                || hyperlinks.is_some()
            {
                out.push(super::ForeignReferences {
                    sheet: index,
                    identity: id,
                    cells: foreign_cells,
                    cf,
                    dv,
                    tables,
                    charts,
                    textboxes,
                    sparklines,
                    hyperlinks,
                });
            }
        }
    }
    visit_workbook_metadata(wb, target, target_name, target_sid, &tx, &mut emit);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Value, model::Sheet, sort_filter::FxHashSet};

    /// The previous representation: an exact `(Location, text)` set built from owned texts.
    fn legacy_set(wb: &Workbook, op: &Shift) -> FxHashSet<(Location, Arc<str>)> {
        let mut set = FxHashSet::default();
        visit(wb, 0, op, None, None, None, |loc, text| {
            set.insert((loc, text.to_arc()));
            true
        });
        set
    }

    fn legacy_covers(set: &FxHashSet<(Location, Arc<str>)>, wb: &Workbook, op: &Shift) -> bool {
        let mut covered = true;
        visit(wb, 0, op, None, None, None, |loc, text| {
            covered = set.contains(&(loc, text.to_arc()));
            covered
        });
        covered
    }

    fn source(name: &str) -> crate::external::Source {
        crate::external::Source {
            name: name.into(),
            kind: crate::external::Kind::Internal { sheet: "Sheet1".into(), rect: (3, 0, 30, 0) },
            at: (0, 5),
            target_sheet: Some("Sheet2".into()),
            rows: 0,
            cols: 0,
            csv_opts: None,
        }
    }

    fn workbook() -> Workbook {
        let mut wb = Workbook::new_blank();
        let mut other = Sheet::new("Sheet2");
        other.identity = wb.sheets[0].identity.wrapping_add(1);
        other.set(0, 0, Cell { value: Value::Empty, formula: Some("=Sheet1!A10".into()) });
        let shared_tpl = Arc::new(crate::refs::SharedFormulaTemplate::compile_normalized("=Sheet1!A2*2"));
        for r in 1..=300u32 {
            other.set_loaded_shared_formula(r, 1, Value::Empty, Arc::clone(&shared_tpl), (r - 1) as i32, 0);
        }
        wb.sheets.push(other);
        wb.names.push(("Rng".into(), None, "Sheet1!$A$5:$A$20".into()));
        // Two bindings reading the same range share one `Location::Source` key.
        wb.sources.push(source("q1"));
        wb.sources.push(source("q2"));
        wb
    }

    #[test]
    fn borrowed_coverage_matches_the_owned_set_semantics() {
        let op = crate::structural::Structural::InsertRows { at: 4, n: 2 }.reference_shift();
        let wb = workbook();
        assert!(
            wb.sheets[1].cells().formula_ref_of(200, 1).is_some_and(|f| f.is_shared()),
            "the filled column must exercise template-backed shared formulas"
        );
        let uses = collect(&wb, 0, &op, None);
        let set = legacy_set(&wb, &op);
        let recorded: usize = uses.entries.values().map(|t| t.iter().count()).sum();
        assert_eq!(recorded, set.len());
        assert!(set.iter().all(|(loc, text)| uses.contains(loc, RefText::Str(text))));
        assert!(uses.entries.values().any(|t| matches!(t, Texts::Many(v) if v.len() == 2)));
        assert!(uses.covers(&wb, 0, &op, None));

        let mutations: [(&str, fn(&mut Workbook), bool); 6] = [
            ("shared formula retyped", |wb| {
                wb.sheets[1].set(150, 1, Cell { value: Value::Empty, formula: Some("=Sheet1!A99*2".into()) });
            }, false),
            ("new reference entered", |wb| {
                wb.sheets[1].set(0, 7, Cell { value: Value::Empty, formula: Some("=Sheet1!B50".into()) });
            }, false),
            ("unaffected reference entered", |wb| {
                wb.sheets[1].set(0, 8, Cell { value: Value::Empty, formula: Some("=Sheet1!B2".into()) });
            }, true),
            ("colliding source renamed", |wb| wb.sources[1].name = "q3".into(), false),
            ("colliding source removed", |wb| { wb.sources.remove(0); }, true),
            ("name redefined", |wb| wb.names[0].2 = "Sheet1!$A$6:$A$20".into(), false),
        ];
        for (label, mutate, expected) in mutations {
            let mut live = wb.clone();
            mutate(&mut live);
            assert_eq!(legacy_covers(&set, &live, &op), expected, "{label}: legacy");
            assert_eq!(uses.covers(&live, 0, &op, None), expected, "{label}: borrowed");
        }
    }

    fn uses_as_set(uses: &Uses) -> FxHashSet<(Location, Arc<str>)> {
        let mut out = FxHashSet::default();
        for (loc, texts) in &uses.entries {
            for t in texts.iter() {
                out.insert((loc.clone(), Arc::clone(t)));
            }
        }
        out
    }

    fn rich_workbook() -> Workbook {
        let mut wb = workbook();
        // Add clamped full-column and full-row ranges (unchanged by insert, changed by delete!)
        // plus multi-page shared formulas and an unrelated foreign sheet.
        {
            let s2 = &mut wb.sheets[1];
            s2.set(0, 3, Cell { value: Value::Empty, formula: Some("=SUM(Sheet1!A1:A1048576)".into()) });
            s2.set(0, 4, Cell { value: Value::Empty, formula: Some("=SUM(Sheet1!A1:XFD1)".into()) });
            s2.set(0, 5, Cell { value: Value::Empty, formula: Some("=Sheet1!A1+Sheet1!B2".into()) });
            s2.set(0, 6, Cell { value: Value::Empty, formula: Some("=Sheet1!C10:E20".into()) });
            for p in 1..6u32 {
                let row = p * crate::store::PAGE_ROWS + 2;
                s2.set(row, 2, Cell { value: Value::Empty, formula: Some("=Sheet1!A12".into()) });
            }
        }
        let mut s3 = Sheet::new("Sheet3");
        s3.identity = wb.sheets[1].identity.wrapping_add(1);
        for p in 0..4u32 {
            let row = p * crate::store::PAGE_ROWS;
            s3.set(row, 0, Cell { value: Value::Empty, formula: Some("=Sheet2!A1".into()) });
        }
        wb.sheets.push(s3);
        wb
    }

    #[test]
    fn merged_capture_after_matches_full_scan_and_skips_foreign_page_rescan() {
        use crate::structural::{Structural, apply_structural_wb};
        let ops = [
            ("insert_rows", Structural::InsertRows { at: 4, n: 2 }),
            ("delete_rows", Structural::DeleteRows { at: 4, n: 2 }),
            ("insert_cols", Structural::InsertCols { at: 2, n: 2 }),
            ("delete_cols", Structural::DeleteCols { at: 2, n: 2 }),
        ];
        for (label, op) in ops {
            let mut wb = rich_workbook();
            FOREIGN_PAGE_SCANS.with(|c| c.set(0));
            let before = super::super::snapshot_structure(&wb, 0, &op);
            let before_scans = FOREIGN_PAGE_SCANS.with(|c| c.get());
            assert!(before_scans > 0, "{label}: snapshot_structure must scan foreign pages");

            apply_structural_wb(&mut wb, 0, &op);

            FOREIGN_PAGE_SCANS.with(|c| c.set(0));
            let after = before.capture_after(&wb);
            let after_scans = FOREIGN_PAGE_SCANS.with(|c| c.get());
            assert_eq!(
                after_scans, 0,
                "{label}: merged capture_after must scan 0 foreign pages, scanned {after_scans}"
            );

            let oracle = collect(&wb, 0, &after.shift, after.movement);
            assert_eq!(
                uses_as_set(&after.reference_uses),
                uses_as_set(&oracle),
                "{label}: merged after.reference_uses must exactly match full collect()"
            );

            // Undo & redo round-trip with reference guard checks.
            let mut stack = super::super::UndoStack::new();
            stack.push_structure(label, before, after, (0, 0, 0));
            // Adding a new live reference after the edit must be rejected by undo's covers() check.
            let mut tampered = wb.clone();
            tampered.sheets[1].set(50, 9, Cell { value: Value::Empty, formula: Some("=Sheet1!D20".into()) });
            assert!(
                stack.undo_workbook(&mut tampered, |_, _, _, _| true).is_none(),
                "{label}: undo must reject when an untracked foreign reference was added"
            );
            // Untampered workbook undoes and redoes cleanly.
            assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some(), "{label}: undo");
            assert!(stack.redo_workbook(&mut wb, |_, _, _, _| true).is_some(), "{label}: redo");
        }

        // Also verify AxisPermute (move rows) skips rescan and matches full oracle.
        let mut wb_mv = rich_workbook();
        let mv = AxisMove::from_drop(Axis::Row, 2, 3, 12).unwrap();
        let before_mv = super::super::snapshot_axis_permute(&wb_mv, 0, mv);
        wb_mv.sheets[0].move_axis_inner(mv, false);
        CoordTransform::from_raw_axis_move(0, mv).apply_workbook_references(&mut wb_mv);
        FOREIGN_PAGE_SCANS.with(|c| c.set(0));
        let after_mv = before_mv.capture_after(&wb_mv);
        assert_eq!(FOREIGN_PAGE_SCANS.with(|c| c.get()), 0, "axis move capture_after must scan 0 foreign pages");
        let oracle_mv = collect(&wb_mv, 0, &after_mv.shift, after_mv.movement);
        assert_eq!(uses_as_set(&after_mv.reference_uses), uses_as_set(&oracle_mv));

        // Also verify `include_foreign_move_changes` (insert-and-move) matches full oracle with 0 rescan.
        let mut wb_im = rich_workbook();
        let orig_im = wb_im.clone();
        let ins_op = Structural::InsertRows { at: 10, n: 2 };
        let mut before_im = super::super::snapshot_structure(&orig_im, 0, &ins_op);
        apply_structural_wb(&mut wb_im, 0, &ins_op);
        // Simulate moving Sheet1!A1 (above `at = 10`) to Sheet1!A11, rewriting Sheet2!F1 (`=Sheet1!A1+Sheet1!B2`).
        wb_im.sheets[1].set(0, 5, Cell { value: Value::Empty, formula: Some("=Sheet1!A11+Sheet1!B2".into()) });
        before_im.include_foreign_move_changes(&orig_im, &wb_im);
        FOREIGN_PAGE_SCANS.with(|c| c.set(0));
        let after_im = before_im.capture_after(&wb_im);
        assert_eq!(FOREIGN_PAGE_SCANS.with(|c| c.get()), 0, "insert-and-move capture_after must scan 0 foreign pages");
        let oracle_im = collect(&wb_im, 0, &after_im.shift, after_im.movement);
        assert_eq!(uses_as_set(&after_im.reference_uses), uses_as_set(&oracle_im));
    }
}
