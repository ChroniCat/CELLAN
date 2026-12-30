//! Heights and manual hiding of long row ranges for undo, kept as intervals.

use crate::layout::{Axis, HiddenIndices};
use crate::model::Sheet;
use crate::sync::{MAX_ROWS, SheetMetaKind};

/// Rows per message when a recorded range is replayed in a room.
const WIRE_ROWS: usize = 50_000;

/// Row layout of a sheet before a command. Cheap to take: it shares or copies intervals only.
pub struct RowLayoutBefore {
    rows: Axis,
    auto: HiddenIndices,
    hidden: HiddenIndices,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct RowRanges {
    /// Covers every changed row. `None` is the default height.
    sizes: Vec<(u32, u32, Option<f32>)>,
    auto: Vec<(u32, u32)>,
    hidden: Vec<(u32, u32)>,
}

/// Only the rows a command really changed, with everything about them that changed together.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RowRangesEdit {
    changed: Vec<(u32, u32)>,
    before: RowRanges,
    after: RowRanges,
}

fn clip(from: &HiddenIndices, to: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for &(lo, hi) in to {
        let all = from.intervals();
        let first = all.partition_point(|&(_, end)| end < lo);
        out.extend(all[first..].iter().take_while(|&&(a, _)| a <= hi).map(|&(a, b)| (a.max(lo), b.min(hi))));
    }
    out
}

impl RowRanges {
    fn of(rows: &Axis, auto: &HiddenIndices, hidden: &HiddenIndices, changed: &[(u32, u32)]) -> Self {
        Self {
            sizes: changed.iter().flat_map(|&(lo, hi)| rows.runs_in(lo, hi)).collect(),
            auto: clip(auto, changed),
            hidden: clip(hidden, changed),
        }
    }

    fn bytes(&self) -> usize {
        std::mem::size_of_val(self.sizes.as_slice())
            + std::mem::size_of_val(self.auto.as_slice())
            + std::mem::size_of_val(self.hidden.as_slice())
    }
}

impl RowLayoutBefore {
    pub fn of(sheet: &Sheet) -> Self {
        Self {
            rows: sheet.rows.clone(),
            auto: sheet.auto_row_heights.clone(),
            hidden: sheet.hidden_rows_user.clone(),
        }
    }

    pub fn finish(self, sheet: &Sheet) -> Option<Box<RowRangesEdit>> {
        let changed = HiddenIndices::from_intervals(
            self.rows
                .changed_ranges(&sheet.rows, MAX_ROWS - 1)
                .into_iter()
                .chain(self.auto.symmetric_difference_intervals(&sheet.auto_row_heights))
                .chain(self.hidden.symmetric_difference_intervals(&sheet.hidden_rows_user)),
        );
        if changed.is_empty() {
            return None;
        }
        let changed = changed.intervals().to_vec();
        Some(Box::new(RowRangesEdit {
            before: RowRanges::of(&self.rows, &self.auto, &self.hidden, &changed),
            after: RowRanges::of(&sheet.rows, &sheet.auto_row_heights, &sheet.hidden_rows_user, &changed),
            changed,
        }))
    }
}

impl RowRangesEdit {
    pub fn changes_visibility(&self) -> bool {
        self.before.hidden != self.after.hidden
            // A height of zero hides a row as well.
            || self.before.sizes.iter().chain(&self.after.sizes).any(|s| s.2.is_some_and(|h| h <= 0.0))
    }

    pub(crate) fn payload_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(self.changed.as_slice())
            + self.before.bytes()
            + self.after.bytes()
    }

    pub(crate) fn replay(&self, sheet: &mut Sheet, redo: bool) -> Vec<SheetMetaKind> {
        let target = if redo { &self.after } else { &self.before };
        sheet.rows.set_runs(&target.sizes);
        for &(lo, hi) in &self.changed {
            sheet.hidden_rows_user.remove_range(lo, hi);
            sheet.auto_row_heights.remove_range(lo, hi);
        }
        for &(lo, hi) in &target.hidden {
            sheet.hidden_rows_user.insert_range(lo, hi);
        }
        for &(lo, hi) in &target.auto {
            sheet.auto_row_heights.insert_range(lo, hi);
        }
        sheet.layout_dirty = true;
        sheet.bump_display_style_revision();
        let mut syncs = Vec::new();
        if self.before.hidden != self.after.hidden {
            let rows: Vec<_> = self.rows().map(|r| (r, sheet.hidden_rows_user.contains(&r))).collect();
            syncs.extend(rows.chunks(WIRE_ROWS).map(|c| SheetMetaKind::HiddenRows(c.to_vec())));
        }
        if self.before.sizes != self.after.sizes || self.before.auto != self.after.auto {
            let rows: Vec<_> = self
                .rows()
                .map(|r| (r, sheet.rows.size(r), sheet.auto_row_heights.contains(&r)))
                .collect();
            syncs.extend(rows.chunks(WIRE_ROWS).map(|c| SheetMetaKind::RowHeightsAuto(c.to_vec())));
        }
        syncs
    }

    fn rows(&self) -> impl Iterator<Item = u32> + '_ {
        self.changed.iter().flat_map(|&(lo, hi)| lo..=hi)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m3x65_only_changed_rows_are_recorded_and_restored_exactly() {
        let mut sheet = Sheet::new("Rows");
        sheet.rows.set_many([(3, 40.0), (900_000, 55.0)]);
        sheet.auto_row_heights.insert(3);
        sheet.hidden_rows_user.insert_range(10, 400_000);
        let old = sheet.clone();
        let before = RowLayoutBefore::of(&sheet);
        sheet.rows.set_runs(&[(0, 600_000, Some(30.0))]);
        sheet.auto_row_heights.remove_range(0, 600_000);
        sheet.hidden_rows_user.remove_range(0, 600_000);
        let new = sheet.clone();
        let edit = before.finish(&sheet).unwrap();
        assert!(edit.changes_visibility() && edit.payload_bytes() < 1_000);
        assert_eq!(edit.changed, vec![(0, 600_000)]);
        // Something else about a row outside the range stays.
        sheet.rows.set(900_000, 70.0);
        let state = |s: &Sheet| (s.rows.runs_in(0, 800_000), s.hidden_rows_user.clone(), s.auto_row_heights.clone());
        edit.replay(&mut sheet, false);
        assert!(state(&sheet) == state(&old) && sheet.rows.size(900_000) == 70.0);
        edit.replay(&mut sheet, true);
        assert!(state(&sheet) == state(&new) && sheet.rows.size(900_000) == 70.0);
        assert!(RowLayoutBefore::of(&sheet).finish(&sheet).is_none());
    }
}
