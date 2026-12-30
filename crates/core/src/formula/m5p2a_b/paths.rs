#![cfg(test)]

use super::*;

#[test]
fn m5p2a_93_groupby_keeps_each_parent_contiguous_before_sorting_children() {
    for middle in ["ẞ", "X", "ß"] {
        let mut wb = Workbook::new_blank();
        for (i, label) in ["ß", middle, "ß"].into_iter().enumerate() {
            let r = i as u32;
            wb.sheet_mut(0).set(r, 0, text(label));
            wb.sheet_mut(0).set(r, 1, num(r as f64 + 1.));
            wb.sheet_mut(0).set(r, 2, num(1.));
        }
        for sort in ["1", "-1"] {
            let src = format!("=GROUPBY(A1:B3,C1:C3,SUM,0,2,{sort})");
            let result = eval_formula(&wb, 0, &src);
            let FValue::Array(a) = result else {
                panic!("{src}: {result:?}")
            };
            assert_eq!(
                a.rows,
                if middle == "ß" { 5 } else { 6 },
                "{middle} {src}: {a:?}"
            );
            assert_eq!(a.get(a.rows - 1, 2), FValue::Number(3.));
            assert_eq!(
                (0..a.rows - 1)
                    .filter(|&i| a.get(i, 1) == FValue::Text("".into())
                        && a.get(i, 2) == FValue::Number(if middle == "ß" { 3. } else { 2. }))
                    .count(),
                1,
                "{a:?}"
            );
        }
    }
}

#[test]
fn m5p2a_106_percentof_uses_sum_cancellation_in_both_arguments_and_subtotals() {
    let mut wb = Workbook::new_blank();
    for (r, label, v) in [(0, "a", 0.1), (1, "b", 0.2), (2, "b", -0.3)] {
        wb.sheet_mut(0).set(r, 1, text(label));
        wb.sheet_mut(0).set(r, 2, num(v));
    }
    let calc = |src| eval_formula(&wb, 0, src);
    assert_eq!(calc("=PERCENTOF(C1,C1:C3)"), FValue::Error(ErrKind::Div0));
    assert_eq!(calc("=PERCENTOF(C1:C3,C1)"), FValue::Number(0.));
    assert_eq!(calc("=PERCENTOF(1E-20,2E-20)"), FValue::Number(0.5));
    let FValue::Array(a) = calc("=GROUPBY(B1:B3,C1:C3,PERCENTOF,0,1)") else {
        panic!()
    };
    assert_eq!(a.get(0, 1), FValue::Error(ErrKind::Div0));
    assert_eq!(a.get(1, 1), FValue::Error(ErrKind::Div0));
}

#[test]
fn m5p2a_108_quartile_rejects_negative_fractions_before_truncation() {
    let mut wb = Workbook::new_blank();
    for i in 0..65 {
        wb.sheet_mut(0).set(i, 0, num(i as f64 + 1.));
    }
    let mut want = Vec::new();
    for n in [63, 64, 65] {
        for f in ["QUARTILE", "QUARTILE.INC"] {
            for extra in ["", "+0"] {
                for (k, out) in [
                    ("-0.5", Value::Error(ErrKind::Num)),
                    ("0", Value::Number(1.)),
                ] {
                    let row = want.len() as u32;
                    wb.sheet_mut(0)
                        .set(row, 2, formula(&format!("={f}(A1:A{n}{extra},{k})")));
                    want.push((0, row, 2, out));
                }
            }
        }
    }
    check_everywhere(&wb, (0, 0, 0), &want);
    let FValue::Array(a) = eval_formula(&wb, 0, "=AGGREGATE(17,4,A1:A64,{-0.5,0})") else {
        panic!()
    };
    assert_eq!(
        &a.data[..],
        &[FValue::Error(ErrKind::Num), FValue::Number(1.)]
    );
}

fn lookup_data() -> Workbook {
    let mut wb = Workbook::new_blank();
    for (i, s) in [(0, "A"), (1, "C")] {
        wb.sheet_mut(0).set(i, 6, text(s));
        wb.sheet_mut(0).set(i, 4, num(i as f64 + 1.));
        wb.sheet_mut(0).set(i, 5, num(i as f64 + 7.));
    }
    wb
}

#[test]
fn m5p2a_111_vlookup_returns_the_original_concatenated_key_after_matching() {
    let mut wb = lookup_data();
    let mut want = Vec::new();
    for (r, (key, index, out)) in [
        ("a1", 1, Value::text("A1")),
        ("A*", 1, Value::text("A1")),
        ("C?", 1, Value::text("C2")),
        ("A1", 2, Value::Number(7.)),
        ("XX", 1, Value::Error(ErrKind::Na)),
        ("XX", 3, Value::Error(ErrKind::Na)),
        ("A1", 3, Value::Error(ErrKind::Ref)),
    ]
    .into_iter()
    .enumerate()
    {
        wb.sheet_mut(0).set(
            r as u32,
            8,
            formula(&format!(
                "=VLOOKUP(\"{key}\",HSTACK(G1:G2&E1:E2,F1:F2),{index},FALSE)"
            )),
        );
        want.push((0, r as u32, 8, out));
    }
    check_everywhere(&wb, (0, 0, 6), &want);
}

#[test]
fn m5p2a_114_batch_xmatch_honors_approximate_modes_on_computed_columns() {
    let wb = lookup_data();
    for range in ["UPPER(G1:G2)", "G1:G2&\"\"", "G1:G2"] {
        for (modes, want) in [
            ("-1", [1, 2]),
            ("1", [2, 0]),
            ("-1,-1", [1, 2]),
            ("-1,2", [1, 2]),
            ("{-1;1}", [1, 0]),
            ("1,{-1;1}", [2, 0]),
        ] {
            let src = format!("=XMATCH({{\"B\";\"D\"}},{range},{modes})");
            let got = eval_formula(&wb, 0, &src);
            let FValue::Array(a) = got else {
                panic!("{src}: {got:?}")
            };
            assert_eq!(
                &a.data[..],
                &want.map(|v| if v == 0 {
                    FValue::Error(ErrKind::Na)
                } else {
                    FValue::Number(v as f64)
                }),
                "{src}"
            );
        }
        let src = format!("=XMATCH({{\"A\";\"C\"}},{range},0)");
        let FValue::Array(a) = eval_formula(&wb, 0, &src) else {
            panic!()
        };
        assert_eq!(&a.data[..], &[FValue::Number(1.), FValue::Number(2.)]);
    }
}

#[test]
fn m5p2a_99_unrelated_fullwidth_text_cannot_change_an_exact_lookup() {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, text("fi"));
    wb.sheet_mut(0).set(0, 1, num(127.));
    wb.sheet_mut(0).set(0, 3, formula("=XMATCH(\"ﬁ\",A1:A2,0)"));
    wb.sheet_mut(0)
        .set(1, 3, formula("=XLOOKUP(\"ﬁ\",A1:A2,B1:B2,0)"));
    wb.sheet_mut(0)
        .set(2, 3, formula("=XMATCH(\"fi\",A1:A2,0)"));
    let reference = eval_formula(&wb, 0, "=XMATCH(\"ﬁ\",{\"fi\";\"x\"},0)");
    let want = match reference {
        FValue::Number(1.) => [Value::Number(1.), Value::Number(127.)],
        FValue::Error(ErrKind::Na) => [Value::Error(ErrKind::Na), Value::Number(0.)],
        _ => panic!("{reference:?}"),
    };
    #[cfg(windows)]
    assert_eq!(reference, FValue::Number(1.));
    for unrelated in ["x", "Ｘ", "汉", "x"] {
        wb.sheet_mut(0).set(1, 0, text(unrelated));
        check_everywhere(
            &wb,
            (0, 1, 0),
            &[
                (0, 0, 3, want[0].clone()),
                (0, 1, 3, want[1].clone()),
                (0, 2, 3, Value::Number(1.)),
            ],
        );
    }
}

#[test]
fn m5p2a_148_ordered_sumif_uses_source_order_with_partial_blocks() {
    for (excluded, first, tiny, want) in [(126, 1e15, 0.1, 0.125), (201, -1e15, 0.02, 0.)] {
        for n in [255, 256, 257, 1024, 8192] {
            let mut wb = Workbook::new_blank();
            let sh = wb.sheet_mut(0);
            for i in 0..n {
                sh.set(i, 0, num(if i == excluded { 0. } else { 1. }));
                sh.set(
                    i,
                    1,
                    num(match i {
                        0 => first,
                        1 => tiny,
                        2 => -first,
                        _ => 0.,
                    }),
                );
            }
            for (i, src) in [
                format!("=SUMIF(A1:A{n},\">0\",B1:B{n})"),
                format!("=SUMIFS(B1:B{n},A1:A{n},\">0\",A1:A{n},\"<2\")"),
                format!("=SUMIFS(B1:B{n},A1:A{n},\">0\")"),
            ]
            .into_iter()
            .enumerate()
            {
                sh.set(i as u32, 2, formula(&src));
            }
            for pass in 0..2 {
                recalc_all_force(&mut wb);
                let got = [0, 1, 2].map(|i| wb.sheet(0).value(i, 2));
                assert_eq!(
                    got,
                    [0; 3].map(|_| Value::Number(want)),
                    "{excluded}, n={n}, pass={pass}"
                );
            }
        }
    }
}
