#![cfg(test)]
use super::*;

#[test]
fn m5p2d_1096_invalid_subtotal_columns_do_not_insert_rows() {
    let _env = crate::test_env::TestEnv::new("m5p2d-1096");
    for key in ["0", "0列", "16385", "XFE", "ZZZZZZZZZZZZZZZZZ", "1列列"] {
        let mut a = app();
        let sh = &mut a.wb.sheets[0];
        sh.set(0, 0, text("地区"));
        sh.set(0, 1, text("金额"));
        for (i, area) in [(1, "北"), (2, "北"), (3, "南")] {
            sh.set(i, 0, text(area));
            sh.set(i, 1, number(i as f64));
        }
        assert!(
            a.subtotal_run("A1:B4", key, "B", sheetcore::subtotal::SubFn::Sum)
                .is_err(),
            "{key}"
        );
        assert!(!a.undo.can_undo());
        assert_eq!(a.wb.sheet(0).value(3, 1), Value::Number(3.));
        assert_eq!(SheetApp::parse_col(key), None);
    }
    for (k, want) in [("1", 0), ("A列", 0), (" xfd ", 16383), ("16384", 16383)] {
        assert_eq!(SheetApp::parse_col(k), Some(want));
    }
}
