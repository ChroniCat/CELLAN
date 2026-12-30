#![cfg(test)]

use super::*;
#[test]
fn m5p2a_940_prompt_excludes_hidden_rows_and_columns() {
    let _env = crate::test_env::TestEnv::new("qv-native-summary");
    for case in ["full", "userRow", "filterRow", "hiddenCol", "hiddenHead"] {
        let mut w = Workbook::new_blank();
        let s = &mut w.sheets[0];
        for (r, v) in ["订单号", "A", "Z"].into_iter().enumerate() {
            s.set(r as u32, 0, sheetcore::wps_data::text_cell(v));
        }
        s.set(0, 1, sheetcore::wps_data::text_cell("金额"));
        for (r, n) in [(1, 10.), (2, 88888.)] {
            s.set(
                r,
                1,
                sheetcore::Cell {
                    value: Value::Number(n),
                    formula: None,
                },
            );
        }
        let mut sel = (0, 0);
        let mut rect = vec![(0, 0, 2, 1)];
        match case {
            "userRow" => {
                s.hidden_rows_user.insert(2);
                s.rows.set(2, 0.);
            }
            "filterRow" => {
                s.hidden_rows.insert(2);
            }
            "hiddenCol" => {
                s.hidden_cols.insert(1);
                s.cols.set(1, 0.);
            }
            "hiddenHead" => {
                s.hidden_rows_user.insert(0);
                s.rows.set(0, 0.);
            }
            "blank" => {
                sel = (99, 25);
                rect = vec![(99, 25, 99, 25)];
            }
            "multi" => {
                sel = (2, 1);
                rect = vec![(1, 1, 1, 1), (2, 1, 2, 1)];
            }
            _ => {}
        }
        let p = build_quick_prompt(AiQuickKind::SummarizeSelection, &w, 0, sel, &rect);
        let c = build_quick_prompt(AiQuickKind::CleanSelection, &w, 0, sel, &rect);
        for prompt in [p, c] {
            assert_eq!(
                prompt.wire_text.contains("88888"),
                matches!(case, "full" | "hiddenHead"),
                "{case} {}",
                prompt.wire_text
            );
            if case == "hiddenHead" {
                assert!(!prompt.wire_text.contains("订单号"));
            }
        }
    }
}
