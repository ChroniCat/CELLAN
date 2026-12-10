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

#[test]
fn partitioned_settlement_merges_large_interleaved_sources_and_currencies() {
    // 108,001 detail rows across four sources. The final malformed line
    // invalidates a key which otherwise balanced across three sorted runs.
    const N: usize = 36_000;
    let keys: Vec<Value> = (0..N).map(|k| json!(k)).collect();
    let cny = json!("CNY");
    let usd = json!("USD");
    let unknown = json!("?");
    let due = json!(100);
    let part = json!(30);
    let rest = json!(70);
    let short = json!(60);
    let extra = json!(80);
    let left: Vec<_> = keys
        .iter()
        .enumerate()
        .map(|(k, key)| Entry {
            source: 1,
            row: k + 2,
            key,
            amount: &due,
            currency: Some(if k % 2 == 0 { &cny } else { &usd }),
            party: None,
        })
        .collect();
    let mut right = Vec::with_capacity(N * 2 + 1);
    for (i, k) in (0..N).rev().enumerate() {
        right.push(Entry {
            source: 2,
            row: i + 2,
            amount: &part,
            ..left[k]
        });
    }
    for i in 0..N {
        let k = (i + N / 2) % N;
        let amount = match k {
            0 => &short,
            1 => &extra,
            _ => &rest,
        };
        right.push(Entry {
            source: 3,
            row: i + 2,
            amount,
            ..left[k]
        });
    }
    right.push(Entry {
        source: 4,
        row: 2,
        currency: Some(&unknown),
        ..left[2]
    });
    let (report, specs) = settle(left, right, "one_to_many", 2, false).unwrap();
    assert!(specs.is_none());
    assert_eq!(report["partitioned_rows"], 108001);
    assert!(report["partitions"].as_u64().unwrap() > 1);
    assert_eq!(report["group_count"], N + 1);
    assert_eq!(report["matched_groups"], N - 3);
    assert_eq!(report["blocked_groups"], 2);
    assert_eq!(
        report["issue_counts"],
        json!({"partial":1,"overpaid":1,"invalid_currency":2})
    );
    assert_eq!(report["examples_truncated"], true);
    assert_eq!(report["examples"][0]["left_row"], 2);
    assert_eq!(report["examples"][0]["right_source"], 2);
    assert_eq!(report["examples"][0]["right_row"], N + 1);
    assert_eq!(report["totals_complete"], false);
    let totals = &report["totals_by_currency"];
    assert_eq!(totals["CNY"]["applied_cents"], 179989000);
    assert_eq!(totals["CNY"]["held_left_cents"], 10000);
    assert_eq!(totals["CNY"]["held_right_cents"], 10000);
    assert_eq!(totals["CNY"]["outstanding_cents"], 1000);
    assert_eq!(totals["USD"]["applied_cents"], 180000000);
    assert_eq!(totals["USD"]["overpaid_cents"], 1000);
}

#[test]
fn partitioned_settlement_never_splits_a_hot_key_or_returns_cancelled_prefix() {
    let n = partition::TARGET_ROWS + 8;
    let a = [json!(["K", n])];
    let b = vec![json!(["K", 1]); n];
    let result = run(&a, &b, "one_to_many");
    assert_eq!(result["partitions"], 1);
    assert_eq!(result["matched"], true);
    let mut visits = 0;
    let error = settle_with_progress(
        entries(1, &a),
        entries(2, &b),
        "one_to_many",
        8,
        false,
        false,
        &mut || {
            visits += 1;
            // Abort after both sort runs are ready, during the merge itself.
            visits < 4
        },
    )
    .unwrap_err();
    assert!(error.contains("取消"));
    let mut invalid = b;
    invalid[n - 1] = json!(["K", -1]);
    let result = run(&a, &invalid, "one_to_many");
    assert_eq!(result["issue_counts"]["mixed_sign"], 1);
    assert_eq!(
        result["totals_by_currency"]["unspecified"]["held_right_cents"],
        n * 100
    );
    let mut duplicate = entries(2, &invalid);
    duplicate[n - 1].row = 2;
    assert!(settle(entries(1, &a), duplicate, "auto", 1, false).is_err());
}
