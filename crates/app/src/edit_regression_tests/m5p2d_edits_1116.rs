#![cfg(test)]
use super::*;

#[test]
fn m5p2d_1116_current_region_expands_past_256_and_stops_at_gap() {
    let _env = crate::test_env::TestEnv::new("m5p2d-1116");
    for horizontal in [false, true] {
        for gap in [false, true] {
            let mut a = app();
            for i in 0..1000 {
                if gap && i == 407 {
                    continue;
                }
                let (r, c) = if horizontal { (0, i) } else { (i, 0) };
                a.wb.sheets[0].set(r, c, number(1.));
            }
            let edge = if gap { 406 } else { 999 };
            let expected = if horizontal {
                (0, 0, 0, edge)
            } else {
                (0, 0, edge, 0)
            };
            assert_eq!(a.current_region_rect(0, 0), expected);
            let (r, c) = if horizontal { (0, 999) } else { (999, 0) };
            assert_eq!(
                a.current_region_rect(r, c),
                sheetcore::sort_filter::current_region(a.wb.sheet(0), r, c)
            );
        }
    }
}
