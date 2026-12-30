#![cfg(test)]

use super::*;
#[test]
fn m5p2a_946_spaced_currency_header_still_requires_matching_currency() {
    let _e = crate::test_env::TestEnv::new("ocr-led07");
    let src = |right: bool, rows: Value, manual: bool| {
        let name = if right {
            "/input/b.csv"
        } else {
            "/input/a.csv"
        };
        let v = if manual {
            json!({"path":name,"header_row":1,"key_col":1,"amount_col":2})
        } else {
            json!({"path":name})
        };
        Table::new(
            Source::parse(&v).unwrap(),
            json!({"rows":rows,"sheet":"data"}),
        )
        .unwrap()
    };
    for cur in ["币种", "币别", "币 别", "结算币 别", "货 币", "ＣＣＹ"] {
        let a = src(
            false,
            json!([["订单号", "金额", cur], ["X1", 100, "USD"]]),
            false,
        );
        let b = src(
            true,
            json!([["订单号", "金额", cur], ["X1", 100, "CNY"]]),
            false,
        );
        let r = analyze(a, Some(b), true, 4, false).unwrap();
        assert!(
            matches!(r["status"].as_str(), Some("needs_review" | "differences")),
            "{cur} {}",
            r["status"]
        );
    }
}
