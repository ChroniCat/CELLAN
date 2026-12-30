//! Legacy array formula regions replaced as a whole by an edit.
use super::super::Rect;
use crate::model::{CellRef, Sheet};
use crate::peer_meta::{
    canonical_legacy_arrays, install_legacy_arrays_on_sheet, valid_legacy_arrays_list,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};

type Region = (CellRef, Rect);

/// Only the affected regions travel, so arrays that others add elsewhere survive an undo.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct ArrayRegions {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    removed: Vec<Region>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    added: Vec<Region>,
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

impl ArrayRegions {
    pub(super) fn between(before: &Sheet, after: &Sheet) -> Option<Self> {
        if before.arrays == after.arrays {
            return None;
        }
        let (old, new) = (
            canonical_legacy_arrays(&before.arrays),
            canonical_legacy_arrays(&after.arrays),
        );
        // Both lists use canonical_legacy_arrays order. Leave an equal
        // element in place so repeated input entries keep set semantics.
        let missing = |from: &[Region], other: &[Region]| {
            let key = |&(anchor, rect): &Region| (anchor.row, anchor.col, rect);
            let mut rest = other;
            let mut result = Vec::new();
            for region in from {
                while let Some(first) = rest.first() {
                    #[cfg(test)]
                    crate::capacity::expansion_cost::add("array.difference", 1);
                    if key(first) >= key(region) {
                        break;
                    }
                    rest = &rest[1..];
                }
                if rest.first() != Some(region) {
                    result.push(*region);
                }
            }
            result
        };
        let out = Self { removed: missing(&old, &new), added: missing(&new, &old) };
        (!out.removed.is_empty() || !out.added.is_empty()).then_some(out)
    }

    pub(super) fn rects(&self) -> impl Iterator<Item = Rect> + '_ {
        self.removed.iter().chain(&self.added).map(|&(_, rect)| rect)
    }

    pub(super) fn valid(&self) -> bool {
        let removed: BTreeSet<_> = self.removed.iter().map(|&(a, r)| (a.row, a.col, r)).collect();
        (!self.removed.is_empty() || !self.added.is_empty())
            && removed.len() == self.removed.len()
            && self.added.iter().all(|&(a, r)| !removed.contains(&(a.row, a.col, r)))
            && valid_legacy_arrays_list(&self.removed, false)
            && valid_legacy_arrays_list(&self.added, true)
    }

    fn sides(&self, forward: bool) -> (&[Region], &[Region]) {
        if forward { (&self.removed, &self.added) } else { (&self.added, &self.removed) }
    }

    /// Every region to take away is still there, and no other array occupies the new ones.
    pub(super) fn matches(&self, sheet: &Sheet, forward: bool) -> bool {
        let (gone, new) = self.sides(forward);
        if gone.len() + new.len() <= 4 {
            return gone.iter().all(|r| sheet.arrays.contains(r))
                && sheet.arrays.iter().filter(|r| !gone.contains(r))
                    .all(|&(_, rect)| new.iter().all(|&(_, added)| !overlaps(rect, added)));
        }
        let present: HashSet<_> = sheet.arrays.iter().copied().collect();
        let removed: HashSet<_> = gone.iter().copied().collect();
        if !removed.is_subset(&present) {
            return false;
        }
        // Exact membership is insufficient here: an unrelated array can
        // partially cover a destination even if it has a different anchor.
        let occupied: crate::merges::Merges = new.iter().map(|&(_, rect)| rect).collect();
        present.difference(&removed)
            .all(|&(_, (r1, c1, r2, c2))| !occupied.any_overlapping_rect(r1, c1, r2, c2))
    }

    /// Runs after the cells were written: tails that were not overwritten are cleared.
    pub(super) fn apply(&self, sheet: &mut Sheet, forward: bool) {
        let (gone, new) = self.sides(forward);
        let mut next = Vec::with_capacity(sheet.arrays.len().saturating_sub(gone.len()) + new.len());
        if gone.len() + new.len() <= 4 {
            next.extend(sheet.arrays.iter().filter(|r| !gone.contains(r)));
            next.extend(new.iter().filter(|r| !sheet.arrays.contains(r)));
        } else {
            let removed: HashSet<_> = gone.iter().copied().collect();
            let added: HashSet<_> = new.iter().copied().collect();
            let mut existing = HashSet::new();
            for r in sheet.arrays.iter() {
                if !removed.contains(r) {
                    next.push(*r);
                }
                if added.contains(r) {
                    existing.insert(*r);
                }
            }
            next.extend(new.iter().filter(|r| !existing.contains(*r)));
        }
        install_legacy_arrays_on_sheet(sheet, &next);
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        (self.removed.capacity() + self.added.capacity()) * std::mem::size_of::<Region>()
    }
}

#[cfg(test)]
mod tests {
    use super::super::ConditionalPastePatch;
    use crate::model::{Cell, CellRef, Value, Workbook};

    fn formula(text: &str) -> Cell {
        Cell { value: Value::Empty, formula: Some(text.into()) }
    }

    fn number(n: f64) -> Cell {
        Cell { value: Value::Number(n), formula: None }
    }

    /// `{=C1:C3*2}` in A1:A3 over the inputs in C1:C3.
    fn array_book() -> Workbook {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        for r in 0..3 {
            sh.set(r, 2, number(f64::from(r + 1)));
        }
        sh.set(0, 0, formula("=C1:C3*2"));
        sh.arrays.push((CellRef::new(0, 0), (0, 0, 2, 0)));
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(2, 0), Value::Number(6.0));
        wb
    }

    /// Paste 7 over A1 and blanks over A2:A3, which removes the whole array.
    fn overwritten(before: &Workbook) -> Workbook {
        let mut after = before.clone();
        let sh = after.sheet_mut(0);
        crate::peer_meta::install_legacy_arrays_on_sheet(sh, &[]);
        sh.set(0, 0, number(7.0));
        after
    }

    #[test]
    fn v217_paste_over_an_array_replaces_it_for_peers_and_undo_restores_it() {
        let before = array_book();
        let after = overwritten(&before);
        let patch = ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap();
        assert!(patch.needs_arrays_links_gen13() && !patch.is_empty());
        let patch: ConditionalPastePatch =
            serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap();
        assert!(patch.affects_metadata(0, 2, 0) && !patch.affects_metadata(0, 3, 0));

        let mut peer = before.clone();
        // An array that someone adds elsewhere does not get in the way of an undo.
        let other = (CellRef::new(5, 5), (5, 5, 6, 5));
        peer.sheet_mut(0).set(5, 5, formula("=C1:C2"));
        peer.sheet_mut(0).arrays.push(other);
        for forward in [true, false, true] {
            assert!(patch.apply(&mut peer, forward));
            crate::formula::recalc_all_force(&mut peer);
            let sh = peer.sheet(0);
            let tail = if forward { Value::Empty } else { Value::Number(6.0) };
            assert_eq!(sh.value(0, 0), Value::Number(if forward { 7.0 } else { 2.0 }));
            assert_eq!(sh.value(2, 0), tail);
            assert_eq!(sh.arrays.len(), if forward { 1 } else { 2 });
            assert!(sh.arrays.contains(&other));
        }

        // The array was resized meanwhile, or another one now covers its place.
        let mut resized = before.clone();
        resized.sheet_mut(0).arrays[0].1 = (0, 0, 1, 0);
        assert!(!patch.matches(&resized, true));
        let mut taken = peer.clone();
        taken.sheet_mut(0).arrays.push((CellRef::new(2, 0), (2, 0, 3, 0)));
        assert!(!patch.matches(&taken, false));
    }

    #[test]
    fn v217_patches_without_array_changes_keep_the_older_wire_form() {
        let before = array_book();
        let mut after = before.clone();
        after.sheet_mut(0).set(9, 0, number(1.0));
        let patch = ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap();
        assert!(!patch.needs_arrays_links_gen13());
        let wire = serde_json::to_string(&patch).unwrap();
        assert!(!wire.contains("arrays") && !wire.contains("broken_link"));

        let mut bad = ConditionalPastePatch::between(&before, &overwritten(&before), 0, false, false)
            .unwrap();
        assert!(bad.wire_valid());
        let regions = bad.sheets[0].arrays.as_mut().unwrap();
        regions.added = regions.removed.clone();
        assert!(!bad.wire_valid(), "a region cannot be removed and added at once");
    }
}
