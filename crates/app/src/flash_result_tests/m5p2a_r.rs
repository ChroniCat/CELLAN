#![cfg(test)]

use super::*;
#[test]
fn m5p2a_438_ambiguous_price_outside_sample_is_not_committed() {
    let _env = TestEnv::new("price-rules");
    for (mismatch, cross) in [(1, false), (17, false), (20, false), (1, true), (17, true)] {
        let ctx = Context::default();
        let mut app = fixture(&ctx, &[""], "100");
        let s = app.wb.sheet_mut(0);
        s.set(
            0,
            1,
            Cell {
                value: Value::Number(100.),
                formula: None,
            },
        );
        for i in 0..21 {
            if cross {
                s.set(
                    i,
                    0,
                    sheetcore::wps_data::text_cell(&format!("原价{}元", 100 + i)),
                );
                s.set(
                    i,
                    2,
                    sheetcore::wps_data::text_cell(&format!(
                        "实付{}元",
                        if i == mismatch { 997 } else { 100 + i }
                    )),
                );
                continue;
            }
            s.set(
                i,
                0,
                sheetcore::wps_data::text_cell(&format!(
                    "原价{}元实付{}元",
                    100 + i,
                    if i == mismatch { 997 } else { 100 + i }
                )),
            );
        }
        app.flash_fill_from_shortcut();
        assert_eq!(
            app.wb.sheet(0).value(mismatch, 1),
            Value::Empty,
            "mismatch row {}",
            mismatch + 1
        );
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(app.editor.flash_pending.is_some(), "{}", app.status);
    }
}
