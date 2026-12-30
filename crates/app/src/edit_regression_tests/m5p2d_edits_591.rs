#![cfg(test)]
use super::*;

#[test]
fn m5p2d_591_pen_uses_visible_merged_outline_only_and_erases_neighbor() {
    use crate::border_brush::{BorderBrush as B, BorderHit as H};
    let env = crate::test_env::TestEnv::new("m5p2d-591");
    for (r, c, side) in [(1, 1, 0), (2, 3, 1), (1, 2, 2), (2, 2, 3)] {
        let mut a = app();
        a.wb.sheet_mut(0).merge_range(1, 1, 2, 3);
        a.clipboard.border_brush_style = 2;
        let (nr, nc) = [(1, 0), (1, 4), (0, 1), (3, 1)][side];
        let mut old = a.wb.styles.get(0).clone();
        old.border[side ^ 1].style = 1;
        let sid = a.wb.styles.intern(old);
        a.wb.sheet_mut(0).set_style(nr, nc, sid);
        let h = H {
            row: r,
            col: c,
            side: Some(side),
        };
        a.paint_border_drag(h, h, B::Outline);
        let state = |wb: &sheetcore::Workbook, r, c| {
            wb.styles
                .get(wb.sheet(0).style_of(r, c))
                .border
                .map(|b| b.style)
        };
        let path = env.path(&format!("merged-{side}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        let disk = sheetcore::xlsx::load(&path).unwrap();
        for wb in [&a.wb, &disk] {
            for row in 1..=2 {
                for col in 1..=3 {
                    let outer = [col == 1, col == 3, row == 1, row == 2];
                    let mut expected = [0; 4];
                    if outer[side] {
                        expected[side] = 2;
                    }
                    assert_eq!(state(wb, row, col), expected, "{row},{col},side={side}");
                }
            }
        }
        assert_eq!(state(&a.wb, nr, nc)[side ^ 1], 2);
        a.paint_border_drag(h, h, B::Erase);
        assert_eq!(state(&a.wb, nr, nc)[side ^ 1], 0);
        for row in 1..=2 {
            for col in 1..=3 {
                assert_eq!(state(&a.wb, row, col), [0; 4]);
            }
        }
        a.do_undo(false);
        assert_eq!(state(&a.wb, nr, nc)[side ^ 1], 2);
        a.do_undo(false);
        assert_eq!(state(&a.wb, nr, nc)[side ^ 1], 1);
        for row in 1..=2 {
            for col in 1..=3 {
                assert_eq!(state(&a.wb, row, col), [0; 4]);
            }
        }
    }
}
