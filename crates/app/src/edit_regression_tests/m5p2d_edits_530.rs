#![cfg(test)]
use super::*;

#[test]
fn m5p2d_530_collapse_columns_keeps_one_visible_without_history_on_refusal() {
    let _env = crate::test_env::TestEnv::new("m5p2d-530");
    let n = sheetcore::sync::MAX_COLS;
    for remaining in [1, 2] {
        let mut a = app();
        let sh = a.wb.sheet_mut(0);
        sh.hidden_cols.extend(remaining..n);
        sh.col_levels.insert(0, 1);
        a.sel = (0, 0);
        a.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        let before = a.wb.dirty;
        a.toggle_detail(true);
        if remaining == 1 {
            assert_eq!(a.wb.sheet(0).hidden_cols.len(), (n - 1) as usize);
            assert!(!a.wb.sheet(0).hidden_cols.contains(&0));
            assert!(!a.undo.can_undo());
            assert_eq!(a.wb.dirty, before);
        } else {
            assert!(a.wb.sheet(0).hidden_cols.contains(&0));
            assert!(!a.wb.sheet(0).hidden_cols.contains(&1));
            a.do_undo(false);
            assert!(!a.wb.sheet(0).hidden_cols.contains(&0));
        }
    }
}
