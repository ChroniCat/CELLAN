use super::*;

fn entries(source: usize, rows: &[Value]) -> Vec<Entry<'_>> {
    rows.iter()
        .enumerate()
        .map(|(i, r)| Entry {
            source,
            row: i + 2,
            key: &r[0],
            amount: &r[1],
            currency: r.get(2),
            party: r.get(3),
        })
        .collect()
}

fn run(a: &[Value], b: &[Value], mode: &str) -> Value {
    settle(entries(1, a), entries(2, b), mode, 8, false)
        .unwrap()
        .0
}

#[test]
fn installments_partial_overpayment_unpaid_and_orphan_are_separate() {
    let a = [
        json!(["001", "100.00", "人民币", "甲"]),
        json!(["002", "(10.00)", "USD", "乙"]),
        json!(["003", "30.01", "CNY", "丙"]),
        json!(["004", "5.00", "CNY", "丁"]),
    ];
    let b = [
        json!(["001", 10, "CNY"]),
        json!(["001", "79.99", "RMB"]),
        json!(["002", -3, "USD"]),
        json!(["002", "(7.00)", "USD"]),
        json!(["003", 30.02, "CNY"]),
        json!(["1", 23.05, "CNY"]),
    ];
    let (v, pages) = settle(entries(1, &a), entries(2, &b), "one_to_many", 2, true).unwrap();
    assert_eq!(
        v["issue_counts"],
        json!({"partial":1,"overpaid":1,"unpaid":1,"right_only":1})
    );
    assert_eq!(v["matched_groups"], 1);
    assert_eq!(v["blocked_groups"], 0);
    assert_eq!(v["examples_truncated"], true);
    assert_eq!(v["examples"].as_array().unwrap().len(), 2);
    assert_eq!(v["examples"][0]["left_source"], 1);
    assert_eq!(v["examples"][0]["right_count"], 2);
    assert_eq!(v["examples"][0]["delta_cents"], 1001);
    let t = &v["totals_by_currency"]["CNY"];
    assert_eq!(t["applied_cents"], 12000);
    assert_eq!(t["outstanding_cents"], 1501);
    assert_eq!(t["overpaid_cents"], 1);
    assert_eq!(t["unallocated_cents"], 2305);
    assert_eq!(v["totals_by_currency"]["USD"]["applied_cents"], 1000);
    assert_eq!(v["totals_by_currency"]["USD"]["left_cents"], -1000);
    let pages = pages.unwrap();
    let expected = [
        ("核销汇总", None),
        ("未收齐", Some(2)),
        ("金额差异", Some(2)),
        ("未匹配", Some(2)),
        ("异常清单", Some(4)),
        ("核销明细", Some(10)),
    ];
    for (page, (name, details)) in pages.iter().zip(expected) {
        assert_eq!(page["name"], name);
        if let Some(n) = details {
            assert_eq!(page["rows"].as_array().unwrap().len(), n + 1);
        }
    }
    assert_eq!(pages[1]["rows"][1][2], "甲");
    assert_eq!(pages[5]["rows"][3][2], 2);
    assert_eq!(pages[5]["rows"][3][3], 3);
    assert_eq!(pages[5]["rows"][3][4], "001");
}

#[test]
fn grouped_payments_require_the_requested_cardinality_and_never_guess_many_to_many() {
    let many = [json!(["K", 10]), json!(["K", 20])];
    let one = [json!(["K", 30])];
    for mode in ["strict", "one_to_many", "many_to_one", "auto"] {
        let r = run(&many, &one, mode);
        assert_eq!(r["matched"], matches!(mode, "auto" | "many_to_one"), "{r}");
        let r = run(&one, &many, mode);
        assert_eq!(r["matched"], matches!(mode, "auto" | "one_to_many"), "{r}");
        let r = run(&many, &many, mode);
        assert_eq!(r["matched"], false);
        assert_eq!(r["issue_counts"]["ambiguous_group"], 1);
        assert_eq!(
            r["totals_by_currency"]["unspecified"]["held_right_cents"],
            3000
        );
        assert_eq!(r["totals_by_currency"]["unspecified"]["applied_cents"], 0);
    }
    let paid = [json!(["K", 12.35])];
    let r = run(&many, &paid, "many_to_one");
    assert_eq!(r["issue_counts"]["partial"], 1);
    assert_eq!(
        r["totals_by_currency"]["unspecified"]["outstanding_cents"],
        1765
    );
    assert_eq!(r["examples"][0]["left_count"], 2);
    assert!(settle(entries(1, &one), entries(1, &one), "auto", 1, false).is_err());
    assert!(settle(entries(1, &one), entries(2, &one), "guess", 1, false).is_err());
}

#[test]
fn invalid_lines_block_entire_key_without_cross_currency_or_sign_netting() {
    let a = [json!(["A", 10, "CNY", "甲"])];
    for (line, kind) in [
        (json!(["A", 0.001, "CNY", "甲"]), "invalid_amount"),
        (json!(["A", "bad", "CNY", "甲"]), "invalid_amount"),
        (json!(["A", null, "CNY", "甲"]), "invalid_amount"),
        (json!(["A", 0, "CNY", "乙"]), "party_mismatch"),
        (json!(["A", 0, "CNY", ""]), "invalid_party"),
        (json!(["A", 0, "unknown", "甲"]), "invalid_currency"),
        (json!(["A", -1, "CNY", "甲"]), "mixed_sign"),
    ] {
        let b = [json!(["A", 10, "CNY", "甲"]), line];
        let r = run(&a, &b, "one_to_many");
        assert_eq!(r["matched_groups"], 0, "{r}");
        assert!(
            r["issue_counts"][kind].as_u64().is_some_and(|n| n > 0),
            "{r}"
        );
        assert_eq!(r["totals_by_currency"]["CNY"]["applied_cents"], 0);
        assert_eq!(r["totals_by_currency"]["CNY"]["held_left_cents"], 1000);
    }
    let bad = [json!(["A", 10, "USD", "甲"])];
    let r = run(&a, &bad, "auto");
    assert_eq!(r["issue_counts"]["currency_mismatch"], 2);
    assert_eq!(r["totals_by_currency"]["USD"]["unallocated_cents"], 0);
    let empty = [json!(["", 10, "CNY"]), json!([null, 10, "CNY"])];
    assert_eq!(
        run(&empty, &empty, "auto")["issue_counts"]["invalid_key"],
        4
    );
    let parties = [json!(["A", 1, "CNY", "甲"]), json!(["A", 9, "CNY", "乙"])];
    let b = [json!(["A", 10, "CNY"])];
    assert_eq!(
        run(&parties, &b, "auto")["issue_counts"]["party_mismatch"],
        1
    );
    assert!(
        settle(
            entries(1, &a),
            entries(2, &[json!(["A", 10])]),
            "auto",
            1,
            false
        )
        .is_err()
    );
    let separate = [json!(["K", 10, "USD"]), json!(["K", 13, "CNY"])];
    assert_eq!(run(&separate, &separate, "auto")["matched_groups"], 2);
}

#[test]
fn settlement_report_keeps_literal_text_exact_amounts_and_export_limits() {
    let rows = [
        json!(["=1+1", "9999999999999.99", "CNY", "+A"]),
        json!(["=1+1", "9999999999999.99", "CNY", "+A"]),
    ];
    let (s, pages) = settle(entries(1, &rows), vec![], "many_to_one", 8, true).unwrap();
    assert_eq!(
        s["totals_by_currency"]["CNY"]["outstanding_cents"],
        1999999999999998i64
    );
    let pages = pages.unwrap();
    assert_eq!(pages[1]["rows"][1][1], "=1+1");
    assert_eq!(pages[1]["rows"][1][2], "+A");
    assert_eq!(pages[1]["rows"][1][4], "19999999999999.98");
    assert!(
        pages
            .iter()
            .flat_map(|p| p["rows"].as_array().unwrap())
            .flat_map(|row| row.as_array().unwrap())
            .all(|v| v.get("formula").is_none())
    );
    let long = [json!(["A".repeat(32768), 0])];
    assert!(settle(entries(1, &long), vec![], "auto", 1, true).is_err());
    let many = vec![json!(["K", 1]); 22500];
    assert!(settle(entries(1, &many), vec![], "many_to_one", 1, true).is_err());
    let v = run(&many, &[], "many_to_one");
    assert_eq!(
        v["totals_by_currency"]["unspecified"]["outstanding_cents"],
        2250000
    );
    let overflow = vec![json!(["K", "9999999999999.99"]); 9224];
    assert!(settle(entries(1, &overflow), vec![], "many_to_one", 1, false).is_err());
}
