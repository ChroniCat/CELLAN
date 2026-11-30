use sheetcore::{Cell, Sheet, Value, Workbook, formula, table::Table, xlinks, xlsx};

fn number(value: f64) -> Cell {
    Cell {
        formula: None,
        value: Value::Number(value),
    }
}

#[test]
fn stale_xlsx_save_retains_new_sheet_and_cells_and_allows_save_as() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, number(1.0));
    wb.sheets[0].set(0, 1, number(2.0));
    let mut totals = Sheet::new("Totals");
    totals.set(0, 0, number(70.0));
    wb.sheets.push(totals);
    xlsx::save_atomic(&path, &wb).unwrap();

    let mut first = xlsx::load(&path).unwrap();
    let mut second = xlsx::load(&path).unwrap();
    second.sheets[0].set(0, 1, number(22.0));
    second.sheets[1].set(0, 0, number(77.0));
    let mut receipts = Sheet::new("Receipts");
    receipts.set(0, 0, number(3000.0));
    second.sheets.push(receipts);
    xlsx::save_atomic(&path, &second).unwrap();

    let committed = std::fs::read(&path).unwrap();
    first.sheets[0].set(0, 0, number(11.0));
    for result in [xlsx::save_atomic(&path, &first), xlsx::save(&path, &first)] {
        assert!(result.unwrap_err().to_string().contains("其他进程"));
        assert_eq!(std::fs::read(&path).unwrap(), committed);
    }
    let copy = dir.path().join("my-edits.xlsx");
    let receipt = xlsx::save_atomic_with_receipt(&copy, &first).unwrap();
    receipt.adopt_document(&mut first, &copy, true);
    assert_eq!(
        xlsx::load(&copy).unwrap().sheets[0].value(0, 0),
        Value::Number(11.0)
    );
    let recovered = xlsx::load(&copy).unwrap();
    assert_eq!(recovered.sheets.len(), 2);
    assert_eq!(recovered.sheets[0].value(0, 1), Value::Number(2.0));
    assert_eq!(recovered.sheets[1].value(0, 0), Value::Number(70.0));
    first.sheets[0].set(0, 0, number(12.0));
    xlsx::save_atomic(&copy, &first).unwrap();
    first.sheets[0].set(0, 0, number(13.0));
    xlsx::save_atomic(&copy, &first).unwrap();
    assert_eq!(
        xlsx::load(&copy).unwrap().sheets[0].value(0, 0),
        Value::Number(13.0)
    );
    assert_eq!(std::fs::read(path).unwrap(), committed);
}

#[test]
fn breaking_book_freezes_its_named_operand_and_preserves_numeric_table_headers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("years.xlsx");
    let mut wb = Workbook::new_blank();
    for (index, target, amount) in [(1, "Sarah's.xlsx", 100.0), (2, "actual.xlsx", 900.0)] {
        let mut book = xlinks::ExternalBook {
            index,
            target: target.into(),
            sheets: vec!["Ledger".into()],
            part: format!("xl/externalLinks/externalLink{index}.xml"),
            refreshed: true,
            ..Default::default()
        };
        book.cache.insert((0, 0, 0), Value::Number(amount));
        wb.links.push(book);
    }
    let sh = &mut wb.sheets[0];
    for (col, header, value) in [(0, "2024", 100.0), (1, "2025", 900.0)] {
        sh.set(
            0,
            col,
            Cell {
                value: Value::text(header),
                formula: None,
            },
        );
        sh.set(1, col, number(value));
    }
    sh.tables.push(Table {
        name: "Sales".into(),
        display: "Sales".into(),
        range: (0, 0, 1, 1),
        columns: vec!["2024".into(), "2025".into()],
        column_ids: vec![1, 2],
        ..Default::default()
    });
    sh.set(
        4,
        0,
        Cell {
            formula: Some("=SUM(CurrentYear)".into()),
            value: Value::Number(900.0),
        },
    );
    sh.set(
        4,
        1,
        Cell {
            formula: Some("=SUM(Sales[2025])+[2]Ledger!A1".into()),
            value: Value::Number(1800.0),
        },
    );
    sh.set(
        4,
        2,
        Cell {
            value: Value::Number(100.0),
            formula: Some("=PlanAmount".into()),
        },
    );
    wb.names
        .push(("CurrentYear".into(), None, "Sales[2025]".into()));
    wb.names.push((
        "PlanAmount".into(),
        None,
        "'[Sarah''s.xlsx]Ledger'!$A$1".into(),
    ));
    wb.names_dirty = true;
    assert_eq!(
        xlinks::raw_formula(&wb, "='[Sarah''s.xlsx]Ledger'!A1"),
        "='[1]Ledger'!A1"
    );
    assert_eq!(
        xlinks::display_formula(&wb, "='[1]Ledger'!A1"),
        "='[Sarah''s.xlsx]Ledger'!A1"
    );
    xlinks::break_link(&mut wb, 0);
    assert_eq!(wb.names[0].2, "Sales[2025]");
    assert_eq!(wb.names[1].2, "100");
    assert_eq!(
        wb.sheets[0].formula_of(4, 1),
        Some("=SUM(Sales[2025])+[1]Ledger!A1")
    );
    formula::recalc_all_force(&mut wb);
    xlsx::save_atomic(&path, &wb).unwrap();
    let back = xlsx::load(&path).unwrap();
    assert_eq!(back.links[0].target, "actual.xlsx");
    assert_eq!(back.sheets[0].value(4, 2), Value::Number(100.0));
    assert_eq!(
        formula::eval_cell(&back, 0, 4, 2),
        formula::FValue::Number(100.0)
    );
    assert_eq!(back.sheets[0].value(4, 0), Value::Number(900.0));
    assert_eq!(back.sheets[0].value(4, 1), Value::Number(1800.0));
    assert_eq!(
        formula::eval_cell(&back, 0, 4, 0),
        formula::FValue::Number(900.0)
    );
}
