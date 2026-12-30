#![cfg(test)]
use super::*;

#[test]
fn m5p2d_476_sort_allows_adjacent_formula_and_guards_real_spills() {
    let _env = crate::test_env::TestEnv::new("m5p2d-476");
    for transposed in [false, true] {
        let mut a = app();
        let sh = a.wb.sheet_mut(0);
        let (anchor, expr) = if transposed {
            ((1, 0), "=SEQUENCE(1,4)")
        } else {
            ((0, 1), "=SEQUENCE(4)")
        };
        sh.set(anchor.0, anchor.1, formula(expr));
        for i in 1..=3 {
            let (r, c) = if transposed { (0, i) } else { (i, 0) };
            sh.set(
                r,
                c,
                if i == 1 {
                    formula("=3+0")
                } else {
                    number((i - 1) as f64)
                },
            );
        }
        sheetcore::formula::recalc_all(&mut a.wb);
        let sh = a.wb.sheet(0);
        assert_eq!(sh.spilled.len(), 3);
        let neighbor = if transposed {
            (0, 1, 0, 3)
        } else {
            (1, 0, 3, 0)
        };
        let (r, c) = anchor;
        assert!(sheetcore::sort_filter::validate_sort_region(sh, neighbor).is_ok());
        assert!(sheetcore::sort_filter::validate_sort_region(sh, (r, c, r, c)).is_err());
        assert!(sheetcore::sort_filter::validate_sort_region(sh, (1, 1, 1, 1)).is_err());

        let sh = a.wb.sheet_mut(0);
        if transposed {
            sheetcore::sort_filter::sort_range_by_row(sh, 0, 1, 0, 3, 0, true).unwrap();
        } else {
            sheetcore::sort_filter::sort_range(sh, 1, 0, 3, 0, 0, true).unwrap();
        }
        sheetcore::formula::recalc_all(&mut a.wb);
        for i in 1..=3 {
            let (r, c) = if transposed { (0, i) } else { (i, 0) };
            assert_eq!(a.wb.sheet(0).value(r, c), Value::Number(i as f64));
            assert_eq!(
                a.wb.sheet(0)
                    .value(r + u32::from(transposed), c + u32::from(!transposed)),
                Value::Number((i + 1) as f64)
            );
        }
    }
}
