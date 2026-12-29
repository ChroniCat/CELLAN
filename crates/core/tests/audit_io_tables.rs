//! Wave 1 regression tests for Formula I/O, Structured Tables, Prefixes,
//! Dynamic Array Metadata, and BIFF8 (.xls) Formula Serialization:
//! - PIU-2: Scalar-returning dynamic-array / array-expression `cm="1"` + `t="array"` + `xl/metadata.xml`
//! - PIU-3: `normalize_formula` preserves whole-column `A:A`, protects `Table1[Jan:Mar]` & `YTD:ZZZ`
//! - PIU-4: Empty table brackets `Table1[]` and `find_table_data_range` helper
//! - PIU-5: `_xlfn.`/`_xlpm.` prefixing in `<definedName>`, `<cfRule>`, `<dataValidation>`, `<calculatedColumnFormula>`
//! - PIU-7: `_xleta.` / `_xleta._xlfn.` round-trip for GROUPBY/PIVOTBY reducers
//! - PIU-11: `LET`/`LAMBDA` built-in call vs parameter shadowing & `Sheet1!x`
//! - PIU-13: BIFF8 `.xls` missing Ftab functions, `_xlfn._xlws.` FILTER/SORT, UTF-16LE NAME records,
//!           whole-col/row clamping, and Reference-class (`0x24`/`0x25`/`0x21`/`0x22`) tokens
//! - PIU-18b: Table column names containing colons (`Table1[Ratio 1:2]`)

use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Cfvo, CfvoKind};
use sheetcore::dv::{DataValidation, DvKind, DvOp};
use sheetcore::formula::{eval_formula, parse, FValue};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::table::{expand_structured, find_table_data_range, parse_table_xml, table_xml, Table};
use sheetcore::xls_formula::{name_record, BookSheets, Compiler, Externs, NameSpace};
use sheetcore::{add_fn_prefixes, normalize_formula, patch, xls_write, xlsx};
use std::io::Read;

fn read_zip_part(path: &std::path::Path, entry: &str) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(f).ok()?;
    let mut part = zip.by_name(entry).ok()?;
    let mut s = String::new();
    part.read_to_string(&mut s).ok()?;
    Some(s)
}

fn cell_tag<'a>(sheet_xml: &'a str, addr: &str) -> &'a str {
    let needle = format!("<c r=\"{addr}\"");
    let start = sheet_xml
        .find(&needle)
        .unwrap_or_else(|| panic!("cell {addr} not found in sheet XML:\n{sheet_xml}"));
    let end = sheet_xml[start..]
        .find("</c>")
        .map(|i| start + i + 4)
        .unwrap_or_else(|| panic!("unterminated cell {addr}"));
    &sheet_xml[start..end]
}

// ---------------------------------------------------------------------------
// PIU-2: Dynamic array metadata (cm="1", t="array", metadata.xml) on fresh & delta saves
// ---------------------------------------------------------------------------

#[test]
fn piu2_fresh_save_marks_scalar_dynamic_and_keeps_plain_scalar_clean() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("piu2_fresh.xlsx");

    let mut wb = Workbook::new_blank();
    {
        let s = &mut wb.sheets[0];
        s.set(0, 0, Cell { value: Value::Text("x".into()), formula: None });
        s.set(1, 0, Cell { value: Value::Text("y".into()), formula: None });
        s.set(2, 0, Cell { value: Value::Text("x".into()), formula: None });

        s.set(0, 1, Cell { value: Value::Text("y".into()), formula: None });
        s.set(1, 1, Cell { value: Value::Text("y".into()), formula: None });
        s.set(2, 1, Cell { value: Value::Text("z".into()), formula: None });

        s.set(0, 2, Cell { value: Value::Number(10.0), formula: None });
        s.set(1, 2, Cell { value: Value::Number(20.0), formula: None });
        s.set(2, 2, Cell { value: Value::Number(30.0), formula: None });

        s.set(0, 3, Cell { value: Value::Number(2.0), formula: None });
        s.set(1, 3, Cell { value: Value::Number(3.0), formula: None });
        s.set(2, 3, Cell { value: Value::Number(4.0), formula: None });

        s.set(0, 4, Cell { value: Value::Text("x".into()), formula: None });

        // Dynamic / array-expression scalar formulas -> MUST get cm="1" and t="array" ref="<cell>"
        s.set(0, 5, Cell { value: Value::Empty, formula: Some("=SUM(IF(A1:A3=\"x\",C1:C3))".into()) }); // F1
        s.set(1, 5, Cell { value: Value::Empty, formula: Some("=SUM(D1:D3*C1:C3)".into()) }); // F2
        s.set(2, 5, Cell { value: Value::Empty, formula: Some("=XLOOKUP(1,(A1:A3=\"x\")*(B1:B3=\"y\"),C1:C3)".into()) }); // F3
        s.set(3, 5, Cell { value: Value::Empty, formula: Some("=FILTER(A1:A3,C1:C3>999,\"none\")".into()) }); // F4
        s.set(4, 5, Cell { value: Value::Empty, formula: Some("=COUNTA(UNIQUE(A1:A3))".into()) }); // F5

        // Plain scalar formulas -> MUST NOT get cm="1" or t="array"
        s.set(0, 6, Cell { value: Value::Empty, formula: Some("=SUM(C1:C3)".into()) }); // G1
        s.set(1, 6, Cell { value: Value::Empty, formula: Some("=VLOOKUP(E1,A1:C3,3,FALSE)".into()) }); // G2
        s.set(2, 6, Cell { value: Value::Empty, formula: Some("=XLOOKUP(\"y\",A1:A3,C1:C3)".into()) }); // G3
    }
    sheetcore::formula::recalc_all(&mut wb);
    xlsx::save(&path, &wb).expect("fresh save failed");

    let meta = read_zip_part(&path, "xl/metadata.xml");
    assert!(meta.is_some(), "xl/metadata.xml must be emitted for scalar dynamic formulas");
    assert!(
        meta.unwrap().contains("XLDAPR"),
        "xl/metadata.xml must declare XLDAPR dynamic array metadata"
    );

    let sheet_xml = read_zip_part(&path, "xl/worksheets/sheet1.xml").unwrap();
    for addr in ["F1", "F2", "F3", "F4", "F5"] {
        let tag = cell_tag(&sheet_xml, addr);
        assert!(tag.contains("cm=\"1\""), "{addr} missing cm=\"1\": {tag}");
        let want_ref = format!("<f t=\"array\" ref=\"{addr}\">");
        assert!(tag.contains(&want_ref), "{addr} missing {want_ref}: {tag}");
    }
    for addr in ["G1", "G2", "G3"] {
        let tag = cell_tag(&sheet_xml, addr);
        assert!(!tag.contains("cm=\""), "{addr} should NOT have cm attr: {tag}");
        assert!(!tag.contains("t=\"array\""), "{addr} should NOT have t=\"array\": {tag}");
    }

    // Reload round-trip must preserve formulas and evaluated values cleanly
    let mut back = xlsx::load(&path).expect("reload failed");
    sheetcore::formula::recalc_all(&mut back);
    assert_eq!(back.sheet(0).value(0, 5), Value::Number(40.0));
    assert_eq!(back.sheet(0).value(1, 5), Value::Number(200.0));
    assert_eq!(back.sheet(0).value(2, 5), Value::Number(10.0));
    assert_eq!(back.sheet(0).value(3, 5), Value::Text("none".into()));
    assert_eq!(back.sheet(0).value(4, 5), Value::Number(2.0));
}

#[test]
fn piu2_delta_save_adds_and_removes_dynamic_meta_on_scalar_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("piu2_delta.xlsx");

    // 1. Start with a plain workbook (no dynamic formulas, no xl/metadata.xml)
    let mut wb = Workbook::new_blank();
    {
        let s = &mut wb.sheets[0];
        s.set(0, 0, Cell { value: Value::Text("x".into()), formula: None });
        s.set(1, 0, Cell { value: Value::Text("y".into()), formula: None });
        s.set(2, 0, Cell { value: Value::Text("x".into()), formula: None });
        s.set(0, 2, Cell { value: Value::Number(10.0), formula: None });
        s.set(1, 2, Cell { value: Value::Number(20.0), formula: None });
        s.set(2, 2, Cell { value: Value::Number(30.0), formula: None });
        s.set(0, 4, Cell { value: Value::Number(1.0), formula: None });
    }
    xlsx::save(&path, &wb).expect("initial save failed");
    assert!(read_zip_part(&path, "xl/metadata.xml").is_none());

    // 2. Reload, edit E1 (existing cell) AND E2 (brand-new cell) to scalar dynamic formulas, delta-save
    let mut wb2 = xlsx::load(&path).expect("reload failed");
    wb2.sheets[0].set(
        0,
        4,
        Cell {
            value: Value::Empty,
            formula: Some("=SUM(IF(A1:A3=\"x\",C1:C3))".into()),
        },
    );
    wb2.sheets[0].set(
        1,
        4,
        Cell {
            value: Value::Empty,
            formula: Some("=COUNTA(UNIQUE(A1:A3))".into()),
        },
    );
    sheetcore::formula::recalc_all(&mut wb2);
    xlsx::save(&path, &wb2).expect("delta save 1 failed");

    assert!(
        read_zip_part(&path, "xl/metadata.xml").is_some(),
        "delta save must create xl/metadata.xml"
    );
    let sheet_xml = read_zip_part(&path, "xl/worksheets/sheet1.xml").unwrap();
    for addr in ["E1", "E2"] {
        let tag = cell_tag(&sheet_xml, addr);
        assert!(tag.contains("cm=\"1\""), "delta {addr} missing cm=\"1\": {tag}");
        assert!(
            tag.contains(&format!("<f t=\"array\" ref=\"{addr}\">")),
            "delta {addr} missing t=\"array\": {tag}"
        );
    }

    // 3. Reload, convert E1 back to plain scalar formula =SUM(C1:C3), delta-save
    let mut wb3 = xlsx::load(&path).expect("reload 2 failed");
    wb3.sheets[0].set(
        0,
        4,
        Cell {
            value: Value::Empty,
            formula: Some("=SUM(C1:C3)".into()),
        },
    );
    sheetcore::formula::recalc_all(&mut wb3);
    xlsx::save(&path, &wb3).expect("delta save 2 failed");

    let sheet_xml2 = read_zip_part(&path, "xl/worksheets/sheet1.xml").unwrap();
    let e1 = cell_tag(&sheet_xml2, "E1");
    assert!(!e1.contains("cm=\""), "E1 reverted to plain scalar must drop cm: {e1}");
    assert!(!e1.contains("t=\"array\""), "E1 reverted to plain scalar must drop t=\"array\": {e1}");
    let e2 = cell_tag(&sheet_xml2, "E2");
    assert!(e2.contains("cm=\"1\""), "E2 must retain cm=\"1\": {e2}");
}

// ---------------------------------------------------------------------------
// PIU-3: Whole-column references preserved verbatim; brackets & >XFD untouched
// ---------------------------------------------------------------------------

#[test]
fn piu3_normalize_preserves_whole_columns_and_protects_brackets_and_non_cols() {
    assert_eq!(normalize_formula("=SUM(A:A)"), "=SUM(A:A)");
    assert_eq!(normalize_formula("=SUM($A:$C)"), "=SUM($A:$C)");
    assert_eq!(
        normalize_formula("=_xlfn.XLOOKUP(A1,A:A,B:B)"),
        "=XLOOKUP(A1,A:A,B:B)"
    );
    assert_eq!(normalize_formula("=SUM(Table1[Jan:Mar])"), "=SUM(Table1[Jan:Mar])");
    assert_eq!(normalize_formula("=SUM(YTD:ZZZ)"), "=SUM(YTD:ZZZ)");
    assert_eq!(normalize_formula("=SUM(XFE:XFF)"), "=SUM(XFE:XFF)");

    // Parser expands valid whole-column XFD:XFD (col 16383), while >XFD (XFE:XFE, YTD:ZZZ) is not treated as a whole-col range
    match parse("SUM(XFD:XFD)").unwrap() {
        sheetcore::formula::Node::Func(_, args) => match &args[0] {
            sheetcore::formula::Node::Range(a, b) => {
                assert_eq!((a.row, a.col, b.row, b.col), (0, 16383, 1_048_575, 16383));
            }
            other => panic!("expected Range for XFD:XFD, got {other:?}"),
        },
        other => panic!("expected Func, got {other:?}"),
    }
    assert!(
        !matches!(
            parse("SUM(XFE:XFE)"),
            Ok(sheetcore::formula::Node::Func(_, ref args))
                if matches!(args.first(), Some(sheetcore::formula::Node::Range(..)))
        ),
        "XFE:XFE exceeds XFD and must not expand to a whole-column Range"
    );
    assert!(
        !matches!(
            parse("SUM(YTD:ZZZ)"),
            Ok(sheetcore::formula::Node::Func(_, ref args))
                if matches!(args.first(), Some(sheetcore::formula::Node::Range(..)))
        ),
        "YTD:ZZZ exceeds XFD and must not expand to a whole-column Range"
    );

    // Full .xlsx save + reload preserves `=SUM(A:A)` verbatim and evaluates properly
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("piu3_whole_col.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Number(25.0), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=SUM(A:A)".into()) });
    sheetcore::formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(35.0));

    xlsx::save(&path, &wb).unwrap();
    let sheet_xml = read_zip_part(&path, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet_xml.contains("<f>SUM(A:A)</f>"),
        "saved XML must keep SUM(A:A) verbatim:\n{sheet_xml}"
    );
    let mut back = xlsx::load(&path).unwrap();
    assert_eq!(back.sheets[0].formula_of(0, 1), Some("=SUM(A:A)"));
    sheetcore::formula::recalc_all(&mut back);
    assert_eq!(back.sheets[0].value(0, 1), Value::Number(35.0));
}

// ---------------------------------------------------------------------------
// PIU-4 & PIU-18b: Table1[], find_table_data_range, and colons in column names
// ---------------------------------------------------------------------------

#[test]
fn piu4_empty_table_brackets_and_find_table_data_range() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sheet1".into();
    let mut s2 = Sheet::new("DataSheet");
    s2.tables.push(Table {
        name: "SalesTbl".into(),
        display: "SalesDisplay".into(),
        range: (1, 0, 5, 2), // A2:C6 (header row 2, data rows 3..5, totals row 6)
        columns: vec!["Item".into(), "Qty".into(), "Amt".into()],
        header_row: true,
        totals_row: true,
        ..Default::default()
    });
    // Populate data rows 2..=4 (0-based)
    s2.set(2, 1, Cell { value: Value::Number(2.0), formula: None });
    s2.set(2, 2, Cell { value: Value::Number(100.0), formula: None });
    s2.set(3, 1, Cell { value: Value::Number(3.0), formula: None });
    s2.set(3, 2, Cell { value: Value::Number(200.0), formula: None });
    s2.set(4, 1, Cell { value: Value::Number(5.0), formula: None });
    s2.set(4, 2, Cell { value: Value::Number(300.0), formula: None });
    // Totals row 5 should NOT be included in #Data / Table[]
    s2.set(5, 2, Cell { value: Value::Number(9999.0), formula: None });
    wb.sheets.push(s2);

    // Table1[] expands to #Data across all columns
    assert_eq!(
        expand_structured(&wb, 1, "SUM(SalesTbl[])").as_deref(),
        Some("SUM(A3:C5)")
    );
    assert_eq!(
        expand_structured(&wb, 0, "SUM(salestbl[])").as_deref(),
        Some("SUM('DataSheet'!A3:C5)")
    );
    assert_eq!(eval_formula(&wb, 1, "=SUM(SalesTbl[])"), FValue::Number(610.0));
    assert_eq!(eval_formula(&wb, 0, "=SUM(SalesTbl[])"), FValue::Number(610.0));

    // Helper for Wave 2 bare Table1 resolution (case-insensitive on name and display)
    assert_eq!(find_table_data_range(&wb, "salestbl"), Some((1, (2, 0, 4, 2))));
    assert_eq!(find_table_data_range(&wb, "SALESDISPLAY"), Some((1, (2, 0, 4, 2))));
    assert_eq!(find_table_data_range(&wb, "NoSuchTable"), None);

    // Table with no data rows returns None
    wb.sheets[0].tables.push(Table {
        name: "EmptyTbl".into(),
        display: "EmptyTbl".into(),
        range: (0, 0, 0, 1),
        columns: vec!["A".into(), "B".into()],
        header_row: true,
        totals_row: false,
        ..Default::default()
    });
    assert_eq!(find_table_data_range(&wb, "EmptyTbl"), None);
}

#[test]
fn piu18b_table_column_name_with_colon_resolves_directly() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].tables.push(Table {
        name: "T1".into(),
        display: "T1".into(),
        range: (0, 0, 3, 2),
        columns: vec!["Ratio 1:2".into(), "Note".into(), "Amt".into()],
        header_row: true,
        totals_row: false,
        ..Default::default()
    });
    wb.sheets[0].set(1, 0, Cell { value: Value::Number(10.0), formula: None });
    wb.sheets[0].set(2, 0, Cell { value: Value::Number(20.0), formula: None });
    wb.sheets[0].set(3, 0, Cell { value: Value::Number(30.0), formula: None });
    wb.sheets[0].set(1, 2, Cell { value: Value::Number(5.0), formula: None });
    wb.sheets[0].set(2, 2, Cell { value: Value::Number(6.0), formula: None });
    wb.sheets[0].set(3, 2, Cell { value: Value::Number(7.0), formula: None });

    assert_eq!(
        expand_structured(&wb, 0, "SUM(T1[Ratio 1:2])").as_deref(),
        Some("SUM(A2:A4)")
    );
    assert_eq!(eval_formula(&wb, 0, "=SUM(T1[Ratio 1:2])"), FValue::Number(60.0));

    // Bracketed column-range syntax still works when spanning from a colon-named column
    assert_eq!(
        expand_structured(&wb, 0, "SUM(T1[[Ratio 1:2]:[Amt]])").as_deref(),
        Some("SUM(A2:C4)")
    );
    assert_eq!(
        eval_formula(&wb, 0, "=SUM(T1[[Ratio 1:2]:[Amt]])"),
        FValue::Number(78.0)
    );
}

// ---------------------------------------------------------------------------
// PIU-5: _xlfn./_xlpm. prefixes in definedName, cfRule, dataValidation, calculatedColumnFormula
// ---------------------------------------------------------------------------

#[test]
fn piu5_metadata_formulas_emit_xlfn_and_xlpm_prefixes() {
    // 1. Conditional Formatting XML
    let cf_block = CfBlock {
        ranges: vec![(0, 0, 5, 0)],
        rules: vec![
            CfRule {
                kind: CfKind::Expr {
                    formula: "=ISFORMULA(A1)".into(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            },
            CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Between,
                    a: "=XLOOKUP(A1,B1:B5,C1:C5)".into(),
                    b: "=MAXIFS(C1:C5,B1:B5,\">0\")".into(),
                    dxf: 1,
                },
                stop: false,
                priority: 2,
            },
            CfRule {
                kind: CfKind::Scale {
                    points: vec![
                        (
                            Cfvo {
                                exclusive: false,
                                kind: CfvoKind::Formula,
                                val: 0.0,
                                formula: "=MINIFS(A1:A5,B1:B5,\">0\")".into(),
                            },
                            [255, 0, 0],
                        ),
                        (Cfvo::max(), [0, 255, 0]),
                    ],
                },
                stop: false,
                priority: 3,
            },
        ],
        pivot: false,
    };
    let cf_xml = patch::cf_blocks_xml(&[cf_block]);
    assert!(cf_xml.contains("<formula>_xlfn.ISFORMULA(A1)</formula>"), "{cf_xml}");
    assert!(cf_xml.contains("<formula>_xlfn.XLOOKUP(A1,B1:B5,C1:C5)</formula>"), "{cf_xml}");
    assert!(
        cf_xml.contains("<formula>_xlfn.MAXIFS(C1:C5,B1:B5,&quot;&gt;0&quot;)</formula>"),
        "{cf_xml}"
    );
    assert!(
        cf_xml.contains("val=\"_xlfn.MINIFS(A1:A5,B1:B5,&quot;&gt;0&quot;)\""),
        "{cf_xml}"
    );

    // 2. Data Validation XML
    let dv_rule = DataValidation {
        ranges: vec![(0, 3, 5, 3)],
        kind: DvKind::Custom,
        op: DvOp::Between,
        f1: "=XOR(D1>0,D2>0)".into(),
        f2: "=ISFORMULA(D1)".into(),
        ..Default::default()
    };
    let dv_out = patch::dv_xml(&[dv_rule]);
    assert!(
        dv_out.contains("<formula1>_xlfn.XOR(D1&gt;0,D2&gt;0)</formula1>"),
        "{dv_out}"
    );
    assert!(
        dv_out.contains("<formula2>_xlfn.ISFORMULA(D1)</formula2>"),
        "{dv_out}"
    );

    // 3. Table <calculatedColumnFormula> round-trip
    let tbl = Table {
        name: "Sales".into(),
        display: "Sales".into(),
        range: (0, 0, 3, 1),
        columns: vec!["Key".into(), "LookedUp".into()],
        calculated_columns: [(
            "LookedUp".into(),
            "=XLOOKUP([@Key],Sheet2!$A$1:$A$5,Sheet2!$B$1:$B$5)".into(),
        )]
        .into(),
        ..Default::default()
    };
    let txml = table_xml(&tbl, 1);
    assert!(
        txml.contains("<calculatedColumnFormula>_xlfn.XLOOKUP([@Key],Sheet2!$A$1:$A$5,Sheet2!$B$1:$B$5)</calculatedColumnFormula>"),
        "{txml}"
    );
    let parsed_tbl = parse_table_xml(&txml).expect("table roundtrip parse");
    assert_eq!(
        parsed_tbl.calculated_columns.get("LookedUp").map(String::as_str),
        Some("XLOOKUP([@Key],Sheet2!$A$1:$A$5,Sheet2!$B$1:$B$5)")
    );

    // 4. <definedName> in fresh save AND patch::write_user_names
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("piu5_names.xlsx");
    let mut wb = Workbook::new_blank();
    wb.names.push(("DoubleFn".into(), None, "=LAMBDA(x,x*2)".into()));
    wb.names.push(("LookFn".into(), Some(0), "=XLOOKUP(A1,B1:B5,C1:C5)".into()));
    xlsx::save(&path, &wb).unwrap();

    let wb_xml = read_zip_part(&path, "xl/workbook.xml").unwrap();
    assert!(
        wb_xml.contains("<definedName name=\"DoubleFn\">_xlfn.LAMBDA(_xlpm.x,_xlpm.x*2)</definedName>"),
        "{wb_xml}"
    );
    assert!(
        wb_xml.contains("<definedName name=\"LookFn\" localSheetId=\"0\">_xlfn.XLOOKUP(A1,B1:B5,C1:C5)</definedName>"),
        "{wb_xml}"
    );

    // Also verify patch::write_user_names on an existing workbook
    let patched_names = vec![(
        "TripleFn".to_string(),
        None,
        "=LAMBDA(v,LET(t,v*3,t))".to_string(),
    )];
    patch::write_user_names(&path, &patched_names).unwrap();
    let wb_xml2 = read_zip_part(&path, "xl/workbook.xml").unwrap();
    assert!(
        wb_xml2.contains("<definedName name=\"TripleFn\">_xlfn.LAMBDA(_xlpm.v,_xlfn.LET(_xlpm.t,_xlpm.v*3,_xlpm.t))</definedName>"),
        "{wb_xml2}"
    );
}

// ---------------------------------------------------------------------------
// PIU-7: _xleta. / _xleta._xlfn. round-trip for GROUPBY/PIVOTBY reducers
// ---------------------------------------------------------------------------

#[test]
fn piu7_xleta_and_xleta_xlfn_roundtrip() {
    let cases = [
        (
            "GROUPBY(A1:A5,B1:B5,SUM)",
            "_xlfn.GROUPBY(A1:A5,B1:B5,_xleta.SUM)",
        ),
        (
            "GROUPBY(A1:A5,B1:B5,PERCENTOF)",
            "_xlfn.GROUPBY(A1:A5,B1:B5,_xleta._xlfn.PERCENTOF)",
        ),
        (
            "GROUPBY(A1:A5,B1:B5,STDEV.S)",
            "_xlfn.GROUPBY(A1:A5,B1:B5,_xleta._xlfn.STDEV.S)",
        ),
        (
            "PIVOTBY(A1:A5,B1:B5,C1:C5,CONCAT)",
            "_xlfn.PIVOTBY(A1:A5,B1:B5,C1:C5,_xleta._xlfn.CONCAT)",
        ),
        (
            "GROUPBY(A1:A5,B1:B5,HSTACK(SUM,PERCENTOF,MODE.SNGL))",
            "_xlfn.GROUPBY(A1:A5,B1:B5,_xlfn.HSTACK(_xleta.SUM,_xleta._xlfn.PERCENTOF,_xleta._xlfn.MODE.SNGL))",
        ),
    ];
    for (model, file) in cases {
        assert_eq!(add_fn_prefixes(model), file, "save form for {model}");
        assert_eq!(normalize_formula(file), model, "load form for {file}");
        // Idempotency: re-prefixing already-prefixed file form must not double-prefix
        assert_eq!(add_fn_prefixes(file), file, "idempotent save for {file}");
    }
    // Non-call `_xlfn.Rate` (not `_xleta.`) stays untouched
    assert_eq!(normalize_formula("=_xlfn.Rate+1"), "=_xlfn.Rate+1");
}

// ---------------------------------------------------------------------------
// PIU-11: LET/LAMBDA built-in function calls vs bound lambdas & Sheet1!x
// ---------------------------------------------------------------------------

#[test]
fn piu11_let_lambda_preserves_builtin_calls_and_sheet_scoped_names() {
    let cases = [
        (
            "LET(max,10,MAX(max,20))",
            "_xlfn.LET(_xlpm.max,10,MAX(_xlpm.max,20))",
        ),
        (
            "LET(date,A1,DATE(YEAR(date),MONTH(date),1))",
            "_xlfn.LET(_xlpm.date,A1,DATE(YEAR(_xlpm.date),MONTH(_xlpm.date),1))",
        ),
        (
            "LET(sort,SORT(A1:A5),SORT(sort,1,-1))",
            "_xlfn.LET(_xlpm.sort,_xlfn._xlws.SORT(A1:A5),_xlfn._xlws.SORT(_xlpm.sort,1,-1))",
        ),
        (
            "LET(x,1,Sheet1!x+x)",
            "_xlfn.LET(_xlpm.x,1,Sheet1!x+_xlpm.x)",
        ),
        (
            "LAMBDA(max,MAX(max,20))",
            "_xlfn.LAMBDA(_xlpm.max,MAX(_xlpm.max,20))",
        ),
        (
            "LAMBDA(fn,fn(3))",
            "_xlfn.LAMBDA(_xlpm.fn,_xlpm.fn(3))",
        ),
        // Bound lambda parameter keeps _xlpm. prefix on invocation
        (
            "LET(f,LAMBDA(v,v*2),f(3))",
            "_xlfn.LET(_xlpm.f,_xlfn.LAMBDA(_xlpm.v,_xlpm.v*2),_xlpm.f(3))",
        ),
    ];
    for (model, file) in cases {
        assert_eq!(add_fn_prefixes(model), file, "add_fn_prefixes({model})");
        assert_eq!(normalize_formula(file), model, "normalize_formula({file})");
    }
}

// ---------------------------------------------------------------------------
// PIU-13: BIFF8 (.xls) Formula Serialization
// ---------------------------------------------------------------------------

fn compile_xls(src: &str, user_names: &[&str]) -> (Vec<u8>, NameSpace) {
    let sheets = vec!["Sheet1".to_string(), "Sheet2".to_string()];
    let mut externs = Externs::default();
    let mut names = NameSpace::default();
    for &n in user_names {
        names.push_user(n.to_string(), None);
    }
    let books: Vec<BookSheets> = Vec::new();
    let node = parse(src).unwrap_or_else(|e| panic!("parse failed for {src}: {e:?}"));
    let mut comp = Compiler {
        sheets: &sheets,
        cur_sheet: 0,
        externs: &mut externs,
        names: &mut names,
        books: &books,
        extra: Vec::new(),
    };
    let tokens = comp
        .compile(&node)
        .unwrap_or_else(|e| panic!("xls compile failed for {src}: {e}"));
    (tokens, names)
}

#[test]
fn piu13_biff8_native_ftab_functions_avoid_xlfn() {
    let formulas = [
        "SLN(1000,100,5)",
        "DAVERAGE(A1:C5,\"Amt\",E1:E2)",
        "MMULT(A1:B2,C1:D2)",
        "TREND(B1:B5,A1:A5)",
        "NORMDIST(1,0,1,TRUE)",
        "FREQUENCY(A1:A5,B1:B3)",
        "GETPIVOTDATA(\"Sales\",A1)",
        "DATEDIF(A1,B1,\"D\")",
        "AREAS(A1:B2)",
        "MDETERM(A1:B2)",
        "MINVERSE(A1:B2)",
        "ISPMT(0.1,1,10,1000)",
        "LENB(\"abc\")",
        "VDB(1000,100,5,0,1)",
    ];
    for f in formulas {
        let (_tokens, names) = compile_xls(f, &[]);
        assert!(
            names.future.is_empty(),
            "{f} is a native BIFF8 Ftab function and must NOT register _xlfn: {:?}",
            names.future
        );
    }

    // FILTER and SORT must use _xlfn._xlws.
    let (_t, names) = compile_xls("FILTER(A1:A5,B1:B5>0)", &[]);
    assert_eq!(names.future, vec!["_xlfn._xlws.FILTER"]);
    let (_t, names) = compile_xls("SORT(A1:A5)", &[]);
    assert_eq!(names.future, vec!["_xlfn._xlws.SORT"]);
}

#[test]
fn piu13_biff8_ref_class_whole_refs_and_non_ascii_names() {
    // 1. Reference-class ptgAreaR (0x25) / ptgRefR (0x24) / ptgFuncVarR (0x22)
    let (t, _) = compile_xls("COUNTIF(A1:A5,\">0\")", &[]);
    assert_eq!(t[0], 0x25, "COUNTIF arg0 must be ptgAreaR (0x25), got {t:02X?}");

    let (t, _) = compile_xls("OFFSET(A1,1,0)", &[]);
    assert_eq!(t[0], 0x24, "OFFSET arg0 must be ptgRefR (0x24), got {t:02X?}");

    let (t, _) = compile_xls("SUM(A1:INDEX(A1:A5,3))", &[]);
    assert_eq!(t[0], 0x24, "DynRange LHS A1 must be ptgRefR (0x24): {t:02X?}");
    assert_eq!(t[5], 0x25, "INDEX arg0 must be ptgAreaR (0x25): {t:02X?}");
    // INDEX(..., 3) ends with ptgFuncVarR (0x22), argc=2, iftab=29 (0x1D, 0x00)
    assert!(
        t.windows(4).any(|w| w == [0x22, 2, 29, 0]),
        "INDEX inside DynRange must emit ptgFuncVarR (0x22): {t:02X?}"
    );

    // 2. Whole-column A:A clamps to 0..=65535; whole-row 1:3 clamps to 0..=255
    let (t, _) = compile_xls("SUM(A:A)", &[]);
    assert_eq!(t[0], 0x25, "SUM(A:A) uses ptgAreaR");
    assert_eq!(u16::from_le_bytes([t[1], t[2]]), 0);
    assert_eq!(u16::from_le_bytes([t[3], t[4]]), 65535);

    let (t, _) = compile_xls("SUM(1:3)", &[]);
    assert_eq!(t[0], 0x25, "SUM(1:3) uses ptgAreaR");
    assert_eq!(u16::from_le_bytes([t[1], t[2]]), 0);
    assert_eq!(u16::from_le_bytes([t[3], t[4]]), 2);
    assert_eq!(u16::from_le_bytes([t[5], t[6]]) & 0x3FFF, 0);
    assert_eq!(u16::from_le_bytes([t[7], t[8]]) & 0x3FFF, 255);

    // Genuine out-of-range coordinates still error
    let sheets = vec!["Sheet1".to_string()];
    let mut externs = Externs::default();
    let mut names = NameSpace::default();
    let books = Vec::new();
    let mut c = Compiler {
        sheets: &sheets,
        cur_sheet: 0,
        externs: &mut externs,
        names: &mut names,
        books: &books,
        extra: Vec::new(),
    };
    assert!(c.compile(&parse("A70000").unwrap()).is_err());
    assert!(c.compile(&parse("ZZ1").unwrap()).is_err());

    // 3. Non-ASCII defined name uses fHighByte=1 + UTF-16LE
    let rec = name_record("税率", None, &[0x1E, 1, 0], false);
    assert_eq!(rec[3], 2, "cch = 2 UTF-16 code units");
    assert_eq!(rec[14], 1, "fHighByte must be 1 for UTF-16LE");
    let expected_utf16: Vec<u8> = "税率"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    assert_eq!(&rec[15..19], expected_utf16.as_slice());
    assert_eq!(&rec[19..], &[0x1E, 1, 0]);

    // 4. Full .xls write + reload round-trip with Chinese name, SLN, SUM(A:A), SUM(1:3), COUNTIF
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("piu13_roundtrip.xls");
    let mut wb = Workbook::new_blank();
    wb.names.push(("税率".into(), None, "=0.13".into()));
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Number(20.0), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=SUM(A:A)".into()) });
    wb.sheets[0].set(1, 1, Cell { value: Value::Empty, formula: Some("=SUM(1:2)".into()) });
    wb.sheets[0].set(2, 1, Cell { value: Value::Empty, formula: Some("=SLN(1000,100,5)".into()) });
    wb.sheets[0].set(3, 1, Cell { value: Value::Empty, formula: Some("=COUNTIF(A1:A2,\">15\")".into()) });
    wb.sheets[0].set(4, 1, Cell { value: Value::Empty, formula: Some("=A1*税率".into()) });
    sheetcore::formula::recalc_all(&mut wb);

    xls_write::write(&path, &wb).expect("xls_write failed");
    let back = xlsx::load(&path).expect("xls reload via calamine/xls_read failed");
    assert_eq!(back.sheets[0].value(0, 1), Value::Number(30.0));
    assert_eq!(back.sheets[0].value(2, 1), Value::Number(180.0));
    assert_eq!(back.sheets[0].value(3, 1), Value::Number(1.0));
    assert_eq!(back.sheets[0].value(4, 1), Value::Number(1.3));

    // Independently verify BIFF8 NAME record & formula RPN decoding with calamine::Xls
    use calamine::{open_workbook, Reader, Xls};
    let mut xls: Xls<_> = open_workbook(&path).expect("calamine open .xls failed");
    assert!(
        xls.defined_names().iter().any(|(n, _)| n == "税率"),
        "Chinese defined name must survive BIFF8 NAME record in calamine: {:?}",
        xls.defined_names()
    );
    let formulas = xls
        .worksheet_formula("Sheet1")
        .expect("calamine read formulas failed");
    let f_sln = formulas.get_value((2, 1)).cloned().unwrap_or_default();
    assert!(
        f_sln.eq_ignore_ascii_case("SLN(1000,100,5)"),
        "SLN should decode as native BIFF8 function (no _xlfn.), got: {f_sln:?}"
    );
    let f_countif = formulas.get_value((3, 1)).cloned().unwrap_or_default();
    assert!(
        f_countif.contains("COUNTIF("),
        "COUNTIF with ptgAreaR should decode cleanly, got: {f_countif:?}"
    );
    let f_name = formulas.get_value((4, 1)).cloned().unwrap_or_default();
    assert!(
        f_name.contains("税率"),
        "formula referencing Chinese defined name should decode cleanly, got: {f_name:?}"
    );
}

// ---------------------------------------------------------------------------
// Wave 3 live Excel 16 interop fixes:
// - Wave3-XLSX-1: Spill `#` <-> `_xlfn.ANCHORARRAY(...)`
// - Wave3-XLSX-2: Bare table refs `Table1` -> `Table1[]` in .xlsx XML
// - Wave3-XLSX-3: Fresh save with tables + wb.names preserves <definedNames>
// ---------------------------------------------------------------------------

#[test]
fn wave3_xlsx1_spill_anchorarray_roundtrip() {
    let cases = [
        ("E1#/2", "_xlfn.ANCHORARRAY(E1)/2"),
        ("SUM(E1#)", "SUM(_xlfn.ANCHORARRAY(E1))"),
        ("SUM('My Sheet'!A1#)", "SUM(_xlfn.ANCHORARRAY('My Sheet'!A1))"),
        ("SUM('Q1''26'!$B$10#)", "SUM(_xlfn.ANCHORARRAY('Q1''26'!$B$10))"),
        ("SUM(Sheet2!A1#)", "SUM(_xlfn.ANCHORARRAY(Sheet2!A1))"),
        ("SUM([1]Sheet1!A1#)", "SUM(_xlfn.ANCHORARRAY([1]Sheet1!A1))"),
        ("SUM(A1#:B1#)", "SUM(_xlfn.ANCHORARRAY(A1):_xlfn.ANCHORARRAY(B1))"),
        ("IFERROR(A1#/2,#DIV/0!)", "IFERROR(_xlfn.ANCHORARRAY(A1)/2,#DIV/0!)"),
        ("@A1#", "@_xlfn.ANCHORARRAY(A1)"),
        // String literals, structured refs, and error literals stay untouched
        ("\"A1#\"&Table1[#Data]", "\"A1#\"&Table1[#Data]"),
    ];
    for (model, file) in cases {
        assert_eq!(add_fn_prefixes(model), file, "save form for {model}");
        assert_eq!(normalize_formula(file), model, "load form for {file}");
        assert_eq!(add_fn_prefixes(file), file, "idempotent save for {file}");
    }
    // Unprefixed ANCHORARRAY(ref) also normalizes back to ref#
    assert_eq!(normalize_formula("=ANCHORARRAY(E1)/2"), "=E1#/2");
    assert_eq!(
        normalize_formula("=SUM(ANCHORARRAY('My Sheet'!$A$1))"),
        "=SUM('My Sheet'!$A$1#)"
    );

    // Full .xlsx fresh save + reload + delta save round-trip
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wave3_spill.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "My Sheet".into();
    wb.sheets[0].set(0, 4, Cell { value: Value::Empty, formula: Some("=SEQUENCE(3)".into()) }); // E1
    wb.sheets[0].set(0, 5, Cell { value: Value::Empty, formula: Some("=E1#/2".into()) }); // F1
    wb.sheets[0].set(0, 6, Cell { value: Value::Empty, formula: Some("=SUM(E1#)".into()) }); // G1
    let mut s2 = Sheet::new("Summary");
    s2.set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=SUM('My Sheet'!E1#)".into()),
        },
    );
    wb.sheets.push(s2);
    sheetcore::formula::recalc_all(&mut wb);
    xlsx::save(&path, &wb).expect("fresh save with spill refs failed");

    let sheet1_xml = read_zip_part(&path, "xl/worksheets/sheet1.xml").unwrap();
    let sheet2_xml = read_zip_part(&path, "xl/worksheets/sheet2.xml").unwrap();
    assert!(!sheet1_xml.contains("E1#"), "raw E1# must not appear in XML: {sheet1_xml}");
    assert!(
        sheet1_xml.contains("_xlfn.ANCHORARRAY(E1)/2"),
        "F1 must use _xlfn.ANCHORARRAY(E1)/2: {sheet1_xml}"
    );
    let g1 = cell_tag(&sheet1_xml, "G1");
    assert!(g1.contains("cm=\"1\""), "G1 scalar spill consumer must have cm=1: {g1}");
    assert!(
        g1.contains("SUM(_xlfn.ANCHORARRAY(E1))"),
        "G1 must use _xlfn.ANCHORARRAY(E1): {g1}"
    );
    assert!(
        sheet2_xml.contains("SUM(_xlfn.ANCHORARRAY('My Sheet'!E1))"),
        "cross-sheet quoted spill ref must use _xlfn.ANCHORARRAY: {sheet2_xml}"
    );

    // Reload and verify clean `#` restoration + evaluation
    let mut back = xlsx::load(&path).expect("reload spill xlsx failed");
    assert_eq!(back.sheets[0].formula_of(0, 5), Some("=E1#/2"));
    assert_eq!(back.sheets[0].formula_of(0, 6), Some("=SUM(E1#)"));
    assert_eq!(back.sheets[1].formula_of(0, 0), Some("=SUM('My Sheet'!E1#)"));
    sheetcore::formula::recalc_all(&mut back);
    assert_eq!(back.sheets[0].value(0, 5), Value::Number(0.5));
    assert_eq!(back.sheets[0].value(2, 5), Value::Number(1.5));
    assert_eq!(back.sheets[0].value(0, 6), Value::Number(6.0));
    assert_eq!(back.sheets[1].value(0, 0), Value::Number(6.0));

    // Delta-save adding a brand-new spill ref cell H1
    back.sheets[0].set(0, 7, Cell { value: Value::Empty, formula: Some("=COUNTA(E1#)".into()) });
    sheetcore::formula::recalc_all(&mut back);
    xlsx::save(&path, &back).expect("delta save with spill ref failed");
    let sheet1_delta = read_zip_part(&path, "xl/worksheets/sheet1.xml").unwrap();
    let h1 = cell_tag(&sheet1_delta, "H1");
    assert!(h1.contains("cm=\"1\""), "delta H1 must have cm=1: {h1}");
    assert!(
        h1.contains("COUNTA(_xlfn.ANCHORARRAY(E1))"),
        "delta H1 must serialize _xlfn.ANCHORARRAY(E1): {h1}"
    );
}

#[test]
fn wave3_xlsx2_and_xlsx3_bare_table_refs_and_fresh_defined_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wave3_tables_names.xlsx");

    let mut wb = Workbook::new_blank();
    {
        let s = &mut wb.sheets[0];
        s.tables.push(Table {
            name: "Table1".into(),
            display: "Table1".into(),
            range: (0, 0, 3, 1),
            columns: vec!["Item".into(), "Amt".into()],
            header_row: true,
            totals_row: false,
            ..Default::default()
        });
        s.set(0, 0, Cell { value: Value::Text("Item".into()), formula: None });
        s.set(0, 1, Cell { value: Value::Text("Amt".into()), formula: None });
        s.set(1, 0, Cell { value: Value::Text("a".into()), formula: None });
        s.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
        s.set(2, 0, Cell { value: Value::Text("b".into()), formula: None });
        s.set(2, 1, Cell { value: Value::Number(20.0), formula: None });
        s.set(3, 0, Cell { value: Value::Text("c".into()), formula: None });
        s.set(3, 1, Cell { value: Value::Number(36.0), formula: None });

        s.set(0, 3, Cell { value: Value::Empty, formula: Some("=SUM(Table1)".into()) }); // D1
        s.set(1, 3, Cell { value: Value::Empty, formula: Some("=ROWS(Table1)".into()) }); // D2
        s.set(2, 3, Cell { value: Value::Empty, formula: Some("=VLOOKUP(\"b\",Table1,2,FALSE)".into()) }); // D3
        s.set(3, 3, Cell { value: Value::Empty, formula: Some("=SUM(Table1[Amt])".into()) }); // D4
        s.set(4, 3, Cell { value: Value::Empty, formula: Some("=LET(Table1,5,Table1+1)".into()) }); // D5
        s.set(5, 3, Cell { value: Value::Empty, formula: Some("=\"Table1\"".into()) }); // D6

        s.cf.blocks.push(CfBlock {
            ranges: vec![(0, 3, 0, 3)],
            rules: vec![CfRule {
                kind: CfKind::Expr {
                    formula: "=SUM(Table1)>10".into(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        s.dv.push(DataValidation {
            ranges: vec![(0, 4, 0, 4)],
            kind: DvKind::Custom,
            f1: "=ROWS(Table1)>1".into(),
            ..Default::default()
        });
    }
    // Wave3-XLSX-3: Add workbook definedNames WITHOUT setting wb.names_dirty = true
    // on a fresh workbook that also has tables (bypassing write_direct).
    wb.names.push(("TaxRate".into(), None, "=0.13".into()));
    wb.names.push(("TblSum".into(), None, "=SUM(Table1)".into()));
    assert!(!wb.names_dirty);

    sheetcore::formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 3), Value::Number(66.0));
    assert_eq!(wb.sheets[0].value(1, 3), Value::Number(3.0));
    assert_eq!(wb.sheets[0].value(2, 3), Value::Number(20.0));
    assert_eq!(wb.sheets[0].value(3, 3), Value::Number(66.0));
    assert_eq!(wb.sheets[0].value(4, 3), Value::Number(6.0));

    xlsx::save(&path, &wb).expect("fresh save with tables + names failed");

    let sheet_xml = read_zip_part(&path, "xl/worksheets/sheet1.xml").unwrap();
    let wb_xml = read_zip_part(&path, "xl/workbook.xml").unwrap();

    // Bare Table1 in cell formulas, CF, DV, and definedName must all be written as Table1[]
    assert!(cell_tag(&sheet_xml, "D1").contains("<f>SUM(Table1[])</f>"), "{sheet_xml}");
    assert!(cell_tag(&sheet_xml, "D2").contains("<f>ROWS(Table1[])</f>"), "{sheet_xml}");
    assert!(
        cell_tag(&sheet_xml, "D3").contains("<f>VLOOKUP(\"b\",Table1[],2,FALSE)</f>")
            || cell_tag(&sheet_xml, "D3").contains("<f>VLOOKUP(&quot;b&quot;,Table1[],2,FALSE)</f>"),
        "{sheet_xml}"
    );
    assert!(cell_tag(&sheet_xml, "D4").contains("<f>SUM(Table1[Amt])</f>"), "{sheet_xml}");
    assert!(
        cell_tag(&sheet_xml, "D5").contains("<f>_xlfn.LET(_xlpm.Table1,5,_xlpm.Table1+1)</f>"),
        "{sheet_xml}"
    );
    assert!(
        cell_tag(&sheet_xml, "D6").contains("<f>\"Table1\"</f>")
            || cell_tag(&sheet_xml, "D6").contains("<f>&quot;Table1&quot;</f>"),
        "{sheet_xml}"
    );
    assert!(sheet_xml.contains("<formula>SUM(Table1[])&gt;10</formula>"), "{sheet_xml}");
    assert!(sheet_xml.contains("<formula1>ROWS(Table1[])&gt;1</formula1>"), "{sheet_xml}");

    // Wave3-XLSX-3: definedNames must be emitted even when names_dirty was false
    assert!(
        wb_xml.contains("<definedName name=\"TaxRate\">0.13</definedName>"),
        "TaxRate missing from workbook.xml: {wb_xml}"
    );
    assert!(
        wb_xml.contains("<definedName name=\"TblSum\">SUM(Table1[])</definedName>"),
        "TblSum missing or unqualified in workbook.xml: {wb_xml}"
    );

    // Reload, verify definedNames + values, add a new bare-table formula and delta-save
    let mut back = xlsx::load(&path).expect("reload failed");
    assert!(back.names.iter().any(|(n, _, _)| n == "TaxRate"));
    assert!(back.names.iter().any(|(n, _, _)| n == "TblSum"));
    back.sheets[0].set(6, 3, Cell { value: Value::Empty, formula: Some("=COUNTA(Table1)".into()) }); // D7
    sheetcore::formula::recalc_all(&mut back);
    assert_eq!(back.sheets[0].value(0, 3), Value::Number(66.0));
    assert_eq!(back.sheets[0].value(6, 3), Value::Number(6.0));

    xlsx::save(&path, &back).expect("delta save with bare table failed");
    let sheet_xml2 = read_zip_part(&path, "xl/worksheets/sheet1.xml").unwrap();
    assert!(cell_tag(&sheet_xml2, "D7").contains("<f>COUNTA(Table1[])</f>"), "{sheet_xml2}");
    // Re-saved D1 must stay Table1[] (never Table1[][])
    assert!(!sheet_xml2.contains("Table1[][]"), "must not double-bracket: {sheet_xml2}");
}

// ---------------------------------------------------------------------------
// Phase 2 docx fixes:
// - P0-7: BIFF8 `.xls` Array-class tokens (`0x65`/`0x64`/`0x63`/`0x7A`/`0x7B`/`0x61`/`0x62`)
//         + `ptgParen (0x15)` inside SUMPRODUCT and array-class functions
// - P1-12: `formula_needs_dynamic_meta` for multi-col/row XLOOKUP (even when `#N/A`),
//          `ISFORMULA`/`FORMULATEXT` array lifting, and structured multi-col XLOOKUP
// ---------------------------------------------------------------------------

#[test]
fn docx_p0_7_biff8_sumproduct_array_class_tokens_and_parens() {
    // 1. Plain SUMPRODUCT(C2:C6, C2:C6) must emit ptgAreaA (0x65), NOT ptgAreaR (0x25) or ptgAreaV (0x45)
    let (t_plain, _) = compile_xls("SUMPRODUCT(C2:C6,C2:C6)", &[]);
    assert_eq!(t_plain[0], 0x65, "arg0 must be ptgAreaA (0x65): {t_plain:02X?}");
    assert_eq!(t_plain[9], 0x65, "arg1 must be ptgAreaA (0x65): {t_plain:02X?}");
    assert_eq!(
        &t_plain[t_plain.len() - 4..],
        &[0x42, 2, 228, 0],
        "outer SUMPRODUCT must be ptgFuncVarV (0x42): {t_plain:02X?}"
    );

    // 2. Boolean-product SUMPRODUCT emits ptgAreaA (0x65) + ptgParen (0x15) around comparisons
    let (t_bool, _) = compile_xls("SUMPRODUCT((A2:A6=\"销售部\")*(B2:B6=\"1月\"),C2:C6)", &[]);
    assert_eq!(t_bool[0], 0x65, "A2:A6 must be ptgAreaA (0x65): {t_bool:02X?}");
    assert!(
        t_bool.windows(2).filter(|w| w == &[0x0B, 0x15]).count() == 2,
        "both Eq subexpressions inside Mul must emit ptgParen (0x15): {t_bool:02X?}"
    );
    assert_eq!(
        &t_bool[t_bool.len() - 4..],
        &[0x42, 2, 228, 0],
        "outer SUMPRODUCT must be ptgFuncVarV: {t_bool:02X?}"
    );

    // 3. Double-unary SUMPRODUCT(--(A2:A6="销售部"),C2:C6) emits ptgAreaA + ptgParen + two ptgUminus
    let (t_unary, _) = compile_xls("SUMPRODUCT(--(A2:A6=\"销售部\"),C2:C6)", &[]);
    assert_eq!(t_unary[0], 0x65, "A2:A6 inside --() must be ptgAreaA (0x65): {t_unary:02X?}");
    assert!(
        t_unary.windows(4).any(|w| w == [0x0B, 0x15, 0x13, 0x13]),
        "--(A2:A6=...) must emit Eq + ptgParen + Uminus + Uminus: {t_unary:02X?}"
    );

    // 4. Nested scalar functions inside SUMPRODUCT lift to ptgFuncA (0x61) / ptgFuncVarA (0x62)
    let (t_nested, _) = compile_xls("SUMPRODUCT(ISNUMBER(SEARCH(\"差旅\",A2:A6))*C2:C6)", &[]);
    assert!(
        t_nested.windows(4).any(|w| w == [0x62, 2, 82, 0]),
        "SEARCH inside SUMPRODUCT must emit ptgFuncVarA (0x62, iftab=82): {t_nested:02X?}"
    );
    assert!(
        t_nested.windows(3).any(|w| w == [0x61, 128, 0]),
        "ISNUMBER inside SUMPRODUCT must emit ptgFuncA (0x61, iftab=128): {t_nested:02X?}"
    );

    // 5. COUNTIF inside SUMPRODUCT keeps arg0 as ptgAreaR (0x25) while lifting arg1 to ptgAreaA (0x65)
    let (t_cnt, _) = compile_xls("SUMPRODUCT(1/COUNTIF(A2:A6,A2:A6))", &[]);
    // Skip leading `1` (0x1E, 0x01, 0x00)
    assert_eq!(t_cnt[3], 0x25, "COUNTIF arg0 must remain ptgAreaR (0x25): {t_cnt:02X?}");
    assert_eq!(t_cnt[12], 0x65, "COUNTIF arg1 must be ptgAreaA (0x65): {t_cnt:02X?}");
    assert_eq!(&t_cnt[21..24], &[0x61, 90, 1], "COUNTIF token must be ptgFuncA (0x61, iftab=346): {t_cnt:02X?}");

    // 6. Cross-sheet area & defined name inside SUMPRODUCT emit ptgArea3dA (0x7B) & ptgNameA (0x63)
    let sheets = vec!["Sheet1".to_string(), "Sheet2".to_string()];
    let mut externs = Externs::default();
    let mut names = NameSpace::default();
    names.push_user("Dept".into(), None);
    let books = Vec::new();
    let mut comp = Compiler {
        sheets: &sheets,
        cur_sheet: 0,
        externs: &mut externs,
        names: &mut names,
        books: &books,
        extra: Vec::new(),
    };
    let t_3d = comp
        .compile(&parse("SUMPRODUCT((Sheet2!A2:A6=\"x\")*Dept)").unwrap())
        .unwrap();
    assert_eq!(t_3d[0], 0x7B, "cross-sheet area in SUMPRODUCT must be ptgArea3dA (0x7B): {t_3d:02X?}");
    assert!(
        t_3d.windows(5).any(|w| w == [0x63, 1, 0, 0, 0]),
        "defined name in SUMPRODUCT must be ptgNameA (0x63): {t_3d:02X?}"
    );

    // 7. Other BIFF8 Array-class functions (MDETERM, CORREL) emit ptgAreaA (0x65)
    let (t_det, _) = compile_xls("MDETERM(A1:B2)", &[]);
    assert_eq!(t_det[0], 0x65, "MDETERM arg0 must be ptgAreaA (0x65): {t_det:02X?}");
    let (t_cor, _) = compile_xls("CORREL(A1:A5,B1:B5)", &[]);
    assert_eq!(t_cor[0], 0x65, "CORREL arg0 must be ptgAreaA (0x65): {t_cor:02X?}");
    assert_eq!(t_cor[9], 0x65, "CORREL arg1 must be ptgAreaA (0x65): {t_cor:02X?}");

    // 8. Full .xls write + calamine decode + CELLAN reload/recalc for all 4 SUMPRODUCT forms
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("docx_p0_7_sumproduct.xls");
    let mut wb = Workbook::new_blank();
    {
        let s = &mut wb.sheets[0];
        let rows = [
            ("销售部", "1月", 100.0),
            ("销售部", "2月", 200.0),
            ("研发部", "1月", 300.0),
            ("销售部", "1月", 500.0),
            ("研发部", "2月", 400.0),
        ];
        for (i, (dept, mon, amt)) in rows.iter().enumerate() {
            let r = (i + 1) as u32; // rows 2..6
            s.set(r, 0, Cell { value: Value::Text((*dept).into()), formula: None });
            s.set(r, 1, Cell { value: Value::Text((*mon).into()), formula: None });
            s.set(r, 2, Cell { value: Value::Number(*amt), formula: None });
        }
        s.set(1, 4, Cell { value: Value::Empty, formula: Some("=SUMPRODUCT((A2:A6=\"销售部\")*(B2:B6=\"1月\"),C2:C6)".into()) }); // E2 = 600
        s.set(2, 4, Cell { value: Value::Empty, formula: Some("=SUMPRODUCT(--(A2:A6=\"销售部\"),C2:C6)".into()) }); // E3 = 800
        s.set(3, 4, Cell { value: Value::Empty, formula: Some("=SUMPRODUCT((A2:A6=\"销售部\")*C2:C6)".into()) }); // E4 = 800
        s.set(4, 4, Cell { value: Value::Empty, formula: Some("=SUMPRODUCT(C2:C6,C2:C6)".into()) }); // E5 = 550000
    }
    sheetcore::formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(1, 4), Value::Number(600.0));
    assert_eq!(wb.sheets[0].value(2, 4), Value::Number(800.0));
    assert_eq!(wb.sheets[0].value(3, 4), Value::Number(800.0));
    assert_eq!(wb.sheets[0].value(4, 4), Value::Number(550000.0));

    xls_write::write(&path, &wb).expect("xls_write with SUMPRODUCT failed");

    use calamine::{open_workbook, Reader, Xls};
    let mut xls: Xls<_> = open_workbook(&path).expect("calamine open .xls failed");
    let formulas = xls.worksheet_formula("Sheet1").expect("calamine read formulas failed");
    let f_e2 = formulas.get_value((1, 4)).cloned().unwrap_or_default();
    let f_e3 = formulas.get_value((2, 4)).cloned().unwrap_or_default();
    let f_e4 = formulas.get_value((3, 4)).cloned().unwrap_or_default();
    let f_e5 = formulas.get_value((4, 4)).cloned().unwrap_or_default();
    assert!(
        f_e2.contains("(A2:A6=\"销售部\")*(B2:B6=\"1月\")"),
        "E2 must preserve parens around comparisons: {f_e2:?}"
    );
    assert!(
        f_e3.contains("--(A2:A6=\"销售部\")"),
        "E3 must preserve parens after double-unary: {f_e3:?}"
    );
    assert!(
        f_e4.contains("(A2:A6=\"销售部\")*C2:C6"),
        "E4 must preserve parens around comparison: {f_e4:?}"
    );
    assert!(
        f_e5.contains("SUMPRODUCT(C2:C6,C2:C6)"),
        "E5 must decode cleanly: {f_e5:?}"
    );

    let mut back = xlsx::load(&path).expect("reload .xls failed");
    sheetcore::formula::recalc_all(&mut back);
    assert_eq!(back.sheets[0].value(1, 4), Value::Number(600.0));
    assert_eq!(back.sheets[0].value(2, 4), Value::Number(800.0));
    assert_eq!(back.sheets[0].value(3, 4), Value::Number(800.0));
    assert_eq!(back.sheets[0].value(4, 4), Value::Number(550000.0));
}

#[test]
fn docx_p1_12_dynamic_meta_multicol_xlookup_and_isformula() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("docx_p1_12.xlsx");

    let mut wb = Workbook::new_blank();
    {
        let s = &mut wb.sheets[0];
        s.tables.push(Table {
            name: "T1".into(),
            display: "T1".into(),
            range: (0, 0, 2, 3), // A1:D3
            columns: vec!["Key".into(), "C1".into(), "C2".into(), "C3".into()],
            header_row: true,
            totals_row: false,
            ..Default::default()
        });
        s.set(0, 0, Cell { value: Value::Text("Key".into()), formula: None });
        s.set(0, 1, Cell { value: Value::Text("C1".into()), formula: None });
        s.set(0, 2, Cell { value: Value::Text("C2".into()), formula: None });
        s.set(0, 3, Cell { value: Value::Text("C3".into()), formula: None });
        s.set(1, 0, Cell { value: Value::Text("k1".into()), formula: None });
        s.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
        s.set(1, 2, Cell { value: Value::Number(20.0), formula: None });
        s.set(1, 3, Cell { value: Value::Number(30.0), formula: None });
        s.set(2, 0, Cell { value: Value::Text("k2".into()), formula: None });
        s.set(2, 1, Cell { value: Value::Number(40.0), formula: None });
        s.set(2, 2, Cell { value: Value::Number(50.0), formula: None });
        s.set(2, 3, Cell { value: Value::Number(60.0), formula: None });

        // G1:G5 mix of values and formulas (3 formulas, 2 constants)
        s.set(0, 6, Cell { value: Value::Number(1.0), formula: None });
        s.set(1, 6, Cell { value: Value::Empty, formula: Some("=1+1".into()) });
        s.set(2, 6, Cell { value: Value::Empty, formula: Some("=2+2".into()) });
        s.set(3, 6, Cell { value: Value::Number(5.0), formula: None });
        s.set(4, 6, Cell { value: Value::Empty, formula: Some("=3+3".into()) });

        // E4 holds an unmatched key so XLOOKUP evaluates to #N/A (spill_shapes is EMPTY!)
        s.set(3, 4, Cell { value: Value::Text("missing".into()), formula: None });

        // MUST emit cm="1" + t="array"
        s.set(0, 8, Cell { value: Value::Empty, formula: Some("=XLOOKUP(E4,A2:A3,B2:D3)".into()) }); // I1: 2D return_array, currently #N/A
        s.set(1, 8, Cell { value: Value::Empty, formula: Some("=XLOOKUP(E4,A:A,B:D)".into()) }); // I2: whole-col multi-col return_array, #N/A
        s.set(2, 8, Cell { value: Value::Empty, formula: Some("=SUM(XLOOKUP(\"k1\",A2:A3,B2:D3))".into()) }); // I3: scalar wrapper around multi-col XLOOKUP
        s.set(3, 8, Cell { value: Value::Empty, formula: Some("=SUM(--ISFORMULA(G1:G5))".into()) }); // I4: lifted ISFORMULA
        s.set(4, 8, Cell { value: Value::Empty, formula: Some("=COUNTA(FORMULATEXT(G1:G5))".into()) }); // I5: lifted FORMULATEXT
        s.set(5, 8, Cell { value: Value::Empty, formula: Some("=XLOOKUP(E4,T1[Key],T1[[C1]:[C3]])".into()) }); // I6: structured multi-col XLOOKUP (#N/A)

        // MUST NOT emit cm="1" or t="array" (plain scalar formulas)
        s.set(0, 9, Cell { value: Value::Empty, formula: Some("=XLOOKUP(\"k1\",A2:A3,B2:B3)".into()) }); // J1: 1D vertical XLOOKUP
        s.set(1, 9, Cell { value: Value::Empty, formula: Some("=XLOOKUP(\"k1\",A2:D2,A3:D3)".into()) }); // J2: 1D horizontal XLOOKUP
        s.set(2, 9, Cell { value: Value::Empty, formula: Some("=ISFORMULA(G2)".into()) }); // J3: scalar ISFORMULA
        s.set(3, 9, Cell { value: Value::Empty, formula: Some("=FORMULATEXT(G2)".into()) }); // J4: scalar FORMULATEXT
        s.set(4, 9, Cell { value: Value::Empty, formula: Some("=TYPE(G1:G5)".into()) }); // J5: scalar TYPE(range)
        s.set(5, 9, Cell { value: Value::Empty, formula: Some("=CELL(\"address\",G1:G5)".into()) }); // J6: scalar CELL
        s.set(6, 9, Cell { value: Value::Empty, formula: Some("=XLOOKUP(E4,T1[Key],T1[C1])".into()) }); // J7: structured 1D XLOOKUP
    }
    sheetcore::formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(2, 8), Value::Number(60.0));
    assert_eq!(wb.sheets[0].value(3, 8), Value::Number(3.0));
    assert_eq!(wb.sheets[0].value(0, 9), Value::Number(10.0));

    xlsx::save(&path, &wb).expect("fresh save failed");
    assert!(read_zip_part(&path, "xl/metadata.xml").is_some());
    let sheet_xml = read_zip_part(&path, "xl/worksheets/sheet1.xml").unwrap();

    for addr in ["I1", "I2", "I3", "I4", "I5", "I6"] {
        let tag = cell_tag(&sheet_xml, addr);
        assert!(tag.contains("cm=\"1\""), "{addr} missing cm=\"1\": {tag}");
        assert!(
            tag.contains(&format!("<f t=\"array\" ref=\"{addr}\">")),
            "{addr} missing t=\"array\": {tag}"
        );
    }
    for addr in ["J1", "J2", "J3", "J4", "J5", "J6", "J7"] {
        let tag = cell_tag(&sheet_xml, addr);
        assert!(!tag.contains("cm=\""), "{addr} should NOT have cm: {tag}");
        assert!(!tag.contains("t=\"array\""), "{addr} should NOT have t=\"array\": {tag}");
    }
}
