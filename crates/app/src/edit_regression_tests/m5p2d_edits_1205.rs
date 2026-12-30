#![cfg(test)]
use super::*;

#[test]
fn m5p2d_1205_row_sort_uses_checked_direction_and_rejects_empty_keys() {
    let _env = crate::test_env::TestEnv::new("m5p2d-1205");
    for enabled in [false, true] {
        let mut a = app();
        for (r, row) in [[30., 10., 20.], [2., 3., 1.], [77., 6., 8.]]
            .iter()
            .enumerate()
        {
            for (c, n) in row.iter().enumerate() {
                a.wb.sheet_mut(0).set(r as u32, c as u32, number(*n));
            }
        }
        a.sel = (0, 0);
        a.sel_end = (2, 2);
        let dlg = DataDlg {
            tab: 0,
            keys: vec![(0, true, false), (1, false, enabled)],
            header: false,
            sort_by_row: true,
            ..Default::default()
        };
        a.run_sort(&dlg);
        let expected = if enabled {
            [30., 20., 10.]
        } else {
            [30., 10., 20.]
        };
        for (c, n) in expected.into_iter().enumerate() {
            assert_eq!(a.wb.sheet(0).value(0, c as u32), Value::Number(n));
        }
        assert_eq!(a.undo.can_undo(), enabled);
        if enabled {
            a.do_undo(false);
            assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(10.));
        }
    }
}
