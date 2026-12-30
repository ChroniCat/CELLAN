//! Conditional formats and data validations under a partial-band cell move.
//!
//! A band move shifts some cells of a rule and leaves others in place, while the
//! cells its formulas read may move independently. Each rule is therefore handled
//! as if every covered cell held its own copy of the formula: the area is cut where
//! that copy starts to move differently, and pieces are joined again only when one
//! relative formula still describes all of them.

use crate::cf::{CfBlock, CfKind, CfRule};
use crate::dv::DataValidation;
use crate::model::Sheet;
use crate::refs::Axis;

type Rect = (u32, u32, u32, u32);

/// A budget for independent slices of one rule area, never permission to approximate.
/// Reject before moving cells instead of making the retained region share a wrong formula.
const RULE_AREA_SLICES: usize = 8_192;
type Strip = ((u32,u32), Vec<(u32,u32)>);

pub(crate) struct BandMove<'a> {
    pub axis: Axis,
    /// Moving columns (`Axis::Row`) or rows (`Axis::Col`).
    pub band: (u32, u32),
    /// Sorted old positions where `map` changes its offset or starts/stops deleting.
    pub cuts: Vec<u32>,
    pub map: &'a dyn Fn(u32) -> Option<u32>,
    pub rewrite: &'a dyn Fn(&str) -> String,
}

/// A rectangle along the moving axis (`u`) and across it (`v`), with formulas for its first cell.
#[derive(Clone, Debug)]
struct Piece {
    u: (u32, u32),
    v: (u32, u32),
    formulas: Vec<String>,
    /// A relative reference swept over a deleted cell, so `formulas` holds a stray `#REF!`.
    stray: bool,
}

/// One endpoint pair of a reference: `(position, absolute)` along `u` and `v`.
type Endpoint = ((u32, bool), (u32, bool));

fn shifted(formulas: &[String], du: i64, dv: i64, axis: Axis) -> Vec<String> {
    let (dr, dc) = match axis {
        Axis::Row => (du, dv),
        Axis::Col => (dv, du),
    };
    if (dr, dc) == (0, 0) {
        return formulas.to_vec();
    }
    formulas.iter().map(|f| crate::refs::translate(f, dr, dc, "")).collect()
}

/// Sorted `[lo, hi]` segments of `span` separated at every cut inside it.
fn segments(span: (u32, u32), mut cuts: Vec<u32>) -> Vec<(u32, u32)> {
    cuts.retain(|&c| c > span.0 && c <= span.1);
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = Vec::with_capacity(cuts.len() + 1);
    let mut lo = span.0;
    for c in cuts {
        out.push((lo, c - 1));
        lo = c;
    }
    out.push((lo, span.1));
    out
}

fn gains_ref_error(before: &[String], after: &[String]) -> bool {
    before.iter().zip(after).any(|(b, a)| a.contains("#REF!") && !b.contains("#REF!"))
}

fn moved_cut(cut: u32, reference: u32, anchor: u32) -> Option<u32> {
    u32::try_from(i64::from(cut) - (i64::from(reference) - i64::from(anchor))).ok()
}

impl BandMove<'_> {
    fn limits(&self) -> (u32, u32) {
        match self.axis {
            Axis::Row => (crate::sync::MAX_ROWS, crate::sync::MAX_COLS),
            Axis::Col => (crate::sync::MAX_COLS, crate::sync::MAX_ROWS),
        }
    }

    fn split(&self, r: Rect) -> ((u32, u32), (u32, u32)) {
        let rows = (r.0.min(r.2), r.0.max(r.2));
        let cols = (r.1.min(r.3), r.1.max(r.3));
        match self.axis {
            Axis::Row => (rows, cols),
            Axis::Col => (cols, rows),
        }
    }

    fn join(&self, p: &Piece) -> Rect {
        match self.axis {
            Axis::Row => (p.u.0, p.v.0, p.u.1, p.v.1),
            Axis::Col => (p.v.0, p.u.0, p.v.1, p.u.1),
        }
    }

    fn in_band(&self, v: u32) -> bool {
        self.band.0 <= v && v <= self.band.1
    }

    /// References of `formulas` that can read a cell inside the band.
    fn endpoints(&self, formulas: &[String], sheet: &str) -> Vec<[Endpoint; 2]> {
        formulas
            .iter()
            .flat_map(|f| crate::refs::sheet_reference_slots(f, sheet, sheet))
            .map(|[(r1, c1), (r2, c2)]| match self.axis {
                Axis::Row => [(r1, c1), (r2, c2)],
                Axis::Col => [(c1, r1), (c2, r2)],
            })
            .filter(|ends| ends.iter().all(|(_, v)| !v.1 || self.in_band(v.0)))
            .collect()
    }

    /// Formulas for the cell that was at `cell` after the move, plus the `stray` flag.
    fn formulas_for(
        &self,
        formulas: &[String],
        ends: &[[Endpoint; 2]],
        anchor: (u32, u32),
        cell: (u32, u32),
    ) -> (Vec<String>, bool) {
        let here = shifted(
            formulas,
            i64::from(cell.0) - i64::from(anchor.0),
            i64::from(cell.1) - i64::from(anchor.1),
            self.axis,
        );
        let next: Vec<String> = here.iter().map(|f| (self.rewrite)(f)).collect();
        let broke = gains_ref_error(&here, &next);
        // Deleting a cell that the rule names as `$A$1` really breaks the rule.
        let names_deleted = broke
            && ends.iter().any(|[(a, av), (b, bv)]| {
                a.1 && b.1 && av.1 && bv.1 && self.surviving_span((a.0.min(b.0), a.0.max(b.0))).is_none()
            });
        (next, broke && !names_deleted)
    }

    /// Use only cuts reachable by this area. A range loses one more reference
    /// at *each* deleted position that an endpoint sweeps over. Clip the sweep
    /// before enumerating it (a whole-column deletion need not allocate 1M cuts).
    fn grid(
        &self, area: Rect, anchor: (u32, u32), ends: &[[Endpoint; 2]], limit: usize,
    ) -> Option<Vec<Strip>> {
        let (u, v) = self.split(area);
        let mut across = vec![self.band.0, self.band.1 + 1];
        let mut shared = std::collections::BTreeSet::new();
        for [a, b] in ends {
            for &(along, cross) in [a, b] {
                if !cross.1 {
                    across.extend(moved_cut(self.band.0, cross.0, anchor.1));
                    across.extend(moved_cut(self.band.1 + 1, cross.0, anchor.1));
                }
                if along.1 { continue; }
                let offset = i64::from(anchor.0) - i64::from(along.0);
                for (i,&cut) in self.cuts.iter().enumerate() {
                    let last = if a.0.0 != b.0.0 && (self.map)(cut).is_none() {
                        self.cuts.get(i + 1).copied().unwrap_or(self.limits().0).saturating_sub(1)
                    } else { cut };
                    let lo = (i64::from(cut) + offset).max(i64::from(u.0) + 1);
                    let hi = (i64::from(last) + offset).min(i64::from(u.1));
                    for n in lo..=hi {
                        shared.insert(n as u32);
                        if shared.len() >= limit { return None; }
                    }
                }
            }
        }
        let mut remaining = limit;
        let mut grid = Vec::new();
        for strip in segments(v, across) {
            let mut cuts: Vec<_> = shared.iter().copied().collect();
            if self.in_band(strip.0) {
                let start = self.cuts.partition_point(|&p| p <= u.0);
                let end = self.cuts.partition_point(|&p| p <= u.1);
                if end - start > remaining { return None; }
                cuts.extend_from_slice(&self.cuts[start..end]);
            }
            let along = segments(u, cuts);
            remaining = remaining.checked_sub(along.len())?;
            grid.push((strip, along));
        }
        Some(grid)
    }

    /// Run against the same per-band source as apply. No cell pages, fills or workbooks are copied.
    pub(crate) fn preflight(&self, sheet: &Sheet) -> Result<(), crate::structural::CellShiftConflict> {
        let check = |formulas: &[String], ranges: &[Rect], shared: bool| {
            if !self.touches(ranges, formulas, &sheet.name) { return Ok(()); }
            let ends = self.endpoints(formulas, &sheet.name);
            for &area in ranges {
                let first = if shared { &ranges[0] } else { &area };
                self.grid(area, self.anchor(first), &ends, RULE_AREA_SLICES)
                    .ok_or(crate::structural::CellShiftConflict::RuleSlices)?;
            }
            Ok(())
        };
        for block in &sheet.cf.blocks {
            check(&rule_formulas(&block.rules), &block.ranges, true)?;
        }
        for rule in &sheet.dv {
            check(&validation_formulas(rule), &rule.ranges, false)?;
        }
        Ok(())
    }

    /// Cut one area of a rule whose formulas are written for the supplied anchor.
    fn pieces(&self, formulas: &[String], sheet: &str, anchor: (u32, u32), area: Rect) -> Vec<Piece> {
        let (u, _) = self.split(area);
        let limit = self.limits().0;
        let whole = u == (0, limit - 1);
        let ends = self.endpoints(formulas, sheet);
        // The participant limits user edits. Internal replay still uses exact pieces.
        let grid = self.grid(area, anchor, &ends, usize::MAX).expect("grid dimensions fit usize");
        let mut out: Vec<Piece> = Vec::new();
        for (strip, segs) in grid {
            let moving = self.in_band(strip.0);
            let spans: Vec<(u32, (u32,u32))> = if moving {
                segs.into_iter().filter_map(|(lo,hi)| Some((lo, ((self.map)(lo)?, (self.map)(hi)?)))).collect()
            } else {
                segs.into_iter().map(|s| (s.0, s)).collect()
            };
            let mut raw: Vec<Piece> = spans
                .into_iter()
                .map(|(old, new)| {
                    let (next, stray) = self.formulas_for(formulas, &ends, anchor, (old, strip.0));
                    Piece { u: new, v: strip, formulas: next, stray }
                })
                .collect();
            self.replace_stray(&mut raw, formulas, anchor);
            if moving && whole {
                // A whole row or column stays whole: cover the blank cells that came in.
                if let Some(last) = raw.last_mut() {
                    last.u.1 = limit - 1;
                }
                if let Some(first) = raw.first().map(|p| p.u.0).filter(|&f| f > 0) {
                    let blank = self.reapplied(formulas, anchor, (0, first - 1), strip);
                    raw.insert(0, blank);
                }
            }
            let mut column: Vec<Piece> = Vec::new();
            for piece in raw {
                self.append(&mut column, piece);
            }
            for piece in column {
                match out.iter_mut().find(|p| {
                    p.u == piece.u && p.v.1 + 1 == piece.v.0 && self.same_rule(p, &piece)
                }) {
                    Some(left) => left.v.1 = piece.v.1,
                    None => out.push(piece),
                }
            }
        }
        out
    }

    /// The rule as written, applied in place to cells of the new grid.
    fn reapplied(
        &self,
        formulas: &[String],
        anchor: (u32, u32),
        u: (u32, u32),
        v: (u32, u32),
    ) -> Piece {
        let formulas = shifted(
            formulas,
            i64::from(u.0) - i64::from(anchor.0),
            i64::from(v.0) - i64::from(anchor.1),
            self.axis,
        );
        Piece { u, v, formulas, stray: false }
    }

    /// Cells whose relative reference was deleted go on following the rule of their neighbours,
    /// or the rule as written when the whole strip lost its references.
    fn replace_stray(&self, column: &mut [Piece], formulas: &[String], anchor: (u32, u32)) {
        for i in 0..column.len() {
            if !column[i].stray {
                continue;
            }
            let (u, v) = (column[i].u, column[i].v);
            let near = i
                .checked_sub(1)
                .filter(|&k| !column[k].stray)
                .or_else(|| (i + 1..column.len()).find(|&k| !column[k].stray));
            let own = self.reapplied(formulas, anchor, u, v);
            let next = near.map(|k| {
                shifted(
                    &column[k].formulas,
                    i64::from(u.0) - i64::from(column[k].u.0),
                    0,
                    self.axis,
                )
            });
            // Following a lower neighbour upwards can run off the grid.
            column[i] = match next {
                Some(next) if !gains_ref_error(&own.formulas, &next) => {
                    Piece { formulas: next, ..own }
                }
                _ => own,
            };
        }
    }

    /// Add the next piece of a strip. Inserted blanks between two pieces follow the upper one.
    fn append(&self, column: &mut Vec<Piece>, piece: Piece) {
        if let Some(last) = column.last_mut() {
            last.u.1 = piece.u.0 - 1;
            if self.same_rule(last, &piece) {
                last.u.1 = piece.u.1;
                return;
            }
        }
        column.push(piece);
    }

    fn same_rule(&self, a: &Piece, b: &Piece) -> bool {
        shifted(
            &a.formulas,
            i64::from(b.u.0) - i64::from(a.u.0),
            i64::from(b.v.0) - i64::from(a.v.0),
            self.axis,
        ) == b.formulas
    }

    /// First surviving old position and the new span of `u`, ignoring what happens in between.
    fn surviving_span(&self, u: (u32, u32)) -> Option<(u32, (u32, u32))> {
        let inside = |c: &u32| *c > u.0 && *c <= u.1;
        let (old, lo) = std::iter::once(u.0)
            .chain(self.cuts.iter().copied().filter(inside))
            .find_map(|x| (self.map)(x).map(|n| (x, n)))?;
        let hi = std::iter::once(u.1)
            .chain(self.cuts.iter().rev().copied().filter(inside).map(|c| c - 1))
            .find_map(self.map)?;
        Some((old, (lo, hi)))
    }

    /// Whether the rule can notice the move at all.
    fn touches(&self, ranges: &[Rect], formulas: &[String], sheet: &str) -> bool {
        let first = self.cuts.first().copied().unwrap_or(0);
        ranges.iter().any(|&r| {
            let (u, v) = self.split(r);
            u.1 >= first && v.0 <= self.band.1 && self.band.0 <= v.1
        }) || !self.endpoints(formulas, sheet).is_empty()
    }

    fn move_cf_block(&self, block: &CfBlock, sheet: &str) -> Option<Vec<CfBlock>> {
        let anchor = self.anchor(block.ranges.first()?);
        if !self.touches(&block.ranges, &rule_formulas(&block.rules), sheet) {
            return None;
        }
        // Color scales, top/duplicate and similar rules compare against the whole area,
        // so they must stay in one block however the cells move.
        let mut runs: Vec<Vec<CfRule>> = Vec::new();
        let mut last_per_cell = None;
        for rule in &block.rules {
            let per_cell = matches!(rule.kind, CfKind::Expr { .. } | CfKind::CellIs { .. });
            if last_per_cell != Some(per_cell) {
                runs.push(Vec::new());
                last_per_cell = Some(per_cell);
            }
            runs.last_mut().unwrap().push(rule.clone());
        }
        if runs.is_empty() {
            runs.push(Vec::new());
        }

        let mut out: Vec<CfBlock> = Vec::new();
        let mut last_single = false;
        for rules in runs {
            let per_cell = rules
                .first()
                .is_some_and(|r| matches!(r.kind, CfKind::Expr { .. } | CfKind::CellIs { .. }));
            let formulas = if per_cell { rule_formulas(&rules) } else { Vec::new() };
            let mut groups: Vec<(Piece, Vec<Rect>)> = Vec::new();
            for &area in &block.ranges {
                for piece in self.pieces(&formulas, sheet, anchor, area) {
                    let rect = self.join(&piece);
                    match groups.iter_mut().find(|(first, _)| self.same_rule(first, &piece)) {
                        Some((_, ranges)) if ranges.contains(&rect) => {}
                        Some((_, ranges)) => ranges.push(rect),
                        None => groups.push((piece, vec![rect])),
                    }
                }
            }
            let single = groups.len() == 1;
            for (first, ranges) in groups {
                let mut rules = rules.clone();
                if per_cell {
                    let mut next = first.formulas.into_iter();
                    for rule in &mut rules {
                        rule.kind.rewrite_formulas(|_| next.next().unwrap_or_default());
                    }
                } else {
                    // Thresholds are evaluated once for the block, at its first cell.
                    let old = self.preimage_of_first(&block.ranges, &ranges, anchor);
                    for rule in &mut rules {
                        rule.kind.rewrite_formulas(|f| {
                            let own = [f.to_string()];
                            let ends = self.endpoints(&own, sheet);
                            self.formulas_for(&own, &ends, anchor, old).0.remove(0)
                        });
                    }
                }
                match out.last_mut() {
                    Some(last) if single && last_single && last.ranges == ranges => {
                        last.rules.extend(rules);
                    }
                    _ => out.push(CfBlock { ranges, rules, pivot: block.pivot }),
                }
            }
            last_single = single;
        }
        (out.len() != 1 || out[0] != *block).then_some(out)
    }

    fn anchor(&self, r: &Rect) -> (u32, u32) {
        let (u, v) = self.split(*r);
        (u.0, v.0)
    }

    fn preimage_of_first(&self, before: &[Rect], after: &[Rect], anchor: (u32, u32)) -> (u32, u32) {
        let Some(first) = after.first().map(|r| self.anchor(r)) else {
            return anchor;
        };
        if !self.in_band(first.1) {
            return first;
        }
        before
            .iter()
            .filter_map(|&r| self.surviving_span(self.split(r).0))
            .find(|(_, new)| new.0 == first.0)
            .map_or(anchor, |(old, _)| (old, first.1))
    }

    fn move_dv(&self, rule: &DataValidation, sheet: &str) -> Option<Vec<DataValidation>> {
        let formulas = validation_formulas(rule);
        if !self.touches(&rule.ranges, &formulas, sheet) {
            return None;
        }
        // Every area of a validation reads the formula from its own top-left cell.
        let mut groups: Vec<(Vec<String>, Vec<Rect>)> = Vec::new();
        for area in &rule.ranges {
            for piece in self.pieces(&formulas, sheet, self.anchor(area), *area) {
                let rect = self.join(&piece);
                match groups.iter_mut().find(|(f, _)| *f == piece.formulas) {
                    Some((_, ranges)) if ranges.contains(&rect) => {}
                    Some((_, ranges)) => ranges.push(rect),
                    None => groups.push((piece.formulas, vec![rect])),
                }
            }
        }
        let out: Vec<DataValidation> = groups
            .into_iter()
            .map(|(formulas, ranges)| {
                let mut next = DataValidation { ranges, ..rule.clone() };
                if let [f1, f2] = formulas.as_slice() {
                    next.f1.clone_from(f1);
                    next.f2.clone_from(f2);
                }
                next
            })
            .collect();
        (out.len() != 1 || out[0] != *rule).then_some(out)
    }

    /// Move the rules of the sheet whose cells move.
    pub(crate) fn apply(&self, sheet: &mut Sheet) {
        let name = sheet.name.clone();
        if let Some(blocks) = replace_each(&sheet.cf.blocks, |b| self.move_cf_block(b, &name)) {
            sheet.cf.blocks = blocks;
            sheet.cf_dirty = true;
            sheet.edited = true;
        }
        if let Some(rules) = replace_each(&sheet.dv, |d| self.move_dv(d, &name)) {
            sheet.dv = rules;
            sheet.dv_dirty = true;
            sheet.edited = true;
        }
    }
}

fn validation_formulas(rule: &DataValidation) -> Vec<String> {
    if rule.kind == crate::dv::DvKind::List && crate::dv::inline_list_literal(&rule.f1).is_some() {
        Vec::new()
    } else {
        vec![rule.f1.clone(), rule.f2.clone()]
    }
}
fn rule_formulas(rules: &[CfRule]) -> Vec<String> {
    let mut out = Vec::new();
    for rule in rules {
        // Same order and same skipping of empty text as `CfKind::rewrite_formulas`.
        rule.kind.visit_formulas(|_, f| {
            if !f.is_empty() {
                out.push(f.to_string());
            }
        });
    }
    out
}

fn replace_each<T: Clone>(items: &[T], mut f: impl FnMut(&T) -> Option<Vec<T>>) -> Option<Vec<T>> {
    let moved: Vec<Option<Vec<T>>> = items.iter().map(&mut f).collect();
    if moved.iter().all(Option::is_none) {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for (item, next) in items.iter().zip(moved) {
        match next {
            Some(parts) => out.extend(parts),
            None => out.push(item.clone()),
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell_shift_patch::CellShiftPatch;
    use crate::cells::Shift;
    use crate::model::Workbook;
    use crate::structural::CellShift;
    use crate::transform::CoordTransform;

    const ROWS: u32 = 16;
    const COLS: u32 = 9;

    fn expr(formula: &str, priority: u32) -> CfRule {
        CfRule { kind: CfKind::Expr { formula: formula.into(), dxf: 0 }, stop: priority == 2, priority }
    }

    fn book(area: Rect, formula: &str) -> Workbook {
        let mut wb = Workbook::new_blank();
        let sheet = wb.sheet_mut(0);
        sheet.cf.blocks.push(CfBlock { ranges: vec![area], rules: vec![expr(formula, 2)], pivot: false });
        sheet.dv.push(DataValidation {
            ranges: vec![area],
            kind: crate::dv::DvKind::Custom,
            f1: formula.into(),
            ..Default::default()
        });
        wb
    }

    fn inside(r: &Rect, (row, col): (u32, u32)) -> bool {
        r.0 <= row && row <= r.2 && r.1 <= col && col <= r.3
    }

    /// The formula as the evaluator reads it at `cell`; panics if two rules claim the cell.
    fn cf_at(wb: &Workbook, cell: (u32, u32)) -> Option<String> {
        let mut hits = wb.sheet(0).cf.blocks.iter().filter(|b| b.ranges.iter().any(|r| inside(r, cell)));
        let block = hits.next()?;
        assert!(hits.next().is_none(), "{cell:?} covered twice: {:?}", wb.sheet(0).cf.blocks);
        assert_eq!((block.rules[0].priority, block.rules[0].stop), (2, true));
        let CfKind::Expr { formula, .. } = &block.rules[0].kind else { panic!() };
        let first = block.ranges[0];
        Some(at(formula, (first.0, first.1), cell))
    }

    fn dv_at(wb: &Workbook, cell: (u32, u32)) -> Option<String> {
        let dv = crate::dv::find(&wb.sheet(0).dv, cell.0, cell.1)?;
        Some(at(&dv.f1, crate::dv::range_anchor(dv, cell.0, cell.1), cell))
    }

    fn at(formula: &str, anchor: (u32, u32), cell: (u32, u32)) -> String {
        crate::refs::translate(
            formula,
            i64::from(cell.0) - i64::from(anchor.0),
            i64::from(cell.1) - i64::from(anchor.1),
            "",
        )
    }

    /// Every surviving cell must read what an ordinary formula in that cell would read.
    fn check(area: Rect, formula: &str, op: CellShift) {
        let mut wb = book(area, formula);
        let tx = CoordTransform::from_cell_shift(0, &op);
        assert!(op.apply(&mut wb, 0));
        let name = wb.sheet(0).name.clone();
        let context = format!("{formula} on {area:?} under {op:?}: {:?}", wb.sheet(0).cf.blocks);
        for row in area.0..=area.2 {
            for col in area.1..=area.3 {
                let Some(now) = tx.map_cell(row, col) else { continue };
                let before = at(formula, (area.0, area.1), (row, col));
                let want = tx.rewrite_formula(&before, &name, &name);
                for got in [cf_at(&wb, now), dv_at(&wb, now)] {
                    let got = got.unwrap_or_else(|| panic!("{now:?} lost its rule: {context}"));
                    let named_cell_gone = formula.contains("$D$7") && want.ends_with("#REF!");
                    if want.contains("#REF!") && !named_cell_gone {
                        // Only a cell moved so far that its reference leaves the grid may break.
                        let in_place = at(formula, (area.0, area.1), now);
                        assert_eq!(got.contains("#REF!"), in_place.contains("#REF!"), "{now:?}: {context}");
                    } else {
                        assert_eq!(got, want, "{now:?}: {context}");
                    }
                }
            }
        }
    }

    #[test]
    fn band_moves_keep_every_cell_reading_the_same_cells() {
        let areas = [(4, 0, 11, 5), (0, 0, 7, 2), (4, 3, 4, 5)];
        let rects = [
            (1, 0, 1, 0), (4, 0, 4, 0), (4, 0, 5, 1), (6, 3, 6, 3), (6, 1, 8, 2),
            (0, 0, 1, 5), (11, 4, 12, 4), (4, 2, 5, 3),
        ];
        for area in areas {
            let r = area.0 + 1;
            let formulas = [
                format!("=$D{r}=\"late\""),
                format!("=A{r}>0"),
                format!("=A{r}>$D$7"),
                format!("=$D{r}<>$D{}", r + 1),
                format!("=SUM($B{r}:$D{r})>B$2"),
                format!("=SUM(D{r}:D{})>0", r + 2),
            ];
            for formula in &formulas {
                for rect in rects {
                    for direction in [Shift::Vertical, Shift::Horizontal] {
                        for insert in [true, false] {
                            check(area, formula, CellShift::new(rect, direction, insert));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn row_highlight_survives_cells_inserted_above_its_first_column() {
        let mut wb = book((4, 0, 99, 5), "=$D5=\"late\"");
        assert!(CellShift::new((1, 0, 1, 0), Shift::Vertical, true).apply(&mut wb, 0));
        assert_eq!(cf_at(&wb, (4, 1)).unwrap(), "=$D5=\"late\"");
        assert_eq!(cf_at(&wb, (99, 5)).unwrap(), "=$D100=\"late\"");
        assert_eq!(cf_at(&wb, (5, 0)).unwrap(), "=$D5=\"late\"");
        assert_eq!(cf_at(&wb, (4, 0)), None);
    }

    #[test]
    fn whole_column_and_row_rules_never_become_ref_errors() {
        let last_row = crate::sync::MAX_ROWS - 1;
        let last_col = crate::sync::MAX_COLS - 1;
        for (area, formula, direction) in [
            ((0, 0, last_row, 5), "=$B1>100", Shift::Vertical),
            ((0, 0, last_row, 5), "=A1>$B1", Shift::Vertical),
            ((0, 0, 5, last_col), "=A$2>100", Shift::Horizontal),
        ] {
            for rect in [(0, 0, 0, 0), (0, 0, 1, 1), (3, 0, 3, 0), (2, 2, 3, 3)] {
                for insert in [true, false] {
                    let mut wb = book(area, formula);
                    assert!(CellShift::new(rect, direction, insert).apply(&mut wb, 0));
                    for row in (0..ROWS).filter(|r| *r <= area.2) {
                        for col in (0..COLS).filter(|c| *c <= area.3) {
                            for got in [cf_at(&wb, (row, col)), dv_at(&wb, (row, col))] {
                                let got = got.expect("whole rows and columns stay covered");
                                assert!(!got.contains("#REF!"), "{rect:?} {insert}: {got}");
                            }
                        }
                    }
                    assert!(cf_at(&wb, (area.2, area.3)).is_some());
                }
            }
        }
        let mut wb = book((0, 0, last_row, 5), "=$B1>100");
        assert!(CellShift::new((0, 0, 0, 0), Shift::Vertical, true).apply(&mut wb, 0));
        assert_eq!(cf_at(&wb, (0, 0)).unwrap(), "=$B1>100");
        assert_eq!(cf_at(&wb, (7, 4)).unwrap(), "=$B8>100");
    }

    #[test]
    fn statistical_rules_stay_in_one_block_and_rule_order_is_kept() {
        let mut wb = book((4, 0, 9, 3), "=$D5>0");
        let top = CfRule {
            kind: CfKind::Dup { unique: false, dxf: 0 },
            stop: false,
            priority: 1,
        };
        wb.sheet_mut(0).cf.blocks[0].rules.insert(0, top.clone());
        assert!(CellShift::new((1, 0, 1, 0), Shift::Vertical, true).apply(&mut wb, 0));
        let blocks = &wb.sheet(0).cf.blocks;
        let dup: Vec<_> = blocks.iter().filter(|b| b.rules.contains(&top)).collect();
        assert_eq!(dup.len(), 1);
        assert_eq!(dup[0].ranges, vec![(5, 0, 10, 0), (4, 1, 9, 3)]);
        assert_eq!(blocks[0].rules, vec![top]);
        assert_eq!(blocks.len(), 3);
    }

    #[test]
    fn split_rules_replay_and_undo_through_the_shared_patch() {
        let before = book((4, 0, 11, 5), "=$D5=\"late\"");
        for insert in [true, false] {
            let op = CellShift::new((4, 0, 4, 0), Shift::Vertical, insert);
            let mut local = before.clone();
            assert!(op.apply(&mut local, 0));
            assert!(local.sheet(0).cf.blocks.len() > 1);
            let patch = CellShiftPatch::prepare(&before, 0, op).unwrap();
            let wire = serde_json::to_string(&patch).unwrap();
            let patch: CellShiftPatch = serde_json::from_str(&wire).unwrap();
            assert!(patch.validate_forward(&before));
            let mut peer = before.clone();
            assert!(patch.apply(&mut peer, true));
            assert_eq!(peer.sheet(0).cf, local.sheet(0).cf);
            assert_eq!(peer.sheet(0).dv, local.sheet(0).dv);
            assert!(patch.apply(&mut peer, false));
            assert_eq!(peer.sheet(0).cf, before.sheet(0).cf);
            assert_eq!(peer.sheet(0).dv, before.sheet(0).dv);
        }
    }

    #[test]
    fn deleting_table_rows_keeps_a_wider_highlight_aligned() {
        use crate::band_delete::{BandRowIntervals, apply};
        let mut wb = book((4, 0, 11, 5), "=$E5=\"late\"");
        apply(&mut wb, 0, &[BandRowIntervals { cols: (0, 2), rows: vec![(4, 4), (7, 8)] }]);
        for row in 4..=11 {
            assert_eq!(cf_at(&wb, (row, 4)).unwrap(), format!("=$E{}=\"late\"", row + 1));
        }
        // A5 was A6 and still reports on row 6.
        assert_eq!(cf_at(&wb, (4, 0)).unwrap(), "=$E6=\"late\"");

        // Thousands of intervals still coalesce when the rule moves with its own cells.
        let mut wide = book((0, 0, 4_999, 5), "=$B1>0");
        let rows = (0..2_000).map(|k| (k * 2, k * 2)).collect();
        apply(&mut wide, 0, &[BandRowIntervals { cols: (0, 5), rows }]);
        assert_eq!(wide.sheet(0).cf.blocks.len(), 1);
        assert_eq!(wide.sheet(0).cf.blocks[0].ranges, vec![(0, 0, 2_999, 5)]);
        assert_eq!(cf_at(&wide, (2_999, 5)).unwrap(), "=$B3000>0");
    }
}
