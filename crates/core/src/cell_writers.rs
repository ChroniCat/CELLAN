//! Who last wrote each cell, kept after a save folds the edit log into the baseline.
//!
//! Undo in a room must not erase a cell that another member wrote later. The edit log answers
//! that until a save compacts it. The author survives here, as runs of rows per column.

use std::collections::BTreeMap;

use crate::sync::COMPACTED_BASELINE_SITE;

type Key = (usize, u32, u32);

/// More runs than this are not worth keeping: every author then counts as unknown.
const MAX_RUNS: usize = 200_000;

#[derive(Clone, Debug, Default)]
pub struct CellWriters {
    /// `(sheet, column, first row)` to `(last row, site)`. Runs do not overlap.
    runs: BTreeMap<(usize, u32, u32), (u32, u32)>,
    lost: bool,
}

impl CellWriters {
    /// Last known author. [`COMPACTED_BASELINE_SITE`] stands for an author that was given up.
    pub fn get(&self, (sheet, row, col): Key) -> Option<u32> {
        self.runs
            .range((sheet, col, 0)..=(sheet, col, row))
            .next_back()
            .filter(|(_, (last, _))| row <= *last)
            .map(|(_, &(_, site))| site)
            .or(self.lost.then_some(COMPACTED_BASELINE_SITE))
    }

    /// Whether a member other than `site` wrote a cell on `sheet` that `matches` accepts.
    pub fn any_other(&self, sheet: usize, site: u32, matches: impl Fn(u32, u32) -> bool) -> bool {
        self.lost
            || self
                .runs
                .range((sheet, 0, 0)..=(sheet, u32::MAX, u32::MAX))
                .filter(|(_, (_, by))| *by != site)
                .any(|(&(_, col, first), &(last, _))| (first..=last).any(|row| matches(row, col)))
    }

    /// Add later writes, listed by sheet, row and column. They replace earlier authors.
    pub fn record(&mut self, cells: impl Iterator<Item = (Key, u32)>) {
        let mut open: BTreeMap<(usize, u32), (u32, u32, u32)> = BTreeMap::new();
        for ((sheet, row, col), site) in cells {
            if site == COMPACTED_BASELINE_SITE || self.lost {
                continue;
            }
            let run = open.entry((sheet, col)).or_insert((row, row, site));
            if run.2 == site && row <= run.1.saturating_add(1) && row >= run.0 {
                run.1 = run.1.max(row);
                continue;
            }
            let done = std::mem::replace(run, (row, row, site));
            self.set_run(sheet, col, done);
        }
        for ((sheet, col), run) in open {
            self.set_run(sheet, col, run);
        }
    }

    fn set_run(&mut self, sheet: usize, col: u32, (first, last, site): (u32, u32, u32)) {
        if self.lost {
            return;
        }
        let (mut lo, mut hi) = (first, last);
        // The run that starts before `first`, then every run that starts inside or right after.
        let before = self
            .runs
            .range((sheet, col, 0)..(sheet, col, first))
            .next_back()
            .map(|(&k, &v)| (k, v))
            .filter(|(_, (end, _))| end.saturating_add(1) >= first);
        let inside: Vec<_> = self
            .runs
            .range((sheet, col, first)..=(sheet, col, last.saturating_add(1)))
            .map(|(&k, &v)| (k, v))
            .collect();
        for (key, (end, by)) in before.into_iter().chain(inside) {
            self.runs.remove(&key);
            if by == site {
                lo = lo.min(key.2);
                hi = hi.max(end);
                continue;
            }
            if key.2 < first {
                self.runs.insert(key, (first - 1, by));
            }
            if end > last {
                self.runs.insert((sheet, col, key.2.max(last + 1)), (end, by));
            }
        }
        self.runs.insert((sheet, col, lo), (hi, site));
        if self.runs.len() > MAX_RUNS {
            self.runs.clear();
            self.lost = true;
        }
    }

    /// Follow a row or column change on `sheet`. Rows keep their order unless they are moved.
    pub fn map(&mut self, sheet: usize, map: impl Fn(u32, u32) -> Option<(u32, u32)>) {
        let old: Vec<_> = self
            .runs
            .extract_if((sheet, 0, 0)..=(sheet, u32::MAX, u32::MAX), |_, _| true)
            .collect();
        for ((_, col, first), (last, site)) in old {
            // Both ends moved alike: so did everything between them.
            if let (Some((a, ca)), Some((b, cb))) = (map(first, col), map(last, col))
                && ca == cb
                && b.checked_sub(a) == Some(last - first)
            {
                self.set_run(sheet, ca, (a, b, site));
                continue;
            }
            let mut run: Option<(u32, (u32, u32, u32))> = None;
            for row in first..=last {
                let Some((r, c)) = map(row, col) else { continue };
                match &mut run {
                    Some((rc, open)) if *rc == c && open.1.checked_add(1) == Some(r) => open.1 = r,
                    _ => {
                        if let Some((rc, done)) = run.replace((c, (r, r, site))) {
                            self.set_run(sheet, rc, done);
                        }
                    }
                }
            }
            if let Some((rc, done)) = run {
                self.set_run(sheet, rc, done);
            }
        }
    }

    /// Follow sheets that were inserted, removed or reordered.
    pub fn map_sheets(&mut self, map: impl Fn(usize) -> Option<usize>) {
        self.runs = std::mem::take(&mut self.runs)
            .into_iter()
            .filter_map(|((s, c, r), run)| Some(((map(s)?, c, r), run)))
            .collect();
    }

    pub fn copy_sheet(&mut self, from: usize, to: usize) {
        let copied: Vec<_> = self
            .runs
            .range((from, 0, 0)..=(from, u32::MAX, u32::MAX))
            .map(|(&(_, c, r), &run)| ((to, c, r), run))
            .collect();
        self.runs.extend(copied);
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty() && !self.lost
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(w: &CellWriters, sheet: usize, rows: u32, cols: u32) -> Vec<Option<u32>> {
        (0..rows).flat_map(|r| (0..cols).map(move |c| (sheet, r, c))).map(|k| w.get(k)).collect()
    }

    #[test]
    fn m3x668_authors_match_a_plain_map_through_writes_and_moves() {
        let mut seed = 17u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 8) % n
        };
        for _ in 0..200 {
            let (mut w, mut plain) = (CellWriters::default(), BTreeMap::<Key, u32>::new());
            for _ in 0..12 {
                match next(4) {
                    0 | 1 => {
                        let (r, c, h, site) = (next(12), next(3), next(6), next(3) + 1);
                        let list: Vec<_> = (r..=r + h).map(|r| ((0, r, c), site)).collect();
                        plain.extend(list.iter().copied());
                        w.record(list.into_iter());
                    }
                    kind => {
                        let (at, n) = (next(14), next(3) + 1);
                        let map = |r: u32, c: u32| {
                            if kind == 2 {
                                Some((if r >= at { r + n } else { r }, c))
                            } else if (at..at + n).contains(&r) {
                                None
                            } else {
                                Some((if r >= at { r - n } else { r }, c))
                            }
                        };
                        plain = plain
                            .into_iter()
                            .filter_map(|((s, r, c), v)| map(r, c).map(|(r, c)| ((s, r, c), v)))
                            .collect();
                        w.map(0, map);
                    }
                }
                let want: Vec<_> = (0..70)
                    .flat_map(|r| (0..3).map(move |c| (0usize, r, c)))
                    .map(|k| plain.get(&k).copied())
                    .collect();
                assert_eq!(cells(&w, 0, 70, 3), want);
            }
        }
    }

    #[test]
    fn m3x668_too_many_runs_make_every_author_unknown() {
        let mut w = CellWriters::default();
        w.record((0..=MAX_RUNS as u32).map(|r| ((0, r / 2, r % 2 * 2), r / 2 % 2 + 1)));
        assert_eq!(w.get((0, 0, 0)), Some(COMPACTED_BASELINE_SITE));
        assert!(w.any_other(0, 1, |_, _| false));
    }
}
