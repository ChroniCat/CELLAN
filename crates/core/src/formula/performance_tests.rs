use super::*;
use crate::model::Value;

fn formula(wb: &mut Workbook, row: u32, col: u32, src: &str) {
    set_formula(&mut wb.sheets[0], row, col, src, FValue::Empty);
}

fn number(wb: &mut Workbook, row: u32, col: u32, value: f64) {
    wb.sheets[0].set(
        row,
        col,
        Cell {
            value: Value::Number(value),
            formula: None,
        },
    );
}

#[test]
fn uncertain_reference_and_its_cross_sheet_readers_use_the_calculated_baseline() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Inputs".into();
    wb.sheets.push(crate::Sheet::new("Report"));
    wb.sheets.push(crate::Sheet::new("Independent"));
    for n in 0..36 {
        let target = if n == 35 {
            "Inputs!A1".into()
        } else {
            format!("BoundName_{}", n + 1)
        };
        wb.names.push((format!("BoundName_{n}"), None, target));
    }
    number(&mut wb, 0, 0, 2.0);
    set_formula(
        &mut wb.sheets[1],
        0,
        0,
        "=IF(Inputs!A1<0,BoundName_0,Inputs!A1+1)",
        FValue::Empty,
    );
    formula(&mut wb, 0, 2, "=Report!A1*2");
    for r in 0..80 {
        set_formula(&mut wb.sheets[2], r, 0, "=2+2", FValue::Empty);
    }
    recalc_all_force(&mut wb);
    let graph = deps::Deps::build_after_recalc(&wb);
    assert!(!graph.requires_full_recalc());
    assert!(
        deps::Deps::build(&wb).requires_full_recalc(),
        "uncalculated dependency baseline stays conservative"
    );
    assert!(deps::Deps::build_with_cached_baseline(&wb, true).requires_full_recalc());
    let unrelated = recalc_dirty(&mut wb, &graph, &[(2, 0, 1)]);
    assert_eq!(
        unrelated, 2,
        "only the uncertain anchor and its reader need a conservative refresh"
    );
    number(&mut wb, 0, 0, 7.0);
    let mut oracle = wb.clone();
    recalc_all_force(&mut oracle);
    let work = recalc_dirty(&mut wb, &graph, &[(0, 0, 0)]);
    assert!(work >= 2 && work < 10, "evaluated {work} formulas");
    assert_eq!(wb.sheets[1].value(0, 0), Value::Number(8.0));
    assert_eq!(wb.sheets[0].value(0, 2), oracle.sheets[0].value(0, 2));
}

#[test]
fn clearing_unknown_spill_obstruction_updates_dynamic_tail_readers_transitively() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(crate::Sheet::new("Report"));
    wb.sheets.push(crate::Sheet::new("Independent"));
    number(&mut wb, 0, 0, 3.0);
    number(&mut wb, 1, 1, 99.0);
    wb.sheets[0].set(
        0,
        4,
        Cell {
            value: Value::Text("A1".into()),
            formula: None,
        },
    );
    wb.sheets[0].set(
        0,
        5,
        Cell {
            value: Value::Text("B3".into()),
            formula: None,
        },
    );
    formula(&mut wb, 0, 1, "=SEQUENCE(INDIRECT(E1),1)");
    formula(&mut wb, 0, 3, "=INDIRECT(F1)");
    set_formula(&mut wb.sheets[1], 0, 0, "=Data!D1*5", FValue::Empty);
    set_formula(&mut wb.sheets[1], 1, 0, "=SUM(Data!B1#)", FValue::Empty);
    for r in 0..64 {
        set_formula(&mut wb.sheets[2], r, 0, "=2+2", FValue::Empty);
    }
    recalc_all_force(&mut wb);
    let graph = deps::Deps::build_after_recalc(&wb);
    assert!(graph.conservatively_tracks_spill((0, 0, 1)));
    assert!(!graph.requires_full_recalc());
    recalc_dirty(&mut wb, &graph, &[(0, 0, 5)]);
    wb.sheets[0].set(1, 1, Cell::default());
    let mut oracle = wb.clone();
    recalc_all_force(&mut oracle);
    let work = recalc_dirty(&mut wb, &graph, &[(0, 1, 1)]);
    assert!(work > 0 && work < 30, "evaluated {work} formulas");
    assert_eq!(wb.sheets[0].spill_shapes, oracle.sheets[0].spill_shapes);
    for (s, r, c) in [(0, 0, 1), (0, 2, 1), (0, 0, 3), (1, 0, 0), (1, 1, 0)] {
        assert_eq!(
            wb.sheets[s].value(r, c),
            oracle.sheets[s].value(r, c),
            "{s}:{r},{c}"
        );
    }
    assert_eq!(wb.sheets[1].value(0, 0), Value::Number(15.0));
}

#[test]
fn stale_spill_watch_finds_new_tail_and_its_later_unblock() {
    let mut wb = Workbook::new_blank();
    number(&mut wb, 0, 0, 2.0);
    formula(&mut wb, 0, 1, "=SEQUENCE(A1,1)");
    formula(&mut wb, 0, 2, "=SUM(B1#)");
    wb.sheets.push(crate::Sheet::new("Independent"));
    for r in 0..40 {
        set_formula(&mut wb.sheets[1], r, 0, "=8+1", FValue::Empty);
    }
    recalc_all_force(&mut wb);
    let graph = deps::Deps::build_after_recalc(&wb);
    number(&mut wb, 0, 0, 5.0);
    recalc_dirty(&mut wb, &graph, &[(0, 0, 0)]);
    for value in [Value::Number(100.0), Value::Empty] {
        wb.sheets[0].set(
            3,
            1,
            Cell {
                value,
                formula: None,
            },
        );
        let mut oracle = wb.clone();
        recalc_all_force(&mut oracle);
        let work = recalc_dirty(&mut wb, &graph, &[(0, 3, 1)]);
        assert!(work > 0 && work < 16, "evaluated {work} formulas");
        for (r, c) in [(0, 1), (3, 1), (4, 1), (0, 2)] {
            assert_eq!(wb.sheets[0].value(r, c), oracle.sheets[0].value(r, c));
        }
    }
}

#[test]
fn deep_forward_chain_preserves_lazy_reads_and_real_cycles() {
    let mut wb = Workbook::new_blank();
    for r in 0..3_000 {
        formula(&mut wb, r, 0, &format!("=IF(TRUE,A{}+1,A1)", r + 2));
    }
    number(&mut wb, 3_000, 0, 0.0);
    assert_eq!(eval_cell(&wb, 0, 0, 0), FValue::number(3_000.0));
    formula(&mut wb, 3_000, 0, "=A3000");
    assert_eq!(eval_cell(&wb, 0, 0, 0), FValue::Error(ErrKind::Circular));
    assert!(take_cycle_cells().contains(&(0, 2999, 0)));
}

#[test]
fn suspended_range_and_lookup_do_not_cache_incomplete_values() {
    let mut wb = Workbook::new_blank();
    for (col, src) in [
        "=B1",
        "=C1",
        "=D1",
        "=SUM(E1:E3)+VLOOKUP(2,E1:F3,2,0)+SUMIFS(F1:F3,E1:E3,2)",
    ]
    .iter()
    .enumerate()
    {
        formula(&mut wb, 0, col as u32, src);
    }
    for r in 0..3 {
        formula(&mut wb, r, 4, &format!("={}", r + 1));
        formula(&mut wb, r, 5, &format!("={}", (r + 1) * 10));
    }
    assert_eq!(eval_cell(&wb, 0, 0, 0), FValue::number(46.0));
}

#[test]
fn shared_prefix_reads_each_cell_once_in_any_order_and_preserves_errors() {
    let mut wb = Workbook::new_blank();
    for r in 0..512 {
        number(&mut wb, r, 0, 1.0);
    }
    wb.sheets[0].set(
        511,
        0,
        Cell {
            value: Value::Error(ErrKind::Na),
            formula: None,
        },
    );
    let mut calc = Calc::new(&wb);
    for r in [511, 200, 400, 512, 4] {
        let result = calc.eval_node(&parse(&format!("SUM($A$1:A{r})")).unwrap(), 0);
        let expected = if r == 512 {
            FValue::Error(ErrKind::Na)
        } else {
            FValue::number(r as f64)
        };
        assert_eq!(result, expected);
    }
    assert_eq!(calc.range_reads, 512);
}

#[test]
fn ordered_range_criteria_match_fresh_scans_when_mixed_with_fractional_sums() {
    let mut wb = Workbook::new_blank();
    for row in 0..640 {
        number(&mut wb, row, 0, (row % 71) as f64 - 30.0);
        number(&mut wb, row, 1, (row % 3) as f64 - 1.0);
        number(&mut wb, row, 2, (row % 7) as f64 / 10.0);
    }
    let mut warm = Calc::new(&wb);
    for condition in [">7", "<4", "<>2", ">=19", "<=-12"] {
        for query in [
            format!("COUNTIFS(A1:A640,\"{condition}\")"),
            format!("SUMIFS(B1:B640,A1:A640,\"{condition}\")"),
            format!("SUMIFS(C1:C640,A1:A640,\"{condition}\")"),
        ] {
            let node = parse(&query).unwrap();
            assert_eq!(warm.eval_node(&node, 0), Calc::new(&wb).eval_node(&node, 0), "{query}");
        }
    }
}

#[test]
fn conditional_aggregates_reuse_only_matching_ranges_and_criteria() {
    let mut wb = Workbook::new_blank();
    for row in 0..5 {
        number(&mut wb, row, 0, (row + 1) as f64);
        number(&mut wb, row, 1, if row % 2 == 0 { 10.0 } else { 20.0 });
    }
    let mut calc = Calc::new(&wb);
    for (src, expected) in [
        ("SUMIFS(B1:B5,A1:A5,\">2\",B1:B5,10)", 20.0),
        ("SUMIFS(B1:B5,A1:A5,\">2\",B1:B5,20)", 20.0),
        ("COUNTIFS(B1:B5,10,A1:A5,\">2\")", 2.0),
        ("AVERAGEIF(B1:B5,10,A1:A5)", 3.0),
        ("AVERAGEIFS(A1:A5,B1:B5,10)", 3.0),
        ("MAXIFS(A1:A5,B1:B5,10)", 5.0),
        ("MINIFS(A1:A5,B1:B5,10)", 1.0),
        ("SUMIFS(A1:A5,B1:B5,10)", 9.0),
    ] {
        let node = parse(src).unwrap();
        assert_eq!(calc.eval_node(&node, 0), FValue::number(expected));
        assert_eq!(calc.eval_node(&node, 0), FValue::number(expected));
    }
    assert_eq!(calc.agg_hits, 8);
    assert_eq!(calc.agg_miss, 8);
}

#[test]
fn grouped_conditional_aggregates_match_the_scan_across_distinct_keys() {
    let mut wb = Workbook::new_blank();
    for r in 0..600 {
        number(&mut wb, r, 0, (r % 7) as f64);
        wb.sheets[0].set(r, 1, Cell {
            value: Value::Text((if r % 2 == 0 { "March" } else { "APRIL" }).into()),
            formula: None,
        });
        number(&mut wb, r, 2, r as f64);
    }
    let mut calc = Calc::new(&wb);
    for k in 0..7 {
        for name in ["SUMIFS", "COUNTIFS"] {
            let amounts = if name == "SUMIFS" { "C1:C600," } else { "" };
            let src = format!("{name}({amounts}A1:A600,{k},B1:B600,\"mArCh\")");
            let Node::Func(_, nodes) = parse(&src).unwrap() else { unreachable!() };
            let slow = calc.call_generic(name, &nodes, 0);
            assert_eq!(calc.eval_node(&parse(&src).unwrap(), 0), slow, "{src}");
        }
    }
    assert!(calc.grouped_criteria.iter().all(|g| g.built_ranges() == 1));
    drop(calc);
    // The grouped index and the scan must both compare 15 significant decimal digits.
    number(&mut wb, 0, 0, 1.0 + f64::EPSILON);
    let mut calc = Calc::new(&wb);
    for k in [0, 1, 2] {
        let src = format!("COUNTIFS(A1:A600,{k})");
        let Node::Func(name, nodes) = parse(&src).unwrap() else { unreachable!() };
        let slow = calc.call_generic(&name, &nodes, 0);
        assert_eq!(calc.eval_node(&parse(&src).unwrap(), 0), slow);
    }
    assert_eq!(calc.grouped_criteria[1].built_ranges(), 1);
}

#[test]
fn multi_criteria_errors_are_not_discarded_by_scans_or_indexes() {
    let mut wb = Workbook::new_blank();
    for row in 0..256 {
        number(&mut wb, row, 0, 1.0);
        number(&mut wb, row, 1, 10.0);
    }
    formula(&mut wb, 0, 3, "=1/0");
    let mut calc = Calc::new(&wb);
    // Excel 16 (`CA-2`): an error criterion searches for matching error cells (no match -> 0 / #DIV/0! for AVERAGEIFS).
    for n in [2, 255, 256] {
        let range = format!("A1:A{n}");
        for name in ["COUNTIFS", "SUMIFS", "AVERAGEIFS", "MINIFS", "MAXIFS"] {
            let amounts = if name == "COUNTIFS" { String::new() } else { format!("B1:B{n},") };
            for tests in [["D1", "1", "1"], ["1", "1/0", "1"], ["1", "1", "D1"]] {
                let src = format!("{name}({amounts}{range},{},{range},{},{range},{})", tests[0], tests[1], tests[2]);
                let node = parse(&src).unwrap();
                let Node::Func(_, args) = &node else { unreachable!() };
                let expected = if name == "AVERAGEIFS" {
                    FValue::Error(ErrKind::Div0)
                } else {
                    FValue::number(0.0)
                };
                assert_eq!(calc.eval_node(&node, 0), expected, "{src}");
                assert_eq!(calc.call_generic(name, args, 0), expected, "scan: {src}");
            }
        }
    }
    // Both typed error criterion (`D1` / `1/0`) and text `"#DIV/0!"` match only error cells in Excel 16 (`CA-2`).
    assert_eq!(eval_formula(&wb, 0, r##"COUNTIFS(D1:D1,"#DIV/0!")"##), FValue::number(1.0));
    assert_eq!(eval_formula(&wb, 0, "COUNTIFS(D1:D1,1/0)"), FValue::number(1.0));
    // Mismatched range lengths must produce #VALUE! on both routes.
    let mixed = parse("SUMIFS(B1:B255,A1:A256,1,A1:A255,D1)").unwrap();
    let Node::Func(name, args) = &mixed else { unreachable!() };
    assert_eq!(calc.eval_node(&mixed, 0), FValue::Error(ErrKind::Value));
    assert_eq!(calc.call_generic(name, args, 0), FValue::Error(ErrKind::Value));
}

#[test]
fn multi_criteria_ranges_require_equal_declared_rows_and_columns() {
    let mut wb = Workbook::new_blank();
    for r in 0..257 {
        number(&mut wb, r, 0, 1.0);
        number(&mut wb, r, 1, 2.0);
    }
    let mut calc = Calc::new(&wb);
    for n in [255, 256, 257] {
        let same = format!("SUMIFS(B{n}:B1,A1:A{n},1)");
        assert_eq!(calc.eval_node(&parse(&same).unwrap(), 0), FValue::number(2.0 * n as f64));
        for src in [
            format!("SUMIFS(B1:B{n},A{}:A1,1)", n - 1),
            format!("COUNTIFS(A{n}:A1,1,B1:B{},2)", n + 1),
        ] {
            let node = parse(&src).unwrap();
            let Node::Func(name, args) = &node else { unreachable!() };
            assert_eq!(calc.eval_node(&node, 0), FValue::Error(ErrKind::Value), "{src}");
            assert_eq!(calc.call_generic(name, args, 0), FValue::Error(ErrKind::Value), "scan: {src}");
        }
    }
    for src in [
        "SUMIFS(B1:B2,A1:B1,1)", "COUNTIFS(B2:B1,2,B1:A1,1)",
        "SUMIFS(A1:A256,A1:B128,1)", "COUNTIFS(A1:B128,1,A1:A256,1)",
        "SUMIFS(B:B,A1:A257,1)", "COUNTIFS(A:A,1,B1:B257,2)",
        "COUNTIFS(A1:A2,1,SEQUENCE(1,2),1)",
        "COUNTIFS(A1:A200001,1,SEQUENCE(257),1)",
        "COUNTIFS(OFFSET(A1,0,0,200001),1,B1:B257,2)",
        r#"SUMIFS(B1:B257,INDIRECT("A1:A200001"),1)"#,
        "COUNTIFS(INDEX(A1:B200001,0,1),1,B1:B257,2)",
    ] {
        assert_eq!(calc.eval_node(&parse(src).unwrap(), 0), FValue::Error(ErrKind::Value), "{src}");
    }
    assert_eq!(eval_formula(&wb, 0, "SUMIF(A1:A2,1,B1)"), FValue::number(4.0));
    let reads = calc.range_reads;
    for src in [
        r#"COUNTIFS(A1:Q1000000,"",SEQUENCE(1),1)"#,
        "COUNTIFS(A:A,1,SEQUENCE(1),1)",
        "COUNTIFS(SEQUENCE(1),1,A:A,1)",
    ] {
        assert_eq!(calc.eval_node(&parse(src).unwrap(), 0), FValue::Error(ErrKind::Value), "{src}");
    }
    assert_eq!(calc.range_reads, reads, "mismatched geometry requires no range materialization");
}

#[test]
fn multi_criteria_indirect_recalculates_a_changed_condition_cell() {
    let mut wb = Workbook::new_blank();
    number(&mut wb, 0, 0, 1.0);
    formula(&mut wb, 0, 3, r#"=COUNTIFS(INDIRECT("A1:A200001"),1)"#);
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 3), Value::Number(1.0));
    let deps = deps::Deps::build(&wb);
    for row in [1, 100_000] {
        number(&mut wb, row, 0, 1.0);
        assert_eq!(recalc_dirty(&mut wb, &deps, &[(0, row, 0)]), 1);
    }
    assert_eq!(wb.sheets[0].value(0, 3), Value::Number(3.0));
}

#[test]
fn multi_criteria_sparse_ranges_share_offsets_across_sheets() {
    let mut wb = Workbook::new_blank();
    wb.sheets.push(crate::Sheet::new("Other"));
    number(&mut wb, 0, 0, 1.0);
    number(&mut wb, 2, 0, 1.0);
    // The source is 1x2 on Other and 3x1 on the first sheet after independent
    // clipping. Matching by the flattened offset would incorrectly pair B1 and A3.
    wb.sheets[1].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    wb.sheets[1].set(0, 1, Cell { value: Value::Number(30.0), formula: None });
    let mut calc = Calc::new(&wb);
    for (src, expected) in [
        ("SUMIFS(Other!A1:B200001,A1:B200001,1)", 10.0),
        ("COUNTIFS(A1:B200001,1,Other!A1:B200001,30)", 0.0),
        (r#"SUMIFS(Other!A1:B200001,A1:B200001,"")"#, 30.0),
        (r#"COUNTIFS(A1:B200001,"",Other!A1:B200001,"")"#, 400002.0 - 3.0),
        (r#"COUNTIFS(A1:B200002,"",Other!A1:B200002,"")"#, 400004.0 - 3.0),
        ("SUMIFS(Other!A:A,A:A,1)", 10.0),
    ] {
        assert_eq!(calc.eval_node(&parse(src).unwrap(), 0), FValue::number(expected), "{src}");
    }

    let mut sparse = Workbook::new_blank();
    sparse.sheets.push(crate::Sheet::new("Other"));
    number(&mut sparse, 999_999, 0, 7.0);
    sparse.sheets[1].set(0, 16, Cell { value: Value::Number(9.0), formula: None });
    let mut calc = Calc::new(&sparse);
    for (src, expected) in [
        (r#"SUMIFS(A1:Q1000000,Other!A1:Q1000000,"")"#, 7.0),
        ("SUMIFS(A1:Q1000000,Other!A1:Q1000000,9)", 0.0),
        (r#"COUNTIFS(A1:Q1000000,"",Other!A1:Q1000000,"")"#, 16_999_998.0),
        (r#"COUNTIFS(A1:Q1000000,7,Other!A1:Q1000000,"")"#, 1.0),
    ] {
        assert_eq!(calc.eval_node(&parse(src).unwrap(), 0), FValue::number(expected), "{src}");
    }
    assert!(calc.range_reads < 64, "sparse queries read {} cells", calc.range_reads);
}

#[test]
fn alternating_criteria_groups_survive_other_ranges_and_remain_bounded() {
    let mut wb = Workbook::new_blank();
    for r in 0..600 {
        for col in 0..6 { number(&mut wb, r, col, ((r + col) % 19) as f64); }
    }
    let mut calc = Calc::new(&wb);
    for (columns, keys) in [(&["A","B","C"][..], 0..4), (&["A","B","C","D","E"][..], 4..9)] {
        for key in keys {
            for col in columns {
                for (name, amount) in [("SUMIFS","F1:F600,"), ("COUNTIFS","")] {
                    let src = format!("{name}({amount}{col}1:{col}600,{key})");
                    let node = parse(&src).unwrap();
                    let Node::Func(_, nodes) = &node else { unreachable!() };
                    let slow = calc.call_generic(name, nodes, 0);
                    assert_eq!(calc.eval_node(&node, 0), slow, "{src}");
                }
            }
        }
        if columns.len() == 3 {
            assert!(calc.grouped_criteria.iter().all(|cache| cache.built_ranges() == 3));
        } else {
            // Wide multi-column reports (5 alternating SUMIFS/COUNTIFS columns) must all warm up & stay resident.
            assert!(calc.grouped_criteria.iter().all(|cache| cache.built_ranges() == 5));
        }
    }
    // Probing >32 distinct ranges must remain strictly bounded at MAX_ENTRIES (32).
    for end_row in 260..300 {
        for key in 0..2 {
            let src = format!("SUMIFS(F1:F{end_row},A1:A{end_row},{key})");
            let node = parse(&src).unwrap();
            let _ = calc.eval_node(&node, 0);
        }
    }
    assert!(calc.grouped_criteria[0].entries_len() <= 32);
}

#[test]
fn alternating_single_criterion_ranges_keep_indexes_and_sum_in_source_order() {
    let mut wb = Workbook::new_blank();
    for r in 0..480 {
        number(&mut wb, r, 0, (r % 9) as f64);
        number(&mut wb, r, 1, (r % 11) as f64);
        number(&mut wb, r, 2, r as f64 + 0.5);
    }
    let mut calc = Calc::new(&wb);
    for k in 0..8 {
        for (column, modulus) in [("A", 9), ("B", 11)] {
            let rows: Vec<_> = (0..480).filter(|r| r % modulus == k).collect();
            let sum: f64 = rows.iter().map(|&r| r as f64 + 0.5).sum();
            let range = format!("{column}1:{column}480");
            assert_eq!(calc.eval_node(&parse(&format!("SUMIF({range},{k},C1:C480)")).unwrap(), 0), FValue::number(sum));
            assert_eq!(calc.eval_node(&parse(&format!("COUNTIF({range},{k})")).unwrap(), 0), FValue::number(rows.len() as f64));
        }
    }
}

#[test]
fn approximate_lookup_uses_last_duplicate_and_match_default_depends_on_function() {
    let mut wb = Workbook::new_blank();
    for (r, v) in [1.0, 3.0, 3.0, 7.0].into_iter().enumerate() {
        number(&mut wb, r as u32, 0, v);
        number(&mut wb, r as u32, 1, r as f64);
    }
    for (f, expected) in [
        ("MATCH(5,A1:A4)", 3.0),
        ("MATCH(3,A1:A4,1)", 3.0),
        ("MATCH(3,A1:A4,0)", 2.0),
        ("VLOOKUP(3,A1:B4,2)", 2.0),
        ("MATCH(4,{9,6,3},-1)", 2.0),
    ] {
        assert_eq!(eval_formula(&wb, 0, f), FValue::number(expected), "{f}");
    }
    assert_eq!(
        eval_formula(&wb, 0, "XMATCH(5,A1:A4)"),
        FValue::Error(ErrKind::Na)
    );
    assert_eq!(
        eval_formula(&wb, 0, "XMATCH(5,{1,3,7})"),
        FValue::Error(ErrKind::Na)
    );
}

#[test]
fn relative_compilation_matches_reference_parser_after_copy_across_rows_and_columns() {
    for (row, col, src) in [
        (0, 0, "SUM($A$1:B2)+B$7+$F2"),
        (3, 2, "SUM($A$1:D5)+D$7+$F5"),
        (9, 1, "SUM($A$1:C11)+C$7+$F11"),
        (5, 0, "1e3+A6"),
        (6, 0, "1e4+A7"),
        (0, 0, "SUM(1:1)+A1"),
        (2, 1, "SUM(3:3)+B3"),
        (0, 1, "Sheet1!A1+LOG10(A1)"),
    ] {
        assert_eq!(
            *compile_at(src, row, col).unwrap(),
            parse(&crate::normalize_formula(src)).unwrap()
        );
    }
}

#[test]
fn defined_name_cycles_are_reported_with_local_and_global_scopes() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".to_string();
    wb.names = vec![
        ("LeftAlias".into(), None, "=Data!RightAlias".into()),
        ("RightAlias".into(), Some(0), "=LeftAlias".into()),
    ];
    assert_eq!(
        eval_formula(&wb, 0, "LeftAlias"),
        FValue::Error(ErrKind::Name)
    );
    assert_eq!(
        eval_formula(&wb, 0, "Data!RightAlias"),
        FValue::Error(ErrKind::Name)
    );
}

#[test]
fn deep_range_of_independent_formulas_is_materialized_in_linear_reads() {
    let mut wb = Workbook::new_blank();
    for (col, src) in ["=B1", "=C1", "=SUM(D1:D1000)"].iter().enumerate() {
        formula(&mut wb, 0, col as u32, src);
    }
    for r in 0..1000 {
        formula(&mut wb, r, 3, "=2");
    }
    let mut calc = Calc::new(&wb);
    assert_eq!(calc.cell_value(0, 0, 0), FValue::number(2000.0));
    assert!(
        calc.range_reads <= 1001,
        "unexpected range replays: {}",
        calc.range_reads
    );
}

#[test]
fn range_cache_hit_promotes_the_entry() {
    let wb = Workbook::new_blank();
    let mut calc = Calc::new(&wb);
    let keys = [(0, 0, 0, 2, 0), (0, 1, 0, 2, 0), (0, 2, 0, 2, 0)];
    let two = std::sync::Arc::new(vec![FValue::Empty; 2]);
    calc.cache_put_with_limit(keys[0], two.clone(), 4);
    calc.cache_put_with_limit(keys[1], two.clone(), 4);
    calc.cache_get(keys[0]).unwrap();
    // O(1) hit promotion updates last_used without duplicating heap entries.
    assert!(calc.range_cache[&keys[0]].1 > calc.range_cache[&keys[1]].1);
    assert_eq!(calc.cache_order.len(), calc.range_cache.len());
    // Overflowing the budget lazily re-heaps `keys[0]` and evicts the older `keys[1]`.
    calc.cache_put_with_limit(keys[2], two, 4);
    assert!(calc.range_cache.contains_key(&keys[0]));
    assert!(!calc.range_cache.contains_key(&keys[1]));
    assert!(calc.range_cache.contains_key(&keys[2]));
    assert_eq!(calc.cache_order.len(), calc.range_cache.len());
}

/// F16: sustained churn across thousands of small ranges keeps exact LRU promotion
/// and bounded lazy-heap size (`cache_order.len() == range_cache.len()`), avoiding O(n²) scans.
#[test]
fn range_cache_lazy_heap_churn_preserves_lru_and_bounds_heap() {
    let wb = Workbook::new_blank();
    let mut calc = Calc::new(&wb);
    let ten = std::sync::Arc::new(vec![FValue::Empty; 10]);
    let limit = 10_000; // 1,000 entries of 10 values each
    let hot_count = 50i64;
    for c in 0..hot_count {
        calc.cache_put_with_limit((0, 0, c, 9, c), ten.clone(), limit);
    }
    for i in hot_count..10_000i64 {
        if i % 500 == 0 {
            for c in 0..hot_count {
                assert!(calc.cache_get((0, 0, c, 9, c)).is_some());
            }
        }
        calc.cache_put_with_limit((0, 0, i, 9, i), ten.clone(), limit);
    }
    for c in 0..hot_count {
        assert!(
            calc.range_cache.contains_key(&(0, 0, c, 9, c)),
            "promoted hot range col {c} was unexpectedly evicted"
        );
    }
    let exact_vals: usize = calc.range_cache.values().map(|(v, _)| v.len()).sum();
    assert_eq!(calc.cache_vals, exact_vals);
    assert!(calc.cache_vals <= limit);
    assert_eq!(calc.cache_order.len(), calc.range_cache.len());
}

#[test]
fn prefix_cache_handles_horizontal_and_unanchored_running_sums() {
    let mut wb = Workbook::new_blank();
    for c in 0..200 {
        number(&mut wb, 0, c, 1.0);
    }
    let mut calc = Calc::new(&wb);
    for (src, expected) in [
        ("SUM(A1:C1)", 3.0),
        ("SUM(A1:Z1)", 26.0),
        ("SUM(A1:B1)", 2.0),
    ] {
        assert_eq!(
            calc.eval_node(&parse(src).unwrap(), 0),
            FValue::number(expected)
        );
    }
    assert_eq!(calc.range_reads, 29);
}

#[test]
fn clearing_a_spill_obstruction_recalculates_evaluated_and_loaded_anchors() {
    for cached in [false, true] {
        let mut wb = Workbook::new_blank();
        for r in 0..1210 {
            number(&mut wb, r, 2, 1.0);
        }
        set_formula(
            &mut wb.sheets[0],
            0,
            0,
            "=SEQUENCE(3,1)",
            FValue::Error(ErrKind::Spill),
        );
        number(&mut wb, 1, 0, 9.0);
        // Build before evaluating to exercise live writeback as well as file caches.
        if !cached {
            wb.sheets[0].set_formula_cache(0, 0, Value::Empty);
        }
        let deps = deps::Deps::build(&wb);
        if !cached {
            recalc_all_force(&mut wb);
            assert_eq!(
                wb.sheets[0].spill_shapes.get(&CellRef::new(0, 0)),
                Some(&(0, 0))
            );
        }
        wb.sheets[0].remove(1, 0);
        assert_eq!(
            recalc_interactive_plan(&mut wb, &deps, &[(0, 1, 0)], true),
            if cached {
                InteractiveRecalc::Complete
            } else {
                InteractiveRecalc::BackgroundDirty
            }
        );
        if !cached {
            assert_eq!(recalc_dirty(&mut wb, &deps, &[(0,1,0)]),1);
        }
        assert_eq!(wb.sheets[0].value(2, 0), Value::Number(3.0));
    }
}

#[test]
fn named_lambda_dynamic_updates_dirty_save_and_reopen() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    wb.names.extend([
        ("ReadTarget".into(), None, "_xlfn.LAMBDA(_xlpm.addr,INDIRECT(_xlpm.addr))".into()),
        ("ReadAlias".into(), None, "ReadTarget".into()),
        ("ReadTotal".into(), Some(1), "LAMBDA(addr,ReadAlias(addr)+1)".into()),
    ]);
    wb.names_dirty = true;
    number(&mut wb, 0, 0, 3.0);
    // Simulate an imported file whose cached values are already up to date.
    set_formula(&mut wb.sheets[0], 0, 1, "=A1*2", FValue::number(6.0));
    set_formula(&mut wb.sheets[1], 0, 0, "=ReadTotal(\"Data!B1\")", FValue::number(7.0));
    set_formula(&mut wb.sheets[1], 0, 1, "=A1*10", FValue::number(70.0));
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("named-lambda.xlsx");
    crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap().apply_to(&mut wb);
    let mut wb = crate::xlsx::load(&path).unwrap();
    assert_eq!(wb.names.len(), 3, "{:?}", wb.names);
    assert_eq!(wb.sheets[1].value(0, 1), Value::Number(70.0));
    let deps = deps::Deps::build(&wb);
    number(&mut wb, 0, 0, 8.0);
    assert_eq!(recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]), 3);
    assert_eq!(wb.sheets[1].value(0, 1), Value::Number(170.0));
    crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap().apply_to(&mut wb);
    let mut reopened = crate::xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheets[1].value(0, 1), Value::Number(170.0));
    recalc_all_force(&mut reopened);
    assert_eq!(reopened.sheets[1].value(0, 1), Value::Number(170.0));
}

#[test]
fn named_lambda_respects_scope_builtins_shadowing_and_recursion() {
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("Report"));
    number(&mut wb, 0, 0, 2.0);
    wb.sheets[1].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
    wb.names.extend([
        ("AddRate".into(), None, "LAMBDA(x,x+A1)".into()),
        ("AddRate".into(), Some(1), "LAMBDA(x,x+A1+10)".into()),
        ("BaseRate".into(), None, "Sheet1!A1".into()),
        ("WithRate".into(), None, "LAMBDA(x,x+BaseRate)".into()),
        ("LoopFunc".into(), None, "LAMBDA(x,OtherLoop(x))".into()),
        ("OtherLoop".into(), None, "LAMBDA(x,LoopFunc(x))".into()),
        ("CountDown".into(), None, "LAMBDA(x,IF(x>0,CountDown(x-1)+1,0))".into()),
        ("ABS".into(), None, "LAMBDA(x,999)".into()),
    ]);
    let mut calc = Calc::new(&wb);
    for (sheet, src, expected) in [
        (0, "AddRate(1)", 3.0),
        (1, "AddRate(1)", 16.0),
        (0, "Report!AddRate(A1)", 17.0),
        (1, "LET(BaseRate,99,WithRate(1))", 3.0),
        (0, "LET(AddRate,LAMBDA(x,x*10),AddRate(3))", 30.0),
        (0, "ABS(-5)", 5.0),
        (0, "CountDown(3)", 3.0),
        (0, "CountDown(128)", 128.0),
    ] {
        assert_eq!(calc.eval_node(&parse(src).unwrap(), sheet), FValue::number(expected), "{src}");
    }
    assert_eq!(calc.eval_node(&parse("CountDown(1000)").unwrap(), 0), FValue::Error(ErrKind::Num));
    assert_eq!(calc.eval_node(&parse("LoopFunc(5)").unwrap(), 0), FValue::Error(ErrKind::Num));
    drop(calc);
    formula(&mut wb, 0, 1, "=Report!AddRate(A1)");
    formula(&mut wb, 0, 2, "=LET(BaseRate,99,WithRate(1))");
    let deps = deps::Deps::build(&wb);
    assert!(!deps.requires_full_recalc());
    assert_eq!(deps.closure(&[(1, 0, 0)]), HashSet::from([(0, 0, 1)]));
    assert_eq!(deps.closure(&[(0, 0, 0)]), HashSet::from([(0, 0, 1), (0, 0, 2)]));
    formula(&mut wb, 0, 3, "=LoopFunc(5)");
    assert!(deps::Deps::build(&wb).requires_full_recalc());
}

#[test]
fn single_cell_legacy_scalar_keeps_unrelated_edits_incremental() {
    let mut wb = Workbook::new_blank();
    number(&mut wb, 0, 0, 2.0);
    formula(&mut wb, 0, 1, "=IF(A1>2,SEQUENCE(2),SUM(A1:A1))");
    wb.sheets[0].arrays.push((CellRef::new(0, 1), (0, 1, 0, 1)));
    formula(&mut wb, 0, 2, "=D1+1");
    formula(&mut wb, 0, 4, "=B2+1");
    recalc_all_force(&mut wb);
    assert!(wb.sheets[0].spill_shapes.is_empty());
    let deps = deps::Deps::build(&wb);
    number(&mut wb, 0, 3, 9.0);
    assert_eq!(recalc_dirty(&mut wb, &deps, &[(0, 0, 3)]), 1);
    assert_eq!(wb.sheets[0].value(0, 2), Value::Number(10.0));
    number(&mut wb, 0, 0, 4.0);
    let mut oracle = wb.clone();
    recalc_all_force(&mut oracle);
    recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
    // Excel 16 (`DA-26`): 1×1 legacy CSE `(0,1,0,1)` clips SEQUENCE(2) to B1=1 and never spills into B2.
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(1.0));
    assert_eq!(wb.sheets[0].value(1, 1), Value::Empty);
    assert_eq!(wb.sheets[0].value(0, 4), Value::Number(1.0));
    assert_eq!(wb.sheets[0].spill_shapes, oracle.sheets[0].spill_shapes);
    assert_eq!(wb.sheets[0].value(1, 1), oracle.sheets[0].value(1, 1));
}

#[test]
fn runtime_references_recalculate_changed_target_and_dependents_only() {
    let mut wb = Workbook::new_blank();
    number(&mut wb, 0, 0, 3.0);
    formula(&mut wb, 0, 1, "=A1*2");
    formula(&mut wb, 0, 2, "=INDIRECT(\"B1\")+OFFSET(A1,0,1)");
    formula(&mut wb, 0, 3, "=C1+1");
    formula(&mut wb, 0, 4, "=42");
    recalc_all_force(&mut wb);
    let deps = deps::Deps::build(&wb);
    assert!(!deps.requires_full_recalc());
    number(&mut wb, 0, 0, 8.0);
    assert_eq!(recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]), 3);
    assert_eq!(wb.sheets[0].value(0, 3), Value::Number(33.0));
    // Unrelated edit to J10 is now pruned via dynamic watch index (0 recalcs instead of 2).
    assert_eq!(recalc_dirty(&mut wb, &deps, &[(0, 9, 9)]), 0);
}

#[test]
fn one_cell_dynamic_arrays_recalculate_in_scope_and_expand_with_tail_dependents() {
    // Exercise both the immediate interactive budget and worker calculation.
    for padding in [0, 1250] {
        let mut wb = Workbook::new_blank();
        number(&mut wb, 0, 0, 7.0);
        number(&mut wb, 1, 0, 8.0);
        number(&mut wb, 0, 1, 1.0);
        wb.sheets[0].set(0, 2, Cell { value: Value::Text("A1:A1".into()), formula: None });
        for (col, src) in [(3, "=OFFSET(A1,0,0,B1,1)"), (4, "=INDIRECT(C1)"),
                           (5, "=SUM(D1#)+SUM(E1#)"), (6, "=D2+E2"), (7, "=999")] {
            formula(&mut wb, 0, col, src);
        }
        for r in 0..padding { number(&mut wb, r, 10, 1.0); }
        recalc_all_force(&mut wb);
        let deps = deps::Deps::build(&wb);
        assert!(!deps.requires_full_recalc());
        number(&mut wb, 0, 0, 12.0);
        assert_eq!(recalc_dirty(&mut wb, &deps, &[(0,0,0)]), 3);
        assert_eq!(wb.sheets[0].value(0,5), Value::Number(24.0));
        number(&mut wb, 0, 0, 13.0);
        assert_eq!(recalc_interactive_plan(&mut wb, &deps, &[(0,0,0)], true), InteractiveRecalc::Complete);
        assert_eq!(wb.sheets[0].value(0,5), Value::Number(26.0));
        for col in [3,4] {
            assert_eq!(wb.sheets[0].spill_shapes.get(&CellRef::new(0,col)), Some(&(1,1)));
        }
        // A bare INDIRECT address returns a scalar. Its displayed amount is unchanged,
        // but E1# must stop resolving as soon as the array shape disappears.
        wb.sheets[0].set(0,2, Cell { value: Value::Text("A1".into()), formula: None });
        recalc_dirty(&mut wb, &deps, &[(0,0,2)]);
        assert!(!wb.sheets[0].spill_shapes.contains_key(&CellRef::new(0,4)));
        assert_eq!(wb.sheets[0].value(0,5), Value::Error(ErrKind::Ref));
        number(&mut wb, 0, 1, 2.0);
        wb.sheets[0].set(0,2, Cell { value: Value::Text("A1:A2".into()), formula: None });
        let seeds = [(0,0,1), (0,0,2)];
        let mut oracle = wb.clone();
        recalc_all_force(&mut oracle);
        match recalc_interactive_plan(&mut wb, &deps, &seeds, true) {
            InteractiveRecalc::Complete => {},
            InteractiveRecalc::BackgroundFull => recalc_all_force(&mut wb),
            InteractiveRecalc::BackgroundDirty => { recalc_dirty(&mut wb, &deps, &seeds); }
        }
        assert_eq!(wb.sheets[0].spill_shapes, oracle.sheets[0].spill_shapes);
        assert_eq!(wb.sheets[0].value(0,5), Value::Number(42.0));
        assert_eq!(wb.sheets[0].value(0,6), Value::Number(16.0));
    }
}

#[test]
fn first_large_sequence_defers_before_array_allocation_and_preserves_small_spills() {
    for (text, cells) in [("=SEQUENCE(4095)", 4095), ("=SEQUENCE(64,64)", 4096),
        ("=sequence(4097)", 4097), ("=SEQUENCE(100000,1)", 100000)] {
        let mut wb = Workbook::new_blank();
        formula(&mut wb, 0, 0, text);
        let deps = deps::Deps::build(&wb);
        let seeds = [(0, 0, 0)];
        let plan = recalc_interactive_plan(&mut wb, &deps, &seeds, true);
        if cells <= 4096 {
            assert_eq!(plan, InteractiveRecalc::Complete);
        } else {
            assert_eq!(plan, InteractiveRecalc::BackgroundDirty);
            assert!(wb.sheets[0].spilled.is_empty());
            assert!(wb.sheets[0].spill_shapes.is_empty());
            recalc_dirty(&mut wb, &deps, &seeds);
        }
        assert_eq!(wb.sheets[0].spilled.len(), cells - 1);
        let (r, c) = if cells == 4096 { (63, 63) } else { (cells as u32 - 1, 0) };
        assert_eq!(wb.sheets[0].value(r, c), Value::Number(cells as f64));
    }
    let mut small = Workbook::new_blank();
    number(&mut small, 0, 0, 3.0);
    formula(&mut small, 0, 1, "=SEQUENCE(A1)");
    let deps = deps::Deps::build(&small);
    assert_eq!(recalc_interactive_plan(&mut small, &deps, &[(0, 0, 1)], true),
        InteractiveRecalc::Complete);
    assert_eq!(small.sheets[0].value(2, 1), Value::Number(3.0));

    // Remote edit polling must see small nested spills without a background frame.
    formula(&mut small, 0, 2, r#"=IF(SEQUENCE(3)>0,"  spill  ","")"#);
    let deps = deps::Deps::build(&small);
    assert_eq!(recalc_interactive_plan(&mut small, &deps, &[(0, 0, 2)], true),
        InteractiveRecalc::Complete);
    assert_eq!(small.sheets[0].value(2, 2), Value::Text("  spill  ".into()));
    assert!(small.sheets[0].spilled.contains(&crate::CellRef::new(2, 2)));

    for padding in [0, 1300] {
        let mut wb = Workbook::new_blank();
        for r in 0..padding { number(&mut wb, r, 4, 1.0); }
        number(&mut wb, 0, 0, 5000.0);
        formula(&mut wb, 0, 1, "=SUM(SEQUENCE(A1))");
        let deps = deps::Deps::build(&wb);
        let seeds = [(0, 0, 1)];
        let before = wb.sheets[0].value(0, 1);
        assert!(!eval_formula_seeds_budgeted(&mut wb, &seeds, std::time::Duration::from_secs(10)));
        assert_eq!(recalc_interactive_plan(&mut wb, &deps, &seeds, true), InteractiveRecalc::BackgroundDirty);
        assert_eq!(wb.sheets[0].value(0, 1), before);
        recalc_dirty(&mut wb, &deps, &seeds);
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(12_502_500.0));
    }
}

#[test]
fn editing_a_large_spill_anchor_defers_evaluation_as_well_as_writeback() {
    let mut wb = Workbook::new_blank();
    number(&mut wb, 0, 0, 10.0);
    number(&mut wb, 0, 1, 1.0);
    formula(&mut wb, 0, 2, "=SEQUENCE(5000,1,A1)");
    formula(&mut wb, 0, 4, "=B1+1");
    recalc_all_force(&mut wb);
    let deps = deps::Deps::build(&wb);
    number(&mut wb, 0, 1, 8.0);
    let seeds = [(0,0,1), (0,0,2), (0,0,4)];
    assert!(!eval_formula_seeds_immediate(&mut wb, &seeds));
    assert_eq!(recalc_interactive_plan(&mut wb, &deps, &seeds, true), InteractiveRecalc::BackgroundFull);
    // If immediate evaluation ran before deferral, E1 would already contain 9.
    assert_eq!(wb.sheets[0].value(0, 4), Value::Number(2.0));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 4), Value::Number(9.0));
    assert_eq!(wb.sheets[0].value(4999, 2), Value::Number(5009.0));
}

#[test]
fn blank_tails_do_not_make_a_large_indirect_spill_an_interactive_small_sheet() {
    let mut wb = Workbook::new_blank();
    number(&mut wb, 0, 0, 1.0);
    number(&mut wb, 9999, 0, 42.0);
    formula(&mut wb, 0, 3, r#"=INDIRECT("A1:A10000")"#);
    recalc_all_force(&mut wb);
    // DA-9: Excel 16 materializes blank spilled cells as numeric 0 in the grid
    // while spill_shapes still records the 10000x1 spill rect for interactive deferral.
    assert_eq!(wb.sheets[0].value(1, 3), Value::Number(0.0));
    assert_eq!(wb.sheets[0].value(9999, 3), Value::Number(42.0));
    assert_eq!(wb.sheets[0].spill_shapes.get(&CellRef::new(0,3)), Some(&(10000,1)));
    let deps = deps::Deps::build(&wb);
    assert_eq!(recalc_interactive_plan(&mut wb, &deps, &[(0,0,3)], true), InteractiveRecalc::BackgroundFull);
    assert_eq!(recalc_interactive_plan(&mut wb, &deps, &[(0,0,8)], true), InteractiveRecalc::BackgroundDirty);
}

#[test]
fn unchanged_indirect_rectangle_stays_incremental_and_changed_tails_refresh_readers() {
    let mut wb = Workbook::new_blank();
    for (r, c, v) in [(0, 0, 2.0), (1, 0, 3.0), (0, 1, 5.0), (1, 1, 7.0)] {
        number(&mut wb, r, c, v);
    }
    formula(&mut wb, 0, 3, r#"=INDIRECT("A1:B2")"#);
    formula(&mut wb, 0, 6, "=SUM(D1#)");
    formula(&mut wb, 0, 7, "=E2+1");
    for r in 0..1400 { formula(&mut wb, r, 9, "=1+1"); }
    recalc_all_force(&mut wb);
    let deps = deps::Deps::build(&wb);
    number(&mut wb, 5, 2, 11.0);
    assert!(recalc_dirty(&mut wb, &deps, &[(0, 5, 2)]) < 10);
    assert_eq!(recalc_interactive_plan(&mut wb, &deps, &[(0, 5, 2)], true), InteractiveRecalc::Complete);
    assert_eq!(wb.sheets[0].value(0, 6), Value::Number(17.0));
    assert_eq!(wb.sheets[0].value(0, 7), Value::Number(8.0));
    number(&mut wb, 1, 1, 20.0);
    recalc_dirty(&mut wb, &deps, &[(0, 1, 1)]);
    assert_eq!(wb.sheets[0].value(0, 6), Value::Number(30.0));
    assert_eq!(wb.sheets[0].value(0, 7), Value::Number(21.0));
}

#[test]
fn unrelated_edit_preserves_materialized_spill_and_recalculates_its_reader() {
    for rows in [1, 3] {
        let mut wb = Workbook::new_blank();
        number(&mut wb, 0, 0, rows as f64);
        formula(&mut wb, 0, 1, "=SEQUENCE(A1,1)");
        formula(&mut wb, 0, 2, "=D1+SUM(B1#)");
        formula(&mut wb, 0, 4, "=B2+1");
        recalc_all_force(&mut wb);
        let deps = deps::Deps::build(&wb);
        assert!(!deps.requires_full_recalc());
        number(&mut wb, 0, 3, 10.0);
        assert_eq!(recalc_dirty(&mut wb, &deps, &[(0, 0, 3)]), 1);
        assert_eq!(wb.sheets[0].value(0, 2), Value::Number(10.0 + (rows * (rows + 1) / 2) as f64));
        number(&mut wb, 0, 0, 2.0);
        recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
        assert_eq!(wb.sheets[0].value(0, 4), Value::Number(3.0));
        assert_eq!(wb.sheets[0].value(0, 2), Value::Number(13.0));
    }
}

#[test]
fn empty_operand_outside_used_bounds_does_not_create_a_spill() {
    let mut wb = Workbook::new_blank();
    for (row, text) in ["=-B2:B1048576", "=B2:B1048576+1", "=B2:B1048576%"].into_iter().enumerate() {
        formula(&mut wb, row as u32, 0, text);
    }
    recalc_all_force(&mut wb);
    assert!(wb.sheets[0].spill_shapes.is_empty());
    for row in 0..3 {
        assert_eq!(wb.sheets[0].value(row, 0), Value::Error(ErrKind::Value));
    }
}

#[test]
fn filter_visibility_seeds_include_cross_sheet_summary_and_its_dependents() {
    let mut wb = Workbook::new_blank();
    wb.sheets.push(crate::Sheet::new("Summary"));
    number(&mut wb, 0, 0, 2.0);
    number(&mut wb, 1, 0, 3.0);
    set_formula(&mut wb.sheets[1], 0, 0, "=SUBTOTAL(9,Sheet1!A1:A2)", FValue::Empty);
    set_formula(&mut wb.sheets[1], 0, 1, "=A1*2", FValue::Empty);
    set_formula(&mut wb.sheets[1], 0, 2, "=SUM(A5:A8)", FValue::Empty);
    recalc_all_force(&mut wb);
    let deps = deps::Deps::build(&wb);
    let seeds = deps.visibility_seeds(0).unwrap();
    assert_eq!(seeds, vec![(1, 0, 0)]);
    assert!(deps.visibility_seeds(1).unwrap().is_empty());
    wb.sheets[0].hidden_rows.insert(1);
    assert_eq!(recalc_dirty(&mut wb, &deps, &seeds), 2);
    assert_eq!(wb.sheets[1].value(0, 1), Value::Number(4.0));
}

#[test]
fn repeated_exact_lookup_shares_only_literal_keys_and_rejects_divergent_snapshots() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    for r in 0..1200 { number(&mut wb,r,0,f64::from(r)); number(&mut wb,r,1,f64::from(r + 7)); }
    set_formula(&mut wb.sheets[1], 0, 0, "=VLOOKUP(750,Data!A1:B1200,2,FALSE)", FValue::Empty);
    let read = |wb: &Workbook| {
        let mut calc = Calc::new(wb);
        let value = calc.cell_value(1,0,0);
        (value.to_number(), calc.range_reads)
    };
    assert_eq!(read(&wb), (Ok(757.0),1200));
    assert_eq!(std::thread::scope(|s| s.spawn(|| read(&wb)).join().unwrap()), (Ok(757.0),0));
    let mut first = wb.clone();
    let mut second = wb.clone();
    number(&mut first,0,0,750.0);
    number(&mut second,1,0,750.0);
    assert_eq!(read(&first), (Ok(7.0),1200));
    assert_eq!(read(&second), (Ok(8.0),1200));
    assert_eq!(read(&first), (Ok(7.0),0));
    formula(&mut first,0,0,"=749+1");
    assert_eq!(read(&first), (Ok(7.0),1200));
    assert_eq!(read(&first), (Ok(7.0),1200));
}

#[test]
fn range_bindings_and_array_values_share_materialized_storage() {
    let mut wb = Workbook::new_blank();
    wb.names.push(("RangeName".into(), None, "A1:A300".into()));
    for r in 0..300 { number(&mut wb,r,0,r as f64); }
    let mut calc = Calc::new(&wb);
    let mut results = Vec::new();
    for src in ["A1:A300", "LET(x,A1:A300,x)", "RangeName", "INDIRECT(\"A1:A300\")"] {
        let FValue::Array(array) = calc.eval_node(&parse(src).unwrap(),0) else { panic!("{src}"); };
        assert_eq!(array.get(299,0),FValue::Number(299.0));
        results.push(array.data.clone());
    }
    assert!(results[1..].iter().all(|r| std::sync::Arc::ptr_eq(&results[0],r)));
    assert_eq!(calc.range_reads,300);
}

#[test]
fn lookup_indexes_keep_first_row_and_first_column_distinct() {
    let mut wb = Workbook::new_blank();
    for (r, c, n) in [
        (0, 0, 1.0),
        (0, 1, 9.0),
        (0, 2, 3.0),
        (1, 0, 3.0),
        (1, 1, 4.0),
        (1, 2, 8.0),
        (2, 0, 9.0),
        (2, 1, 5.0),
    ] {
        number(&mut wb, r, c, n);
    }
    let mut calc = Calc::new(&wb);
    for (f, expected) in [
        ("VLOOKUP(3,A1:C3,2,FALSE)", 4.0),
        ("HLOOKUP(3,A1:C3,2,FALSE)", 8.0),
        ("VLOOKUP(9,A1:C3,2,FALSE)", 5.0),
        ("HLOOKUP(9,A1:C3,2,FALSE)", 4.0),
    ] {
        assert_eq!(
            calc.eval_node(&parse(f).unwrap(), 0),
            FValue::number(expected)
        );
    }
}

#[test]
fn plain_named_lookup_table_uses_key_column_and_respects_let_shadowing() {
    let mut wb = Workbook::new_blank();
    wb.names.push(("TableData".into(), None, "Sheet1!$A$1:$C$300".into()));
    for row in 0..300 {
        number(&mut wb, row, 0, row as f64);
        number(&mut wb, row, 1, 10.0 + row as f64);
    }
    let mut calc = Calc::new(&wb);
    assert_eq!(calc.eval_node(&parse("VLOOKUP(9,TableData,2,0)").unwrap(), 0), FValue::number(19.0));
    assert_eq!(calc.range_reads(), 300);
    let shadowed = parse("LET(TableData,{9,85},VLOOKUP(9,TableData,2,0))").unwrap();
    assert_eq!(calc.eval_node(&shadowed, 0), FValue::number(85.0));
}

#[test]
fn approximate_lookups_skip_holes_and_use_only_keys_of_the_lookup_type() {
    let empty = Workbook::new_blank();
    for (key, result) in [(3, 2.0), (2, 3.0), (4, 1.0)] {
        let f = format!("MATCH({key},{{5,3,3,1}},-1)");
        assert_eq!(eval_formula(&empty, 0, &f), FValue::number(result));
    }

    let mut wb = Workbook::new_blank();
    for (r, value) in [
        (0, Value::Number(1.0)),
        (1, Value::Number(3.0)),
        (3, Value::Number(5.0)),
        (4, Value::Text("a".into())),
        (5, Value::Text("c".into())),
        (6, Value::Bool(false)),
        (7, Value::Bool(true)),
    ] {
        wb.sheets[0].set(
            r,
            0,
            Cell {
                value: value.clone(),
                formula: None,
            },
        );
        wb.sheets[0].set(
            0,
            r + 3,
            Cell {
                value,
                formula: None,
            },
        );
    }
    for r in 0..10 {
        number(&mut wb, r, 1, (r + 1) as f64);
        number(&mut wb, 1, r + 3, (r + 1) as f64);
    }
    for (key, result) in [
        ("2", 1.0),
        ("3", 2.0),
        ("6", 4.0),
        ("\"b\"", 5.0),
        ("FALSE", 7.0),
        ("TRUE", 8.0),
    ] {
        for f in [
            format!("VLOOKUP({key},A1:B10,2)"),
            format!("HLOOKUP({key},D1:M2,2)"),
            format!("MATCH({key},A1:A10)"),
        ] {
            assert_eq!(eval_formula(&wb, 0, &f), FValue::number(result), "{f}");
        }
    }
    assert_eq!(
        eval_formula(&wb, 0, "MATCH(X1,A1:A10)"),
        FValue::Error(ErrKind::Na)
    );
    number(&mut wb, 0, 0, 0.0);
    assert_eq!(
        eval_formula(&wb, 0, "MATCH(X1,A1:A10)"),
        FValue::number(1.0)
    );
    for (r, value) in [(0, 5.0), (2, 3.0), (3, 1.0)] {
        number(&mut wb, r, 14, value);
    }
    assert_eq!(
        eval_formula(&wb, 0, "MATCH(2,O1:O10,-1)"),
        FValue::number(3.0)
    );
}

#[test]
fn wave5_p0_02_parallel_batch_borrows_without_memo_clone_and_converges_spills() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "CalcSheet".into();
    wb.sheets.push(Sheet::new("SpillSheet"));
    for r in 0..2_000u32 {
        number(&mut wb, r, 0, (r + 1) as f64);
        formula(&mut wb, r, 1, &format!("=A{}*2", r + 1));
    }
    // Sequential dynamic array on Sheet 1 reading parallel scalar result from Sheet 0
    set_formula(
        &mut wb.sheets[1],
        0,
        0,
        "=SEQUENCE(4,1,CalcSheet!B2000,10)",
        FValue::Empty,
    );
    // Case A: no formula reads spill tails -> Pass-0 precheck skips full Deps rebuild
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[1].value(0, 0), Value::Number(4000.0));
    assert_eq!(wb.sheets[1].value(3, 0), Value::Number(4030.0));

    // Case B: formula reads spill tail -> Pass-0 precheck detects dependency and converges locally
    set_formula(&mut wb.sheets[1], 0, 2, "=SUM(A1:A4)", FValue::Empty);
    number(&mut wb, 1_999, 0, 500.0);
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[1].value(0, 0), Value::Number(1000.0));
    assert_eq!(wb.sheets[1].value(3, 0), Value::Number(1030.0));
    assert_eq!(wb.sheets[1].value(0, 2), Value::Number(4060.0));
}

#[test]
fn wave5_p0_07_deep_chain_dirty_recalc_and_incremental_tail_and_overlay_indexes() {
    // 1. Width-1 forward chain dirty recalc (`try_eval_tight_forward_chain` + bitset BFS)
    let mut chain_wb = Workbook::new_blank();
    number(&mut chain_wb, 0, 0, 1.0);
    for r in 1..4_000u32 {
        formula(&mut chain_wb, r, 0, &format!("=A{}+1", r));
    }
    recalc_all_force(&mut chain_wb);
    let chain_deps = deps::Deps::build_after_recalc(&chain_wb);
    number(&mut chain_wb, 0, 0, 101.0);
    assert_eq!(recalc_dirty(&mut chain_wb, &chain_deps, &[(0, 0, 0)]), 3_999);
    assert_eq!(chain_wb.sheets[0].value(3_999, 0), Value::Number(4_100.0));

    // 2. Tail row append crossing 256-row page boundary incrementally patches LookupMap & SharedCondColumn
    let mut sheet = Sheet::new("Data");
    for r in 0..2048u32 {
        sheet.set(
            r,
            0,
            Cell {
                value: Value::Text(format!("k{r}").into()),
                formula: None,
            },
        );
        sheet.set(
            r,
            1,
            Cell {
                value: Value::Number((r % 100) as f64),
                formula: None,
            },
        );
    }
    let (_, r0) = sheet
        .shared_lookup
        .get_or_build_vertical(&sheet, (0, 0, 0, 2047, 0), &lookup_cache::LookupEvalScope::UNSCOPED)
        .unwrap();
    assert_eq!(r0, 2048);
    let (sc0, _) = sheet
        .shared_lookup
        .get_or_build_cond_column(&sheet, (0, 0, 1, 2047, 1), &lookup_cache::LookupEvalScope::UNSCOPED)
        .unwrap();
    let _ = sc0.sorted_nums().unwrap();
    let (sc_txt0, _) = sheet
        .shared_lookup
        .get_or_build_cond_column(&sheet, (0, 0, 0, 2047, 0), &lookup_cache::LookupEvalScope::UNSCOPED)
        .unwrap();
    let _ = sc_txt0.text_dict().unwrap();

    // Append row 2048 (page 8, crossing 256-row boundary!)
    let mut grown = sheet.clone();
    grown.set(
        2048,
        0,
        Cell {
            value: Value::Text("k2048".into()),
            formula: None,
        },
    );
    grown.set(
        2048,
        1,
        Cell {
            value: Value::Number(777.0),
            formula: None,
        },
    );
    let (idx_grown, v_reads) = grown
        .shared_lookup
        .get_or_build_vertical(&grown, (0, 0, 0, 2048, 0), &lookup_cache::LookupEvalScope::UNSCOPED)
        .unwrap();
    assert!(v_reads <= 256, "expected incremental tail patch <= 256 reads, got {v_reads}");
    assert_eq!(
        idx_grown.get_first(&lookup_cache::LookupKey::from_fvalue(&FValue::text("k2048"))),
        Some(2048)
    );
    let (sc_grown, c_reads) = grown
        .shared_lookup
        .get_or_build_cond_column(&grown, (0, 0, 1, 2048, 1), &lookup_cache::LookupEvalScope::UNSCOPED)
        .unwrap();
    assert!(c_reads <= 256, "expected incremental cond tail patch <= 256 reads, got {c_reads}");
    let fresh_sc = lookup_cache::SharedLookup::default()
        .get_or_build_cond_column(&grown, (0, 0, 1, 2048, 1), &lookup_cache::LookupEvalScope::UNSCOPED)
        .unwrap()
        .0;
    assert_eq!(sc_grown.sorted_nums(), fresh_sc.sorted_nums());
    let (sc_txt_grown, t_reads) = grown
        .shared_lookup
        .get_or_build_cond_column(&grown, (0, 0, 0, 2048, 0), &lookup_cache::LookupEvalScope::UNSCOPED)
        .unwrap();
    assert!(t_reads <= 256);
    let fresh_txt = lookup_cache::SharedLookup::default()
        .get_or_build_cond_column(&grown, (0, 0, 0, 2048, 0), &lookup_cache::LookupEvalScope::UNSCOPED)
        .unwrap()
        .0;
    assert_eq!(sc_txt_grown.text_dict(), fresh_txt.text_dict());

    // 3. Formula key column dirty overlay + persistent BuiltOrdered value-delta patch & BuiltGroups reuse
    let mut fwb = Workbook::new_blank();
    for r in 0..1024u32 {
        fwb.sheets[0].set(
            r,
            1,
            Cell {
                value: Value::Text(format!("item{r}").into()),
                formula: None,
            },
        );
        number(&mut fwb, r, 2, r as f64);
        number(&mut fwb, r, 3, (r % 10) as f64);
        number(&mut fwb, r, 4, (r * 3) as f64);
        number(&mut fwb, r, 5, (r % 7) as f64 / 10.0);
        formula(&mut fwb, r, 0, &format!("=B{}&\"-\"&C{}", r + 1, r + 1));
    }
    formula(&mut fwb, 0, 6, "=XLOOKUP(\"patched-5\",A1:A1024,E1:E1024,-1)");
    formula(&mut fwb, 1, 6, "=SUMIFS(E1:E1024,D1:D1024,\">4\")");
    formula(&mut fwb, 2, 6, "=SUMIFS(F1:F1024,D1:D1024,\">4\")");
    formula(&mut fwb, 3, 6, "=SUMIFS(E1:E1024,D1:D1024,3)");
    formula(&mut fwb, 4, 6, "=SUMIFS(E1:E1024,D1:D1024,5)");
    recalc_all_force(&mut fwb);
    let fdeps = deps::Deps::build_after_recalc(&fwb);
    assert_eq!(fwb.sheets[0].value(0, 6), Value::Number(-1.0));

    // Edit B6 -> A6 becomes "patched-5", XLOOKUP finds row 5 (`5 * 3 = 15.0`) via dirty overlay
    fwb.sheets[0].set(
        5,
        1,
        Cell {
            value: Value::Text("patched".into()),
            formula: None,
        },
    );
    recalc_dirty(&mut fwb, &fdeps, &[(0, 5, 1)]);
    assert_eq!(fwb.sheets[0].value(0, 6), Value::Number(15.0));

    // Edit 1 value cell in E and F while D is unchanged -> exercises BuiltOrdered exact + paged delta patch!
    number(&mut fwb, 9, 4, 10_000.0); // D10 is 9 (> 4)
    number(&mut fwb, 9, 5, 99.25);
    recalc_dirty(&mut fwb, &fdeps, &[(0, 9, 4), (0, 9, 5)]);
    let fresh_exact = Calc::new(&fwb).eval_node(&parse("SUMIFS(E1:E1024,D1:D1024,\">4\")").unwrap(), 0);
    let fresh_frac = Calc::new(&fwb).eval_node(&parse("SUMIFS(F1:F1024,D1:D1024,\">4\")").unwrap(), 0);
    assert_eq!(to_fvalue(&fwb.sheets[0].value(1, 6)), fresh_exact);
    assert_eq!(to_fvalue(&fwb.sheets[0].value(2, 6)), fresh_frac);
}

#[test]
fn wave5_p0_08_p1_05_columnar_fast_paths_sumif_unique_and_template_sharing() {
    let mut wb = Workbook::new_blank();
    for r in 0..1024u32 {
        if r % 5 != 0 {
            number(&mut wb, r, 0, (r + 1) as f64);
        }
        number(&mut wb, r, 1, ((r % 20) + 1) as f64);
        number(&mut wb, r, 2, 2.0);
    }
    // Tall column A (up to row 5000) next to short column G (only 10 rows) -> col_max_row trimming!
    number(&mut wb, 5000, 0, 1.0);
    for r in 0..10u32 {
        wb.sheets[0].set(
            r,
            6,
            Cell {
                value: Value::Text((if r % 2 == 0 { "East" } else { "West" }).into()),
                formula: None,
            },
        );
        number(&mut wb, r, 7, 10.0);
    }

    let mut calc = Calc::new(&wb);
    // COUNT POPCNT + 2D & multi-arg streaming aggregates + streaming SUMPRODUCT
    for src in [
        "COUNT(A1:A1024)",
        "SUM(A1:C1024)",
        "AVERAGE(A1:C1024)",
        "MIN(A1:C1024)",
        "MAX(A1:C1024)",
        "COUNT(A1:C1024)",
        "COUNTA(A1:C1024)",
        "SUM(A1:A512,B1:B512,10)",
        "SUMPRODUCT(B1:B1024,C1:C1024)",
        "SUMIF(B1:B1024,\">10\",C1:C1024)",
        "SUMIF(B1:B1024,5,C1:C1024)",
    ] {
        let node = parse(src).unwrap();
        let Node::Func(ref fname, ref fargs) = node else { unreachable!() };
        let got = calc.eval_node(&node, 0);
        let want = Calc::new(&wb).call_generic(fname.as_str(), fargs, 0);
        assert!((got.to_number().unwrap() - want.to_number().unwrap()).abs() < 1e-9, "{src}: {got:?} vs {want:?}");
    }

    // Per-column G:G trimming despite A5001 existing on the same sheet!
    let mut trim_calc = Calc::new(&wb);
    assert_eq!(
        trim_calc.eval_node(&parse("SUMIF(G:G,\"East\",H:H)").unwrap(), 0),
        FValue::number(50.0)
    );
    assert!(
        trim_calc.range_reads <= 512,
        "expected per-column G:G trimming <= 512 reads, got {}",
        trim_calc.range_reads
    );

    // UNIQUE typed hashing: 12 vs "12", Empty vs "", TRUE vs "TRUE" stay distinct!
    let u_val = eval_formula(&wb, 0, "UNIQUE({12;\"12\";12;TRUE;\"TRUE\";\"\"})");
    let FValue::Array(u_arr) = u_val else { panic!("expected UNIQUE array") };
    assert_eq!(u_arr.rows, 5);

    // Template sharing for Defined Names, scoped names, LET, LAMBDA, and array literals
    for pattern in [
        ("=TaxRate*A1+{1,2}", "=TaxRate*A2+{1,2}"),
        ("=Sheet1!LocalRate+B1", "=Sheet1!LocalRate+B2"),
        ("=LET(x,A1*2,y,x+1,y)", "=LET(x,A2*2,y,x+1,y)"),
        ("=LAMBDA(v,v+A1)(5)", "=LAMBDA(v,v+A2)(5)"),
    ] {
        let (p1, dr1) = compiled::with_shifted(pattern.0.trim_start_matches('='), 0, 2, |node, dr, _| {
            (node as *const Node as usize, dr)
        })
        .unwrap();
        let (p2, dr2) = compiled::with_shifted(pattern.1.trim_start_matches('='), 1, 2, |node, dr, _| {
            (node as *const Node as usize, dr)
        })
        .unwrap();
        assert_eq!(
            (p1, dr2 - dr1),
            (p2, 1),
            "expected shared Template Node pointer for {:?}",
            pattern
        );
    }
}

#[test]
fn wave5_p0_09_p1_06_cancel_frame_budget_today_baseline_and_dynamic_watch() {
    use std::sync::atomic::AtomicBool;

    // 1. Mid-formula cancellation & recalc_sheet_with_progress
    let mut wb = Workbook::new_blank();
    for r in 0..16_384u32 {
        number(&mut wb, r, 0, r as f64);
    }
    formula(&mut wb, 0, 1, "=SUM(A1:A16384)");
    let cancel = AtomicBool::new(true);
    assert_eq!(recalc_sheet_with_progress(&mut wb, 0, Some(&cancel), None), None);
    assert!(wb.calc_pending);
    let not_cancelled = AtomicBool::new(false);
    assert_eq!(
        recalc_sheet_with_progress(&mut wb, 0, Some(&not_cancelled), None),
        Some(1)
    );
    assert!(!wb.calc_pending);

    // 2. Budgeted seed evaluation with expired deadline never writes partial/error values
    wb.sheets[0].set_formula_cache(0, 1, Value::Number(123.0));
    assert!(!eval_formula_seeds_budgeted(
        &mut wb,
        &[(0, 0, 1)],
        std::time::Duration::ZERO
    ));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(123.0));

    // 3. TODAY() cached baseline certification
    let mut today_wb = Workbook::new_blank();
    formula(&mut today_wb, 0, 0, "=TODAY()");
    formula(&mut today_wb, 1, 0, "=A1+1");
    recalc_all_force(&mut today_wb);
    let certified = deps::Deps::build_with_cached_baseline(&today_wb, true);
    assert!(certified.can_reuse_calculated_sheets(&today_wb));
    today_wb.sheets[0].set_formula_cache(0, 0, Value::Number(1.0)); // stale date serial
    let uncertified = deps::Deps::build_with_cached_baseline(&today_wb, true);
    assert!(!uncertified.can_reuse_calculated_sheets(&today_wb));

    // 4. OFFSET / INDIRECT dynamic watch pruning on unrelated spill-tail hops
    let mut dwb = Workbook::new_blank();
    number(&mut dwb, 0, 0, 3.0);
    number(&mut dwb, 0, 4, 42.0);
    formula(&mut dwb, 0, 1, "=SEQUENCE(A1,1,1,1)"); // spills B1:B3
    formula(&mut dwb, 0, 2, "=SUM(B1:B5)"); // reads spill tail
    formula(&mut dwb, 0, 3, "=OFFSET(E1,0,0)"); // unrelated dynamic cell watching E1
    recalc_all_force(&mut dwb);
    let ddeps = deps::Deps::build_after_recalc(&dwb);
    // Prime dynamic watch on D1 (`(0, 0, 3)`), then trigger spill growth on B1 (`A1 = 4`)
    number(&mut dwb, 0, 0, 4.0);
    let evaluated = recalc_dirty(&mut dwb, &ddeps, &[(0, 0, 0)]);
    assert_eq!(dwb.sheets[0].value(0, 2), Value::Number(10.0));
    assert_eq!(dwb.sheets[0].value(0, 3), Value::Number(42.0));
    // Static literal OFFSET(E1,0,0) is resolved to E1 so D1 is skipped on both hops:
    // hop 1 evaluates B1, C1 (2 cells); hop 2 after B4 tail materializes re-evaluates C1 (1 cell) => 3 total!
    assert_eq!(evaluated, 3);

    // 5. Cold XLOOKUP index build respects expired frame budget deadline via LookupEvalScope
    let mut lwb = Workbook::new_blank();
    for r in 0..16_384u32 {
        number(&mut lwb, r, 0, r as f64);
        number(&mut lwb, r, 1, (r * 10) as f64);
    }
    formula(&mut lwb, 0, 2, "=XLOOKUP(16000,A1:A16384,B1:B16384,-1)");
    lwb.sheets[0].set_formula_cache(0, 2, Value::Number(777.0));
    assert!(!eval_formula_seeds_budgeted(
        &mut lwb,
        &[(0, 0, 2)],
        std::time::Duration::ZERO
    ));
    assert_eq!(lwb.sheets[0].value(0, 2), Value::Number(777.0));
}

#[test]
fn wave5_multi_arg_scalar_coercion_blank_key_lookup_and_xlinks_utf8_safety() {
    let mut wb = Workbook::new_blank();
    for r in 0..300u32 {
        number(&mut wb, r, 0, (r + 1) as f64);
    }
    number(&mut wb, 2_000, 5, 99.0); // extend sheet_bounds max_r to 2000 while col A ends at 299

    let mut calc = Calc::new(&wb);
    for src in [
        "SUM(A1:A300,TRUE,\"123\",\"abc\")",
        "AVERAGE(A1:A300,TRUE,\"123\",\"abc\")",
        "MIN(A1:A300,FALSE,\"-999\")",
        "MAX(A1:A300,TRUE,\"9999\")",
        "COUNT(A1:A300,TRUE,FALSE,\"123\",\"abc\")",
        "COUNTA(A1:A300,TRUE,\"\",\"abc\")",
    ] {
        let node = parse(src).unwrap();
        let Node::Func(ref fname, ref fargs) = node else { unreachable!() };
        let got = calc.eval_node(&node, 0);
        let want = Calc::new(&wb).call_generic(fname.as_str(), fargs, 0);
        assert_eq!(got, want, "{src}");
    }

    // Dense prefix A1:A300 with trailing blanks A301:A1000:
    // P0-LR2 (Excel 16): legacy MATCH/VLOOKUP exact-match coerces blank lookup_value to 0,
    // which does NOT match empty cells (returns #N/A), while XMATCH matches empty cells!
    assert_eq!(eval_formula(&wb, 0, "MATCH(Z99,A1:A1000,0)"), FValue::Error(ErrKind::Na));
    assert_eq!(eval_formula(&wb, 0, "XMATCH(Z99,A1:A1000,0,1)"), FValue::number(301.0));
    assert_eq!(eval_formula(&wb, 0, "XMATCH(Z99,A1:A1000,0,-1)"), FValue::number(1000.0));
    assert_eq!(eval_formula(&wb, 0, "VLOOKUP(Z99,A1:B1000,2,FALSE)"), FValue::Error(ErrKind::Na));

    // Byte-scanned xlinks::books_in_formula handles UTF-8 sheet names, string literals, and structured table refs
    assert_eq!(
        crate::xlinks::books_in_formula("=\"[Fake.xlsx]Sheet1!A1\" & '[预算2026.xlsx]一月明细'!B2 + 表1[金额]"),
        vec!["预算2026.xlsx".to_string()]
    );
}

#[test]
fn perf_30mb_p0_dirty_formula_overlay_sumifs_and_full_recalc_shared_cond() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Params".into();
    wb.sheets.push(crate::model::Sheet::new("Data"));
    wb.sheets.push(crate::model::Sheet::new("Summary"));

    // Params!A1 = discount rate
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(0.10), formula: None });

    // Data: 600 rows with Chinese region/category text + formula Net column (col 4) + lookup key (col 5)
    let regions = ["华东", "华南", "华北", "西南"];
    let cats = ["产品A", "产品B", "产品C", "服务D", "配件E"];
    for r in 0..600u32 {
        let reg = regions[(r as usize) % regions.len()];
        let cat = cats[(r as usize) % cats.len()];
        let qty = ((r % 17) + 1) as f64;
        let price = ((r % 23) + 10) as f64;
        wb.sheets[1].set(r, 0, Cell { value: Value::Text(reg.into()), formula: None });
        wb.sheets[1].set(r, 1, Cell { value: Value::Text(cat.into()), formula: None });
        wb.sheets[1].set(r, 2, Cell { value: Value::Number(qty), formula: None });
        wb.sheets[1].set(r, 3, Cell { value: Value::Number(price), formula: None });
        wb.sheets[1].set(
            r,
            4,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=C{}*D{}*(1-Params!$A$1)", r + 1, r + 1).into()),
            },
        );
        wb.sheets[1].set(
            r,
            5,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=\"KEY-\"&ROW(A{})", r + 1).into()),
            },
        );
    }

    // Summary: 20 rows × 5 alternating criteria formulas over formula column Data!E1:E600 + VLOOKUP over formula col F
    let mut row_i = 0u32;
    for reg in regions {
        for cat in cats {
            wb.sheets[2].set(row_i, 0, Cell { value: Value::Text(reg.into()), formula: None });
            wb.sheets[2].set(row_i, 1, Cell { value: Value::Text(cat.into()), formula: None });
            wb.sheets[2].set(
                row_i,
                2,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=SUMIFS(Data!$E$1:$E$600,Data!$A$1:$A$600,A{},Data!$B$1:$B$600,B{})", row_i + 1, row_i + 1).into()),
                },
            );
            wb.sheets[2].set(
                row_i,
                3,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=COUNTIFS(Data!$A$1:$A$600,A{},Data!$B$1:$B$600,B{})", row_i + 1, row_i + 1).into()),
                },
            );
            wb.sheets[2].set(
                row_i,
                4,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=AVERAGEIFS(Data!$E$1:$E$600,Data!$A$1:$A$600,A{},Data!$B$1:$B$600,B{})", row_i + 1, row_i + 1).into()),
                },
            );
            wb.sheets[2].set(
                row_i,
                5,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=MAXIFS(Data!$E$1:$E$600,Data!$A$1:$A$600,A{},Data!$B$1:$B$600,B{})", row_i + 1, row_i + 1).into()),
                },
            );
            wb.sheets[2].set(
                row_i,
                6,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=MINIFS(Data!$E$1:$E$600,Data!$A$1:$A$600,A{},Data!$B$1:$B$600,B{})", row_i + 1, row_i + 1).into()),
                },
            );
            wb.sheets[2].set(
                row_i,
                7,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=MATCH(\"KEY-\"&{},Data!$F$1:$F$600,0)", (row_i + 1) * 10).into()),
                },
            );
            row_i += 1;
        }
    }

    recalc_all_force(&mut wb);
    let deps = deps::Deps::build_after_recalc(&wb);

    // Edit Params!A1 from 0.10 -> 0.25 (dirties ALL 600 Net formula rows + all Summary formulas!)
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(0.25), formula: None });
    let mut ref_wb = wb.clone();
    let dirty_count = recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
    assert!(dirty_count >= 680, "expected dirty recalc of Data!E + Summary, got {dirty_count}");
    recalc_all_force(&mut ref_wb);

    for r in 0..20u32 {
        for c in 2..=7u32 {
            assert_eq!(
                wb.sheets[2].value(r, c),
                ref_wb.sheets[2].value(r, c),
                "Summary mismatch at ({r}, {c}) after dirty overlay recalc"
            );
        }
    }
}

#[test]
fn perf_30mb_p0_expanding_range_cap_and_today_interactive_plan() {
    // 1. P0-3: Expanding running sum over a formula column must not OOM/explode Plan::build
    let mut wb = Workbook::new_blank();
    for r in 0..320u32 {
        number(&mut wb, r, 0, (r + 1) as f64);
        formula(&mut wb, r, 1, &format!("=A{}*2", r + 1));
        formula(&mut wb, r, 2, &format!("=SUM($B$1:B{})", r + 1));
    }
    recalc_all_force(&mut wb);
    let expected_last = (1..=320u64).map(|x| x * 2).sum::<u64>() as f64;
    assert_eq!(wb.sheets[0].value(319, 2), Value::Number(expected_last));
    let deps = deps::Deps::build_after_recalc(&wb);
    number(&mut wb, 0, 0, 11.0);
    recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
    assert_eq!(wb.sheets[0].value(319, 2), Value::Number(expected_last + 20.0));

    // 2. P0-4: >96 unchanged =TODAY() dependents must not force unrelated leaf edits to BackgroundDirty
    let mut twb = Workbook::new_blank();
    formula(&mut twb, 0, 0, "=TODAY()");
    for r in 1..=150u32 {
        formula(&mut twb, r, 0, &format!("=$A$1+{r}"));
    }
    // Push sheet cell count past 1_200 small-sheet threshold
    for r in 0..1_300u32 {
        number(&mut twb, r, 5, r as f64);
    }
    number(&mut twb, 0, 10, 5.0);
    formula(&mut twb, 0, 11, "=K1*3");
    formula(&mut twb, 0, 12, "=SEQUENCE(5,1,K1)");
    recalc_all_force(&mut twb);
    let tdeps = deps::Deps::build_after_recalc(&twb);

    // Edit unrelated leaf cell K1: only L1 and small spill M1 depend on K1, while 150 TODAY() dependents are skipped!
    number(&mut twb, 0, 10, 7.0);
    assert_eq!(
        recalc_interactive_plan(&mut twb, &tdeps, &[(0, 0, 10)], true),
        InteractiveRecalc::Complete
    );
    assert_eq!(twb.sheets[0].value(0, 11), Value::Number(21.0));
    assert_eq!(twb.sheets[0].value(4, 12), Value::Number(11.0));

    // Editing a small dynamic-array seed formula directly should return BackgroundDirty (not BackgroundFull!)
    formula(&mut twb, 0, 12, "=SEQUENCE(6,1,K1)");
    let mut tdeps2 = tdeps.clone();
    tdeps2.update_cell(&twb, (0, 0, 12));
    assert_eq!(
        recalc_interactive_plan(&mut twb, &tdeps2, &[(0, 0, 12)], true),
        InteractiveRecalc::BackgroundDirty
    );
}

#[test]
fn perf_30mb_p1_countif_rank_mode_prefix_deps_csr_and_compiled_err_template() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Main".into();
    for i in 1..=6 {
        wb.sheets.push(crate::model::Sheet::new(format!("Tab{i}")));
    }
    // 400 rows of mixed numeric, Chinese/ASCII text, bools, errors, and blanks
    for r in 0..400u32 {
        let v = match r % 10 {
            0 => Value::Number(10.0),
            1 => Value::Number(20.0),
            2 => Value::Number(20.0),
            3 => Value::Number(30.0),
            4 => Value::Text("华东-Alpha".into()),
            5 => Value::Text("华南-Beta".into()),
            6 => Value::Bool(true),
            7 => Value::Error(ErrKind::Na),
            8 => Value::Text("".into()),
            _ => Value::Empty,
        };
        wb.sheets[0].set(r, 0, Cell { value: v, formula: None });
        wb.sheets[0].set(r, 1, Cell { value: Value::Number(((r * 37) % 97) as f64), formula: None });
        // Cross-sheet formula + #N/A literal template test
        wb.sheets[1].set(
            r,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=IF(Main!A{}=\"\",#N/A,Main!B{})", r + 1, r + 1).into()),
            },
        );
    }

    // P1-3: #N/A literal formulas across rows must produce identical relative template keys
    let mut k1 = Vec::new();
    let mut k2 = Vec::new();
    assert!(compiled::encode_relative_formula_key("=IF(Main!A1=\"\",#N/A,Main!B1)", 0, 0, &mut k1).is_some());
    assert!(compiled::encode_relative_formula_key("=IF(Main!A250=\"\",#N/A,Main!B250)", 249, 0, &mut k2).is_some());
    assert_eq!(k1, k2);

    // P1-1: COUNTIF & COUNTBLANK via SharedCondColumn must match call_generic on all criterion kinds
    let mut calc = Calc::new(&wb);
    for src in [
        "COUNTIF(A1:A400,20)",
        "COUNTIF(A1:A400,\">10\")",
        "COUNTIF(A1:A400,\">=20\")",
        "COUNTIF(A1:A400,\"<30\")",
        "COUNTIF(A1:A400,\"<=20\")",
        "COUNTIF(A1:A400,\"<>20\")",
        "COUNTIF(A1:A400,\"华东-alpha\")",
        "COUNTIF(A1:A400,\"*beta*\")",
        "COUNTIF(A1:A400,TRUE)",
        "COUNTIF(A1:A400,#N/A)",
        "COUNTIF(A1:A400,\"\")",
        "COUNTIF(A1:A400,\"=\")",
        "COUNTIF(A1:A400,\"<>\")",
        "COUNTBLANK(A1:A400)",
    ] {
        let node = parse(src).unwrap();
        let Node::Func(ref fname, ref fargs) = node else { unreachable!() };
        let got = calc.eval_node(&node, 0);
        let want = Calc::new(&wb).call_generic(fname.as_str(), fargs, 0);
        assert_eq!(got, want, "COUNTIF/COUNTBLANK mismatch for {src}");
    }

    // P1-6: RANK / RANK.EQ / RANK.AVG / LARGE / SMALL / PERCENTILE / QUARTILE / MODE / MEDIAN
    for src in [
        "RANK(50,B1:B400,0)",
        "RANK(50,B1:B400,1)",
        "RANK.EQ(0,B1:B400,0)",
        "RANK.AVG(50,B1:B400,0)",
        "RANK.AVG(50,B1:B400,1)",
        "RANK(999,B1:B400,0)",
        "LARGE(B1:B400,1)",
        "LARGE(B1:B400,15)",
        "SMALL(B1:B400,1)",
        "SMALL(B1:B400,15)",
        "PERCENTILE(B1:B400,0.25)",
        "PERCENTILE.INC(B1:B400,0.9)",
        "QUARTILE(B1:B400,2)",
        "QUARTILE.INC(B1:B400,3)",
        "MODE(A1:A400)",
        "MODE.SNGL(A1:A400)",
        "MEDIAN(B1:B400)",
    ] {
        let node = parse(src).unwrap();
        let Node::Func(ref fname, ref fargs) = node else { unreachable!() };
        let got = calc.eval_node(&node, 0);
        let want = Calc::new(&wb).call_generic(fname.as_str(), fargs, 0);
        assert_eq!(got, want, "Stat mismatch for {src}");
    }

    // P1-6: Generalized PrefixAgg for running SUM/AVERAGE/COUNT/COUNTA/MAX/MIN (including error cells!)
    drop(calc);
    {
        let mut pcalc = Calc::new(&wb);
        for r in 1..=25u32 {
            for func in ["SUM", "AVERAGE", "COUNT", "COUNTA", "MAX", "MIN"] {
                let src = format!("{func}($A$1:A{r})");
                let node = parse(&src).unwrap();
                let Node::Func(ref fname, ref fargs) = node else { unreachable!() };
                let got = pcalc.eval_node(&node, 0);
                let want = Calc::new(&wb).call_generic(fname.as_str(), fargs, 0);
                assert_eq!(got, want, "PrefixAgg mismatch for {src}");
            }
        }
    }

    // P1-2 & P2-2: Compact CSR Deps + cross-sheet TemplateRefSummary + OpenRecalc::Reuse vs Full
    let (_, open_empty) = deps::Deps::build_for_cached_open(&wb, Vec::new());
    assert_eq!(open_empty, deps::OpenRecalc::Full);
    recalc_all_force(&mut wb);
    let (mut deps, open_ready) = deps::Deps::build_for_cached_open(&wb, Vec::new());
    assert_eq!(open_ready, deps::OpenRecalc::Reuse);
    assert!(deps.refs.get(&(1, 0, 0)).is_some_and(|r| r.len() == 2));
    assert_eq!(deps.refs.len(), 400);

    // Edit Main!B10 -> Tab1!A10 must be in dirty closure; update_cell must update CSR overlay cleanly
    let dirty = deps.edit_closure(&[(0, 9, 1)]);
    assert!(dirty.contains(&(1, 9, 0)));
    wb.sheets[1].set(9, 0, Cell { value: Value::Number(123.0), formula: None });
    deps.update_cell(&wb, (1, 9, 0));
    assert!(deps.refs.get(&(1, 9, 0)).is_none());
    assert_eq!(deps.refs.len(), 399);
    assert!(!deps.edit_closure(&[(0, 9, 1)]).contains(&(1, 9, 0)));

    // P2-3: GROUPBY sorted by value metric column
    let gb_node = parse("GROUPBY(A1:A10,B1:B10,SUM,0,0,-2)").unwrap();
    let gb_val = Calc::new(&wb).eval_node(&gb_node, 0);
    assert!(matches!(gb_val, FValue::Array(ref a) if a.rows >= 2 && a.cols == 2));
}

#[test]
fn perf_30mb_verifier_regressions_crit_lambda_and_rank_error_priority() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..100u32 {
            sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
            sh.set(r, 1, Cell { value: Value::Number((r + 1) as f64), formula: None });
        }
        // Col C: B1-equivalent with #DIV/0! error at row 0 and numbers 2..=100 below
        sh.set(0, 2, Cell { value: Value::Error(ErrKind::Div0), formula: None });
        for r in 1..100u32 {
            sh.set(r, 2, Cell { value: Value::Number((r + 1) as f64), formula: None });
        }
    }

    // 1. CritCacheKey::from_fvalue must not stack-overflow on FValue::Lambda(_)
    let mut calc = Calc::new(&wb);
    for src in [
        "COUNTIF(A1:A10,LAMBDA(x,x))",
        "SUMIF(A1:A10,LAMBDA(x,x))",
        "SUMIF(A1:A10,LAMBDA(x,x),B1:B10)",
    ] {
        let node = parse(src).unwrap();
        let Node::Func(ref fname, ref fargs) = node else { unreachable!() };
        let got = calc.eval_node(&node, 0);
        let want = Calc::new(&wb).call_generic(fname.as_str(), fargs, 0);
        assert_eq!(got, want, "Lambda criteria mismatch for {src}");
    }

    // 2. RANK / RANK.EQ / RANK.AVG error precedence on >=64-cell ranges:
    //    (1) ref range errors, (2) x error/coercion, (3) order error/coercion.
    for src in [
        "RANK(50,C1:C100,\"bad\")",
        "RANK.EQ(50,C1:C100,\"bad\")",
        "RANK.AVG(50,C1:C100,\"bad\")",
        "RANK(#N/A,B1:B100,#DIV/0!)",
        "RANK.EQ(#N/A,B1:B100,#DIV/0!)",
        "RANK.AVG(\"abc\",B1:B100,#DIV/0!)",
        "RANK(\"abc\",B1:B100,#DIV/0!)",
    ] {
        let node = parse(src).unwrap();
        let Node::Func(ref fname, ref fargs) = node else { unreachable!() };
        let got = calc.eval_node(&node, 0);
        let want = Calc::new(&wb).call_generic(fname.as_str(), fargs, 0);
        assert_eq!(got, want, "RANK error priority mismatch for {src}");
    }
    assert_eq!(calc.eval_node(&parse("RANK(50,C1:C100,\"bad\")").unwrap(), 0), FValue::Error(ErrKind::Div0));
    assert_eq!(calc.eval_node(&parse("RANK(#N/A,B1:B100,#DIV/0!)").unwrap(), 0), FValue::Error(ErrKind::Na));
    assert_eq!(calc.eval_node(&parse("RANK.AVG(\"abc\",B1:B100,#DIV/0!)").unwrap(), 0), FValue::Error(ErrKind::Value));
}

#[test]
fn header_text_does_not_defeat_whole_column_numeric_cond_indexes_while_formatted_numbers_still_match() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        // Row 0: typical finance table plain text headers
        sh.set(0, 0, Cell { value: Value::text("年份"), formula: None });
        sh.set(0, 1, Cell { value: Value::text("科目编码"), formula: None });
        sh.set(0, 2, Cell { value: Value::text("金额"), formula: None });
        for r in 1..=2000u32 {
            sh.set(r, 0, Cell { value: Value::Number((2020 + (r % 6)) as f64), formula: None });
            sh.set(r, 1, Cell { value: Value::Number((100 + (r % 5)) as f64), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(r as f64), formula: None });
        }
    }
    let sh = wb.sheet(0);
    let sc = sh.shared_lookup.get_or_build_cond_column_status(
        sh,
        (0, 0, 0, 2000, 0),
        &lookup_cache::LookupEvalScope::UNSCOPED,
    );
    let lookup_cache::CondBuildResult::Ready(sc, _) = sc else {
        panic!("expected Ready SharedCondColumn");
    };
    assert!(
        !sc.has_non_coerced_text,
        "plain text header must not trigger formatted-number fallback"
    );

    let mut calc = Calc::new(&wb);
    for (year, acct) in [(2021, 101), (2022, 102), (2025, 104)] {
        for expr in [
            format!("COUNTIF(A:A,{year})"),
            format!("SUMIF(A:A,{year},C:C)"),
            format!("SUMIFS(C:C,A:A,{year},B:B,{acct})"),
            format!("COUNTIFS(A:A,{year},B:B,{acct})"),
        ] {
            let node = parse(&expr).unwrap();
            let Node::Func(ref fname, ref fargs) = node else { unreachable!() };
            let got = calc.eval_node(&node, 0);
            let want = Calc::new(&wb).call_generic(fname.as_str(), fargs, 0);
            assert_eq!(got, want, "mismatch on {expr}");
        }
    }
    assert!(
        calc.grouped_criteria[0].built_ranges() >= 1 && calc.grouped_criteria[1].built_ranges() >= 1,
        "SUMIFS/COUNTIFS on numeric columns with text header must populate GroupedCriteria"
    );
    drop(calc);

    // Adding a formatted-number text ("1,000") or date string ("2024-01-15") MUST set the flag
    // and keep numeric equality matching those formatted text cells.
    wb.sheet_mut(0).set(2001, 0, Cell { value: Value::text("2,021"), formula: None });
    wb.sheet_mut(0).set(2001, 2, Cell { value: Value::Number(10_000.0), formula: None });
    let sh2 = wb.sheet(0);
    let lookup_cache::CondBuildResult::Ready(sc2, _) = sh2
        .shared_lookup
        .get_or_build_cond_column_status(
            sh2,
            (0, 0, 0, 2001, 0),
            &lookup_cache::LookupEvalScope::UNSCOPED,
        )
    else {
        panic!("expected Ready SharedCondColumn after formatted text");
    };
    assert!(
        sc2.has_non_coerced_text,
        "formatted number text like \"2,021\" must set has_non_coerced_text"
    );
    let mut calc2 = Calc::new(&wb);
    for expr in ["COUNTIF(A:A,2021)", "SUMIF(A:A,2021,C:C)", "SUMIFS(C:C,A:A,2021)"] {
        let node = parse(expr).unwrap();
        let Node::Func(ref fname, ref fargs) = node else { unreachable!() };
        let got = calc2.eval_node(&node, 0);
        let want = Calc::new(&wb).call_generic(fname.as_str(), fargs, 0);
        assert_eq!(got, want, "formatted-number match mismatch on {expr}");
    }
}

#[test]
fn value_and_mixed_slabs_stay_unmaterialized_across_lookup_cond_sumproduct_and_save() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        let cats = ["华东", "华南", "华北", "西南", "西北", "东北"];
        for r in 0..1024u32 {
            // Column A: DictText ValueSlab (categorical text, > 32 rows per page)
            sh.set(r, 0, Cell { value: Value::text(cats[(r as usize) % cats.len()]), formula: None });
            // Column B: NumberSlab
            sh.set(r, 1, Cell { value: Value::Number((r + 1) as f64), formula: None });
            // Column C: Sparse MixedSlab (<= 16 formulas per 256-row page)
            if r % 32 == 0 {
                sh.set(
                    r,
                    2,
                    Cell {
                        value: Value::Number((r + 1) as f64 * 2.0),
                        formula: Some(format!("=B{}*2", r + 1).into()),
                    },
                );
            }
        }
    }

    // Confirm initial slab representations before running formulas & saves.
    {
        let page0 = wb.sheet(0).cells().page(0).unwrap();
        let crate::store::ColSlab::Values(vs0) = page0.cols.get(0).unwrap().as_ref() else {
            panic!("col 0 must be Values slab");
        };
        assert!(vs0.is_dict_text(), "col 0 must be DictText compressed");
        assert!(!vs0.is_materialized());
        let crate::store::ColSlab::Mixed(cs2) = page0.cols.get(2).unwrap().as_ref() else {
            panic!("col 2 must be Mixed slab");
        };
        assert!(!cs2.is_materialized());
    }

    // Exercise lookup, conditional agg, SUMPRODUCT, and plain agg across DictText + Sparse Mixed.
    {
        let mut calc = Calc::new(&wb);
        for expr in [
            r#"VLOOKUP("西南",A1:B1024,2,0)"#,
            r#"XLOOKUP("西北",A1:A1024,B1:B1024)"#,
            r#"COUNTIF(A1:A1024,"华东")"#,
            r#"SUMIF(A1:A1024,"华南",B1:B1024)"#,
            r#"SUMIFS(B1:B1024,A1:A1024,"华北")"#,
            r#"SUM(C1:C1024)"#,
            r#"SUMPRODUCT((A1:A1024="华东")*B1:B1024)"#,
            r#"SUMPRODUCT(B1:B1024,C1:C1024)"#,
        ] {
            let node = parse(expr).unwrap();
            let got = calc.eval_node(&node, 0);
            assert!(matches!(got, FValue::Number(_)), "unexpected result for {expr}: {got:?}");
        }
    }

    // Also exercise XLSX fresh save and XLS BIFF8 save.
    let tmp = tempfile::tempdir().unwrap();
    let xlsx_path = tmp.path().join("no_mat.xlsx");
    let xls_path = tmp.path().join("no_mat.xls");
    crate::xlsx::save(&xlsx_path, &wb).unwrap();
    crate::xls_write::write(&xls_path, &wb).unwrap();

    // Every DictText ValueSlab and Sparse MixedSlab must remain unmaterialized!
    for (pi, page) in wb.sheet(0).cells().iter_pages() {
        if let Some(slab) = page.cols.get(0)
            && let crate::store::ColSlab::Values(vs) = slab.as_ref()
        {
            assert!(
                !vs.is_materialized(),
                "page {pi} col 0 DictText ValueSlab must not materialize dense_cache"
            );
        }
        if let Some(slab) = page.cols.get(2)
            && let crate::store::ColSlab::Mixed(cs) = slab.as_ref()
        {
            assert!(
                !cs.is_materialized(),
                "page {pi} col 2 Sparse MixedSlab must not materialize dense_cache"
            );
        }
    }
}

#[test]
fn expanding_cumulative_countif_and_sumif_match_scan_and_scale_linearly() {
    let mut wb = Workbook::new_blank();
    let n = 1_200u32;
    let cats = ["销售", "研发", "财务", "法务", "行政"];
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text("部门"), formula: None });
        sh.set(0, 1, Cell { value: Value::text("编码"), formula: None });
        sh.set(0, 2, Cell { value: Value::text("金额"), formula: None });
        for r in 1..=n {
            if r % 40 != 0 {
                sh.set(r, 0, Cell { value: Value::text(cats[(r as usize) % cats.len()]), formula: None });
            }
            sh.set(r, 1, Cell { value: Value::Number((100 + (r % 12)) as f64), formula: None });
            sh.set(r, 2, Cell { value: Value::Number((r as f64) * 1.5), formula: None });
            // Expanding cumulative COUNTIF on text, COUNTIF on numbers, SUMIF on text, COUNTBLANK
            sh.set(r, 3, Cell { value: Value::Empty, formula: Some(format!("=COUNTIF($A$2:A{},A{})", r + 1, r + 1).into()) });
            sh.set(r, 4, Cell { value: Value::Empty, formula: Some(format!("=COUNTIF($B$2:B{},B{})", r + 1, r + 1).into()) });
            sh.set(r, 5, Cell { value: Value::Empty, formula: Some(format!("=SUMIF($A$2:A{},A{},$C$2:C{})", r + 1, r + 1, r + 1).into()) });
            sh.set(r, 6, Cell { value: Value::Empty, formula: Some(format!("=SUMIF($B$2:B{},B{},$C$2:C{})", r + 1, r + 1, r + 1).into()) });
            sh.set(r, 7, Cell { value: Value::Empty, formula: Some(format!("=COUNTBLANK($A$2:A{})", r + 1).into()) });
        }
    }
    super::recalc_all(&mut wb);

    // Spot-check across early, middle, blank, and final rows against fresh generic evaluation.
    for r in [1u32, 2, 3, 40, 80, 300, 600, 999, n] {
        for c in 3..=7u32 {
            let f = wb.sheet(0).get(r, c).unwrap().formula.as_deref().unwrap().to_string();
            let node = parse(&f[1..]).unwrap();
            let Node::Func(ref fname, ref fargs) = node else { unreachable!() };
            let want = Calc::new(&wb).call_generic(fname.as_str(), fargs, 0);
            let got = to_fvalue(&wb.sheet(0).value(r, c));
            assert_eq!(got, want, "expanding mismatch at ({r}, {c}) formula={f}");
        }
    }

    // Verify self-referencing expanding column falls back cleanly without cycles!
    let mut wb_self = Workbook::new_blank();
    {
        let sh = wb_self.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        for r in 1..=100u32 {
            sh.set(r, 0, Cell { value: Value::Empty, formula: Some(format!("=COUNTIF($A$1:A{},1)", r).into()) });
        }
    }
    super::recalc_all(&mut wb_self);
    assert_eq!(wb_self.sheet(0).value(1, 0), Value::Number(1.0));
    assert_eq!(wb_self.sheet(0).value(2, 0), Value::Number(2.0));
    assert_eq!(wb_self.sheet(0).value(3, 0), Value::Number(2.0));
    assert_eq!(wb_self.sheet(0).value(100, 0), Value::Number(2.0));
}

#[test]
fn xlookup_xmatch_match_concat_index_matches_generic_across_modes() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..500u32 {
            sh.set(r, 0, Cell { value: Value::text(format!("K{}", r % 100)), formula: None });
            sh.set(r, 1, Cell { value: Value::Number((r / 100) as f64), formula: None });
            sh.set(r, 2, Cell { value: Value::Number((r as f64) * 10.0), formula: None });
        }
    }
    let shared = SharedCalcCaches::default();
    let mut calc = Calc::new(&wb);
    calc.shared = Some(&shared);
    for expr in [
        r#"XLOOKUP("K42-3",A:A&"-"&B:B,C:C,"MISS")"#,
        r#"XLOOKUP("K42-3",A1:A500&"-"&B1:B500,C1:C500,"MISS",0,-1)"#,
        r#"XLOOKUP("-",A:A&"-"&B:B,C:C,"MISS",0,1)"#,
        r#"XLOOKUP("-",A1:A600&"-"&B1:B600,ROW(A1:A600),"MISS",0,-1)"#,
        r#"XLOOKUP("K4*-2",A1:A500&"-"&B1:B500,C1:C500,"MISS",2,1)"#,
        r#"XLOOKUP("K4*-2",A1:A500&"-"&B1:B500,C1:C500,"MISS",2,-1)"#,
        r#"XMATCH("K17-4",A:A&"-"&B:B,0,1)"#,
        r#"XMATCH("K17-4",A1:A500&"-"&B1:B500,0,-1)"#,
        r#"MATCH("K17-4",A:A&"-"&B:B,0)"#,
        r#"MATCH("K1?-4",A1:A500&"-"&B1:B500,0)"#,
        r#"MATCH("NOPE",A1:A500&"-"&B1:B500,0)"#,
    ] {
        let node = parse(expr).unwrap();
        let got = calc.eval_node(&node, 0);
        // Compare against explicit finite-range / non-concat baseline
        let want = match expr {
            r#"XLOOKUP("K42-3",A:A&"-"&B:B,C:C,"MISS")"# => FValue::Number(3420.0),
            r#"XLOOKUP("K42-3",A1:A500&"-"&B1:B500,C1:C500,"MISS",0,-1)"# => FValue::Number(3420.0),
            r#"XLOOKUP("-",A:A&"-"&B:B,C:C,"MISS",0,1)"# => FValue::Empty,
            r#"XLOOKUP("-",A1:A600&"-"&B1:B600,ROW(A1:A600),"MISS",0,-1)"# => FValue::Number(600.0),
            r#"XLOOKUP("K4*-2",A1:A500&"-"&B1:B500,C1:C500,"MISS",2,1)"# => FValue::Number(2040.0),
            r#"XLOOKUP("K4*-2",A1:A500&"-"&B1:B500,C1:C500,"MISS",2,-1)"# => FValue::Number(2490.0),
            r#"XMATCH("K17-4",A:A&"-"&B:B,0,1)"# => FValue::Number(418.0),
            r#"XMATCH("K17-4",A1:A500&"-"&B1:B500,0,-1)"# => FValue::Number(418.0),
            r#"MATCH("K17-4",A:A&"-"&B:B,0)"# => FValue::Number(418.0),
            r#"MATCH("K1?-4",A1:A500&"-"&B1:B500,0)"# => FValue::Number(411.0),
            r#"MATCH("NOPE",A1:A500&"-"&B1:B500,0)"# => FValue::Error(ErrKind::Na),
            _ => unreachable!(),
        };
        assert_eq!(got, want, "concat lookup mismatch on {expr}");
    }
    assert!(
        !calc.expr_lookup_index.is_empty(),
        "XLOOKUP/XMATCH/MATCH concat expressions must populate shared expr_lookup_index"
    );
}

#[test]
fn sort_sortby_precomputed_collation_matches_chinese_and_mixed_types() {
    let mut wb = Workbook::new_blank();
    let words = [
        "重庆", "北京", "上海", "广州", "深圳", "杭州", "成都", "南京", "武汉", "西安",
        "北京", "上海", "ORD-002", "ORD-001", "ord-010", "a-1", "a_2", "天津", "苏州", "长沙",
    ];
    {
        let sh = wb.sheet_mut(0);
        for (i, w) in words.iter().enumerate() {
            sh.set(i as u32, 0, Cell { value: Value::text(*w), formula: None });
            sh.set(i as u32, 1, Cell { value: Value::Number((20 - i) as f64), formula: None });
        }
        // Add mixed blank, bool, number, error rows to verify full rank order (len = 24 >= 16)
        sh.set(20, 0, Cell { value: Value::Number(10.0), formula: None });
        sh.set(20, 1, Cell { value: Value::Number(100.0), formula: None });
        sh.set(21, 0, Cell { value: Value::Bool(true), formula: None });
        sh.set(21, 1, Cell { value: Value::Number(101.0), formula: None });
        sh.set(22, 0, Cell { value: Value::Error(ErrKind::Na), formula: None });
        sh.set(22, 1, Cell { value: Value::Number(102.0), formula: None });
        // row 23 col 0 intentionally empty
        sh.set(23, 1, Cell { value: Value::Number(103.0), formula: None });
    }
    let mut calc = Calc::new(&wb);
    let asc = calc.eval_node(&parse("SORT(A1:B24,1,1)").unwrap(), 0);
    let desc = calc.eval_node(&parse("SORT(A1:B24,1,-1)").unwrap(), 0);
    let sortby = calc.eval_node(&parse("SORTBY(B1:B24,A1:A24,1,B1:B24,-1)").unwrap(), 0);

    let FValue::Array(asc_a) = asc else { panic!("expected array") };
    assert_eq!(asc_a.rows, 24);
    // Numbers first, then text in Chinese collation order, then Bool, then Error, Empty ALWAYS last.
    assert_eq!(asc_a.data[0], FValue::Number(10.0));
    assert_eq!(asc_a.data[21 * 2], FValue::Bool(true));
    assert_eq!(asc_a.data[22 * 2], FValue::Error(ErrKind::Na));
    assert_eq!(asc_a.data[23 * 2], FValue::Empty);

    let FValue::Array(desc_a) = desc else { panic!("expected array") };
    // Empty stays last in descending order too; Error -> Bool -> Text -> Number.
    assert_eq!(desc_a.data[0], FValue::Error(ErrKind::Na));
    assert_eq!(desc_a.data[2], FValue::Bool(true));
    assert_eq!(desc_a.data[22 * 2], FValue::Number(10.0));
    assert_eq!(desc_a.data[23 * 2], FValue::Empty);

    // Check monotonic Chinese collation on text slice of `asc_a`
    for r in 1..20 {
        let FValue::Text(ref a) = asc_a.data[r * 2] else { panic!("expected text at {r}") };
        let FValue::Text(ref b) = asc_a.data[(r + 1) * 2] else { panic!("expected text at {}", r + 1) };
        assert!(
            super::value::compare_text(a, b) != std::cmp::Ordering::Greater,
            "out of order: {a} > {b}"
        );
    }

    // Verify SORTBY secondary tie-break on duplicate "北京"
    let FValue::Array(sb_a) = sortby else { panic!("expected array") };
    assert_eq!(sb_a.rows, 24);
    assert_eq!(sb_a.data[0], FValue::Number(100.0)); // Number(10) row
    assert_eq!(sb_a.data[23], FValue::Number(103.0)); // Empty row always last
}

#[test]
fn getpivotdata_indexed_lookup_matches_dates_general_and_multi_level_axes() {
    use crate::pivot::{Agg, GroupBy};
    use crate::pivot_engine::{PivotTableModel, compute_table_with_styles, write_table_styled};
    use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};

    let mut wb = Workbook::new_blank();
    let date_sid = {
        let mut st = crate::style::CellStyle::default();
        st.format = "yyyy-mm-dd".into();
        wb.styles.intern(st)
    };
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text("区域"), formula: None });
        sh.set(0, 1, Cell { value: Value::text("日期"), formula: None });
        sh.set(0, 2, Cell { value: Value::text("年份"), formula: None });
        sh.set(0, 3, Cell { value: Value::text("金额"), formula: None });
        let regions = ["华东", "华南", "华北"];
        for r in 1..=60u32 {
            sh.set(r, 0, Cell { value: Value::text(regions[(r as usize) % 3]), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(45292.0 + (r % 5) as f64), formula: None });
            sh.set_style(r, 1, date_sid);
            sh.set(r, 2, Cell { value: Value::Number((2023 + (r % 2)) as f64), formula: None });
            sh.set(r, 3, Cell { value: Value::Number((r as f64) * 10.0), formula: None });
        }
    }
    let spec = PivotSpec2 {
        source: (0, 0, 60, 3),
        rows: vec![
            AxisField { col: 0, group: GroupBy::None },
            AxisField { col: 1, group: GroupBy::None },
        ],
        cols: vec![AxisField { col: 2, group: GroupBy::None }],
        values: vec![ValueField {
            col: 3,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new("P1".into(), "Sheet1".into(), None, 0, (0, 6), spec);
    let comp = compute_table_with_styles(wb.sheet(0), &wb.styles, &model);
    let rect = write_table_styled(&mut wb.sheets[0], &mut wb.styles, model.anchor, &comp, &model);
    model.rect = rect;
    model.last_meta = comp.meta;
    wb.pivots.push(model);

    let mut calc = Calc::new(&wb);
    // Detail cell with text region + date serial + numeric year
    let v_detail = calc.eval_node(
        &parse(r#"GETPIVOTDATA("金额",$G$1,"区域","华东","日期",45293,"年份",2024)"#).unwrap(),
        0,
    );
    let v_grand = calc.eval_node(&parse(r#"GETPIVOTDATA("金额",$G$1)"#).unwrap(), 0);
    let v_miss = calc.eval_node(
        &parse(r#"GETPIVOTDATA("金额",$G$1,"区域","不存在","年份",2024)"#).unwrap(),
        0,
    );
    // Expected grand total = sum_{r=1..=60} r*10 = 18300
    assert_eq!(v_grand, FValue::Number(18300.0));
    assert_eq!(v_miss, FValue::Error(ErrKind::Ref));
    // Expected detail: r in 1..=60 with r%3==0 ("华东"), r%5==1 (45293), r%2==1 (2024)
    let want_detail: f64 = (1..=60u32)
        .filter(|&r| r % 3 == 0 && r % 5 == 1 && r % 2 == 1)
        .map(|r| (r as f64) * 10.0)
        .sum();
    assert_eq!(v_detail, FValue::Number(want_detail));
}

#[test]
fn post_sort_and_clear_formula_free_sheet_stays_cached_zero() {
    use crate::data_tools::CompactSort;

    let mut wb = Workbook::new_blank();
    let rows = 8_000u32;
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Number((rows - r) as f64), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(format!("R{}", r % 100).into()), formula: None });
        }
    }
    let plan = CompactSort::plan_with_min_area(
        wb.sheet(0),
        0,
        (0, 0, rows - 1, 1),
        0,
        true,
        false,
        100,
    )
    .unwrap()
    .unwrap();
    plan.apply_to_sheet(wb.sheet_mut(0));
    assert_eq!(wb.sheet(0).formula_count(), 0);
    assert_eq!(wb.sheet(0).value(0, 0), Value::Number(1.0));

    // Partial clear followed by 1,000 non-formula writes must keep formula_count == 0.
    {
        let sh = wb.sheet_mut(0);
        let mut cleared = std::mem::take(&mut sh.cleared);
        sh.cells.clear_rect(0, 1, 2_000, 1, &mut cleared);
        sh.cleared = cleared;
    }
    for r in 0..1_000u32 {
        wb.sheet_mut(0).set(r, 2, Cell { value: Value::Number(r as f64), formula: None });
    }
    assert_eq!(wb.sheet(0).formula_count(), 0);
    assert_eq!(wb.sheet(0).value(999, 2), Value::Number(999.0));
}

#[test]
fn parallel_plan_single_lookup_mixed_vlookup_sumifs_and_chains_match_serial() {
    let mut wb = Workbook::new_blank();
    let mut report = crate::Sheet::new("Report");
    {
        let src = wb.sheet_mut(0);
        for r in 0..400u32 {
            src.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            src.set(r, 1, Cell { value: Value::Text(format!("G{}", r % 16).into()), formula: None });
            src.set(r, 2, Cell { value: Value::Number((r % 13 + 1) as f64), formula: None });
        }
    }
    for r in 0..1_200u32 {
        let f = match r % 3 {
            0 => format!(
                "=IF(Sheet1!A{}>0, VLOOKUP({},Sheet1!$A$1:$C$400,3,FALSE), 0)",
                (r % 400) + 1,
                r % 400
            ),
            1 => format!(
                "=SUMIFS(Sheet1!$C$1:$C$400,Sheet1!$B$1:$B$400,\"G{}\")",
                r % 16
            ),
            _ => {
                if r < 3 {
                    format!("=Sheet1!C{}*2+1", (r % 400) + 1)
                } else {
                    format!("=IF(A{}>0,A{}+Sheet1!C{},0)", r - 2, r - 2, (r % 400) + 1)
                }
            }
        };
        report.set(r, 0, Cell { value: Value::Empty, formula: Some(f.into()) });
    }
    wb.sheets.push(report);

    let mut serial_wb = wb.clone();
    super::recalc_all_force(&mut wb);
    let deps = deps::Deps::build_after_recalc(&wb);
    assert!(!deps.requires_full_recalc());

    let ctx = functions::EvalCtx::from_workbook(&serial_wb);
    let mut calc = Calc::new_worker(&serial_wb, ctx, None, None);
    for r in [0u32, 1, 2, 3, 5, 17, 399, 400, 401, 402, 799, 1197, 1198, 1199] {
        let expected = match calc.cell_value(1, r, 0) {
            FValue::Empty => Value::Number(0.0),
            other => from_fvalue(&other),
        };
        assert_eq!(wb.sheet(1).value(r, 0), expected, "mismatch at Report!A{}", r + 1);
    }
    drop(calc);
    // Verify incremental dirty recalc on edited source row matches full recalc.
    wb.sheet_mut(0).set(10, 2, Cell { value: Value::Number(777.0), formula: None });
    serial_wb.sheet_mut(0).set(10, 2, Cell { value: Value::Number(777.0), formula: None });
    let dirty_n = super::recalc_dirty(&mut wb, &deps, &[(0, 10, 2)]);
    assert!(dirty_n > 0);
    super::recalc_all_force(&mut serial_wb);
    for r in 0..1_200u32 {
        assert_eq!(
            wb.sheet(1).value(r, 0),
            serial_wb.sheet(1).value(r, 0),
            "dirty recalc mismatch at Report!A{}",
            r + 1
        );
    }
}

#[test]
fn xlookup_binary_search_dense_and_filtered_matches_linear_across_modes() {
    let mut wb = Workbook::new_blank();
    let n = 400u32;
    {
        let sh = wb.sheet_mut(0);
        for r in 0..n {
            // Col A: ascending dense numbers (0, 10, 20, ...)
            sh.set(r, 0, Cell { value: Value::Number((r * 10) as f64), formula: None });
            // Col B: descending dense numbers
            sh.set(r, 1, Cell { value: Value::Number(((n - 1 - r) * 10) as f64), formula: None });
            // Col C: ascending numbers with embedded #DIV/0! error cells (filtered positions)
            let c_val = if r % 50 == 25 {
                Value::Error(ErrKind::Div0)
            } else {
                Value::Number((r * 10) as f64)
            };
            sh.set(r, 2, Cell { value: c_val, formula: None });
            // Col D: return payload
            sh.set(r, 3, Cell { value: Value::Number((r * 100 + 7) as f64), formula: None });
        }
    }
    let queries = [
        ("=XLOOKUP(1500, A1:A400, D1:D400, -1, 0, 2)", Value::Number(15007.0)),
        ("=XLOOKUP(1505, A1:A400, D1:D400, -1, 0, 2)", Value::Number(-1.0)),
        ("=XLOOKUP(1505, A1:A400, D1:D400, -1, -1, 2)", Value::Number(15007.0)),
        ("=XLOOKUP(1505, A1:A400, D1:D400, -1, 1, 2)", Value::Number(15107.0)),
        ("=XMATCH(1500, A1:A400, 0, 2)", Value::Number(151.0)),
        ("=XLOOKUP(1500, B1:B400, D1:D400, -1, 0, -2)", Value::Number(24907.0)),
        ("=XLOOKUP(1505, B1:B400, D1:D400, -1, -1, -2)", Value::Number(24907.0)),
        ("=XLOOKUP(1505, B1:B400, D1:D400, -1, 1, -2)", Value::Number(24807.0)),
        ("=XMATCH(1500, B1:B400, 0, -2)", Value::Number(250.0)),
        // Filtered (error-containing) column C: row 25 is #DIV/0!, row 24=240, row 26=260
        ("=XLOOKUP(250, C1:C400, D1:D400, -1, 0, 2)", Value::Number(-1.0)),
        ("=XLOOKUP(250, C1:C400, D1:D400, -1, -1, 2)", Value::Number(2407.0)),
        ("=XLOOKUP(250, C1:C400, D1:D400, -1, 1, 2)", Value::Number(2607.0)),
        ("=XLOOKUP(260, C1:C400, D1:D400, -1, 0, 2)", Value::Number(2607.0)),
        // Full-column A:A with cropped empty tail
        ("=XLOOKUP(3990, A:A, D:D, -1, 0, 2)", Value::Number(39907.0)),
    ];
    for (idx, (f, _)) in queries.iter().enumerate() {
        wb.sheet_mut(0).set(idx as u32, 5, Cell { value: Value::Empty, formula: Some((*f).into()) });
    }
    super::recalc_all_force(&mut wb);
    for (idx, (f, expected)) in queries.iter().enumerate() {
        assert_eq!(wb.sheet(0).value(idx as u32, 5), *expected, "binary search mismatch for {f}");
    }
    let deps = deps::Deps::build_after_recalc(&wb);
    wb.sheet_mut(0).set(150, 3, Cell { value: Value::Number(888_888.0), formula: None });
    let evals = super::recalc_dirty(&mut wb, &deps, &[(0, 150, 3)]);
    assert!(evals > 0);
    assert_eq!(wb.sheet(0).value(0, 5), Value::Number(888_888.0));
    assert_eq!(wb.sheet(0).value(2, 5), Value::Number(888_888.0));
}

#[test]
fn expanding_range_exact_lookups_match_linear_for_xlookup_vlookup_and_match() {
    let mut wb = Workbook::new_blank();
    let rows = 360u32;
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            // Mix repeating keys, case variants, numeric 0, and occasional blank keys.
            let key_val = match r % 30 {
                0 => Value::Empty,
                1 => Value::Number(0.0),
                k if k % 2 == 0 => Value::Text(format!("K-{:02}", k).into()),
                k => Value::Text(format!("k-{:02}", k).into()),
            };
            sh.set(r, 0, Cell { value: key_val, formula: None });
            sh.set(r, 1, Cell { value: Value::Number((r + 1) as f64 * 10.0), formula: None });
            if r >= 1 {
                let row_num = r + 1;
                let prev = r;
                sh.set(
                    r,
                    2,
                    Cell {
                        value: Value::Empty,
                        formula: Some(format!("=XLOOKUP(A{row_num},$A$1:A{prev},$B$1:B{prev},\"NEW\",0,-1)").into()),
                    },
                );
                sh.set(
                    r,
                    3,
                    Cell {
                        value: Value::Empty,
                        formula: Some(format!("=XLOOKUP(A{row_num},$A$1:A{prev},$B$1:B{prev},\"NEW\",0,1)").into()),
                    },
                );
                sh.set(
                    r,
                    4,
                    Cell {
                        value: Value::Empty,
                        formula: Some(format!("=IFERROR(VLOOKUP(A{row_num},$A$1:B{prev},2,FALSE),\"NEW\")").into()),
                    },
                );
                sh.set(
                    r,
                    5,
                    Cell {
                        value: Value::Empty,
                        formula: Some(format!("=IFERROR(MATCH(A{row_num},$A$1:A{prev},0),0)").into()),
                    },
                );
            }
        }
    }
    super::recalc_all_force(&mut wb);
    let check_all = |wb: &Workbook| {
        let sh = wb.sheet(0);
        for r in 1..rows {
            let key = sh.value(r, 0);
            let mut first_modern = None;
            let mut last_modern = None;
            let mut first_legacy = None;
            for p in 0..r {
                let cand = sh.value(p, 0);
                let modern_eq = match (&key, &cand) {
                    (Value::Empty, Value::Empty) => true,
                    (Value::Number(a), Value::Number(b)) => a == b,
                    (Value::Text(a), Value::Text(b)) => a.eq_ignore_ascii_case(b),
                    _ => false,
                };
                if modern_eq {
                    if first_modern.is_none() {
                        first_modern = Some(p);
                    }
                    last_modern = Some(p);
                }
                let legacy_eq = match (&key, &cand) {
                    (Value::Empty, Value::Number(b)) => *b == 0.0,
                    (Value::Number(a), Value::Number(b)) => a == b,
                    (Value::Text(a), Value::Text(b)) => a.eq_ignore_ascii_case(b),
                    _ => false,
                };
                if legacy_eq && first_legacy.is_none() {
                    first_legacy = Some(p);
                }
            }
            let exp_rev = last_modern.map_or(Value::Text("NEW".into()), |p| sh.value(p, 1));
            let exp_fwd = first_modern.map_or(Value::Text("NEW".into()), |p| sh.value(p, 1));
            let exp_vl = first_legacy.map_or(Value::Text("NEW".into()), |p| sh.value(p, 1));
            let exp_m = first_legacy.map_or(Value::Number(0.0), |p| Value::Number((p + 1) as f64));
            assert_eq!(sh.value(r, 2), exp_rev, "XLOOKUP reverse expanding mismatch at row {r}");
            assert_eq!(sh.value(r, 3), exp_fwd, "XLOOKUP forward expanding mismatch at row {r}");
            assert_eq!(sh.value(r, 4), exp_vl, "VLOOKUP expanding mismatch at row {r}");
            assert_eq!(sh.value(r, 5), exp_m, "MATCH expanding mismatch at row {r}");
        }
    };
    check_all(&wb);

    // Edit key & value at row 10 and verify incremental dirty recalc matches linear ground truth.
    let deps = deps::Deps::build_after_recalc(&wb);
    wb.sheet_mut(0).set(10, 0, Cell { value: Value::Text("K-04".into()), formula: None });
    wb.sheet_mut(0).set(10, 1, Cell { value: Value::Number(999_999.0), formula: None });
    super::recalc_dirty(&mut wb, &deps, &[(0, 10, 0), (0, 10, 1)]);
    check_all(&wb);
}

#[test]
fn bool_mul_wrapped_column_and_computed_return_lookups_match_generic() {
    let mut wb = Workbook::new_blank();
    let mut src = crate::Sheet::new("Src");
    let rows = 120u32;
    for r in 0..rows {
        let dept = if r % 3 == 0 { "FIN" } else if r % 3 == 1 { "OPS" } else { "ENG" };
        // Col A: dept (with a duplicate pair and one error cell at row 55)
        if r == 55 {
            src.set(r, 0, Cell { value: Value::Error(ErrKind::Div0), formula: None });
        } else {
            src.set(r, 0, Cell { value: Value::Text(dept.into()), formula: None });
        }
        // Col B: code (padded spaces + mixed case for TRIM/UPPER/LEFT/MID/CLEAN tests)
        let code = if r == 40 {
            format!("  Sku-0040\u{0007}  ")
        } else {
            format!("  SKU-{:04}  ", r % 60)
        };
        src.set(r, 1, Cell { value: Value::Text(code.into()), formula: None });
        // Col C: numeric metric (row 12 has 0.1 + 0.2 float ULP test)
        let metric = if r == 12 { 0.1_f64 + 0.2_f64 } else { (r as f64) * 5.0 };
        src.set(r, 2, Cell { value: Value::Number(metric), formula: None });
        // Col D: return payload
        src.set(r, 3, Cell { value: Value::Number((r as f64) * 100.0 + 1.0), formula: None });
        // Col E: numeric text for VALUE() test
        src.set(r, 4, Cell { value: Value::Text(format!("{}", 1000 + r).into()), formula: None });
        // Col F: clean code for exact bool_mul (r % 60 so row 10 and row 70 share pair ("OPS", "C-10"))
        src.set(r, 5, Cell { value: Value::Text(format!("C-{:02}", r % 60).into()), formula: None });
    }
    wb.sheets.push(src);

    // Report sheet formulas covering every new fast path and edge case
    let cases: &[(&str, Value)] = &[
        // 1. Boolean multiplication XLOOKUP forward & reverse
        ("=XLOOKUP(1,(Src!A:A=\"OPS\")*(Src!F:F=\"C-10\"),Src!D:D,\"MISS\",0,1)", Value::Number(1001.0)),
        ("=XLOOKUP(1,(Src!A:A=\"OPS\")*(Src!F:F=\"C-10\"),Src!D:D,\"MISS\",0,-1)", Value::Number(7001.0)),
        // 2. Mixed Eq + inequality predicate
        ("=XLOOKUP(1,(Src!A:A=\"OPS\")*(Src!F:F=\"C-10\")*(Src!C:C>100),Src!D:D,\"MISS\",0,1)", Value::Number(7001.0)),
        // 3. Single comparison: TRUE matches, Number(1) must NOT match Bool (returns MISS), -- coerces to 1
        ("=XLOOKUP(TRUE,Src!F:F=\"C-10\",Src!D:D,\"MISS\",0,1)", Value::Number(1001.0)),
        ("=XLOOKUP(1,Src!F:F=\"C-10\",Src!D:D,\"MISS\",0,1)", Value::Text("MISS".into())),
        ("=XLOOKUP(1,--(Src!F:F=\"C-10\"),Src!D:D,\"MISS\",0,1)", Value::Number(1001.0)),
        // 4. Float ULP tolerance in bool-mul equality (`0.1+0.2 = 0.3` at row 12)
        ("=XLOOKUP(1,(Src!A:A=\"FIN\")*(Src!C:C=0.3),Src!D:D,\"MISS\",0,1)", Value::Number(1201.0)),
        // 5. Error row in Src!A56 (#DIV/0!) is safely skipped (finds row 115 = 11501, or MISS if only row)
        ("=XLOOKUP(1,(Src!A:A=\"OPS\")*(Src!F:F=\"C-55\"),Src!D:D,\"MISS\",0,1)", Value::Number(11501.0)),
        ("=XLOOKUP(1,(Src!A:A=\"OPS\")*(Src!C:C=275),Src!D:D,\"MISS\",0,1)", Value::Text("MISS".into())),
        // 5b. Blank-tail matching predicates (`A=""` and `C=0` both match Empty rows 120..124)
        ("=XMATCH(1,(Src!A1:A125=\"\")*(Src!C1:C125=0),0,1)", Value::Number(121.0)),
        ("=XMATCH(1,(Src!A1:A125=\"\")*(Src!C1:C125=0),0,-1)", Value::Number(125.0)),
        // 6. XMATCH & INDEX+MATCH with bool-mul
        ("=XMATCH(1,(Src!A:A=\"OPS\")*(Src!F:F=\"C-10\"),0,1)", Value::Number(11.0)),
        ("=XMATCH(1,(Src!A:A=\"OPS\")*(Src!F:F=\"C-10\"),0,-1)", Value::Number(71.0)),
        ("=INDEX(Src!D:D,MATCH(1,(Src!A:A=\"OPS\")*(Src!F:F=\"C-10\"),0))", Value::Number(1001.0)),
        // 7. LOOKUP(1, 0/(...), C:C) and LOOKUP(2, 1/(...), C:C) return LAST matching row
        ("=LOOKUP(1,0/((Src!A:A=\"OPS\")*(Src!F:F=\"C-10\")),Src!D:D)", Value::Number(7001.0)),
        ("=LOOKUP(2,1/((Src!A:A=\"OPS\")*(Src!F:F=\"C-10\")),Src!D:D)", Value::Number(7001.0)),
        ("=LOOKUP(1,0/(Src!F:F=\"C-10\"),Src!D:D)", Value::Number(7001.0)),
        // 8. Wrapped lookup columns: TRIM, CLEAN, UPPER, LOWER, VALUE, TEXT, LEFT, RIGHT, MID, + concat
        ("=XLOOKUP(\"SKU-0010\",TRIM(Src!B:B),Src!D:D,\"MISS\",0,1)", Value::Number(1001.0)),
        ("=XLOOKUP(\"SKU-0010\",TRIM(Src!B:B),Src!D:D,\"MISS\",0,-1)", Value::Number(7001.0)),
        ("=XLOOKUP(\"  Sku-0040  \",CLEAN(Src!B:B),Src!D:D,\"MISS\",0,1)", Value::Number(4001.0)),
        ("=XLOOKUP(\"  SKU-0015  \",UPPER(Src!B:B),Src!D:D,\"MISS\",0,1)", Value::Number(1501.0)),
        ("=XLOOKUP(\"  sku-0015  \",LOWER(Src!B:B),Src!D:D,\"MISS\",0,1)", Value::Number(1501.0)),
        ("=XLOOKUP(1042,VALUE(Src!E:E),Src!D:D,\"MISS\",0,1)", Value::Number(4201.0)),
        ("=XLOOKUP(\"0050\",TEXT(Src!C:C,\"0000\"),Src!D:D,\"MISS\",0,1)", Value::Number(1001.0)),
        ("=XLOOKUP(\"  SKU-0020\",LEFT(Src!B:B,10),Src!D:D,\"MISS\",0,1)", Value::Number(2001.0)),
        ("=XLOOKUP(\"0021  \",RIGHT(Src!B:B,6),Src!D:D,\"MISS\",0,1)", Value::Number(2101.0)),
        ("=XLOOKUP(\"SKU-0022\",MID(Src!B:B,3,8),Src!D:D,\"MISS\",0,1)", Value::Number(2201.0)),
        ("=XLOOKUP(\"OPS-SKU-0010\",Src!A:A&\"-\"&TRIM(Src!B:B),Src!D:D,\"MISS\",0,1)", Value::Number(1001.0)),
        ("=MATCH(\"SKU-0010\",TRIM(Src!B:B),0)", Value::Number(11.0)),
        // 9. Computed elementwise binary return_array (O(1) cell eval on match + miss)
        ("=XLOOKUP(\"C-10\",Src!F:F,Src!C:C+Src!D:D,\"MISS\")", Value::Number(50.0 + 1001.0)),
        ("=XLOOKUP(\"C-10\",Src!F:F,Src!D:D*2,\"MISS\")", Value::Number(2002.0)),
        ("=XLOOKUP(\"NOPE\",Src!F:F,Src!C:C+Src!D:D,\"MISS\")", Value::Text("MISS".into())),
        ("=XLOOKUP(\"C-10\",Src!F:F,Src!A:A&\":\"&Src!F:F,\"MISS\")", Value::Text("OPS:C-10".into())),
    ];
    for (idx, (f, _)) in cases.iter().enumerate() {
        wb.sheet_mut(0).set(idx as u32, 0, Cell { value: Value::Empty, formula: Some((*f).into()) });
    }
    super::recalc_all_force(&mut wb);
    for (idx, (f, expected)) in cases.iter().enumerate() {
        assert_eq!(wb.sheet(0).value(idx as u32, 0), *expected, "mismatch for {f}");
    }

    // Mutate source row 10 (`Src!D11`, `Src!B11`) and verify incremental dirty recalc updates caches.
    let deps = deps::Deps::build_after_recalc(&wb);
    wb.sheet_mut(1).set(10, 3, Cell { value: Value::Number(55_555.0), formula: None });
    wb.sheet_mut(1).set(10, 1, Cell { value: Value::Text("   SKU-9999   ".into()), formula: None });
    super::recalc_dirty(&mut wb, &deps, &[(1, 10, 3), (1, 10, 1)]);
    assert_eq!(wb.sheet(0).value(0, 0), Value::Number(55_555.0));
    assert_eq!(wb.sheet(0).value(17, 0), Value::Number(7001.0), "TRIM cache must invalidate after editing Src!B11");
    assert_eq!(wb.sheet(0).value(29, 0), Value::Number(50.0 + 55_555.0), "computed binary return_array must refresh");
}

#[test]
fn batch_multicol_spill_in_place_updates_and_unique_key_wildcards_match_exact() {
    // Part A: Batch multi-column spilling XLOOKUP (in-place same-shape fast path + obstruction/recovery)
    let mut wb = Workbook::new_blank();
    let mut src = crate::Sheet::new("Src");
    let n = 300u32;
    for r in 0..n {
        src.set(r, 0, Cell { value: Value::Text(format!("ITEM-{r:05}-TAIL").into()), formula: None });
        for c in 1..=5u32 {
            src.set(r, c, Cell { value: Value::Number((r * 10 + c) as f64), formula: None });
        }
    }
    wb.sheets.push(src);

    for r in 0..n {
        wb.sheet_mut(0).set(r, 0, Cell { value: Value::Text(format!("ITEM-{r:05}-TAIL").into()), formula: None });
        wb.sheet_mut(0).set(
            r,
            1,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=XLOOKUP(A{},Src!$A$1:$A${n},Src!$B$1:$F${n})", r + 1).into()),
            },
        );
        // Downstream reader consuming spilled tail cells B..F
        wb.sheet_mut(0).set(
            r,
            6,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=SUM(B{}:F{})", r + 1, r + 1).into()),
            },
        );
    }
    super::recalc_all_force(&mut wb);
    let expected_sum_10 = (1..=5).map(|c| (10 * 10 + c) as f64).sum::<f64>();
    assert_eq!(wb.sheet(0).value(10, 6), Value::Number(expected_sum_10));
    assert_eq!(wb.sheet(0).spill_shapes.len(), n as usize);
    assert_eq!(wb.sheet(0).spilled.len(), (n * 4) as usize);

    // 1. Same-shape in-place dirty update: edit 1 source cell, verify tail & downstream SUM update.
    let deps = deps::Deps::build_after_recalc(&wb);
    wb.sheet_mut(1).set(10, 4, Cell { value: Value::Number(9_000.0), formula: None });
    super::recalc_dirty(&mut wb, &deps, &[(1, 10, 4)]);
    assert_eq!(wb.sheet(0).value(10, 4), Value::Number(9_000.0));
    assert_eq!(
        wb.sheet(0).value(10, 6),
        Value::Number(expected_sum_10 - 104.0 + 9_000.0),
        "downstream SUM over spilled tail cells must refresh on in-place spill update"
    );

    // 2. Obstruction with literal causes #SPILL!, clearing restores full 1x5 spill.
    wb.sheet_mut(0).set(20, 3, Cell { value: Value::Text("BLOCK".into()), formula: None });
    wb.sheet_mut(0).spilled.remove(&crate::CellRef::new(20, 3));
    let deps2 = deps::Deps::build_after_recalc(&wb);
    super::recalc_dirty(&mut wb, &deps2, &[(0, 20, 3)]);
    assert_eq!(wb.sheet(0).value(20, 1), Value::Error(ErrKind::Spill));
    wb.sheet_mut(0).set(20, 3, Cell::default());
    super::recalc_dirty(&mut wb, &deps2, &[(0, 20, 3)]);
    assert_eq!(wb.sheet(0).value(20, 1), Value::Number(201.0));
    assert_eq!(wb.sheet(0).value(20, 5), Value::Number(205.0));

    // Part B: High-cardinality unique-key wildcards (prefix, prefix+wild, suffix, contains, escaped, reverse, edit invalidation)
    let mut wb_w = Workbook::new_blank();
    {
        let sh = wb_w.sheet_mut(0);
        for r in 0..320u32 {
            let s = match r {
                100 => "PRE*LITERAL-100".to_owned(),
                200 => "ΟΣ-GREEK-200".to_owned(),
                _ => format!("ACC-{r:04}-END"),
            };
            sh.set(r, 0, Cell { value: Value::Text(s.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number((r + 1) as f64), formula: None });
        }
        let w_cases = [
            ("=VLOOKUP(\"ACC-0123*\",$A$1:$B$320,2,FALSE)", Value::Number(124.0)),
            ("=XLOOKUP(\"ACC-012*\",$A$1:$A$320,$B$1:$B$320,-1,2,1)", Value::Number(121.0)),
            ("=XLOOKUP(\"ACC-012*\",$A$1:$A$320,$B$1:$B$320,-1,2,-1)", Value::Number(130.0)),
            ("=XLOOKUP(\"*-0299-END\",$A$1:$A$320,$B$1:$B$320,-1,2,1)", Value::Number(300.0)),
            ("=XLOOKUP(\"*0250*\",$A$1:$A$320,$B$1:$B$320,-1,2,1)", Value::Number(251.0)),
            ("=XLOOKUP(\"ACC-012?-END\",$A$1:$A$320,$B$1:$B$320,-1,2,-1)", Value::Number(130.0)),
            ("=XLOOKUP(\"PRE~*LITERAL-100\",$A$1:$A$320,$B$1:$B$320,-1,2,1)", Value::Number(101.0)),
            ("=XLOOKUP(\"*ς-greek*\",$A$1:$A$320,$B$1:$B$320,-1,2,1)", Value::Number(201.0)),
        ];
        for (i, (f, _)) in w_cases.iter().enumerate() {
            sh.set(i as u32, 3, Cell { value: Value::Empty, formula: Some((*f).into()) });
        }
    }
    super::recalc_all_force(&mut wb_w);
    let expected_w = [124.0, 121.0, 130.0, 300.0, 251.0, 130.0, 101.0, 201.0];
    for (i, exp) in expected_w.iter().enumerate() {
        assert_eq!(wb_w.sheet(0).value(i as u32, 3), Value::Number(*exp), "wildcard case {i} failed");
    }
    // Edit row 120 so "ACC-0120-END" becomes "ZZZ-0120-END" -> sorted_texts overlay must update!
    let deps_w = deps::Deps::build_after_recalc(&wb_w);
    wb_w.sheet_mut(0).set(120, 0, Cell { value: Value::Text("ZZZ-0120-END".into()), formula: None });
    super::recalc_dirty(&mut wb_w, &deps_w, &[(0, 120, 0)]);
    assert_eq!(
        wb_w.sheet(0).value(1, 3),
        Value::Number(122.0),
        "prefix wildcard must reflect edited row after sorted_texts invalidation"
    );
}

#[test]
fn subtotal_aggregate_same_sheet_formula_slabs_skip_only_real_nested_summaries() {
    let mut wb = Workbook::new_blank();
    let rows = 1_200u32;
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            let v = (r + 1) as f64;
            sh.set(r, 0, Cell { value: Value::Number(v), formula: None });
            // Col B (1): 1,200 ordinary formulas (`=A{r}*2`) — Mixed slabs with ZERO nested summaries
            sh.set(
                r,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=A{}*2", r + 1).into()),
                },
            );
            // Col C (2): ordinary formulas PLUS genuinely nested SUBTOTAL/AGGREGATE (direct, IF, LET, LAMBDA, spilled)
            // plus a string-literal false positive `"SUBTOTAL"` at row 500.
            let c_formula = match r {
                100 => "=SUBTOTAL(9,C1:C10)".to_string(),
                200 => "=IF(A201>0,SUBTOTAL(9,C1:C10),0)".to_string(),
                300 => "=LET(x,AGGREGATE(9,4,C1:C10),x*2)".to_string(),
                400 => "=LAMBDA(rng,SUBTOTAL(9,rng))(C1:C10)".to_string(),
                500 => "=\"SUBTOTAL\"".to_string(),
                600 => "=VSTACK(SUBTOTAL(9,A1:A10),SUBTOTAL(1,A1:A10))".to_string(), // spills into C601:C602 (rows 600..=601)
                601 => String::new(),                          // empty so row 600 spills cleanly here
                _ => format!("=A{}+10", r + 1),
            };
            if !c_formula.is_empty() {
                sh.set(
                    r,
                    2,
                    Cell {
                        value: Value::Empty,
                        formula: Some(c_formula.into()),
                    },
                );
            }
            // Col D (3): ordinary formulas (`=B{r}+1`) for multi-column tests
            sh.set(
                r,
                3,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=B{}+1", r + 1).into()),
                },
            );
        }
        // Same-sheet summary formulas in Col F (5)
        sh.set(0, 5, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(9,B1:B1200)".into()) });
        sh.set(1, 5, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(9,C1:C1200)".into()) });
        sh.set(2, 5, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(3,C1:C1200)".into()) });
        sh.set(3, 5, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(9,B1:D1200)".into()) });
        sh.set(4, 5, Cell { value: Value::Empty, formula: Some("=AGGREGATE(9,0,C1:C1200)".into()) });
        sh.set(5, 5, Cell { value: Value::Empty, formula: Some("=AGGREGATE(9,4,C1:C1200)".into()) });
        sh.set(6, 5, Cell { value: Value::Empty, formula: Some("=AGGREGATE(14,0,B1:B1200,1)".into()) });
        sh.set(7, 5, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(1,B1:B1200)".into()) });
    }
    super::recalc_all_force(&mut wb);

    let sum_b: f64 = (1..=rows).map(|r| (r as f64) * 2.0).sum();
    let sum_d: f64 = (1..=rows).map(|r| (r as f64) * 2.0 + 1.0).sum();
    let excluded_c = |r: u32| matches!(r, 100 | 200 | 300 | 400 | 600 | 601);
    let sum_c_no_nested: f64 = (0..rows)
        .filter(|&r| !excluded_c(r) && r != 500)
        .map(|r| (r + 1) as f64 + 10.0)
        .sum();
    let counta_c_no_nested = (0..rows).filter(|&r| !excluded_c(r)).count() as f64;
    // Value of C1:C10 = sum((1..=10)+10) = 55 + 100 = 155; A1:A10 sum=55, avg=5.5
    let nested_c_total = 155.0 + 155.0 + 310.0 + 155.0 + 55.0 + 5.5;

    let sh = wb.sheet(0);
    // Verify spilled SUBTOTAL occupied rows 600 and 601
    assert_eq!(sh.value(600, 2), Value::Number(55.0));
    assert_eq!(sh.value(601, 2), Value::Number(5.5));
    // Verify exact parity for all same-sheet SUBTOTAL/AGGREGATE formulas
    assert_eq!(sh.value(0, 5), Value::Number(sum_b));
    assert_eq!(sh.value(1, 5), Value::Number(sum_c_no_nested));
    assert_eq!(sh.value(2, 5), Value::Number(counta_c_no_nested));
    assert_eq!(sh.value(3, 5), Value::Number(sum_b + sum_c_no_nested + sum_d));
    assert_eq!(sh.value(4, 5), Value::Number(sum_c_no_nested));
    assert_eq!(sh.value(5, 5), Value::Number(sum_c_no_nested + nested_c_total));
    assert_eq!(sh.value(6, 5), Value::Number(2400.0));
    assert_eq!(sh.value(7, 5), Value::Number(sum_b / rows as f64));

    // Verify fast-path summary index & slab hint behavior directly:
    let mut calc = Calc::new(&wb);
    assert!(
        !calc.has_summary_formula_in_rect(0, 0, 1, rows - 1, 1),
        "ordinary formula column B must report ZERO nested summary formulas"
    );
    assert!(
        calc.has_summary_formula_in_rect(0, 0, 2, rows - 1, 2),
        "column C with nested SUBTOTAL/AGGREGATE must be accurately flagged"
    );
    let c_rows = calc.summary_rows_in_col(0, 2);
    assert_eq!(c_rows.as_slice(), &[100, 200, 300, 400, 600, 601]);
    // Every MixedSlab in column B must have `has_summary_formula_hint == false`
    for p in wb.sheet(0).cf_pages((0, 1, rows - 1, 1)) {
        let agg = p.cells.agg_summary().expect("clean formula slab must have agg_summary");
        assert!(
            !agg.has_summary_formula_hint,
            "ordinary formula slab on page {} must not set summary hint",
            p.page
        );
    }

    drop(calc);

    // Incremental dirty recalc after editing 1 cell in Col A must hit clean-slab summaries & stay exact
    let deps = deps::Deps::build_after_recalc(&wb);
    wb.sheet_mut(0).set(700, 0, Cell { value: Value::Number(10_000.0), formula: None });
    super::recalc_dirty(&mut wb, &deps, &[(0, 700, 0)]);
    let delta_a = 10_000.0 - 701.0;
    assert_eq!(wb.sheet(0).value(0, 5), Value::Number(sum_b + delta_a * 2.0));
    assert_eq!(wb.sheet(0).value(1, 5), Value::Number(sum_c_no_nested + delta_a));
    assert_eq!(
        wb.sheet(0).value(3, 5),
        Value::Number(sum_b + sum_c_no_nested + sum_d + delta_a * 5.0)
    );
    assert_eq!(wb.sheet(0).value(6, 5), Value::Number(20_000.0));
}

#[test]
fn sumproduct_chunked_scalar_lifted_funcs_2d_ranges_and_date_systems_match_fallback() {
    let mut wb = Workbook::new_blank();
    let rows = 1_200u32;
    {
        let sh = wb.sheet_mut(0);
        // Header row 0 for 2D broadcast-row tests (`E1:H1`)
        sh.set(0, 4, Cell { value: Value::Text("Q1".into()), formula: None });
        sh.set(0, 5, Cell { value: Value::Text("Q2".into()), formula: None });
        sh.set(0, 6, Cell { value: Value::Text("Q1".into()), formula: None });
        sh.set(0, 7, Cell { value: Value::Text("Q4".into()), formula: None });

        for i in 0..rows {
            let r = i + 1;
            // Col A (0): Excel date serials (45292 = 2024-01-01 .. across 2024-2025, plus occasional blanks)
            if i % 37 != 0 {
                sh.set(r, 0, Cell { value: Value::Number(45292.0 + (i % 730) as f64), formula: None });
            }
            // Col B (1): amounts
            sh.set(r, 1, Cell { value: Value::Number(((i % 25) as f64 + 1.0) * 1.5), formula: None });
            // Col C (2): codes for LEFT/RIGHT/MID/SEARCH/FIND/TRIM/UPPER/LEN
            let code = match i % 4 {
                0 => format!("  ORD-{i:04}  "),
                1 => format!("VIP-{:02}", i % 10),
                2 => format!("vip-{:02}", i % 10),
                _ => format!("REG-{:02}", i % 10),
            };
            sh.set(r, 2, Cell { value: Value::Text(code.into()), formula: None });
            // Col D (3): signed decimals with zeros (for ABS/INT/ROUND/IFERROR(1/D, 0))
            let dval = if i % 15 == 0 {
                0.0
            } else {
                ((i % 20) as f64 - 9.5) * 1.37
            };
            sh.set(r, 3, Cell { value: Value::Number(dval), formula: None });
            // 2D blocks E..H (cols 4..=7) and I..L (cols 8..=11)
            for c in 0..4u32 {
                sh.set(
                    r,
                    4 + c,
                    Cell {
                        value: Value::Number(((i + c * 7) % 100) as f64),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    8 + c,
                    Cell {
                        value: Value::Number(((i % 13 + c + 1) as f64) * 0.5),
                        formula: None,
                    },
                );
            }
        }
    }

    let formulas = [
        "SUMPRODUCT((MONTH(A2:A1201)=1)*B2:B1201)",
        "SUMPRODUCT((YEAR(A2:A1201)=2025)*(MONTH(A2:A1201)=12)*B2:B1201)",
        "SUMPRODUCT((DAY(A2:A1201)=15)*B2:B1201)",
        "SUMPRODUCT((WEEKDAY(A2:A1201,2)<=5)*B2:B1201)",
        "SUMPRODUCT((LEFT(TRIM(C2:C1201),3)=\"ORD\")*B2:B1201)",
        "SUMPRODUCT((RIGHT(C2:C1201,2)=\"05\")*B2:B1201)",
        "SUMPRODUCT((MID(C2:C1201,1,3)=\"VIP\")*B2:B1201)",
        "SUMPRODUCT(ISNUMBER(SEARCH(\"vip\",C2:C1201))*B2:B1201)",
        "SUMPRODUCT(ISNUMBER(FIND(\"VIP\",C2:C1201))*B2:B1201)",
        "SUMPRODUCT((LEN(UPPER(TRIM(C2:C1201)))>=8)*B2:B1201)",
        "SUMPRODUCT(ABS(D2:D1201),INT(B2:B1201))",
        "SUMPRODUCT(ROUND(D2:D1201,1),B2:B1201)",
        "SUMPRODUCT(IFERROR(1/D2:D1201,0),B2:B1201)",
        "SUMPRODUCT(NOT(ISBLANK(A2:A1201))*ISNUMBER(B2:B1201)*B2:B1201)",
        // Comma-arg Bool ignored vs `--` coercion
        "SUMPRODUCT(MONTH(A2:A1201)=1,B2:B1201)",
        "SUMPRODUCT(--(MONTH(A2:A1201)=1),B2:B1201)",
        // Blank tail where `MONTH(Empty) = 1`
        "SUMPRODUCT((MONTH(A2:A2000)=1)*1)",
        // 2D streaming ranges, expressions, and col/row broadcasts
        "SUMPRODUCT(E2:H1201,I2:L1201)",
        "SUMPRODUCT((E2:H1201>50)*I2:L1201)",
        "SUMPRODUCT((LEFT(C2:C1201,3)=\"VIP\")*E2:H1201)",
        "SUMPRODUCT((E1:H1=\"Q1\")*E2:H1201)",
        "SUMPRODUCT((MONTH(A2:A1201)=1)*E2:H1201)",
    ];

    for sys in [crate::model::DateSystem::D1900, crate::model::DateSystem::D1904] {
        wb.date_system = sys;
        let mut calc = Calc::new(&wb);
        for src in formulas {
            let node = parse(src).unwrap();
            let Node::Func(_, args) = &node else { unreachable!() };
            let fast = calc
                .try_chunked_sumproduct(args, 0)
                .unwrap_or_else(|| panic!("expected chunked SUMPRODUCT fast path for {src} ({sys:?})"));
            let slow = calc.call_generic("SUMPRODUCT", args, 0);
            match (&fast, &slow) {
                (FValue::Number(a), FValue::Number(b)) => assert!(
                    (a - b).abs() <= 1e-7 * b.abs().max(1.0),
                    "mismatch for {src} ({sys:?}): fast={a}, slow={b}"
                ),
                _ => assert_eq!(fast, slow, "mismatch for {src} ({sys:?})"),
            }
        }
    }

    // 2D row-major error ordering: earlier row in later column beats later row in earlier column!
    wb.date_system = crate::model::DateSystem::D1900;
    wb.sheet_mut(0).set(500, 6, Cell { value: Value::Error(ErrKind::Na), formula: None });
    wb.sheet_mut(0).set(600, 4, Cell { value: Value::Error(ErrKind::Div0), formula: None });
    {
        let mut calc = Calc::new(&wb);
        let node = parse("SUMPRODUCT(E2:H1201,I2:L1201)").unwrap();
        let Node::Func(_, args) = &node else { unreachable!() };
        assert_eq!(calc.try_chunked_sumproduct(args, 0), Some(FValue::Error(ErrKind::Na)));
        assert_eq!(calc.call_generic("SUMPRODUCT", args, 0), FValue::Error(ErrKind::Na));
        // Shape mismatch still returns #VALUE!
        assert_eq!(
            calc.eval_node(&parse("SUMPRODUCT(E2:H1201,I2:K1201)").unwrap(), 0),
            FValue::Error(ErrKind::Value)
        );
    }
}

#[test]
fn xlookup_multi_condition_shared_composite_cache_parity_and_edge_cases() {
    let mut wb = Workbook::new_blank();
    let mut src = crate::Sheet::new("Src");
    let rows = 2_400u32;
    let regions = ["North", "South", "East", "West", "Central", "APAC", "EMEA", "LATAM"];
    for r in 0..rows {
        // Low-cardinality cols A (8 values) & B (12 values) -> ~200-300 rows/value -> triggers shared CompositeLookupMap!
        let reg = regions[(r as usize) % regions.len()];
        let month = ((r / 8) % 12 + 1) as f64;
        let tier = format!("T{}", (r / 96) % 5);
        let metric = (r as f64) * 2.0;
        let payload = (r as f64) * 10.0 + 3.0;

        if r == 20 {
            // Error in col A BEFORE a valid later match for ("Central", 3, "T0")
            src.set(r, 0, Cell { value: Value::Error(ErrKind::Div0), formula: None });
            src.set(r, 1, Cell { value: Value::Number(3.0), formula: None });
            src.set(r, 2, Cell { value: Value::Text("T0".into()), formula: None });
        } else if r == 21 {
            // Error in col B
            src.set(r, 0, Cell { value: Value::Text("North".into()), formula: None });
            src.set(r, 1, Cell { value: Value::Error(ErrKind::Na), formula: None });
            src.set(r, 2, Cell { value: Value::Text("T0".into()), formula: None });
        } else if r == 30 {
            // Blank / Empty cell in col A paired with month 99
            src.set(r, 1, Cell { value: Value::Number(99.0), formula: None });
            src.set(r, 2, Cell { value: Value::Text("T0".into()), formula: None });
        } else if r == 31 {
            // Numeric 0 in col A paired with month 99
            src.set(r, 0, Cell { value: Value::Number(0.0), formula: None });
            src.set(r, 1, Cell { value: Value::Number(99.0), formula: None });
            src.set(r, 2, Cell { value: Value::Text("T0".into()), formula: None });
        } else if r == 32 {
            // Empty string "" in col A paired with month 99
            src.set(r, 0, Cell { value: Value::Text("".into()), formula: None });
            src.set(r, 1, Cell { value: Value::Number(99.0), formula: None });
            src.set(r, 2, Cell { value: Value::Text("T0".into()), formula: None });
        } else if r == 33 {
            // Float ULP tolerance test: 0.1 + 0.2 vs 0.3
            src.set(r, 0, Cell { value: Value::Text("ULP".into()), formula: None });
            src.set(r, 1, Cell { value: Value::Number(0.1_f64 + 0.2_f64), formula: None });
            src.set(r, 2, Cell { value: Value::Text("T0".into()), formula: None });
        } else if r == 34 {
            // Large-integer non-monotonic ±4 ULP parity (`2^52 - 2` vs `2^52 - 0.5`:
            // step +2 hits integer `2^52 - 1` which is NOT equal, step +3 hits `2^52 - 0.5` which IS equal)
            src.set(r, 0, Cell { value: Value::Text("ULP52".into()), formula: None });
            src.set(r, 1, Cell { value: Value::Number(((1u64 << 52) as f64) - 0.5), formula: None });
            src.set(r, 2, Cell { value: Value::Text("T0".into()), formula: None });
        } else if r == 35 {
            // Symmetric downward ±4 ULP parity (`2^52 - 2` vs `2^52 - 3.5`:
            // step -2 hits integer `2^52 - 3` which is NOT equal, step -3 hits `2^52 - 3.5` which IS equal)
            src.set(r, 0, Cell { value: Value::Text("ULP52".into()), formula: None });
            src.set(r, 1, Cell { value: Value::Number(((1u64 << 52) as f64) - 3.5), formula: None });
            src.set(r, 2, Cell { value: Value::Text("T0".into()), formula: None });
        } else {
            src.set(r, 0, Cell { value: Value::Text(reg.into()), formula: None });
            src.set(r, 1, Cell { value: Value::Number(month), formula: None });
            src.set(r, 2, Cell { value: Value::Text(tier.into()), formula: None });
        }
        src.set(r, 3, Cell { value: Value::Number(payload), formula: None });
        src.set(r, 4, Cell { value: Value::Number(metric), formula: None });
    }
    wb.sheets.push(src);

    // Brute-force oracle matching exact Excel `(A=x)*(B=y)[*(C=z)][*(E>m)] == 1`
    let oracle = |wb: &Workbook,
                  k_a: &FValue,
                  k_b: &FValue,
                  k_c: Option<&FValue>,
                  min_e: Option<f64>,
                  reverse: bool|
     -> Option<f64> {
        let sh = &wb.sheets[1];
        for step in 0..rows {
            let r = if reverse { rows - 1 - step } else { step };
            let va = to_fvalue(&sh.value(r, 0));
            let vb = to_fvalue(&sh.value(r, 1));
            if !matches!(va.compare(k_a), Ok(std::cmp::Ordering::Equal)) {
                continue;
            }
            if !matches!(vb.compare(k_b), Ok(std::cmp::Ordering::Equal)) {
                continue;
            }
            if let Some(kc) = k_c {
                let vc = to_fvalue(&sh.value(r, 2));
                if !matches!(vc.compare(kc), Ok(std::cmp::Ordering::Equal)) {
                    continue;
                }
            }
            if let Some(me) = min_e {
                let ve = to_fvalue(&sh.value(r, 4));
                if !matches!(ve.compare(&FValue::Number(me)), Ok(std::cmp::Ordering::Greater)) {
                    continue;
                }
            }
            return match sh.value(r, 3) {
                Value::Number(n) => Some(n),
                _ => None,
            };
        }
        None
    };

    let mut calc = Calc::new(&wb);
    // 1. Sweep all 8x12 (region, month) pairs forward & reverse + case-insensitivity + operand flips
    for (ri, &reg) in regions.iter().enumerate() {
        for m in 1..=12u32 {
            let q_reg = if (ri + m as usize) % 2 == 0 {
                reg.to_ascii_lowercase()
            } else {
                reg.to_ascii_uppercase()
            };
            let fwd_f = format!(
                "XLOOKUP(1,(Src!$A$1:$A${rows}=\"{q_reg}\")*(Src!$B$1:$B${rows}={m}),Src!$D$1:$D${rows},\"MISS\",0,1)"
            );
            let rev_f = format!(
                "XLOOKUP(1,({m}=Src!$B$1:$B${rows})*(\"{q_reg}\"=Src!$A$1:$A${rows}),Src!$D$1:$D${rows},\"MISS\",0,-1)"
            );
            let exp_fwd = oracle(&wb, &FValue::text(q_reg.as_str()), &FValue::number(m as f64), None, None, false)
                .map_or_else(|| FValue::text("MISS"), FValue::number);
            let exp_rev = oracle(&wb, &FValue::text(q_reg.as_str()), &FValue::number(m as f64), None, None, true)
                .map_or_else(|| FValue::text("MISS"), FValue::number);
            assert_eq!(calc.eval_node(&parse(&fwd_f).unwrap(), 0), exp_fwd, "{fwd_f}");
            assert_eq!(calc.eval_node(&parse(&rev_f).unwrap(), 0), exp_rev, "{rev_f}");
        }
    }
    assert!(
        !calc.composite_lookup_index.is_empty(),
        "low-cardinality multi-condition XLOOKUP must populate shared composite_lookup_index"
    );

    // 2. Unary `--`, 3-way composite, mixed Eq+inequality, blank/0/""/ULP, error key, misses, XMATCH/MATCH/LOOKUP
    let edge_cases: &[(&str, FValue)] = &[
        (
            "XLOOKUP(1,--(Src!$A$1:$A$2400=\"central\")*--(Src!$B$1:$B$2400=3),Src!$D$1:$D$2400,\"MISS\",0,1)",
            FValue::number(oracle(&wb, &FValue::text("central"), &FValue::number(3.0), None, None, false).unwrap()),
        ),
        (
            "XLOOKUP(1,(Src!$A$1:$A$2400=\"East\")*(Src!$B$1:$B$2400=5)*(Src!$C$1:$C$2400=\"t2\"),Src!$D$1:$D$2400,\"MISS\",0,1)",
            FValue::number(oracle(&wb, &FValue::text("East"), &FValue::number(5.0), Some(&FValue::text("t2")), None, false).unwrap()),
        ),
        (
            "XLOOKUP(1,(Src!$A$1:$A$2400=\"East\")*(Src!$B$1:$B$2400=5)*(Src!$E$1:$E$2400>1000),Src!$D$1:$D$2400,\"MISS\",0,1)",
            FValue::number(oracle(&wb, &FValue::text("East"), &FValue::number(5.0), None, Some(1000.0), false).unwrap()),
        ),
        // Blank vs 0 vs "" equality semantics:
        // `=0` matches row 30 (Empty) first and row 31 (0) last (NOT row 32 ""!)
        ("XLOOKUP(1,(Src!$A$1:$A$2400=0)*(Src!$B$1:$B$2400=99),Src!$D$1:$D$2400,\"MISS\",0,1)", FValue::number(303.0)),
        ("XLOOKUP(1,(Src!$A$1:$A$2400=0)*(Src!$B$1:$B$2400=99),Src!$D$1:$D$2400,\"MISS\",0,-1)", FValue::number(313.0)),
        // `=""` matches row 30 (Empty) first and row 32 ("") last (NOT row 31 0!)
        ("XLOOKUP(1,(Src!$A$1:$A$2400=\"\")*(Src!$B$1:$B$2400=99),Src!$D$1:$D$2400,\"MISS\",0,1)", FValue::number(303.0)),
        ("XLOOKUP(1,(Src!$A$1:$A$2400=\"\")*(Src!$B$1:$B$2400=99),Src!$D$1:$D$2400,\"MISS\",0,-1)", FValue::number(323.0)),
        // Float ULP tolerance (`0.1+0.2 = 0.3` at row 33)
        ("XLOOKUP(1,(Src!$A$1:$A$2400=\"ulp\")*(Src!$B$1:$B$2400=0.3),Src!$D$1:$D$2400,\"MISS\",0,1)", FValue::number(333.0)),
        // Large-integer non-monotonic ±4 ULP parity (`2^52 - 2` = 4503599627370494 matches
        // `2^52 - 0.5` at row 34 forward and `2^52 - 3.5` at row 35 reverse via CompositeLookupMap!)
        (
            "XLOOKUP(1,(Src!$A$1:$A$2400=\"ULP52\")*(Src!$B$1:$B$2400=4503599627370494),Src!$D$1:$D$2400,\"MISS\",0,1)",
            FValue::number(oracle(&wb, &FValue::text("ULP52"), &FValue::number(((1u64 << 52) - 2) as f64), None, None, false).unwrap()),
        ),
        (
            "XLOOKUP(1,(Src!$A$1:$A$2400=\"ULP52\")*(Src!$B$1:$B$2400=4503599627370494),Src!$D$1:$D$2400,\"MISS\",0,-1)",
            FValue::number(oracle(&wb, &FValue::text("ULP52"), &FValue::number(((1u64 << 52) - 2) as f64), None, None, true).unwrap()),
        ),
        // Error in lookup criterion -> misses cleanly to if_not_found
        ("XLOOKUP(1,(Src!$A$1:$A$2400=1/0)*(Src!$B$1:$B$2400=1),Src!$D$1:$D$2400,\"MISS\",0,1)", FValue::text("MISS")),
        // Non-existent combination -> if_not_found / #N/A
        ("XLOOKUP(1,(Src!$A$1:$A$2400=\"North\")*(Src!$B$1:$B$2400=777),Src!$D$1:$D$2400,\"MISS\",0,1)", FValue::text("MISS")),
        ("XLOOKUP(1,(Src!$A$1:$A$2400=\"North\")*(Src!$B$1:$B$2400=777),Src!$D$1:$D$2400)", FValue::Error(ErrKind::Na)),
        // LOOKUP(1, 0/(...), D) returns last match
        (
            "LOOKUP(1,0/((Src!$A$1:$A$2400=\"North\")*(Src!$B$1:$B$2400=1)),Src!$D$1:$D$2400)",
            FValue::number(oracle(&wb, &FValue::text("North"), &FValue::number(1.0), None, None, true).unwrap()),
        ),
    ];
    for (src_f, exp) in edge_cases {
        assert_eq!(calc.eval_node(&parse(src_f).unwrap(), 0), *exp, "{src_f}");
    }
    drop(calc);

    // 3. Verify incremental dirty recalc invalidates shared composite lookup cache on edit
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=XLOOKUP(1,(Src!$A$1:$A$2400=\"North\")*(Src!$B$1:$B$2400=1),Src!$D$1:$D$2400,\"MISS\",0,1)".into()),
        },
    );
    super::recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(0, 0), Value::Number(3.0));
    let deps = deps::Deps::build_after_recalc(&wb);
    wb.sheet_mut(1).set(0, 0, Cell { value: Value::Text("CHANGED".into()), formula: None });
    super::recalc_dirty(&mut wb, &deps, &[(1, 0, 0)]);
    let next_expected = oracle(&wb, &FValue::text("North"), &FValue::number(1.0), None, None, false).unwrap();
    assert_eq!(wb.sheet(0).value(0, 0), Value::Number(next_expected));
}

#[test]
fn filter_chunked_streaming_dense_ne_lifted_errors_and_if_empty_parity() {
    let mut wb = Workbook::new_blank();
    let rows = 2_000u32;
    let depts = ["North", "South", "East", "West"];
    {
        let sh = wb.sheet_mut(0);
        for i in 0..rows {
            let r = i + 1;
            sh.set(r, 0, Cell { value: Value::Text(depts[(i as usize) % 4].into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(45292.0 + (i % 365) as f64), formula: None });
            sh.set(
                r,
                2,
                Cell {
                    value: Value::Text(
                        if i % 5 == 0 {
                            format!("VIP-{i:04}")
                        } else {
                            format!("REG-{i:04}")
                        }
                        .into(),
                    ),
                    formula: None,
                },
            );
            sh.set(r, 3, Cell { value: Value::Number((i as f64) * 3.0), formula: None });
        }
    }

    let cases = [
        // Dense (>25% occupancy) equality & inequality (`<>` default-TRUE)
        "FILTER(A2:D2001,A2:A2001=\"North\")",
        "FILTER(A2:D2001,A2:A2001<>\"North\")",
        // Scalar-lifted predicates (MONTH, LEFT, SEARCH)
        "FILTER(A2:D2001,MONTH(B2:B2001)=3)",
        "FILTER(A2:D2001,(LEFT(C2:C2001,3)=\"VIP\")*(D2:D2001>3000))",
        "FILTER(A2:D2001,ISNUMBER(SEARCH(\"vip\",C2:C2001)))",
        // Blank tail (`2002..=2500` are empty): `=` excludes blanks, `<>` includes blanks!
        "FILTER(A2:B2500,A2:A2500=\"North\")",
        "FILTER(A2:B2500,A2:A2500<>\"North\")",
        // Empty result with & without `if_empty`
        "FILTER(A2:D2001,A2:A2001=\"NONE\")",
        "FILTER(A2:D2001,A2:A2001=\"NONE\",\"EMPTY\")",
    ];
    for src in cases {
        let mut calc = Calc::new(&wb);
        let node = parse(src).unwrap();
        let Node::Func(_, args) = &node else { unreachable!() };
        let rr = calc.resolve_range_node(&args[0], 0).unwrap();
        let r_len = (rr.r2() - rr.r1() + 1) as usize;
        let c_len = (rr.c2() - rr.c1() + 1) as usize;
        assert!(
            calc.try_chunked_filter_indices(&args[1], r_len, c_len, 0).is_some(),
            "expected chunked FILTER path for {src}"
        );
        let mut calc_fast = Calc::new(&wb);
        let fast = calc_fast.eval_node(&node, 0);
        assert!(
            calc_fast.range_cache.is_empty(),
            "chunked FILTER must not materialize full include range into range_cache for {src}"
        );
        let mut calc_slow = Calc::new(&wb);
        let slow = calc_slow.call_generic("FILTER", args, 0);
        assert_eq!(fast, slow, "FILTER parity mismatch for {src}");
    }

    // Error propagation inside `include` (row 1200)
    wb.sheet_mut(0).set(1200, 0, Cell { value: Value::Error(ErrKind::Div0), formula: None });
    for src in [
        "FILTER(A2:D2001,A2:A2001=\"North\")",
        "FILTER(A2:D2001,A2:A2001<>\"North\")",
    ] {
        let mut calc = Calc::new(&wb);
        let node = parse(src).unwrap();
        let Node::Func(_, args) = &node else { unreachable!() };
        assert_eq!(calc.eval_node(&node, 0), FValue::Error(ErrKind::Div0), "{src}");
        assert_eq!(calc.call_generic("FILTER", args, 0), FValue::Error(ErrKind::Div0), "{src}");
    }
}

#[test]
fn byrow_map_zero_alloc_nested_let_refs_escaping_closures_and_parallel_parity() {
    // 1. Unit-verify EnvFrame zero-alloc small init, in-place reuse, clear, and >4-param Map promotion
    let mut frame = value::EnvFrame::new_small();
    assert!(!frame.contains_key("x"));
    let p_a: std::sync::Arc<str> = "A".into();
    let p_b: std::sync::Arc<str> = "B".into();
    let params = [p_a.clone(), p_b.clone()];
    let mut f2 = value::EnvFrame::init_params(&params);
    let mut vals = [FValue::number(10.0), FValue::number(20.0)];
    f2.set_params_in_place(&params, &mut vals);
    assert_eq!(f2.get("a"), Some(&FValue::number(10.0)));
    assert_eq!(f2.get("B"), Some(&FValue::number(20.0)));
    f2.clear_values_keep_keys();
    assert_eq!(f2.get("A"), Some(&FValue::Empty));
    f2.clear();
    assert_eq!(f2.get("A"), None);
    for i in 0..6 {
        frame.insert(format!("K{i}"), FValue::number(i as f64));
    }
    for i in 0..6 {
        assert_eq!(frame.get(&format!("k{i}")), Some(&FValue::number(i as f64)));
    }

    // 2. Large pure parallel BYROW / MAP / MAKEARRAY (>= 2,048 rows) + eta builtins + nested LET
    let mut wb = Workbook::new_blank();
    let rows = 2_048u32;
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            let base = (r as f64) + 1.0;
            sh.set(r, 0, Cell { value: Value::Number(base), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(-base * 0.5), formula: None });
            sh.set(r, 2, Cell { value: Value::Number((r % 7) as f64), formula: None });
            sh.set(r, 3, Cell { value: Value::Number(2.0), formula: None });
            // Date serials in Col G (6) for 1904 parallel TLS test
            sh.set(r, 6, Cell { value: Value::Number(365.0 * ((r % 10) as f64) + 10.0), formula: None });
        }
        // Weights in F1:F4 for impure nested-LET range-ref test
        for c in 0..4u32 {
            sh.set(c, 5, Cell { value: Value::Number((c + 1) as f64), formula: None });
        }
    }

    let check_arr_nums = |got: FValue, expected: &[f64], label: &str| {
        let FValue::Array(arr) = got else {
            panic!("{label}: expected Array, got {got:?}");
        };
        assert_eq!(arr.data.len(), expected.len(), "{label} len mismatch");
        for (i, (&exp, got_v)) in expected.iter().zip(arr.data.iter()).enumerate() {
            match got_v {
                FValue::Number(n) => assert!(
                    (n - exp).abs() <= 1e-7 * exp.abs().max(1.0),
                    "{label}[{i}]: expected {exp}, got {n}"
                ),
                other => panic!("{label}[{i}]: expected Number({exp}), got {other:?}"),
            }
        }
    };

    {
        let mut calc = Calc::new(&wb);
        // Eta builtin BYROW(SUM)
        let exp_sum: Vec<f64> = (0..rows)
            .map(|r| {
                let b = (r + 1) as f64;
                b - b * 0.5 + (r % 7) as f64 + 2.0
            })
            .collect();
        check_arr_nums(
            calc.eval_node(&parse("BYROW(A1:D2048,SUM)").unwrap(), 0),
            &exp_sum,
            "BYROW(SUM)",
        );
        // Pure parallel BYROW with nested LET
        let exp_let: Vec<f64> = exp_sum.iter().map(|&s| s / 4.0).collect();
        check_arr_nums(
            calc.eval_node(
                &parse("BYROW(A1:D2048,LAMBDA(r,LET(s,SUM(r),c,COUNT(r),IF(c>0,s/c,0))))")
                    .unwrap(),
                0,
            ),
            &exp_let,
            "BYROW(LAMBDA+LET)",
        );
        // Eta builtin MAP(ABS)
        let exp_abs: Vec<f64> = (0..rows).map(|r| ((r + 1) as f64) * 0.5).collect();
        check_arr_nums(
            calc.eval_node(&parse("MAP(B1:B2048,ABS)").unwrap(), 0),
            &exp_abs,
            "MAP(ABS)",
        );
        // Pure parallel 2-arg MAP with nested LET
        let exp_map2: Vec<f64> = (0..rows)
            .map(|r| {
                let b = (r + 1) as f64;
                let d = b - (-b * 0.5);
                d * 2.0
            })
            .collect();
        check_arr_nums(
            calc.eval_node(
                &parse("MAP(A1:A2048,B1:B2048,LAMBDA(x,y,LET(d,x-y,IF(d>0,d*2,-d))))").unwrap(),
                0,
            ),
            &exp_map2,
            "MAP(2-arg LAMBDA+LET)",
        );
        // Pure parallel MAKEARRAY (64x32 = 2048 cells)
        let exp_ma: Vec<f64> = (1..=64)
            .flat_map(|r| (1..=32).map(move |c| (r * 100 + c) as f64))
            .collect();
        check_arr_nums(
            calc.eval_node(&parse("MAKEARRAY(64,32,LAMBDA(r,c,r*100+c))").unwrap(), 0),
            &exp_ma,
            "MAKEARRAY",
        );
        // Nested array return inside parallel BYROW must still return deterministic #CALC!
        assert_eq!(
            calc.eval_node(&parse("BYROW(A1:D2048,LAMBDA(r,r))").unwrap(), 0),
            FValue::Error(ErrKind::Calc)
        );
        // Impure BYROW with nested LET binding a worksheet range ref (`ISREF(w)` + `ROWS(w)` + `SUM(w)`)
        let exp_ref: Vec<f64> = exp_sum.iter().map(|&s| s + 10.0 + 4.0).collect();
        check_arr_nums(
            calc.eval_node(
                &parse("BYROW(A1:D2048,LAMBDA(r,LET(w,$F$1:$F$4,IF(ISREF(w),SUM(r)+SUM(w)+ROWS(w),-1))))").unwrap(),
                0,
            ),
            &exp_ref,
            "BYROW(impure LET range ref)",
        );
        // Escaping closures from BYROW & MAP must capture distinct lexical frames & row buffers!
        // Row 0 sum = 1 - 0.5 + 0 + 2 = 2.5; Row 4 sum = 5 - 2.5 + 4 + 2 = 8.5 -> (2.5+100)+(8.5+100) = 211
        assert_eq!(
            calc.eval_node(
                &parse("LET(fns,BYROW(A1:D5,LAMBDA(r,LAMBDA(x,SUM(r)+x))),fn_a,INDEX(fns,1),fn_b,INDEX(fns,5),fn_a(100)+fn_b(100))")
                    .unwrap(),
                0,
            ),
            FValue::number(211.0)
        );
        // MAP escaping closure: A1=1, A4=4 -> (1*10+7)+(4*10+7) = 64
        assert_eq!(
            calc.eval_node(
                &parse("LET(fns,MAP(A1:A5,LAMBDA(a,LAMBDA(b,a*10+b))),fn_a,INDEX(fns,1),fn_b,INDEX(fns,4),fn_a(7)+fn_b(7))")
                    .unwrap(),
                0,
            ),
            FValue::number(64.0)
        );
    }

    // 3. Verify parallel MAP respects DateSystem::D1904 on worker threads
    wb.date_system = crate::model::DateSystem::D1904;
    let mut calc1904 = Calc::new(&wb);
    let got_years = calc1904.eval_node(&parse("MAP(G1:G2048,LAMBDA(d,YEAR(d)))").unwrap(), 0);
    let FValue::Array(arr_y) = got_years else {
        panic!("expected array for 1904 MAP(YEAR)");
    };
    assert_eq!(arr_y.data.len(), rows as usize);
    // Serial 10 in 1904 system = 1904-01-11 -> YEAR = 1904 (whereas 1900 system would yield 1900!)
    assert_eq!(arr_y.data[0], FValue::number(1904.0));
}

#[test]
fn cross_track_parallel_arrays_byrow_filter_xlookup_chinese_search_subtotal_and_open_plan() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(crate::model::Sheet::new("Calc"));
    wb.sheets.push(crate::model::Sheet::new("Disjoint"));

    const ROWS: u32 = 1_200;
    for r in 0..ROWS {
        let label = match r % 3 {
            0 => "华东-项目收入",
            1 => "华北-项目成本",
            _ => "华南-服务收入",
        };
        wb.sheets[0].set(r, 0, Cell { value: Value::Text(label.into()), formula: None });
        wb.sheets[0].set(
            r,
            1,
            Cell { value: Value::Text(format!("R{}", r % 16).into()), formula: None },
        );
        wb.sheets[0].set(
            r,
            2,
            Cell { value: Value::Text(format!("C{}", (r / 16) % 75).into()), formula: None },
        );
        wb.sheets[0].set(r, 4, Cell { value: Value::Number((r + 1) as f64), formula: None });
        wb.sheets[0].set(
            r,
            5,
            Cell { value: Value::Number(((r % 10) + 1) as f64), formula: None },
        );
        set_formula(
            &mut wb.sheets[0],
            r,
            3,
            &format!("=10+E{}*2", r + 1),
            FValue::Empty,
        );
    }

    // Track 1a + 4e: large pure BYROW & MAP evaluated inside parallel `dependency_batch`
    set_formula(&mut wb.sheets[1], 0, 0, "=BYROW(Data!D1:E1200,LAMBDA(r,SUM(r)))", FValue::Empty);
    set_formula(
        &mut wb.sheets[1],
        0,
        1,
        "=MAP(Data!D1:D1200,Data!F1:F1200,LAMBDA(a,b,a*b))",
        FValue::Empty,
    );
    // Track 4d + 1b: dense `<>` FILTER chunked streaming + SpillColIndex
    set_formula(
        &mut wb.sheets[1],
        0,
        2,
        "=FILTER(Data!D1:D1200,Data!B1:B1200<>\"R0\")",
        FValue::Empty,
    );
    // Track 4b + 2a: chunked SUMPRODUCT with scalar-lifted Chinese BMP SEARCH
    set_formula(
        &mut wb.sheets[1],
        0,
        3,
        "=SUMPRODUCT(--ISNUMBER(SEARCH(\"收入\",Data!A1:A1200)),Data!D1:D1200)",
        FValue::Empty,
    );
    // Track 4a: SUBTOTAL on ordinary formula column (no nested summaries in Data!D)
    set_formula(&mut wb.sheets[1], 1, 3, "=SUBTOTAL(9,Data!D1:D1200)", FValue::Empty);
    // Track 4a + 1a: spilled SUBTOTAL whose tails E1:E3 must all be excluded by outer SUBTOTAL
    set_formula(&mut wb.sheets[1], 0, 4, "=SUBTOTAL(9,Data!D1:D10)*SEQUENCE(3)", FValue::Empty);
    wb.sheets[1].set(3, 4, Cell { value: Value::Number(77.0), formula: None });
    set_formula(&mut wb.sheets[1], 4, 4, "=SUBTOTAL(9,E1:E4)", FValue::Empty);

    // Track 4c: 160 multi-condition XLOOKUPs sharing CompositeLookupMap over Data!B:C -> formula Data!D
    for r in 0..160u32 {
        wb.sheets[1].set(
            r,
            6,
            Cell { value: Value::Text(format!("R{}", r % 16).into()), formula: None },
        );
        wb.sheets[1].set(
            r,
            7,
            Cell { value: Value::Text(format!("C{}", (r / 16) % 75).into()), formula: None },
        );
        set_formula(
            &mut wb.sheets[1],
            r,
            8,
            &format!(
                "=XLOOKUP(1,(Data!$B$1:$B$1200=G{})*(Data!$C$1:$C$1200=H{}),Data!$D$1:$D$1200,-1)",
                r + 1,
                r + 1
            ),
            FValue::Empty,
        );
        // Track 1a + 1b: 160 parallel dynamic array spills coalesced in SpillColIndex
        set_formula(
            &mut wb.sheets[1],
            r,
            10,
            &format!("=SEQUENCE(1,5,{})", (r + 1) * 10),
            FValue::Empty,
        );
    }

    // Track 3a + 3c + 3d: Disjoint TODAY(), wide-area SUM (>=17 cols), and shared INDIRECT watches
    set_formula(&mut wb.sheets[2], 0, 0, "=TODAY()", FValue::Empty);
    set_formula(&mut wb.sheets[2], 1, 0, "=A1+1", FValue::Empty);
    wb.sheets[2].set(0, 3, Cell { value: Value::Number(10.0), formula: None });
    set_formula(&mut wb.sheets[2], 0, 1, "=SUM(D1:Z1)", FValue::Empty);
    for r in 0..20u32 {
        set_formula(&mut wb.sheets[2], r, 2, "=INDIRECT(\"D1\")", FValue::Empty);
    }

    // 1. Full recalc exercises parallel `dependency_batch` across all 4 tracks simultaneously
    reset_test_sched_array_stats();
    recalc_all_force(&mut wb);
    let (adopted_arrays, _pending_serial, _batches) = test_sched_array_stats();
    assert!(
        adopted_arrays >= 160,
        "expected >=160 parallel dynamic arrays adopted across tracks, got {adopted_arrays}"
    );

    let d_val = |r: u32| 10.0 + ((r + 1) as f64) * 2.0;
    assert_eq!(wb.sheets[1].value(0, 0), Value::Number(d_val(0) + 1.0));
    assert_eq!(wb.sheets[1].value(ROWS - 1, 0), Value::Number(d_val(ROWS - 1) + ROWS as f64));
    assert_eq!(wb.sheets[1].value(0, 1), Value::Number(d_val(0) * 1.0));
    assert_eq!(
        wb.sheets[1].value(ROWS - 1, 1),
        Value::Number(d_val(ROWS - 1) * (((ROWS - 1) % 10 + 1) as f64))
    );
    // FILTER excludes rows with r % 16 == 0, so first kept row is r = 1, last is r = 1199
    assert_eq!(wb.sheets[1].value(0, 2), Value::Number(d_val(1)));
    assert_eq!(wb.sheets[1].value(1_124, 2), Value::Number(d_val(ROWS - 1)));
    let expected_sumprod: f64 = (0..ROWS).filter(|r| r % 3 != 1).map(d_val).sum();
    let expected_subtotal: f64 = (0..ROWS).map(d_val).sum();
    assert_eq!(wb.sheets[1].value(0, 3), Value::Number(expected_sumprod));
    assert_eq!(wb.sheets[1].value(1, 3), Value::Number(expected_subtotal));
    // Outer SUBTOTAL(9, E1:E4) skips spilled SUBTOTAL anchor E1 AND tails E2:E3, keeping literal E4 = 77
    assert_eq!(wb.sheets[1].value(4, 4), Value::Number(77.0));
    assert_eq!(wb.sheets[1].value(0, 8), Value::Number(d_val(0)));
    assert_eq!(wb.sheets[1].value(159, 8), Value::Number(d_val(159)));
    assert_eq!(wb.sheets[1].value(159, 14), Value::Number(1604.0));
    assert_eq!(wb.sheets[2].value(0, 1), Value::Number(10.0));
    assert_eq!(wb.sheets[2].value(19, 2), Value::Number(10.0));

    // 2. Direct serial `Calc` (`scheduling == false`) triggers BYROW/MAP internal `pool::run_parallel`
    //    and must match the `dependency_batch`-computed spilled cells bit-for-bit.
    {
        let mut calc = Calc::new(&wb);
        let FValue::Array(byrow_par) =
            calc.eval_node(&parse("BYROW(Data!D1:E1200,LAMBDA(r,SUM(r)))").unwrap(), 1)
        else {
            panic!("expected BYROW array");
        };
        let FValue::Array(map_par) = calc.eval_node(
            &parse("MAP(Data!D1:D1200,Data!F1:F1200,LAMBDA(a,b,a*b))").unwrap(),
            1,
        ) else {
            panic!("expected MAP array");
        };
        assert_eq!(byrow_par.data.len(), ROWS as usize);
        assert_eq!(map_par.data.len(), ROWS as usize);
        for r in 0..ROWS {
            assert_eq!(from_fvalue(&byrow_par.data[r as usize]), wb.sheets[1].value(r, 0));
            assert_eq!(from_fvalue(&map_par.data[r as usize]), wb.sheets[1].value(r, 1));
        }
    }

    // 3. Incremental `recalc_dirty` across composite lookups, summary_spill_rects, Chinese SEARCH,
    //    wide-area SUM, and INDIRECT dynamic watches must match fresh `recalc_all_force`.
    let deps = deps::Deps::build_after_recalc(&wb);
    // Warm INDIRECT watches once via dirty recalc on Disjoint!D1
    wb.sheets[2].set(0, 3, Cell { value: Value::Number(25.0), formula: None });
    recalc_dirty(&mut wb, &deps, &[(2, 0, 3)]);
    assert_eq!(wb.sheets[2].value(0, 1), Value::Number(25.0));
    assert_eq!(wb.sheets[2].value(19, 2), Value::Number(25.0));

    wb.sheets[0].set(0, 4, Cell { value: Value::Number(101.0), formula: None }); // Data!D1: 12 -> 212
    wb.sheets[0].set(
        1,
        0,
        Cell { value: Value::Text("华北-项目收入".into()), formula: None }, // now matches "收入"
    );
    wb.sheets[2].set(0, 3, Cell { value: Value::Number(42.0), formula: None });
    let mut oracle = wb.clone();
    recalc_all_force(&mut oracle);
    let dirty_evals = recalc_dirty(&mut wb, &deps, &[(0, 0, 4), (0, 1, 0), (2, 0, 3)]);
    assert!(dirty_evals > 0);
    for &(si, r, c) in &[
        (0, 0, 3),
        (1, 0, 0),
        (1, 0, 1),
        (1, 0, 2),
        (1, 0, 3),
        (1, 1, 3),
        (1, 0, 4),
        (1, 2, 4),
        (1, 4, 4),
        (1, 0, 8),
        (1, 159, 8),
        (2, 0, 1),
        (2, 19, 2),
    ] {
        assert_eq!(
            wb.sheets[si].value(r, c),
            oracle.sheets[si].value(r, c),
            "dirty vs oracle mismatch at ({si}, {r}, {c})"
        );
    }

    // 4. Track 3d: `plan_loaded_formula_cache` stays `OpenRecalc::Dirty` when stale TODAY() on
    //    Disjoint is disjoint from all dynamic arrays/spills on Calc.
    let mut open_wb = oracle.clone();
    open_wb.sheets[2].set_formula_cache(0, 0, Value::Number(1.0));
    open_wb.sheets[2].set_formula_cache(1, 0, Value::Number(2.0));
    let (open_deps, open_plan) = deps::Deps::plan_loaded_formula_cache(&open_wb, Vec::new());
    let deps::OpenRecalc::Dirty(seeds) = open_plan else {
        panic!("expected OpenRecalc::Dirty for disjoint stale TODAY(), got {open_plan:?}");
    };
    assert_eq!(seeds, vec![(2, 0, 0)]);
    recalc_dirty(&mut open_wb, &open_deps, &seeds);
    assert_eq!(open_wb.sheets[2].value(0, 0), oracle.sheets[2].value(0, 0));
    assert_eq!(open_wb.sheets[2].value(1, 0), oracle.sheets[2].value(1, 0));
}

/// F15: `SharedCalcCaches` caches 1M–4M multi-column ranges, keeps same-shard large ranges
/// without thrashing, and evicts per-entry under a unified cross-shard element budget.
#[test]
fn shared_calc_caches_range_budget_and_per_entry_eviction() {
    let shared = SharedCalcCaches::default();

    // 1. A 1.2M-element multi-column range (previously rejected by SHARD_VAL_CAP = 1,048,576)
    //    enters SharedCalcCaches and is shared across Calc instances by Arc pointer identity.
    let big_key: RangeKey = (0, 0, 0, 599_999, 1);
    let big_vals = std::sync::Arc::new(vec![FValue::Empty; 1_200_000]);
    shared.put_range(big_key, &big_vals);
    let got = shared.get_range(big_key).expect("1.2M multi-col range must be cached");
    assert!(std::sync::Arc::ptr_eq(&big_vals, &got));

    // 2. Two 600k-element columns hashing to the same shard coexist (previously wiped each other).
    let shard0 = SharedCalcCaches::shard_idx(&(0usize, 0i64, 0i64, 599_999i64, 0i64));
    let mut same_shard_keys = Vec::new();
    for col in 0i64..1000 {
        let k: RangeKey = (0, 0, col, 599_999, col);
        if SharedCalcCaches::shard_idx(&k) == shard0 {
            same_shard_keys.push(k);
            if same_shard_keys.len() == 2 {
                break;
            }
        }
    }
    assert_eq!(same_shard_keys.len(), 2);
    let col_a = std::sync::Arc::new(vec![FValue::Empty; 600_000]);
    let col_b = std::sync::Arc::new(vec![FValue::Empty; 600_000]);
    shared.put_range(same_shard_keys[0], &col_a);
    shared.put_range(same_shard_keys[1], &col_b);
    assert!(shared.get_range(same_shard_keys[0]).is_some(), "first 600k col evicted by sibling");
    assert!(shared.get_range(same_shard_keys[1]).is_some(), "second 600k col missing");

    // 3. Unified cross-shard budget evicts cold entries per-entry while preserving hot entries
    //    and keeping `total_range_vals` exact across inserts, invalidations, and clear_all.
    let budgeted = SharedCalcCaches::with_range_budget(400, 1_000);
    let mut keys = Vec::new();
    for c in 0i64..10 {
        let k: RangeKey = (0, 0, c, 99, c);
        budgeted.put_range(k, &std::sync::Arc::new(vec![FValue::Empty; 100]));
        keys.push(k);
    }
    // Mark first two entries hot via get_range.
    assert!(budgeted.get_range(keys[0]).is_some());
    assert!(budgeted.get_range(keys[1]).is_some());
    // Insert a 300-element range -> must evict cold entries per-entry, not clear everything.
    let extra_k: RangeKey = (0, 0, 50, 299, 50);
    budgeted.put_range(extra_k, &std::sync::Arc::new(vec![FValue::Empty; 300]));
    assert!(budgeted.get_range(extra_k).is_some());
    let surviving_initial = keys.iter().filter(|&&k| budgeted.get_range(k).is_some()).count();
    assert!(
        surviving_initial >= 4,
        "expected per-entry eviction to keep warm entries, only {surviving_initial} survived"
    );
    let shard_sum: usize = budgeted
        .shards
        .iter()
        .map(|s| s.read().unwrap().range_vals)
        .sum();
    assert_eq!(
        budgeted
            .total_range_vals
            .load(std::sync::atomic::Ordering::Relaxed),
        shard_sum
    );
    assert!(shard_sum <= 1_000);

    // Invalidate one column and verify accounting remains exact.
    budgeted.invalidate_cells(&[(0, 0, 50)]);
    assert!(budgeted.get_range(extra_k).is_none());
    let after_inv: usize = budgeted
        .shards
        .iter()
        .map(|s| s.read().unwrap().range_vals)
        .sum();
    assert_eq!(
        budgeted
            .total_range_vals
            .load(std::sync::atomic::Ordering::Relaxed),
        after_inv
    );
    budgeted.clear_all();
    assert_eq!(
        budgeted
            .total_range_vals
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );

    // 4. Count-bounded shard maps (`sorted_nums`) evict oldest entry instead of wiping the shard.
    let target_shard = SharedCalcCaches::shard_idx(&(0usize, 0i64, 0i64, 1i64, 0i64));
    let mut same_shard = Vec::new();
    for col in 0i64..10_000 {
        let k: RangeKey = (0, 0, col, 1, col);
        if SharedCalcCaches::shard_idx(&k) == target_shard {
            same_shard.push(k);
            if same_shard.len() == 65 {
                break;
            }
        }
    }
    assert_eq!(same_shard.len(), 65);
    for &k in &same_shard {
        budgeted.put_sorted_nums(k, None);
    }
    assert!(budgeted.get_sorted_nums(same_shard[0]).is_none(), "oldest should be evicted");
    assert!(
        same_shard[1..].iter().all(|&k| budgeted.get_sorted_nums(k).is_some()),
        "all 63 newer entries must remain cached (no whole-shard clear)"
    );
}

/// F18: `wildcard_match_ci` uses independent `Cow`s for Greek `'Σ'` and keeps full
/// case-insensitive semantics for un-lowercased uppercase patterns.
#[test]
fn wildcard_match_ci_sigma_and_uppercase_patterns() {
    use std::borrow::Cow;

    // `prepare_wildcard_pat` borrows when no 'Σ' is present and owns lowered text when 'Σ' is present.
    assert!(matches!(functions::prepare_wildcard_pat("ABC*DEF"), Cow::Borrowed("ABC*DEF")));
    assert!(matches!(functions::prepare_wildcard_pat("ÄÖÜ*"), Cow::Borrowed("ÄÖÜ*")));
    let sigma_pat = functions::prepare_wildcard_pat("ΣΟΦΟΣ*");
    assert!(matches!(sigma_pat, Cow::Owned(_)));
    assert_eq!(sigma_pat.as_ref(), "σοφος*");

    // 'Σ' only in pattern, only in text, and in both: final-sigma context preserved.
    assert!(functions::wildcard_match_ci("ΣΟΦΟΣ*", "σοφος_123"));
    assert!(functions::wildcard_match_ci("*ΟΣ", "σοφος"));
    assert!(functions::wildcard_match_ci("σοφος", "ΣΟΦΟΣ"));
    assert!(functions::wildcard_match_ci("*ς", "ΣΟΦΟΣ"));
    assert!(functions::wildcard_match_ci("Σ?ΦΟΣ", "ΣΟΦΟΣ"));
    assert!(functions::wildcard_match_ci("*ΟΣ", "ΣΟΦΟΣ"));
    assert!(!functions::wildcard_match_ci("ΣΟΦΟΣ", "σοφοσ"));

    // Un-lowercased uppercase ASCII and Unicode patterns still match case-insensitively.
    assert!(functions::wildcard_match_ci("ABC*DEF", "abc_123_def"));
    assert!(functions::wildcard_match_ci("ΜΗΛ*", "μηλο"));
    assert!(functions::wildcard_match_ci("ÄÖÜ?ß", "äöüXß"));
    assert!(functions::wildcard_match_ci("МОСКВА*2026", "москва_q1_2026"));

    // Escaped wildcards with 'Σ' and uppercase letters.
    assert!(functions::wildcard_match_ci("ΣΟΦΟΣ~*", "σοφος*"));
    assert!(!functions::wildcard_match_ci("ΣΟΦΟΣ~*", "σοφος123"));
    assert!(functions::wildcard_match_ci("ABC~?DEF", "abc?def"));
    assert!(!functions::wildcard_match_ci("ABC~?DEF", "abcXdef"));
}
