#![cfg(test)]
use super::*;
use crate::{Workbook, cells::Shift, sparkline::Sparkline, structural::CellShift};

thread_local! { static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
pub(super) fn visit() {
    VISITS.with(|v| v.set(v.get() + 1));
}

#[test]
fn m5p2b_475_sparkline_shift_validates_and_replays_with_bounded_visits() {
    for n in [64u32, 128] {
        let mut wb = Workbook::new_blank();
        for r in 0..n {
            wb.sheet_mut(0).sparklines.push(Sparkline {
                r,
                c: 4,
                rect: (r, 0, r, 3),
                ..Default::default()
            });
        }
        let patch =
            CellShiftPatch::prepare(&wb, 0, CellShift::new((0, 4, 0, 4), Shift::Vertical, true))
                .unwrap();
        assert!(patch.wire_valid());
        let mut conflict = wb.clone();
        let duplicate = conflict.sheet(0).sparklines[3].clone();
        conflict.sheet_mut(0).sparklines.push(duplicate);
        assert!(!patch.matches(&conflict, true));

        VISITS.with(|v| v.set(0));
        assert!(patch.matches(&wb, true));
        let verify = VISITS.with(|v| v.replace(0));
        assert!(patch.apply_committed(&mut wb, true));
        let apply = VISITS.with(|v| v.replace(0));
        assert_eq!(wb.sheet(0).sparklines.len(), n as usize);
        for (i, spark) in wb.sheet(0).sparklines.iter().enumerate() {
            let row = i as u32;
            assert_eq!(
                (spark.r, spark.c, spark.rect),
                (row + 1, 4, (row, 0, row, 3))
            );
        }
        assert!(patch.matches(&wb, false));
        assert!(patch.apply_committed(&mut wb, false));
        let mut positions: Vec<_> = wb
            .sheet(0)
            .sparklines
            .iter()
            .map(|s| (s.r, s.c, s.rect))
            .collect();
        positions.sort_unstable();
        for (i, &(r, c, rect)) in positions.iter().enumerate() {
            assert_eq!((r, c, rect), (i as u32, 4, (r, 0, r, 3)));
        }
        eprintln!("n={n} verify={verify} apply={apply}");
        assert!(
            verify > 0 && apply > 0 && verify + apply <= n as usize * 16,
            "n={n} verify={verify} apply={apply}"
        );
    }
}
