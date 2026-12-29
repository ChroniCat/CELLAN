//! Whole-axis insertion is a structural operation. Shape and declarations still
//! use the ordinary clipboard's capture and mapping; the structural history owns
//! both sheets. Never infer a tail from its cached numeric value.
use super::{
    CellTransferPlan, CellTransferPolicy, CopiedGroup, CopiedSpills, MAX_COLS, MAX_ROWS,
    MappedRows, PasteSpills, Rect, SourceAxis, TransferOpKind,
};
use crate::model::{CellRef, CellSet, Sheet};
use std::collections::HashSet;

/// Supplement to CopiedSpills for the insert-copied-rows/columns command only.
/// Axis styles and the style table are CoW. Keep them also for the eager
/// multi-area clipboard, whose matrix stores only effective cell style IDs.
pub struct AxisCopy {
    pub styles: crate::style::StyleTable,
    pub rows: crate::layout::AxisStyles,
    pub cols: crate::layout::AxisStyles,
    pub eager_explicit: Option<crate::model::CellJournal>,
    clipped: HashSet<CellRef>,
    incomplete: bool,
    uncertain: bool,
}

impl AxisCopy {
    pub fn capture(
        source: &Sheet,
        styles: &crate::style::StyleTable,
        (r1, c1, r2, c2): Rect,
        rows: Option<&[u32]>,
        cols: Option<&[u32]>,
        complete: Option<&CopiedSpills>,
        multi: bool,
    ) -> Option<Box<Self>> {
        let is_row = c1 == 0 && c2 == MAX_COLS - 1;
        let is_col = r1 == 0 && r2 == MAX_ROWS - 1;
        if is_row == is_col {
            return None;
        }
        // The multi-area eager matrix already exists (bounded at 200k).
        // Retain only its explicit coordinates. Do not expand the default style
        // on 16,384 blank cells, or rescan rows hidden in the source gaps.
        let eager_explicit = (multi && is_row).then(|| {
            let mut keys = crate::model::CellJournal::default();
            for &r in rows.unwrap_or_default() {
                source
                    .styles
                    .visit_rect_style_runs((r, c1, r, c2), |col, first, last, _| {
                        keys.insert_rect(first, col, last, col);
                        std::ops::ControlFlow::Continue(())
                    });
            }
            keys
        });
        let mut result = Self {
            eager_explicit,
            rows: source.row_styles.clone(),
            cols: source.col_styles.clone(),
            styles: styles.clone(),
            clipped: HashSet::new(),
            incomplete: false,
            uncertain: false,
        };
        if source.arrays.is_empty()
            && source.spill_shapes.len() == complete.map_or(0, |s| s.0.len())
        {
            return Some(Box::new(result));
        }
        let (lo, hi, selected) = if is_col {
            (c1, c2, cols)
        } else {
            (r1, r2, rows)
        };
        // Complete groups were already checked by the ordinary copy classifier.
        let intact: HashSet<_> = complete
            .into_iter()
            .flat_map(|s| &s.0)
            .map(|g| g.anchor())
            .collect();
        let mut inspect = |a: CellRef, end: u32| {
            if intact.contains(&a) {
                return;
            }
            let start = if is_col { a.col } else { a.row };
            let (touches, owns, full) = if let Some(selection) = selected {
                let first = selection.partition_point(|&v| v < start);
                let item = selection.get(first);
                let last = first.saturating_add(end.saturating_sub(start) as usize);
                (
                    item.is_some_and(|&v| v <= end),
                    item == Some(&start),
                    item == Some(&start) && selection.get(last) == Some(&end),
                )
            } else {
                (
                    lo <= end && hi >= start,
                    (lo..=hi).contains(&start),
                    lo <= start && end <= hi,
                )
            };
            // Partial groups can be copied as displayed cells. Cutting would
            // remove the producer or split its footprint, including hidden rows.
            result.incomplete |= touches;
            if owns {
                if full && !source.is_formula_hidden(styles, a.row, a.col) {
                    // No proof that every tail still belongs to this producer.
                    // Never turn a whole formula or a typed obstruction into cache.
                    result.uncertain = true;
                } else {
                    result.clipped.insert(a);
                }
            }
        };
        for (&a, &(h, w)) in source.spill_shapes.iter() {
            if h == 0 || w == 0 || (h == 1 && w == 1) {
                continue;
            }
            inspect(
                a,
                if is_col {
                    a.col.saturating_add(w - 1)
                } else {
                    a.row.saturating_add(h - 1)
                },
            );
        }
        for &(a, (_, _, b, d)) in &source.arrays {
            inspect(a, if is_col { d } else { b });
        }
        Some(Box::new(result))
    }

    pub fn value_only(&self, row: u32, col: u32) -> bool {
        !self.clipped.is_empty() && self.clipped.contains(&CellRef::new(row, col))
    }

    pub fn partial_copy(&self) -> bool {
        self.incomplete
    }

    pub fn can_insert(&self, cut: bool) -> bool {
        !self.uncertain && !(cut && self.incomplete)
    }
}

/// Only the aligned destination geometry survives past preflight. Cached cells
/// still travel with the original sparse payload, including manual calculation.
#[derive(Clone, Debug, Default)]
pub struct AxisInputs {
    groups: Vec<CopiedGroup>,
    declarations: Vec<CellRef>,
}

impl AxisInputs {
    pub fn project(
        groups: Option<&CopiedSpills>,
        declarations: &CellSet<(u32, u32)>,
        src: Option<usize>,
        dst: usize,
        cut: bool,
        (r, c, b, d): Rect,
        rows: Option<&[u32]>,
        cols: Option<&[u32]>,
        is_col: bool,
        target: u32,
    ) -> Option<Self> {
        let mut result = Self::default();
        let (top, left) = if is_col { (0, target) } else { (target, 0) };
        if let Some(groups) = groups {
            let ys = SourceAxis::from_bounds_and_explicit(r, b, rows);
            let xs = SourceAxis::from_bounds_and_explicit(c, d, cols);
            let (h, w) = (ys.len(), xs.len());
            let plan = CellTransferPlan::new(
                CellTransferPolicy::for_op(TransferOpKind::for_paste(cut, false, false)),
                src,
                dst,
                ys,
                xs,
                h,
                w,
                1,
                1,
                MappedRows::contiguous(top, h)?,
                left,
                false,
                false,
                None,
            );
            result.groups = groups.aligned(&plan)?.0;
            if result.groups.len() != groups.0.len() {
                return None;
            }
        }
        for &(dy, dx) in declarations.iter() {
            result
                .declarations
                .push(CellRef::new(top.checked_add(dy)?, left.checked_add(dx)?));
        }
        Some(result)
    }

    pub(crate) fn fits(&self, is_col: bool, at: u32, count: u32) -> bool {
        let covers = |r, c| {
            let axis: u32 = if is_col { c } else { r };
            r < MAX_ROWS && c < MAX_COLS && axis >= at && axis - at < count
        };
        self.groups.iter().all(|g| {
            let (r, c, b, d) = g.rect;
            covers(r, c) && covers(b, d)
        }) && self.declarations.iter().all(|k| covers(k.row, k.col))
    }

    // The normal cut receipt already verifies cell text/amounts and styles.
    // A generated 2 overwritten by a literal 2 must nevertheless fail here.
    pub(crate) fn cut_still_owned(
        &self,
        source: &Sheet,
        is_col: bool,
        at: u32,
        indices: &[u32],
        selected: &HashSet<u32>,
    ) -> bool {
        if self.groups.is_empty() && source.spilled.is_empty() && source.spill_shapes.is_empty() {
            return true;
        }
        let mut tails = 0u64;
        for g in &self.groups {
            let (r, c, b, d) = g.rect;
            let (first, last) = if is_col { (c, d) } else { (r, b) };
            let Some(&i) = indices.get((first - at) as usize) else {
                return false;
            };
            let Some(&j) = indices.get((last - at) as usize) else {
                return false;
            };
            if j.checked_sub(i) != Some(last - first) {
                return false;
            }
            let original = CopiedGroup {
                rect: if is_col { (r, i, b, j) } else { (i, c, j, d) },
                ..*g
            };
            if g.fixed && !source.arrays.contains(&(original.anchor(), original.rect)) {
                return false;
            }
            if !g.cached {
                continue;
            }
            if source.spill_shapes.get(&original.anchor()) != Some(&g.shape())
                || !original.tails().all(|k| source.spilled.contains(&k))
            {
                return false;
            }
            let (h, w) = g.shape();
            tails += u64::from(h) * u64::from(w) - 1;
        }
        // Check both directions, including new producers growing outside the
        // cut. For a small cut on a sheet with many spills, inspect only that
        // band, never the entire result cache. Cut size is bounded by the UI.
        let span = if is_col { MAX_ROWS } else { MAX_COLS };
        let area = selected.len().saturating_mul(span as usize);
        let in_band = |k: &CellRef| selected.contains(&if is_col { k.col } else { k.row });
        let in_cells = |test: &dyn Fn(&CellRef) -> bool| {
            selected
                .iter()
                .map(|&v| {
                    (0..span)
                        .filter(|&w| {
                            let k = if is_col {
                                CellRef::new(w, v)
                            } else {
                                CellRef::new(v, w)
                            };
                            test(&k)
                        })
                        .count()
                })
                .sum::<usize>()
        };
        let multi = |&(h, w): &(u32, u32)| h > 1 || w > 1;
        let heads = if source.spill_shapes.len() > area {
            in_cells(&|k| source.spill_shapes.get(k).is_some_and(multi))
        } else {
            source
                .spill_shapes
                .iter()
                .filter(|(k, shape)| in_band(k) && multi(shape))
                .count()
        };
        let derived = if source.spilled.len() > area {
            in_cells(&|k| source.spilled.contains(k))
        } else {
            source.spilled.iter().filter(|k| in_band(k)).count()
        };
        heads == self.groups.iter().filter(|g| g.cached).count() && derived as u64 == tails
    }

    pub(crate) fn install(self, sheet: &mut Sheet) {
        for key in self.declarations {
            // This is a no-op for a value-only, hidden or clipped producer.
            sheet.set_dynamic_formula_declaration(key.row, key.col, true);
        }
        if self.groups.iter().any(|g| g.fixed) {
            sheet.arrays.extend(
                self.groups
                    .iter()
                    .filter(|g| g.fixed)
                    .map(|g| (g.anchor(), g.rect)),
            );
            sheet.arrays = crate::peer_meta::canonical_legacy_arrays(&sheet.arrays);
        }
        PasteSpills(self.groups).bind_written_results(sheet);
    }
}

impl AxisInputs {
    /// After target insertion, before any payload write or source clear. Source
    /// formulas already include the insertion's displacement. Do not transform
    /// the final destination reference through this displacement again.
    pub(crate) fn retarget_cut(
        wb: &mut crate::model::Workbook,
        history: &mut crate::undo::StructureSnapshot,
        src: usize,
        dst: usize,
        indices: &[u32],
        at: u32,
        columns: bool,
        writes: &mut [crate::tx::StyledCellWrite],
    ) {
        let source = &wb.sheets[src];
        let destination = &wb.sheets[dst];
        let map = |formula: &str, owner: &str, moving| {
            crate::refs::relocate_inserted_axis(
                formula,
                owner,
                &source.name,
                &destination.name,
                indices,
                at,
                columns,
                moving,
            )
        };
        let moved = |key: CellRef| -> Option<CellRef> {
            let i = indices.binary_search(&if columns { key.col } else { key.row }).ok()? as u32;
            Some(if columns { CellRef::new(key.row, at + i) } else { CellRef::new(at + i, key.col) })
        };
        for w in writes {
            let Some(cell) = w.cell.as_mut().filter(|c| c.formula.is_some()) else {
                continue;
            };
            let pos = if columns { w.col } else { w.row };
            let old = indices[(pos - at) as usize];
            let (r, c) = if columns { (w.row, old) } else { (old, w.col) };
            if let Some(view) = source.get_view(r, c)
                && let Some(formula) = view.formula_ref()
            {
                cell.formula = Some(map(&formula.as_cow(), &source.name, true).into());
            }
        }
        let changed = crate::Workbook::moved_observers(&wb.sheets, src, |si, key, text, owner| {
            (si != src || moved(key).is_none()).then(|| map(text, owner, false))
        });
        history.include_cut_formula_sources(wb, &changed);
        wb.apply_move_formula_rewrites(&changed);

        let [source, destination] = wb
            .sheets
            .get_disjoint_mut([src, dst])
            .expect("preflight checked both sheets and distinct indices");
        let notes = source.notes.keys().filter_map(|&k| Some((k, moved(k)?))).collect::<Vec<_>>();
        let threads = source.threads.keys().filter_map(|&k| Some((k, moved(k)?))).collect::<Vec<_>>();
        if !notes.is_empty() || !threads.is_empty() {
            source.notes_dirty |= !notes.is_empty();
            source.threads_dirty |= !threads.is_empty();
            source.bump_display_style_revision();
            let source_notes = &mut source.notes;
            let source_threads = &mut source.threads;
            crate::tx::install_comments(
                destination,
                notes.into_iter().map(|(from, to)| ((to.row, to.col), source_notes.remove(&from))),
                threads.into_iter().map(|(from, to)| ((to.row, to.col), source_threads.remove(&from))),
            );
        }
    }
}
