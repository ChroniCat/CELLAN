#![cfg(test)]

use super::*;
#[test]
fn m5p2a_1484_count_by_value_distinguishes_empty_text_and_numbers() {
    let _env = crate::test_env::TestEnv::new("qhreshape");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut p = crate::ui_prefs::UiPrefs::default();
        p.user_name = "synthetic".into();
        let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
        app.workspace.detached_canvas = false;
        app
    };

    for (agg, value) in [
        (AggFunc::Count, None),
        (AggFunc::Count, Some(2)),
        (AggFunc::Count, Some(3)),
        (AggFunc::CountA, Some(2)),
    ] {
        let mut a = mk();
        a.workspace.has_open_workbook = true;
        fill(
            a.wb.sheet_mut(0),
            0,
            &[
                &["部门", "城市", "金额", "空白"],
                &["市场", "上海", "10"],
                &["市场", "上海", ""],
                &["市场", "上海", "abc"],
            ],
        );
         let result=run_reshape(&mut a,&ctx,|p|{p.mode=ReshapeMode::PivotExpand;p.row_keys=vec![0];p.col_field=Some(1);p.value_field=value;p.agg=agg;p.add_col_total=false;p.add_row_total=false;});
assert!(result.is_ok(), "{result:?}");
        let expected = if agg == AggFunc::CountA {
            2.
        } else {
            match value {
                None => 3.,
                Some(2) => 1.,
                _ => 0.,
            }
        };
        assert_eq!(
            a.wb.sheets.last().unwrap().value(1, 1),
            sheetcore::Value::Number(expected)
        );
    }
}
