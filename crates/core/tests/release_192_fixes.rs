//! Regression tests for v1.92 adversarial review fixes in `sheetcore`.

use sheetcore::cf::{CfBlock, CfKind, CfRule};
use sheetcore::formula::{self, ErrKind, FValue};
use sheetcore::model::{Cell, DateSystem, Value, Workbook};
use sheetcore::pivot::Agg;
use sheetcore::pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::richtext::RichRun;
use sheetcore::sort_filter::{DateGroupItem, Filter};
use sheetcore::style::CellStyle;
use sheetcore::{dv, table, xlinks, xlsx};
use tempfile::tempdir;

fn num(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}

fn text(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}

fn form(f: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(f.into()) }
}

#[test]
fn calc_eval_node_at_evaluates_row_and_column_at_target_cell() {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, num(10.0));
    wb.sheet_mut(0).set(3, 2, num(42.0));

    let node_row = formula::parse("MOD(ROW(),2)=0").unwrap();
    let node_col = formula::parse("COLUMN()").unwrap();
    let mut calc = formula::Calc::new(&wb);

    assert_eq!(calc.eval_node_at(&node_row, 0, (0, 0)), FValue::Bool(false));
    assert_eq!(calc.eval_node_at(&node_row, 0, (1, 0)), FValue::Bool(true));
    assert_eq!(calc.eval_node_at(&node_row, 0, (2, 0)), FValue::Bool(false));
    assert_eq!(calc.eval_node_at(&node_row, 0, (3, 0)), FValue::Bool(true));
    assert_eq!(calc.eval_node_at(&node_col, 0, (3, 2)), FValue::Number(3.0));
}

#[test]
fn numberstring_does_not_emit_double_zero_above_ten_thousand() {
    let mut wb = Workbook::new_blank();
    let cases = [
        ("=NUMBERSTRING(10001,2)", "壹万零壹"),
        ("=NUMBERSTRING(10500,1)", "一万零五百"),
        ("=NUMBERSTRING(100000001,2)", "壹亿零壹"),
        ("=NUMBERSTRING(10010,2)", "壹万零壹拾"),
        ("=NUMBERSTRING(10100,2)", "壹万零壹佰"),
        ("=NUMBERSTRING(10000,2)", "壹万"),
    ];
    for (i, (f, _)) in cases.iter().enumerate() {
        wb.sheet_mut(0).set(i as u32, 0, form(f));
    }
    formula::recalc_all(&mut wb);
    for (i, (f, want)) in cases.iter().enumerate() {
        assert_eq!(
            wb.sheet(0).value(i as u32, 0),
            Value::Text((*want).into()),
            "formula {f}"
        );
    }
}

#[test]
fn groupby_and_pivotby_sort_mixed_types_and_errors_without_panicking() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // Mixed key types (Number, Text, Bool, Empty) + error metric (#DIV/0!)
    sh.set(0, 0, text("Beta"));
    sh.set(0, 1, num(20.0));
    sh.set(0, 2, text("Q1"));

    sh.set(1, 0, num(5.0));
    sh.set(1, 1, Cell { value: Value::Error(ErrKind::Div0), formula: Some("=1/0".into()) });
    sh.set(1, 2, text("Q2"));

    sh.set(2, 0, Cell { value: Value::Bool(true), formula: None });
    sh.set(2, 1, num(10.0));
    sh.set(2, 2, text("Q1"));

    sh.set(3, 0, text("alpha"));
    sh.set(3, 1, num(15.0));
    sh.set(3, 2, text("Q1"));

    // Row 4 col 0 intentionally blank (Empty)
    sh.set(4, 1, num(7.0));
    sh.set(4, 2, text("Q2"));

    sh.set(0, 4, form("=GROUPBY(A1:A5,B1:B5,SUM,0,0,1)"));
    sh.set(0, 7, form("=GROUPBY(A1:A5,B1:B5,SUM,0,0,-2)"));
    sh.set(10, 4, form("=PIVOTBY(A1:A5,C1:C5,B1:B5,SUM,0,0,1,0,-1)"));

    formula::recalc_all(&mut wb);

    // Ascending key order: Number (5) < Text ("alpha", "Beta") < Bool (TRUE) < Empty
    let sh = wb.sheet(0);
    assert_eq!(sh.value(0, 4), Value::Number(5.0));
    assert_eq!(sh.value(1, 4), Value::Text("alpha".into()));
    assert_eq!(sh.value(2, 4), Value::Text("Beta".into()));
    assert_eq!(sh.value(3, 4), Value::Bool(true));
    // DA-9 (Excel 16): blank cell spilled onto worksheet grid materializes as numeric 0.
    assert_eq!(sh.value(4, 4), Value::Number(0.0));
    // Descending metric sort (-2) does not panic even when one group sums to #DIV/0!
    assert_eq!(sh.value(0, 7), Value::Number(5.0));
    // PIVOTBY produced non-error top-left result without panicking
    assert!(!matches!(sh.value(10, 4), Value::Error(_)));
}

#[test]
fn xlookup_rejects_2d_lookup_array_and_mismatched_lengths() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for r in 0..3u32 {
        sh.set(r, 0, num((r + 1) as f64));
        sh.set(r, 1, num((r + 10) as f64));
        sh.set(r, 2, text(&format!("R{r}")));
    }
    // 2D lookup_array must return #VALUE! even when if_not_found is supplied
    sh.set(0, 4, form("=XLOOKUP(1,A1:B2,C1:C2,\"miss\")"));
    // Mismatched 1D lengths (3 vs 2) must return #VALUE!
    sh.set(1, 4, form("=XLOOKUP(1,A1:A3,C1:C2,\"miss\")"));
    // Valid miss still honors if_not_found
    sh.set(2, 4, form("=XLOOKUP(99,A1:A3,C1:C3,\"miss\")"));
    // Valid hit works
    sh.set(3, 4, form("=XLOOKUP(2,A1:A3,C1:C3,\"miss\")"));

    formula::recalc_all(&mut wb);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(0, 4), Value::Error(ErrKind::Value));
    assert_eq!(sh.value(1, 4), Value::Error(ErrKind::Value));
    assert_eq!(sh.value(2, 4), Value::Text("miss".into()));
    assert_eq!(sh.value(3, 4), Value::Text("R1".into()));
}

#[test]
fn subtotal_rejects_invalid_function_codes() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, num(10.0));
    sh.set(1, 0, num(20.0));
    sh.set(2, 0, num(30.0));
    sh.set(0, 1, form("=SUBTOTAL(209,A1:A3)"));
    sh.set(1, 1, form("=SUBTOTAL(0,A1:A3)"));
    sh.set(2, 1, form("=SUBTOTAL(12,A1:A3)"));
    sh.set(3, 1, form("=SUBTOTAL(9,A1:A3)"));
    sh.set(4, 1, form("=SUBTOTAL(109,A1:A3)"));

    formula::recalc_all(&mut wb);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(0, 1), Value::Error(ErrKind::Value));
    assert_eq!(sh.value(1, 1), Value::Error(ErrKind::Value));
    assert_eq!(sh.value(2, 1), Value::Error(ErrKind::Value));
    assert_eq!(sh.value(3, 1), Value::Number(60.0));
    assert_eq!(sh.value(4, 1), Value::Number(60.0));
}

#[test]
fn chinese_table_names_do_not_corrupt_prefix_siblings_on_rename_or_convert() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, text("金额"));
    sh.set(1, 0, num(10.0));
    sh.set(0, 2, text("金额"));
    sh.set(1, 2, num(20.0));
    sh.tables.push(table::Table {
        name: "销售表".into(),
        display: "销售表".into(),
        range: (0, 0, 1, 0),
        columns: vec!["金额".into()],
        column_ids: vec![1],
        ..Default::default()
    });
    sh.tables.push(table::Table {
        name: "总销售表".into(),
        display: "总销售表".into(),
        range: (0, 2, 1, 2),
        columns: vec!["金额".into()],
        column_ids: vec![1],
        ..Default::default()
    });
    sh.set(4, 0, form("=SUM(销售表[金额])+SUM(总销售表[金额])"));

    assert!(table::rename_table_column(&mut wb, "销售表", "金额", "含税金额"));
    assert_eq!(
        wb.sheet(0).formula_of(4, 0),
        Some("=SUM(销售表[含税金额])+SUM(总销售表[金额])")
    );

    assert!(table::convert_table_to_range(&mut wb, "销售表"));
    let converted = wb.sheet(0).formula_of(4, 0).unwrap();
    assert!(
        converted.contains("总销售表[金额]") && !converted.contains("销售表[含税金额]"),
        "expected only 销售表 to expand, got {converted}"
    );
}

#[test]
fn dv_list_membership_respects_multi_select() {
    let mut wb = Workbook::new_blank();
    let rule = dv::DataValidation {
        kind: dv::DvKind::List,
        multi_select: true,
        allow_blank: true,
        ranges: vec![(0, 0, 5, 0)],
        f1: "\"甲,乙,丙\"".into(),
        ..Default::default()
    };
    wb.sheet_mut(0).dv.push(rule.clone());
    let mut membership = dv::ListMembership::new(&wb, 0, &rule);
    assert_eq!(membership.contains(&Value::Text("甲; 乙".into()), 0, 0), Some(true));
    assert_eq!(membership.contains(&Value::Text("甲; 丁".into()), 0, 0), Some(false));
    assert_eq!(membership.contains(&Value::Text("甲; 甲".into()), 0, 0), Some(false));
    assert_eq!(membership.contains(&Value::Empty, 0, 0), Some(true));
}

#[test]
fn xltx_saved_as_xlsx_normalizes_workbook_content_type() {
    let dir = tempdir().unwrap();
    let base_xlsx = dir.path().join("base.xlsx");
    let xltx_path = dir.path().join("tpl.xltx");
    let out_xlsx = dir.path().join("out.xlsx");

    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, text("模板内容"));
    xlsx::save_atomic(&base_xlsx, &wb).unwrap();

    // Rewrite [Content_Types].xml to a template main ContentType (like Excel .xltx)
    {
        let src = std::fs::File::open(&base_xlsx).unwrap();
        let mut zin = zip::ZipArchive::new(src).unwrap();
        let dst = std::fs::File::create(&xltx_path).unwrap();
        let mut zout = zip::ZipWriter::new(dst);
        for i in 0..zin.len() {
            let mut f = zin.by_index(i).unwrap();
            let name = f.name().unwrap().into_owned();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut f, &mut data).unwrap();
            if name == "[Content_Types].xml" {
                let s = String::from_utf8(data).unwrap().replace(
                    "spreadsheetml.sheet.main+xml",
                    "spreadsheetml.template.main+xml",
                );
                data = s.into_bytes();
            }
            zout.start_file(&name, zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut zout, &data).unwrap();
        }
        zout.finish().unwrap();
    }

    let mut loaded = xlsx::load(&xltx_path).unwrap();
    loaded.sheet_mut(0).set(0, 1, num(123.0));
    loaded.dirty = true;
    xlsx::save_atomic(&out_xlsx, &loaded).unwrap();

    let ct_xml = String::from_utf8(xlsx::read_part(&out_xlsx, "[Content_Types].xml").unwrap()).unwrap();
    assert!(
        ct_xml.contains("spreadsheetml.sheet.main+xml") && !ct_xml.contains("template.main+xml"),
        "ContentTypes was not normalized: {ct_xml}"
    );
}

#[test]
fn xlsx_fresh_roundtrips_rich_underline_strike_and_vert_align() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rich_vert.xlsx");

    let mut wb = Workbook::new_blank();
    let mut cell_style = CellStyle::default();
    cell_style.vert_align = 2; // subscript
    let sid = wb.styles.intern(cell_style);
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, text("H2O"));
        sh.set_style(0, 0, sid);

        sh.set(1, 0, text("AB"));
        let mut r0 = RichRun::plain("A");
        r0.underline = true;
        r0.strikethrough = true;
        r0.vert_align = 1;
        let mut r1 = RichRun::plain("B");
        r1.vert_align = 2;
        sh.rich.insert((1, 0), vec![r0, r1]);
        sh.rich_dirty = true;
    }

    xlsx::save_atomic(&path, &wb).unwrap();
    let back = xlsx::load(&path).unwrap();

    let back_sid = back.sheet(0).style_of(0, 0);
    assert_eq!(back.styles.get(back_sid).vert_align, 2);

    let runs = back.sheet(0).rich.get(&(1, 0)).expect("rich runs must survive roundtrip");
    assert_eq!(runs.len(), 2);
    assert!(runs[0].underline, "underline lost");
    assert!(runs[0].strikethrough, "strikethrough lost");
    assert_eq!(runs[0].vert_align, 1, "superscript lost");
    assert_eq!(runs[1].vert_align, 2, "subscript lost");
}

#[test]
fn autofilter_blank_flag_and_date_groups_or_allows_roundtrip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("af_blank.xlsx");

    let mut wb = Workbook::new_blank();
    let mut date_st = CellStyle::default();
    date_st.format = "yyyy-mm-dd".into();
    let date_sid = wb.styles.intern(date_st);
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, text("日期"));
        // 2026-03-15 -> Excel serial 46096
        sh.set(1, 0, num(46096.0));
        sh.set_style(1, 0, date_sid);
        // 2025-03-15 -> Excel serial 45731
        sh.set(2, 0, num(45731.0));
        sh.set_style(2, 0, date_sid);
        // Row 3 blank
        sh.set(3, 1, text("keep-blank-row"));

        let mut af = Filter {
            range: (0, 0, 3, 1),
            ..Default::default()
        };
        af.allows.insert(0, [String::new()].into_iter().collect());
        af.date_groups.insert(
            0,
            vec![DateGroupItem {
                year: 2026,
                month: None,
                day: None,
                clock: Default::default(),
            }],
        );
        sh.filter = Some(af);
        sh.filter_dirty = true;
    }

    // OR semantics on same column: 2026 date (row 1) AND blank (row 3) stay visible; 2025 (row 2) hidden!
    let hidden = wb.sheet(0).filter.as_ref().unwrap().hidden_row_intervals_with_styles(
        wb.sheet(0),
        &wb.styles,
        DateSystem::D1900,
    );
    assert!(!hidden.contains(&1), "2026 row should match date_groups");
    assert!(hidden.contains(&2), "2025 row should be hidden");
    assert!(!hidden.contains(&3), "blank row should match allows via OR");

    // Save & inspect OOXML uses blank="1" rather than <filter val=""/>
    xlsx::save_atomic(&path, &wb).unwrap();
    let sheet_xml =
        String::from_utf8(xlsx::read_part(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
    assert!(
        sheet_xml.contains("blank=\"1\"") && !sheet_xml.contains("<filter val=\"\"/>"),
        "AutoFilter blank XML mismatch: {sheet_xml}"
    );
    let back = xlsx::load(&path).unwrap();
    let back_af = back.sheet(0).filter.as_ref().expect("filter must survive reload");
    assert!(
        back_af.allows.get(&0).is_some_and(|v| v.iter().any(|s| s.is_empty())),
        "blank allow must survive reload: {:?}",
        back_af.allows
    );
}

#[test]
fn xlinks_break_link_renumbers_names_cf_and_dv() {
    let mut wb = Workbook::new_blank();
    wb.links.push(xlinks::ExternalBook {
        index: 1,
        target: "first.xlsx".into(),
        sheets: vec!["Sheet1".into()],
        ..Default::default()
    });
    wb.links.push(xlinks::ExternalBook {
        index: 2,
        target: "second.xlsx".into(),
        sheets: vec!["Sheet1".into()],
        ..Default::default()
    });
    wb.names.push(("ExtRef".into(), None, "[2]Sheet1!$A$1".into()));
    wb.sheet_mut(0).cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 5, 0)],
        rules: vec![CfRule {
            kind: CfKind::Expr {
                formula: "[2]Sheet1!A1>0".into(),
                dxf: 0,
            },
            stop: false,
            priority: 1,
        }],
        pivot: false,
    });
    wb.sheet_mut(0).dv.push(dv::DataValidation {
        kind: dv::DvKind::List,
        ranges: vec![(0, 1, 5, 1)],
        f1: "=[2]Sheet1!$A$1:$A$3".into(),
        ..Default::default()
    });
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            formula: Some("=[1]Sheet1!A1".into()),
            value: Value::Number(99.0),
        },
    );

    let converted = xlinks::break_link(&mut wb, 0);
    assert_eq!(converted, 1);
    assert_eq!(wb.links.len(), 1);
    assert_eq!(wb.links[0].index, 1);
    assert_eq!(wb.names[0].2, "[1]Sheet1!$A$1");
    match &wb.sheet(0).cf.blocks[0].rules[0].kind {
        CfKind::Expr { formula, .. } => assert_eq!(formula, "[1]Sheet1!A1>0"),
        other => panic!("unexpected CF kind: {other:?}"),
    }
    assert_eq!(wb.sheet(0).dv[0].f1, "=[1]Sheet1!$A$1:$A$3");
}

#[test]
fn pivot_page_filter_location_and_show_as_base_field_roundtrip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("pivot_page_showas.xlsx");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    {
        let s = &mut wb.sheets[0];
        for (i, h) in ["地区", "产品", "金额"].iter().enumerate() {
            s.set(0, i as u32, text(h));
        }
        let rows = [
            ("华东", "A", 10.0),
            ("华东", "B", 20.0),
            ("华北", "A", 30.0),
            ("华北", "B", 40.0),
        ];
        for (i, (r, p, a)) in rows.iter().enumerate() {
            let row = i as u32 + 1;
            s.set(row, 0, text(r));
            s.set(row, 1, text(p));
            s.set(row, 2, num(*a));
        }
    }
    xlsx::save_atomic_with_receipt(&path, &wb).unwrap().apply_to(&mut wb);
    wb.path = Some(path.clone());

    let spec = PivotSpec2 {
        source: (0, 0, 4, 2),
        rows: vec![AxisField {
            col: 1, // 产品 (index 1, NOT 0!)
            group: sheetcore::pivot::GroupBy::None,
        }],
        cols: vec![],
        values: vec![ValueField {
            col: 2,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::RunningTotal,
            base: None,
        }],
        filters: vec![FilterField {
            col: 0,
            keep: vec!["华东".into()],
        }],
        layout: PivotLayout::default(),
    };
    let mut model = sheetcore::pivot_engine::PivotTableModel::new(
        "Pivot1".into(),
        "Data".into(),
        Some(wb.sheets[0].identity),
        0,
        (6, 0),
        spec,
    );
    let computed = sheetcore::pivot_engine::compute_table(&wb.sheets[0], &model);
    assert!(computed.meta.page_filter_rows >= 2, "expected page filter rows in pivot meta");
    let rect = sheetcore::pivot_engine::write_table_styled(
        &mut wb.sheets[0],
        &mut wb.styles,
        model.anchor,
        &computed,
        &model,
    );
    model.rect = rect;
    model.last_meta = computed.meta;
    wb.pivots.push(model);

    xlsx::save_atomic(&path, &wb).unwrap();

    let pt_xml = String::from_utf8(
        xlsx::read_part(&path, "xl/pivotTables/pivotTable1.xml").unwrap(),
    )
    .unwrap();
    // Location starts below page filter rows (row 6 + page_filter_rows) and sets rowPageCount="1"
    assert!(
        pt_xml.contains("rowPageCount=\"1\""),
        "missing rowPageCount=\"1\" in {pt_xml}"
    );
    // Default baseField for RunningTotal must be row axis field col 1 (产品), not hardcoded 0
    assert!(
        pt_xml.contains("baseField=\"1\""),
        "expected baseField=\"1\" (产品), got {pt_xml}"
    );

    // Reload and verify parsed pivot rect aligns with full output rect (starting at row 6)
    let back = xlsx::load(&path).unwrap();
    let pv = back.pivots.first().expect("pivot must reload");
    assert_eq!(pv.rect.0, 6, "parsed pivot rect should start at page filter top row 6");
    assert_eq!(pv.spec.values[0].show_as, ShowAs::RunningTotal);
}

// The expected caches in these inputs were calculated and saved by desktop Excel.
#[test]
fn excel_precision_and_truncation_caches_survive_save_and_reopen() {
    let dir = tempdir().unwrap();
    for filename in ["precision.xlsx", "round.xlsx"] {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/release-192").join(filename);
        let reference = xlsx::load(&src).unwrap();
        let mut book = reference.clone();
        assert_eq!(book.precision_as_displayed, filename == "precision.xlsx");
        // A stale or missing cache cannot make this test pass by package preservation.
        for sh in &mut book.sheets {
            let coords: Vec<_> = sh.formula_cells().map(|(key, _)| key).collect();
            for key in coords { sh.set_formula_cache(key.row, key.col, Value::Number(-999.0)); }
        }
        formula::recalc_all_force(&mut book);
        let file = dir.path().join(filename);
        xlsx::save_atomic(&file, &book).unwrap();
        let reopened = xlsx::load(&file).unwrap();
        assert_eq!(reopened.precision_as_displayed, reference.precision_as_displayed);
        for (key, cell) in reference.sheet(0).iter() {
            let actual = reopened.sheet(0).get(key.row, key.col).unwrap();
            assert_eq!(actual.formula, cell.formula, "{filename} {key:?}");
            match (&actual.value, &cell.value) {
                (Value::Number(a), Value::Number(b)) => assert!((a-b).abs() < 1e-12, "{filename} {key:?}: {a} vs {b}"),
                _ => assert_eq!(actual.value, cell.value),
            }
        }
    }
}

#[test]
fn displayed_precision_respects_formats_inputs_and_cross_sheet_dependents() {
    let dir = tempdir().unwrap();
    let mut wb = Workbook::new_blank();
    wb.precision_as_displayed = true;
    wb.sheets.push(sheetcore::Sheet::new("Totals"));
    let cases = [("General", 43210.56789345), ("0", 43211.), ("0.00", 43210.57),
        ("0.0%", 43210.568), ("#,##0,", 43000.), ("0.00E+00", 43200.), ("##0.0E+00", 43000.),
        ("# ?/?", 43210. + 4./7.), ("# ?/8", 43210.625), ("hh:mm", 43210.56789345)];
    for (r, (fmt, _)) in cases.iter().enumerate() {
        let mut style = wb.styles.get(0).clone();
        style.format = (*fmt).into();
        let id = wb.styles.intern(style);
        wb.sheet_mut(0).set_row_style(r as u32, id);
        wb.sheet_mut(0).set(r as u32, 0, num(43210.56789345));
        wb.sheet_mut(0).set(r as u32, 1, form("=43210.56789345"));
    }
    let sh_name = &wb.sheet(0).name;
    let sum = format!("=SUM('{sh_name}'!A1:B{})", cases.len());
    wb.sheet_mut(1).set(0, 0, form(&sum));
    formula::recalc_all_force(&mut wb);
    let file = dir.path().join("formats.xlsx");
    xlsx::save_atomic(&file, &wb).unwrap();
    let back = xlsx::load(&file).unwrap();
    assert!(back.precision_as_displayed);
    for (r, (fmt, expected)) in cases.iter().enumerate() {
        for col in 0..2 {
            let Value::Number(n) = back.sheet(0).value(r as u32, col) else { panic!("{fmt}") };
            assert!((n-expected).abs() < 1e-9, "{fmt}: {n} vs {expected}");
        }
    }
    let Value::Number(total) = back.sheet(1).value(0,0) else { panic!("cross-sheet SUM") };
    assert!((total - 2.*cases.iter().map(|(_,n)| n).sum::<f64>()).abs() < 1e-8);
    // A format-only change invalidates dependent formula caches at the save boundary.
    let mut edited = back;
    let mut whole = edited.styles.get(0).clone();
    whole.format = "0".to_owned();
    let id = edited.styles.intern(whole);
    edited.sheet_mut(0).set_style(0, 0, id);
    xlsx::save_atomic(&file, &edited).unwrap();
    let back = xlsx::load(&file).unwrap();
    assert_eq!(back.sheet(0).value(0,0), Value::Number(43211.0));
    let Value::Number(after) = back.sheet(1).value(0,0) else { panic!("cross-sheet SUM after restyling") };
    assert!((after - total - (43211.0-43210.56789345)).abs() < 1e-8);
    let binary = dir.path().join("formats.xls");
    xlsx::save_atomic(&binary, &back).unwrap();
    assert!(xlsx::load(&binary).unwrap().precision_as_displayed);
    for name in ["ROUNDDOWN", "TRUNC"] {
        assert_eq!(formula::eval_formula(&back, 0, &format!("={name}(123456789012345+0.5,0)")), FValue::Number(123456789012346.));
        assert_eq!(formula::eval_formula(&back, 0, &format!("={name}(2-1E-14,0)")), FValue::Number(1.));
        for (n, d, expected) in [(-0.29, 2, -0.29), (1.9999999999999, 0, 1.),
            (-29.9, -1, -20.), (12.34, 1000, 12.34), (12.34, -1000, 0.)] {
            assert_eq!(formula::eval_formula(&back, 0, &format!("={name}({n},{d})")), FValue::Number(expected));
        }
    }
}
