use super::*;
use crate::formula::eval_formula;
use crate::model::{Cell, Workbook};

fn put(sheet: &mut Sheet, r: u32, c: u32, text: &str) {
    sheet.set(r, c, Cell { value: Value::Text(text.into()), formula: None });
}

fn book() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "录入".into();
    for (r, item) in ["甲", "乙", "丙", "丁", "戊", "己"].into_iter().enumerate() {
        put(&mut wb.sheets[0], r as u32, 0, item);
    }
    wb
}

fn rule(expr: &str) -> DataValidation {
    DataValidation {
        ranges: vec![(1, 2, 2, 2)],
        kind: DvKind::List,
        f1: expr.into(),
        ..Default::default()
    }
}

/// Check the ordered popup, the single-cell edit and one shared circle pass.
fn check(wb: &Workbook, si: usize, expr: &str, rows: [&[&str]; 2], wrong: [&str; 2]) {
    let dv = rule(expr);
    let mut scan = ListMembership::new(wb, si, &dv);
    for (i, expected) in rows.iter().enumerate() {
        let r = i as u32 + 1;
        let got = list_items_wb(wb, si, &dv, r, 2).unwrap_or_else(|| panic!("{expr} @ {r}"));
        assert_eq!(got.as_slice(), *expected, "{expr} @ {r}");
        let items = cached_list_set_wb(wb, si, &dv, r, 2).unwrap();
        assert_eq!(items.len(), expected.len());
        for item in expected.iter().copied().chain([wrong[i]]) {
            let accepted = item != wrong[i];
            let v = Value::Text(item.into());
            assert_eq!(items.contains(item), accepted, "{expr}: {item}");
            assert_eq!(scan.contains(&v, r, 2), Some(accepted), "{expr}: {item}");
            assert_eq!(
                validate_wb(wb, si, &dv, &v, r, 2, |_, _, _| unreachable!()),
                accepted,
                "{expr}: {item}",
            );
        }
    }
}

#[test]
fn offset_uses_formula_precedence_and_truncates_only_finished_arguments() {
    let mut wb = book();
    let expr = "OFFSET($A4,-1+2,0,1,1)";
    assert_eq!(eval_formula(&wb, 0, expr).display(), "戊");
    check(&wb, 0, expr, [&["戊"], &["己"]], ["甲", "乙"]);
    check(&wb, 0, "=OFFSET($A4,-(1+2),0)", [&["甲"], &["乙"]], ["戊", "己"]);
    let expr = "OFFSET($A1,0,0,3/2*2,1)";
    assert_eq!(eval_formula(&wb, 0, &format!("ROWS({expr})")).display(), "3");
    check(&wb, 0, expr, [&["甲", "乙", "丙"], &["乙", "丙", "丁"]], ["丁", "甲"]);
    check(&wb, 0, "=OFFSET($A1,3/2,0,3/2,1)", [&["乙"], &["丙"]], ["甲", "乙"]);
    check(&wb, 0, "=OFFSET($A3,0,0,-2,1)", [&["乙", "丙"], &["丙", "丁"]], ["丁", "乙"]);
    put(&mut wb.sheets[0], 0, 1, "右一");
    put(&mut wb.sheets[0], 1, 1, "右二");
    check(&wb, 0, "=OFFSET($B1,0,0,1,-2)", [&["甲", "右一"], &["乙", "右二"]], ["乙", "甲"]);
    check(&wb, 0, "=OFFSET($A1:$B2,0,0,,1)", [&["甲", "乙"], &["乙", "丙"]], ["右一", "右二"]);
}

#[test]
fn offset_short_names_follow_definition_scope_and_explicit_columns_remain_columns() {
    let mut wb = book();
    let mut other = Sheet::new("选项,表");
    put(&mut other, 0, 0, "异表");
    wb.sheets.push(other);
    for (address, item) in [("ID1", "远列"), ("IDS1", "旁列"), ("ZZ1", "无名称")] {
        let (r, c) = crate::a1::parse_cell(address).unwrap();
        put(&mut wb.sheets[0], r, c, item);
    }
    wb.names.extend([
        ("Ids".into(), None, "=录入!$A$1:$A$2".into()),
        ("Id".into(), None, "=录入!$A$1:$A$2".into()),
        ("LongIds".into(), None, "=Ids".into()),
        ("Choices".into(), None, "=OFFSET(Ids,0,0)".into()),
        ("Ids".into(), Some(0), "=录入!$A$3:$A$4".into()),
        ("Ids".into(), Some(1), "=$A$1".into()),
        ("LocalList".into(), Some(0), "=OFFSET(Ids,0,0)".into()),
    ]);
    for expr in ["=Id", "=OFFSET(Id,0,0)", "=LongIds", "=OFFSET(LongIds,0,0)", "=Choices"] {
        check(&wb, 0, expr, [&["甲", "乙"]; 2], ["远列", "丙"]);
    }
    for expr in ["=Ids", "=OFFSET(iDs,0,0)", "=LocalList"] {
        check(&wb, 0, expr, [&["丙", "丁"]; 2], ["甲", "旁列"]);
    }
    check(&wb, 0, "=OFFSET(IDS:IDS,0,0)", [&["旁列"]; 2], ["甲", "丙"]);
    check(&wb, 0, "='选项,表'!Ids", [&["异表"]; 2], ["丙", "甲"]);
    check(&wb, 0, "=SORT(UNIQUE(OFFSET('选项,表'!Ids,0,0)))", [&["异表"]; 2], ["甲", "旁列"]);
    check(&wb, 1, "=OFFSET(录入!Ids,0,0)", [&["丙", "丁"]; 2], ["甲", "异表"]);
    for expr in ["=ZZ", "=OFFSET(ZZ,0,0,1,1)", "=OFFSET(无此表!Ids,0,0)"] {
        let dv = rule(expr);
        assert!(list_items_wb(&wb, 0, &dv, 1, 2).is_none(), "{expr}");
        assert!(cached_list_set_wb(&wb, 0, &dv, 1, 2).is_none(), "{expr}");
    }
}

#[test]
fn offset_translates_relative_whole_columns_and_rejects_past_xfd() {
    let mut wb = book();
    for (address, item) in [("IDS1", "左"), ("IDT1", "右"), ("XFD1", "末列")] {
        let (r, c) = crate::a1::parse_cell(address).unwrap();
        put(&mut wb.sheets[0], r, c, item);
    }
    wb.names.push(("Ids".into(), None, "=$A$1".into()));
    for (expr, first, second) in [
        ("=OFFSET(Ids,0,0)", "甲", "甲"),
        ("=OFFSET(IDS:IDS,0,0)", "左", "右"),
        ("=OFFSET($IDS:$IDS,0,0)", "左", "左"),
        ("=OFFSET(XFD$1,0,0)", "末列", ""),
    ] {
        let mut dv = rule(expr);
        dv.ranges = vec![(1, 2, 1, 3)];
        let mut pass = ListMembership::new(&wb, 0, &dv);
        assert_eq!(list_items_wb(&wb, 0, &dv, 1, 2).unwrap(), [first]);
        assert_eq!(pass.contains(&Value::Text(first.into()), 1, 2), Some(true));
        let items = list_items_wb(&wb, 0, &dv, 1, 3);
        let found = pass.contains(&Value::Text(first.into()), 1, 3);
        if second.is_empty() {
            assert!(items.is_none(), "{expr}");
            assert_eq!(found, None);
        } else {
            assert_eq!(items.unwrap(), [second], "{expr}");
            assert_eq!(found, Some(first == second), "{expr}");
            assert_eq!(pass.contains(&Value::Text(second.into()), 1, 3), Some(true));
        }
    }
}

#[test]
fn named_whole_columns_and_bounds_follow_each_list_range_anchor() {
    let mut wb = book();
    for (address, text) in [("IDS1", "左"), ("IDT1", "右"), ("XFD1", "末列")] {
        let (r, c) = crate::a1::parse_cell(address).unwrap();
        put(&mut wb.sheets[0], r, c, text);
    }
    wb.names.extend([
        ("Ids".into(), None, "=IDS:IDS".into()),
        ("Pinned".into(), None, "=$IDS:$IDS".into()),
        ("Edge".into(), None, "=XFD$1".into()),
    ]);
    for (expr, left, right) in [
        ("=IDS:IDS", "左", Some("右")),
        ("=Ids", "左", Some("右")),
        ("=UNIQUE(Ids)", "左", Some("右")),
        ("=OFFSET(Ids,0,0)", "左", Some("右")),
        ("=Pinned", "左", Some("左")),
        ("=XFD$1", "末列", None),
        ("=Edge", "末列", None),
        ("=UNIQUE(Edge)", "末列", None),
        ("=OFFSET(Edge,0,0)", "末列", None),
    ] {
        let mut dv = rule(expr);
        dv.ranges = vec![(1, 2, 1, 3), (3, 5, 3, 6)];
        let mut scan = ListMembership::new(&wb, 0, &dv);
        for (r, c, expected) in [(1, 2, Some(left)), (1, 3, right), (3, 5, Some(left)), (3, 6, right)] {
            let choices = list_items_wb(&wb, 0, &dv, r, c);
            assert_eq!(choices, expected.map(|s| vec![s.to_string()]), "{expr} @ {r},{c}");
            let set = cached_list_set_wb(&wb, 0, &dv, r, c);
            for text in ["左", "右", "末列"] {
                let value = Value::Text(text.into());
                let accepted = expected.map(|s| s == text);
                assert_eq!(set.as_ref().map(|s| s.contains(text)), accepted, "{expr} @ {r},{c}");
                assert_eq!(scan.contains(&value, r, c), accepted, "{expr} @ {r},{c}");
                assert_eq!(
                    validate_wb(&wb, 0, &dv, &value, r, c, |_, _, _| unreachable!()),
                    accepted == Some(true),
                    "{expr} @ {r},{c}",
                );
            }
        }
    }
}

#[test]
fn filter_nonblank_keeps_quoted_sheets_and_text_distinct() {
    let mut wb = book();
    for name in ["A B", "A$B", "AB", "O'Brien, $1"] {
        let mut sheet = Sheet::new(name);
        put(&mut sheet, 0, 0, "甲");
        if name != "AB" {
            put(&mut sheet, 1, 0, "乙");
        }
        wb.sheets.push(sheet);
    }
    // 不同来源的筛选不属于“同一区域去空白”的简写，不能放行乙。
    for expr in [
        r#"=FILTER('A B'!$A$1:$A$2,'AB'!$A$1:$A$2<>"")"#,
        r#"=FILTER('A$B'!$A$1:$A$2,'AB'!$A$1:$A$2<>"")"#,
        r#"=FILTER(OFFSET('A B'!$A$1,0,0,2,1),OFFSET('AB'!$A$1,0,0,2,1)<>"")"#,
        r#"=FILTER(INDIRECT("'A B'!A1:A2"),INDIRECT("'AB'!A1:A2")<>"")"#,
    ] {
        let dv = rule(expr);
        let value = Value::Text("乙".into());
        assert_eq!(list_items_wb(&wb, 0, &dv, 1, 2), None, "{expr}");
        assert_eq!(cached_list_set_wb(&wb, 0, &dv, 1, 2), None, "{expr}");
        assert_eq!(ListMembership::new(&wb, 0, &dv).contains(&value, 1, 2), None, "{expr}");
        assert!(!validate_wb(&wb, 0, &dv, &value, 1, 2, |_, _, _| unreachable!()), "{expr}");
    }
    check(&wb, 0, r#"=FILTER('A B'!$A$1:$A$2,'A B'!$A$1:$A$2 <> "")"#,
        [&["甲", "乙"]; 2], ["丙", "丁"]);
    let mut dv = rule(r#"=FILTER('O''Brien, $1'!$A$1:$A$2,'o''brien, $1'!A$1:A$2 <> "")"#);
    dv.ranges = vec![(1, 2, 1, 3), (3, 5, 3, 6)];
    let mut scan = ListMembership::new(&wb, 0, &dv);
    let value = Value::Text("乙".into());
    for (r, c, valid) in [(1, 2, true), (1, 3, false), (3, 5, true), (3, 6, false)] {
        assert_eq!(list_items_wb(&wb, 0, &dv, r, c), valid.then(|| vec!["甲".to_string(), "乙".to_string()]));
        assert_eq!(scan.contains(&value, r, c), valid.then_some(true));
        assert_eq!(validate_wb(&wb, 0, &dv, &value, r, c, |_, _, _| unreachable!()), valid);
    }
}

#[test]
fn structured_list_names_preserve_escaped_headers_and_target_rows() {
    let mut wb = book();
    let mut source = Sheet::new("O'Brien, 1");
    let headers = ["O'Brien", "OBrien", "#Data"];
    for (c, header) in headers.iter().enumerate() {
        put(&mut source, 0, c as u32, header);
    }
    for (c, pair) in [["明细甲", "明细乙"], ["近似甲", "近似乙"], ["代码甲", "代码乙"]].iter().enumerate() {
        put(&mut source, 1, c as u32, pair[0]);
        put(&mut source, 2, c as u32, pair[1]);
    }
    source.tables.push(crate::table::Table {
        name: "Sales".into(),
        display: "Sales".into(),
        range: (0, 0, 2, 2),
        columns: headers.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    });
    wb.sheets.push(source);
    wb.names.extend([
        ("Ids".into(), None, "=Sales[O''Brien]".into()),
        ("Selected".into(), None, "=UNIQUE(Sales[[#Data],[O''Brien]])".into()),
        ("Codes".into(), None, "=Sales['#Data]".into()),
        ("Line".into(), None, "=Sales[@[O''Brien]]".into()),
    ]);
    let check_lists = |wb: &Workbook| {
        for expr in ["=Ids", "=UNIQUE(Ids)", "=OFFSET(Ids,0,0)", "=Selected"] {
            check(wb, 0, expr, [&["明细甲", "明细乙"]; 2], ["近似甲", "近似乙"]);
        }
        check(wb, 0, "=Codes", [&["代码甲", "代码乙"]; 2], ["明细甲", "近似乙"]);
        check(wb, 0, "=Line", [&["明细甲"], &["明细乙"]], ["明细乙", "明细甲"]);
        assert!(ListMembership::new(wb, 0, &rule("=Ids")).shift_invariant);
        assert!(!ListMembership::new(wb, 0, &rule("=Line")).shift_invariant);
    };
    check_lists(&wb);
    assert!(crate::table::rename_table_column(&mut wb, "Sales", "O'Brien", "A1"));
    check_lists(&wb);
}

#[test]
fn offset_membership_tracks_target_position_and_reuses_fixed_sparse_sources() {
    let mut wb = book();
    wb.names.push(("LineNo".into(), None, "=ROW()-2".into()));
    wb.names.push(("RelativeList".into(), None, "=OFFSET($A1,0,0)".into()));
    for expr in [
        "=RelativeList",
        "=OFFSET($A$1,ROW()-2,0,1,1)",
        "=OFFSET($A$1,LineNo,0,1,1)",
        "=SORT(UNIQUE(OFFSET($A$1,ROW()-2,0,1,1)))",
    ] {
        check(&wb, 0, expr, [&["甲"], &["乙"]], ["乙", "甲"]);
    }
    wb.calc_manual = true;
    wb.sheets[0].set(0, 1, Cell {
        value: Value::Number(2.0), formula: Some("=1+2".into()),
    });
    check(&wb, 0, "=OFFSET($A$1,0,0,$B$1,1)", [&["甲", "乙"]; 2], ["丙", "丁"]);
    assert_eq!(wb.sheet(0).value(0, 1), Value::Number(2.0));
    assert!(wb.calc_manual);
    wb.sheets[0].set_formula_cache(0, 1, Value::Number(3.0));
    check(&wb, 0, "=OFFSET($A$1,0,0,$B$1,1)", [&["甲", "乙", "丙"]; 2], ["丁", "戊"]);
    put(&mut wb.sheets[0], 1_048_575, 0, "末行");
    let mut dv = rule("=OFFSET($A$1,0,0,COUNTA($A:$A),1)");
    dv.ranges[0].2 = 1_048_575;
    let mut pass = ListMembership::new(&wb, 0, &dv);
    assert!(pass.shift_invariant, "固定来源不能按目标逐行重算 COUNTA");
    assert_eq!(pass.contains(&Value::Text("乙".into()), 1, 2), Some(true));
    assert_eq!(pass.contains(&Value::Text("末行".into()), 1_048_575, 2), Some(false));
    let all = rule("=OFFSET($A:$A,0,0)");
    let first = cached_list_set_wb(&wb, 0, &all, 1, 2).unwrap();
    assert!(first.contains("末行"));
    let second = cached_list_set_wb(&wb, 0, &all, 2, 2).unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    put(&mut wb.sheets[0], 1_048_575, 0, "新末行");
    let changed = cached_list_set_wb(&wb, 0, &all, 2, 2).unwrap();
    assert!(changed.contains("新末行") && !changed.contains("末行"));
}

#[test]
fn wrapped_offset_names_shift_once_for_dropdown_edit_and_circle_pass() {
    let mut wb = book();
    wb.names.extend([
        ("RelativeList".into(), None, "=OFFSET($A1,0,0)".into()),
        ("Wrapped".into(), None, "=UNIQUE(RelativeList)".into()),
        ("OneCell".into(), None, "=$A1".into()),
        ("Fixed".into(), None, "=$A$1".into()),
        ("Forwarded".into(), None, "=OneCell".into()),
    ]);
    for expr in [
        "=UNIQUE(RelativeList)",
        "=SORT(Wrapped)",
        r#"=FILTER(RelativeList,RelativeList<>"")"#,
        "=UNIQUE(OneCell)",
        "=UNIQUE(OFFSET($A1,0,0))",
        "=IF(1,OFFSET($A1,0,0),$A$4)",
        "=IF(1,RelativeList,$A$1)",
        "=OFFSET(OneCell,0,0)",
        "=OFFSET(Forwarded,0,0)",
        "=OFFSET(录入!OneCell,0,0)",
    ] {
        check(&wb, 0, expr, [&["甲"], &["乙"]], ["乙", "甲"]);
    }
    let fixed = rule("=UNIQUE(OFFSET(Fixed,0,0))");
    assert!(ListMembership::new(&wb, 0, &fixed).shift_invariant);
    let moving = rule("=OFFSET(OneCell,0,0)");
    assert!(!ListMembership::new(&wb, 0, &moving).shift_invariant);
    // The nonblank shortcut applies only where both FILTER arguments still
    // point at the same cells. Reject mismatched rows even after a cache hit.
    let filter = rule(r#"=FILTER($A$1,$A1 <> "")"#);
    let mut scan = ListMembership::new(&wb, 0, &filter);
    let item = Value::Text("甲".into());
    assert_eq!(list_items_wb(&wb, 0, &filter, 1, 2).unwrap(), ["甲"]);
    assert_eq!(scan.contains(&item, 1, 2), Some(true));
    assert_eq!(list_items_wb(&wb, 0, &filter, 2, 2), None);
    assert_eq!(cached_list_set_wb(&wb, 0, &filter, 2, 2), None);
    assert_eq!(scan.contains(&item, 2, 2), None);
    assert_eq!(scan.contains(&item, 1, 2), Some(true));
    // Each range of the same rule starts at its own anchor. Revisit the
    // first column after moving right, with an unchanged OFFSET expression.
    wb.names.push(("Across".into(), None, "=A$1".into()));
    put(&mut wb.sheets[0], 0, 1, "右");
    let mut across = rule("=OFFSET(Across,0,0)");
    across.ranges = vec![(1, 2, 1, 3), (3, 5, 3, 6)];
    let mut scan = ListMembership::new(&wb, 0, &across);
    for (r, c, expected) in [(1, 2, "甲"), (1, 3, "右"), (3, 5, "甲"), (3, 6, "右")] {
        let v = Value::Text(expected.into());
        assert_eq!(list_items_wb(&wb, 0, &across, r, c).unwrap(), [expected]);
        assert_eq!(scan.contains(&v, r, c), Some(true));
        assert!(validate_wb(&wb, 0, &across, &v, r, c, |_, _, _| unreachable!()));
    }
    // A global definition must not capture the local name of the calling sheet.
    wb.names.push(("RelativeList".into(), Some(0), "=OFFSET($A3,0,0)".into()));
    check(&wb, 0, "=SORT(Wrapped)", [&["甲"], &["乙"]], ["丙", "丁"]);
    check(&wb, 0, "=SORT(RelativeList)", [&["丙"], &["丁"]], ["甲", "乙"]);
    for (r, value) in ["3", "1", "2"].into_iter().enumerate() {
        put(&mut wb.sheets[0], r as u32, 0, value);
    }
    wb.names.push(("Pair".into(), None, "=OFFSET($A1,0,0,2,1)".into()));
    check(&wb, 0, "=SORT(UNIQUE(Pair),1,-1)", [&["3", "1"], &["2", "1"]], ["2", "3"]);
    check(&wb, 0, "=SORT(SORT(Pair,1,-1))", [&["1", "3"], &["1", "2"]], ["2", "3"]);
}

#[test]
fn nested_offset_references_read_the_same_manual_caches_as_direct_sources() {
    let mut wb = book();
    wb.calc_manual = true;
    wb.sheets[0].set(0, 1, Cell {
        value: Value::Number(2.0), formula: Some("=1+2".into()),
    });
    wb.names.push(("ViaIf".into(), None, "=IF(1,OFFSET($A$1,0,0,$B$1,1),$A$4)".into()));
    let cases = [
        "=OFFSET($A$1,0,0,$B$1,1)",
        "=IF(1,OFFSET($A$1,0,0,$B$1,1),$A$4)",
        "=CHOOSE(1,OFFSET($A$1,0,0,$B$1,1),$A$4)",
        "=UNIQUE(ViaIf)",
    ];
    for expr in cases {
        check(&wb, 0, expr, [&["甲", "乙"]; 2], ["丙", "丁"]);
    }
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(2.0));
    assert!(wb.calc_manual);
    wb.sheets[0].set_formula_cache(0, 1, Value::Number(3.0));
    for expr in cases {
        check(&wb, 0, expr, [&["甲", "乙", "丙"]; 2], ["丁", "戊"]);
    }
}

#[test]
fn multiselect_copy_keeps_shifted_sources_and_uses_cached_array_conditions() {
    let mut wb = book();
    wb.calc_manual = true;
    for r in 0..3 {
        wb.sheets[0].set(r, 1, Cell {
            value: Value::Number(if r < 2 { 1.0 } else { 0.0 }),
            formula: Some("=1".into()),
        });
    }
    let mut rows = rule("=IF(1,OFFSET($A1,0,0),$A$4)");
    rows.multi_select = true;
    let mut filtered = rule("=FILTER($A$1:$A$3,$B$1:$B$3>0)");
    filtered.ranges = vec![(1, 3, 1, 3)];
    filtered.multi_select = true;
    wb.sheets[0].dv.extend([rows, filtered]);
    let (mut copy, count) = excel_multiselect_copy(&wb).unwrap();
    assert_eq!(count, 3);
    assert!(wb.calc_manual);
    copy.calc_manual = true;
    let choices = |book: &Workbook, r, c| {
        let dv = find(&book.sheets[0].dv, r, c).unwrap();
        list_items_wb(book, 0, dv, r, c).unwrap()
    };
    assert_eq!(choices(&copy, 1, 2), ["甲"]);
    assert_eq!(choices(&copy, 2, 2), ["乙"]);
    assert_eq!(choices(&copy, 1, 3), ["甲", "乙"]);
    let filtered = find(&copy.sheets[0].dv, 1, 3).unwrap();
    let v = Value::Text("丙".into());
    assert_eq!(ListMembership::new(&copy, 0, filtered).contains(&v, 1, 3), Some(false));
    copy.sheets[0].set_formula_cache(2, 1, Value::Number(1.0));
    assert_eq!(choices(&copy, 1, 3), ["甲", "乙", "丙"]);
}

#[test]
fn offset_empty_sources_differ_from_invalid_or_out_of_sheet_references() {
    let mut wb = book();
    put(&mut wb.sheets[0], 1_048_575, 16_383, "末格");
    check(&wb, 0, "=OFFSET($XFD$1048576,0,0)", [&["末格"]; 2], ["甲", "乙"]);
    for expr in ["=OFFSET($A$1,0,0,COUNTA($D:$D),1)", "=OFFSET($A$1,0,0,2,0)", "=OFFSET($D$1,0,0)"] {
        check(&wb, 0, expr, [&[], &[]], ["甲", "乙"]);
    }
    assert_eq!(eval_formula(&wb, 0, "ROWS(OFFSET($A$1,0,0,0,1))").display(), "#REF!");
    for expr in [
        "=OFFSET($A$1,-1,0)", "=OFFSET($A$1,0,-1)", "=OFFSET($A$1,0,0,-2,1)",
        "=OFFSET($XFD$1048576,1,0)", "=OFFSET($XFD$1048576,0,1)", "=OFFSET($A$1,1/0,0)",
    ] {
        let dv = rule(expr);
        assert!(list_items_wb(&wb, 0, &dv, 1, 2).is_none(), "{expr}");
        let v = Value::Text("甲".into());
        assert_eq!(ListMembership::new(&wb, 0, &dv).contains(&v, 1, 2), None, "{expr}");
        assert!(!validate_wb(&wb, 0, &dv, &v, 1, 2, |_, _, _| unreachable!()), "{expr}");
    }
}

#[test]
fn list_name_relative_axes_survive_fresh_and_patched_xlsx_with_fixed_cell_calls() {
    use crate::{formula::recalc_all_force, xlsx};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("validation-names.xlsx");
    let mut wb = book();
    put(&mut wb.sheets[0], 0, 1, "右甲");
    put(&mut wb.sheets[0], 1, 1, "右乙");
    let rules = [
        ("RelativeList", "$A1", ["甲", "甲", "乙", "乙"]),
        ("Across", "A$1", ["甲", "右甲", "甲", "右甲"]),
        ("Either", "A1", ["甲", "右甲", "乙", "右乙"]),
        ("Locked", "$A$1", ["甲"; 4]),
        ("LocalList", "$A1", ["甲", "甲", "乙", "乙"]),
    ];
    for (i, (name, address, _)) in rules.iter().enumerate() {
        let c = 2 + i as u32 * 2;
        wb.names.push((name.to_string(), (*name == "LocalList").then_some(0), format!("=OFFSET({address},0,0)")));
        let mut validation = rule(&format!("={name}"));
        validation.ranges = vec![(1, c, 2, c + 1), (5, c, 6, c + 1)];
        wb.sheets[0].dv.push(validation);
        crate::formula::set_formula(
            &mut wb.sheets[0], 9, c, &format!("={name}"), crate::formula::FValue::Empty,
        );
    }
    wb.sheets[0].dv_dirty = true;
    wb.names_dirty = true;
    for step in 0..=2 {
        recalc_all_force(&mut wb);
        for (i, (name, _, expected)) in rules.iter().enumerate() {
            let col = 2 + i as u32 * 2;
            let dv = find(&wb.sheet(0).dv, 1, col).unwrap();
            assert_eq!(dv.f1.trim_start_matches('='), *name);
            assert_eq!(wb.sheet(0).value(9, col), Value::Text("甲".into()), "step {step}, {name}");
            let mut scan = ListMembership::new(&wb, 0, dv);
            for start in [1, 5] {
                for (offset, want) in expected.iter().enumerate() {
                    let (r, c) = (start + offset as u32 / 2, col + offset as u32 % 2);
                    let items = list_items_wb(&wb, 0, dv, r, c).unwrap();
                    assert_eq!(items, [*want], "step {step} {name} at {r},{c} {:?}", wb.names);
                    for s in ["甲", "乙", "右甲", "右乙"] {
                        let v = Value::Text(s.into());
                        assert_eq!(scan.contains(&v, r, c), Some(s == *want), "{name} {r},{c}");
                        assert_eq!(
                            validate_wb(&wb, 0, dv, &v, r, c, |_, _, _| unreachable!()),
                            s == *want, "step {step} {name} at {r},{c}",
                        );
                    }
                }
            }
        }
        eprintln!("step={step} names={:?} validation passed for 5 names x 8 cells", wb.names);
        if step < 2 {
            if step == 1 {
                wb.names.push(("SecondaryName".into(), None, "42".into()));
                wb.names_dirty = true;
                wb.dirty = true;
            }
            xlsx::save_atomic(&path, &wb).unwrap();
            let xml = String::from_utf8(crate::fixups::read_part_file(&path, "xl/workbook.xml").unwrap()).unwrap();
            let doc = roxmltree::Document::parse(&xml).unwrap();
            assert!(doc.descendants().any(|n| n.is_element() && n.tag_name().name() == "definedName"
                && n.text() == Some(r#"OFFSET(CHOOSE(1,INDIRECT("$A$1"),!$A$1),0,0)"#)), "{xml}");
            wb = xlsx::load(&path).unwrap();
            assert_eq!(wb.names.len(), 5 + step);
        }
    }
}
