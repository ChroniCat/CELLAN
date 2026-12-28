use super::{Table, expand_structured, expand_structured_at, rename_table_column};
use crate::formula::{deps::Deps, recalc_all_force, recalc_dirty};
use crate::model::{Cell, Sheet, Value, Workbook};
use crate::table_sync::TableIntent;
use crate::tx::{TxIntent, WorkbookTx};
use crate::undo::UndoStack;

fn sales(headers: &[&str], rows: u32) -> Workbook {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.name = "Input".into();
    for (c, header) in headers.iter().enumerate() {
        sh.set(0, c as u32, Cell { value: Value::text(*header), formula: None });
    }
    sh.tables.push(Table {
        name: "Sales".into(),
        display: "Sales".into(),
        range: (0, 0, rows, headers.len() as u32 - 1),
        columns: headers.iter().map(|s| s.to_string()).collect(),
        column_ids: (11..11 + headers.len() as u32).collect(),
        ..Table::default()
    });
    sh.tables_dirty = true;
    wb.sheets.push(Sheet::new("Summary"));
    wb
}

fn number(sheet: &mut Sheet, row: u32, col: u32, value: f64) {
    sheet.set(row, col, Cell { value: Value::Number(value), formula: None });
}

fn formula(sheet: &mut Sheet, row: u32, col: u32, body: &str) {
    sheet.set(row, col, Cell { value: Value::Empty, formula: Some(body.into()) });
}

fn rename_first(name: &str) -> TxIntent {
    rename_at(0, name)
}

fn rename_at(col_index: usize, name: &str) -> TxIntent {
    TxIntent::from_table(TableIntent::RenameColumn {
        sheet: 0,
        table_name: "Sales".into(),
        col_index,
        new_name: name.into(),
        header_style: None,
    })
}

fn rewritten(wb: &Workbook, old: &str, new: &str, body: &str, inside: bool) -> String {
    let mut wb = wb.clone();
    let si = usize::from(!inside);
    formula(&mut wb.sheets[si], 1, 1, &format!("={body}"));
    assert!(rename_table_column(&mut wb, "Sales", old, new));
    wb.sheets[si].formula_of(1, 1).unwrap().strip_prefix('=').unwrap().to_owned()
}

fn check_reopened(wb: &Workbook, check: impl Fn(&Workbook)) {
    let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    let dir = tempfile::tempdir_in(target).unwrap();
    let path = dir.path().join("structured.xlsx");
    crate::xlsx::save_atomic(&path, wb).unwrap();
    let mut reopened = crate::xlsx::load(&path).unwrap();
    check(&reopened);
    recalc_all_force(&mut reopened);
    check(&reopened);
}

#[test]
fn apostrophe_rename_binds_exact_column_after_undo_recalc_and_reopen() {
    let mut wb = sales(&["Amount", "OBrien", "Net"], 1);
    number(&mut wb.sheets[0], 1, 0, 100.0);
    number(&mut wb.sheets[0], 1, 1, 7.0);
    formula(&mut wb.sheets[0], 1, 2, "=[@Amount]");
    wb.sheets[0].tables[0]
        .calculated_columns
        .insert("Net".into(), "[@Amount]".into());
    for (r, f) in [
        "=SUM(Sales[Amount])",
        "=SUM(Sales[[#Data],[Amount]])",
        "=SUM(Sales[OBrien])",
        "=SUM(Sales[[Amount]:[OBrien]])",
    ]
    .into_iter()
    .enumerate()
    {
        formula(&mut wb.sheets[1], r as u32, 0, f);
    }
    assert!(WorkbookTx::execute(&mut wb, rename_first("obrien"), (0, 0, 0)).is_err());
    assert_eq!(wb.sheets[0].value(0, 0), Value::text("Amount"));
    assert_eq!(wb.sheets[0].formula_of(1, 2), Some("=[@Amount]"));
    assert_eq!(wb.sheets[1].formula_of(1, 0), Some("=SUM(Sales[[#Data],[Amount]])"));
    let mut history = UndoStack::new();
    let tx = WorkbookTx::execute(&mut wb, rename_first("O'Brien"), (0, 0, 0)).unwrap();
    history.push_tx(tx);
    let check = |wb: &Workbook| {
        let (input, summary) = (&wb.sheets[0], &wb.sheets[1]);
        assert_eq!(input.value(0, 0), Value::text("O'Brien"));
        assert_eq!(input.tables[0].column_ids, vec![11, 12, 13]);
        assert_eq!(input.tables[0].calculated_columns["Net"], "[@[O''Brien]]");
        assert_eq!(input.formula_of(1, 2), Some("=[@[O''Brien]]"));
        assert_eq!(input.value(1, 2), Value::Number(100.0));
        assert_eq!(summary.formula_of(0, 0), Some("=SUM(Sales[O''Brien])"));
        assert_eq!(summary.formula_of(1, 0), Some("=SUM(Sales[[#Data],[O''Brien]])"));
        assert_eq!(summary.formula_of(3, 0), Some("=SUM(Sales[[O''Brien]:[OBrien]])"));
        for (r, v) in [100.0, 100.0, 7.0, 107.0].into_iter().enumerate() {
            assert_eq!(summary.value(r as u32, 0), Value::Number(v));
        }
    };
    recalc_all_force(&mut wb);
    check(&wb);
    assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert!(!history.can_undo());
    assert_eq!(wb.sheets[0].value(0, 0), Value::text("Amount"));
    assert_eq!(wb.sheets[0].formula_of(1, 2), Some("=[@Amount]"));
    assert_eq!(wb.sheets[1].formula_of(1, 0), Some("=SUM(Sales[[#Data],[Amount]])"));
    assert!(history.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    recalc_all_force(&mut wb);
    check(&wb);
    check_reopened(&wb, check);

    let deps = Deps::build(&wb);
    let touched = deps.closure(&[(0, 1, 0)]);
    assert!(touched.contains(&(0, 1, 2)) && touched.contains(&(1, 1, 0)));
    assert!(!touched.contains(&(1, 2, 0)));
    number(&mut wb.sheets[0], 1, 0, 130.0);
    recalc_dirty(&mut wb, &deps, &[(0, 1, 0)]);
    assert_eq!(wb.sheets[0].value(1, 2), Value::Number(130.0));
    assert_eq!(wb.sheets[1].value(1, 0), Value::Number(130.0));
    assert_eq!(wb.sheets[1].value(2, 0), Value::Number(7.0));
    assert_eq!(wb.sheets[1].value(3, 0), Value::Number(137.0));
}

#[test]
fn named_table_columns_agree_in_reference_functions_and_value_contexts() {
    let mut wb = sales(&["O'Brien", "OBrien"], 2);
    for (r, amount) in [(1, 11.0), (2, 18.0)] {
        number(&mut wb.sheets[0], r, 0, amount);
        number(&mut wb.sheets[0], r, 1, 1000.0 + amount);
    }
    wb.names.extend([
        ("Ids".into(), None, "Sales[O''Brien]".into()),
        ("LocalIds".into(), Some(0), "Sales[O''Brien]".into()),
    ]);
    wb.names_dirty = true;
    for (col, name) in ["Ids", "Input!LocalIds"].iter().enumerate() {
        for (row, body) in [
            format!("=SUM({name})"), format!("=IF(ISREF({name}),AREAS({name}),0)"),
            format!("=SUM(OFFSET({name},0,0))"), format!("=ROWS({name})"),
        ].iter().enumerate() {
            formula(&mut wb.sheets[1], row as u32, col as u32, body);
        }
    }
    let check = |wb: &Workbook| {
        for col in 0..=1 {
            for (row, value) in [29.0, 1.0, 29.0, 2.0].into_iter().enumerate() {
                let sh = &wb.sheets[1];
                assert_eq!(sh.value(row as u32, col), Value::Number(value),
                    "{:?}", sh.formula_of(row as u32, col));
            }
        }
    };
    recalc_all_force(&mut wb);
    check(&wb);
    let mut undo = UndoStack::new();
    let tx = WorkbookTx::execute(&mut wb, rename_first("TotalAmount"), (0, 0, 0)).unwrap();
    undo.push_tx(tx);
    recalc_all_force(&mut wb);
    check(&wb);
    check_reopened(&wb, check);
    assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    recalc_all_force(&mut wb);
    check(&wb);
    let deps = Deps::build(&wb);
    number(&mut wb.sheets[0], 2, 0, 50.0);
    recalc_dirty(&mut wb, &deps, &[(0, 2, 0)]);
    for col in 0..=1 {
        for r in [0, 2] {
            assert_eq!(wb.sheet(1).value(r, col), Value::Number(61.0));
        }
    }
}

#[test]
fn area_and_escaped_header_stay_distinct_through_rename_and_reopen() {
    let mut wb = sales(&["#Data", "Amount"], 3);
    for row in 1..=3 {
        number(&mut wb.sheets[0], row, 0, f64::from(row));
        number(&mut wb.sheets[0], row, 1, f64::from(row) * 100.0);
    }
    let selector = "=SUM(Sales[#Data])";
    let column = "=SUM(Sales['#Data])";
    let compound = "=SUM(Sales[[#Data],['#Data]])";
    for (row, f) in [selector, column, compound].into_iter().enumerate() {
        formula(&mut wb.sheets[1], row as u32, 0, f);
    }
    let check = |wb: &Workbook, header: &str, single: &str, nested: &str| {
        let summary = &wb.sheets[1];
        assert_eq!(wb.sheets[0].value(0, 0), Value::text(header));
        assert_eq!(summary.formula_of(0, 0), Some(selector));
        assert_eq!(summary.formula_of(1, 0), Some(single));
        assert_eq!(summary.formula_of(2, 0), Some(nested));
        assert_eq!(summary.value(0, 0), Value::Number(606.0));
        assert_eq!(summary.value(1, 0), Value::Number(6.0));
        assert_eq!(summary.value(2, 0), Value::Number(6.0));
    };
    recalc_all_force(&mut wb);
    check(&wb, "#Data", column, compound);
    let mut history = UndoStack::new();
    let tx = WorkbookTx::execute(&mut wb, rename_first("Code"), (0, 0, 0)).unwrap();
    history.push_tx(tx);
    recalc_all_force(&mut wb);
    let renamed = |wb: &Workbook| {
        check(wb, "Code", "=SUM(Sales[Code])", "=SUM(Sales[[#Data],[Code]])")
    };
    renamed(&wb);
    check_reopened(&wb, renamed);
    assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    recalc_all_force(&mut wb);
    check(&wb, "#Data", column, compound);
    check_reopened(&wb, |wb| check(wb, "#Data", column, compound));
}

#[test]
fn selectors_and_literal_labels_keep_their_roles_in_inline_and_qualified_refs() {
    for (label, expected) in [
        ("#Data", "A2:B4"),
        ("#All", "A1:B4"),
        ("#Headers", "A1:B1"),
        ("#This Row", "A2:B2"),
        ("#Totals", "#REF!"),
        ("#数据", "#REF!"),
    ] {
        let wb = sales(&[label, "Amount"], 3);
        let rename = |text: &str, inside| rewritten(&wb, label, "Gross", text, inside);
        let area = format!("Sales[{label}]");
        let literal = format!("Sales['{label}]");
        let inline = format!("[@['{label}]]");
        let group = format!("Sales[[#Data],['{label}]:[Amount]]");
        let expand = |text: &str| expand_structured_at(&wb, 0, Some(1), Some(1), text);
        assert_eq!(expand(&area).as_deref(), Some(expected), "{area}");
        assert_eq!(expand(&literal).as_deref(), Some("A2:A4"));
        assert_eq!(expand(&inline).as_deref(), Some("A2"));
        assert_eq!(expand(&group).as_deref(), Some("A2:B4"));
        assert_eq!(rename(&area, true), area);
        assert_eq!(rename(&literal, false), "Sales[Gross]");
        assert_eq!(rename(&inline, true), "[@[Gross]]");
        assert_eq!(rename(&inline, false), inline);
        assert_eq!(rename(&group, false), "Sales[[#Data],[Gross]:[Amount]]");
    }
}

#[test]
fn cached_syntax_rebinds_headers_and_preserves_non_column_text() {
    let a = sales(&["O'Brien", "OBrien", "Ratio 1:2"], 3);
    let b = sales(&["OBrien", "O'Brien", "Ratio 1", "2"], 1);
    let formula = "SUM(Sales[[#Data],[O''Brien]])+SUM(Sales[Ratio 1:2])";
    for (wb, expected) in [
        (&a, "SUM(A2:A4)+SUM(C2:C4)"),
        (&b, "SUM(B2)+SUM(C2:D2)"),
        (&a, "SUM(A2:A4)+SUM(C2:C4)"),
    ] {
        assert_eq!(expand_structured(wb, 0, formula).as_deref(), Some(expected));
    }
    let sole = sales(&["O'Brien", "@收入"], 1);
    assert_eq!(
        expand_structured(&sole, 0, "SUM(Sales[[#Data],[O''Brien]])+SUM(Sales[OBrien])").as_deref(),
        Some("SUM(A2)+SUM(#REF!)")
    );
    assert_eq!(
        expand_structured_at(&sole, 0, Some(1), Some(0), "[@['@收入]]").as_deref(),
        Some("B2")
    );
    let rename = |text: &str| rewritten(&a, "O'Brien", "净价", text, true);
    let text = r#""Sales[O''Brien]"&'[Sales]Y'!A1&[1]Sheet1!A1&Other[O''Brien]&sALES[O''Brien]"#;
    assert_eq!(
        rename(text),
        r#""Sales[O''Brien]"&'[Sales]Y'!A1&[1]Sheet1!A1&Other[O''Brien]&sALES[净价]"#
    );
    for bad in ["Sales[O'Brien]", "Sales[[#未知],[O''Brien]]", "Sales[[O''Brien]"] {
        assert_eq!(rename(bad), bad);
    }
    assert_eq!(
        rewritten(&a, "OBrien", "Net", "LAMBDA([OBrien],OBrien+[@OBrien])", true),
        "LAMBDA([OBrien],OBrien+[@Net])"
    );
    let nested = "Sales[[#Data],[O''Brien]]";
    assert_eq!(rewritten(&a, "OBrien", "Net", nested, false), nested);
}

#[test]
fn legacy_colon_ranges_preserve_their_binding_across_header_renames() {
    // 改端点后与现有列重名，或另一列改名后占用旧区间的写法。
    for (third, index, target, interval, single) in [
        ("X:Tax", 0, "X", "[X]:[Tax]", "X:Tax"),
        ("Other", 2, "Amount:Tax", "[Amount]:[Tax]", "[Amount:Tax]"),
    ] {
        let mut wb = sales(&["Amount", "Tax", third, "Total"], 1);
        for (col, n) in [100.0, 7.0, 500.0].into_iter().enumerate() {
            number(&mut wb.sheets[0], 1, col as u32, n);
        }
        formula(&mut wb.sheets[0], 1, 3, "=SUM([@Amount:Tax])");
        formula(&mut wb.sheets[1], 0, 0, "=SUM(Sales[Amount:Tax])");
        formula(&mut wb.sheets[1], 1, 0, &format!("=SUM(Sales[{third}])"));
        let check = |book: &Workbook, range: &str, one: &str| {
            let (input, summary) = (&book.sheets[0], &book.sheets[1]);
            assert_eq!(input.formula_of(1, 3).unwrap(), format!("=SUM([@{range}])"));
            assert_eq!(summary.formula_of(0, 0).unwrap(), format!("=SUM(Sales[{range}])"));
            assert_eq!(summary.formula_of(1, 0).unwrap(), format!("=SUM(Sales[{one}])"));
            assert_eq!(input.value(1, 3), Value::Number(107.0));
            assert_eq!(summary.value(0, 0), Value::Number(107.0));
            assert_eq!(summary.value(1, 0), Value::Number(500.0));
        };
        recalc_all_force(&mut wb);
        check(&wb, "Amount:Tax", third);
        let mut history = UndoStack::new();
        let tx = WorkbookTx::execute(&mut wb, rename_at(index, target), (0, 0, 0)).unwrap();
        history.push_tx(tx);
        let renamed = |book: &Workbook| {
            assert_eq!(book.sheets[0].tables[0].columns[index], target);
            check(book, interval, single);
        };
        recalc_all_force(&mut wb);
        renamed(&wb);
        assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        recalc_all_force(&mut wb);
        check(&wb, "Amount:Tax", third);
        assert!(history.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        recalc_all_force(&mut wb);
        renamed(&wb);
        check_reopened(&wb, renamed);

        let deps = Deps::build(&wb);
        let touched = deps.closure(&[(0, 1, 2)]);
        assert!(touched.contains(&(1, 1, 0)));
        assert!(!touched.contains(&(1, 0, 0)) && !touched.contains(&(0, 1, 3)));
        number(&mut wb.sheets[0], 1, 2, 550.0);
        recalc_dirty(&mut wb, &deps, &[(0, 1, 2)]);
        assert_eq!(wb.sheets[1].value(1, 0), Value::Number(550.0));
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(107.0));
        assert_eq!(wb.sheets[0].value(1, 3), Value::Number(107.0));
    }

    let literal = sales(&["Amount", "Tax", "Amount:Tax"], 1);
    let both = "SUM(Sales[Amount:Tax])+SUM(Sales[[Amount]:[Tax]])";
    assert_eq!(
        rewritten(&literal, "Amount", "Cost", both, false),
        "SUM(Sales[Amount:Tax])+SUM(Sales[[Cost]:[Tax]])"
    );
    assert_eq!(
        rewritten(&literal, "Amount:Tax", "Fee", both, false),
        "SUM(Sales[Fee])+SUM(Sales[[Amount]:[Tax]])"
    );
    let range = sales(&["Amount", "Tax", "Other"], 1);
    let untouched = "SUM(Sales[Amount:Tax])+SUM(Elsewhere[Other:Tax])";
    assert_eq!(rewritten(&range, "Other", "Fee", untouched, false), untouched);
    assert_eq!(
        rewritten(&range, "Tax", "New", "Sales[amount : Tax]", false),
        "Sales[[amount] : [New]]"
    );
    assert_eq!(
        rewritten(&range, "Tax", "New", "Sales[Missing:Tax]", false),
        "Sales[Missing:Tax]"
    );
}

#[test]
fn renamed_edge_spaces_do_not_retarget_a_similar_column() {
    let mut wb = sales(&["Amount", "O'Brien", "Total"], 1);
    number(&mut wb.sheets[0], 1, 0, 100.0);
    number(&mut wb.sheets[0], 1, 1, 7.0);
    formula(&mut wb.sheets[0], 1, 2, "=[@Amount]");
    formula(&mut wb.sheets[1], 0, 0, "=SUM(Sales[Amount])");
    formula(&mut wb.sheets[1], 1, 0, "=SUM(Sales[O''Brien])");
    let mut history = UndoStack::new();
    let tx = WorkbookTx::execute(&mut wb, rename_first(" O'Brien "), (0, 0, 0)).unwrap();
    history.push_tx(tx);
    let check = |book: &Workbook| {
        let (input, summary) = (&book.sheets[0], &book.sheets[1]);
        assert_eq!(input.tables[0].columns[0], " O'Brien ");
        assert_eq!(input.formula_of(1, 2), Some("=[@[ O''Brien ]]"));
        assert_eq!(summary.formula_of(0, 0), Some("=SUM(Sales[[ O''Brien ]])"));
        assert_eq!(summary.formula_of(1, 0), Some("=SUM(Sales[O''Brien])"));
        assert_eq!(input.value(1, 2), Value::Number(100.0));
        assert_eq!(summary.value(0, 0), Value::Number(100.0));
        assert_eq!(summary.value(1, 0), Value::Number(7.0));
    };
    recalc_all_force(&mut wb);
    check(&wb);
    check_reopened(&wb, check);
    assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=SUM(Sales[Amount])"));
    assert_eq!(wb.sheets[1].value(0, 0), Value::Number(100.0));
    assert_eq!(wb.sheets[1].value(1, 0), Value::Number(7.0));
}
