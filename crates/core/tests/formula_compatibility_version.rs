use sheetcore::cell_shift_patch::CellShiftOverlay;
use sheetcore::formula::{self, FValue};
use sheetcore::{Value, Workbook, xlsx};

#[test]
fn nested_text_functions_use_the_same_position_units() {
    let mut wb = Workbook::new_blank();
    for (version, position) in [(1, 3.0), (2, 2.0)] {
        wb.compatibility_version = version;
        for (formula, expected) in [
            (r#"=MID("😀A",LEN("😀")+1,1)"#, FValue::text("A")),
            (r#"=REPLACE("😀A",LEN("😀")+1,1,"B")"#, FValue::text("😀B")),
            (r#"=FIND("A","😀A")=LEN("😀")+1"#, FValue::Bool(true)),
            (r#"=SEARCH("a","😀A")=LEN("😀")+1"#, FValue::Bool(true)),
            (r#"=FIND("A","😀A",LEN("😀")+1)"#, FValue::number(position)),
            (r#"=SEARCH("a","😀A",LEN("😀")+1)"#, FValue::number(position)),
            (r#"=SEARCH("?A","😀A")"#, FValue::number(position - 1.0)),
            (r#"=ISNUMBER(SEARCH("??A","😀A"))"#, FValue::Bool(version == 1)),
            (r#"=MID("文😀️A",FIND("️","文😀️A"),1)"#, FValue::text("️")),
            (r#"=REPLACE("😀",LEN("😀")+1,0,"!")"#, FValue::text("😀!")),
            (r#"=SEARCH("~?","😀?",LEN("😀")+1)"#, FValue::number(position)),
        ] {
            assert_eq!(formula::eval_formula(&wb, 0, formula), expected, "v{version} {formula}");
        }
    }
}

#[test]
fn legacy_surrogate_halves_survive_references_and_an_xlsx_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let mut wb = Workbook::new_blank();
    wb.compatibility_version = 1;
    let formulas = [
        r#"=MID("😀",1,1)"#, r#"=MID("😀",2,1)"#, "=A1&A2", "=UNICODE(A1)", "=UNICODE(A2)",
        "=EXACT(A1,A2)", r#"=FIND(A2,"😀A")"#, r#"=REPLACE("😀",2,1,A2)"#,
        r#"=EXACT(A1,"�")"#, r#"=EXACT(A1,"_xD83D_")"#,
        "=CONCAT(A1,A2)", "=CONCATENATE(A1,A2)", r#"=TEXTJOIN("",FALSE,A1:A2)"#,
    ];
    for (row, f) in formulas.iter().enumerate() {
        formula::set_formula(&mut wb.sheets[0], row as u32, 0, f, FValue::Empty);
    }
    formula::recalc_all_force(&mut wb);
    let path = dir.path().join("surrogates.xlsx");
    xlsx::save_atomic(&path, &wb).unwrap();
    let xml = String::from_utf8(sheetcore::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
    assert!(xml.contains("<v>_xD83D_</v>") && xml.contains("<v>_xDE00_</v>"));
    for book in [wb, xlsx::load(&path).unwrap()] {
        for (row, unit) in [(0, 0xd83d), (1, 0xde00)] {
            let val = book.sheets[0].value(row, 0);
            let Value::Text(t) = &val else { panic!("expected text") };
            assert_eq!(t.unpaired_units(), Some(&[unit][..]));
            let wire = sheetcore::sync::ValueWire::from(&val);
            let json = serde_json::to_vec(&wire).unwrap();
            let copy: sheetcore::sync::ValueWire = serde_json::from_slice(&json).unwrap();
            assert_eq!(Value::from(&copy), val);
            use sheetcore::sync::{decode_msg_compact, encode_msg_compact, Msg, Op};
            let op = Op { sheet: 0, row, col: 0, value: wire, formula: None, ts: 1, site: 1 };
            let legacy_json = serde_json::to_value(&op).unwrap();
            assert_eq!(legacy_json["value"]["Text"], "�");
            assert_eq!(legacy_json["utf16"][0], unit);
            let encoded = encode_msg_compact(&Msg::Snapshot { ops: vec![op] });
            assert_eq!(encoded[0], 0); // Older compact readers also accept the JSON frame.
            let Some(Msg::Snapshot { ops }) = decode_msg_compact(&encoded) else { panic!("invalid snapshot") };
            assert_eq!(Value::from(&ops[0].value), val);
        }
        let expected = [
            Value::text("😀"), Value::Error(formula::ErrKind::Value), Value::Number(56832.0),
            Value::Bool(false), Value::Number(2.0), Value::text("😀"), Value::Bool(false), Value::Bool(false),
            Value::text("😀"), Value::text("😀"), Value::text("😀"),
        ];
        for (i, val) in expected.into_iter().enumerate() {
            assert_eq!(book.sheets[0].value((i + 2) as u32, 0), val, "{}", formulas[i + 2]);
        }
    }
}

#[test]
fn text_positions_use_the_workbook_version_in_recalculation_snapshots_and_saved_files() {
    let dir = tempfile::tempdir().unwrap();
    let formula = "=LEN(\"A😀️\")"; // A, one supplementary character, one variation selector.
    for (version, length) in [(1, 4.0), (2, 3.0), (3, 3.0)] {
        let path = dir.path().join(format!("v{version}.xlsx"));
        let mut source = Workbook::new_blank();
        source.compatibility_version = version;
        formula::set_formula(&mut source.sheets[0], 0, 0, formula, FValue::Number(-1.0));
        let nested = r#"=MID("😀A",LEN("😀")+1,1)"#;
        formula::set_formula(&mut source.sheets[0], 1, 0, nested, FValue::Empty);
        xlsx::save_atomic(&path, &source).unwrap();
        let xml = String::from_utf8(sheetcore::fixups::read_part_file(&path, "xl/workbook.xml").unwrap()).unwrap();
        if version == 1 {
            assert!(!xml.contains("workbookCompatibilityVersion"));
        } else {
            assert!(xml.contains(&format!("setVersion=\"{version}\"")));
        }

        let mut book = xlsx::load(&path).unwrap();
        assert_eq!(book.compatibility_version, version);
        let snapshot = sheetcore::sync::calc_snapshot_workbook(&book);
        assert_eq!(formula::eval_formula(&snapshot, 0, formula), FValue::Number(length));
        assert_eq!(formula::eval_formula(&snapshot, 0, nested), FValue::text("A"));
        let mut guest = book.clone();
        guest.compatibility_version = if version == 1 { 2 } else { 1 };
        assert!(CellShiftOverlay::capture(&book).apply_to(&mut guest));
        assert_eq!(guest.compatibility_version, version);
        assert_eq!(formula::eval_formula(&guest, 0, nested), FValue::text("A"));

        formula::recalc_all_force(&mut book);
        assert_eq!(book.sheets[0].value(0, 0), Value::Number(length));
        let copy = dir.path().join(format!("copy-{version}.xlsx"));
        xlsx::save_atomic(&copy, &book).unwrap();
        let saved = xlsx::load(&copy).unwrap();
        assert_eq!(saved.compatibility_version, version);
        assert_eq!(saved.sheets[0].value(0, 0), Value::Number(length));
        assert_eq!(saved.sheets[0].value(1, 0), Value::text("A"));
    }
}
