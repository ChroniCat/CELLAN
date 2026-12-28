use sheetcore::{
    formula,
    model::{Cell, Value, Workbook},
    xlsx,
};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pivot-review")
        .join(name)
}
fn formula_cell(wb: &mut Workbook, si: usize, r: u32, c: u32, f: &str) {
    wb.sheet_mut(si).set(
        r,
        c,
        Cell {
            value: Value::Empty,
            formula: Some(f.into()),
        },
    );
}
#[test]
fn grouped_and_cross_tabulated_formulas_with_filters_subtotals_and_lambda() {
    let mut wb = Workbook::new_blank();
    for (i, (region, year, amount)) in [
        ("B", 2024., 11.),
        ("A", 2025., 5.),
        ("A", 2024., 7.),
        ("A", 2025., 3.),
    ]
    .iter()
    .enumerate()
    {
        for (j, v) in [
            Value::Text((*region).into()),
            Value::Number(*year),
            Value::Number(*amount),
        ]
        .into_iter()
        .enumerate()
        {
            wb.sheet_mut(0).set(
                i as u32,
                j as u32,
                Cell {
                    value: v,
                    formula: None,
                },
            );
        }
    }
    formula_cell(&mut wb, 0, 0, 4, "=GROUPBY(A1:A4,C1:C4,SUM,0,1)");
    formula_cell(&mut wb, 0, 0, 7, "=PIVOTBY(A1:A4,B1:B4,C1:C4,SUM,0,1,,1)");
    formula_cell(
        &mut wb,
        0,
        6,
        4,
        "=LET(reducer,LAMBDA(items,MAX(items)-MIN(items)),GROUPBY(A1:A4,C1:C4,reducer,0,0,,B1:B4=2025))",
    );
    formula::recalc_all(&mut wb);
    for (r, c, val) in [
        (0, 5, 15.),
        (1, 5, 11.),
        (2, 5, 26.),
        (1, 8, 7.),
        (1, 9, 8.),
        (3, 10, 26.),
        (6, 5, 2.),
    ] {
        assert_eq!(wb.sheet(0).value(r, c), Value::Number(val), "{r} {c}");
    }
}
#[test]
fn excel_two_input_data_table_remains_live_after_save() {
    let mut wb = xlsx::load(&fixture("native-data-table.xlsx")).unwrap();
    assert!(!wb.load_incomplete);
    assert_eq!(wb.sheet(0).formula_of(2, 4), Some("=TABLE(A1,A2)"));
    wb.sheet_mut(0).set(
        0,
        4,
        Cell {
            value: Value::Number(9.),
            formula: None,
        },
    );
    formula::recalc_all(&mut wb);
    assert_eq!(wb.sheet(0).value(2, 4), Value::Number(96.));
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("data.xlsx");
    xlsx::save(&out, &wb).unwrap();
    let mut back = xlsx::load(&out).unwrap();
    assert!(!back.load_incomplete);
    assert_eq!(back.sheet(0).formula_of(2, 4), Some("=TABLE(A1,A2)"));
    back.sheet_mut(0).set(
        2,
        2,
        Cell {
            value: Value::Number(8.),
            formula: None,
        },
    );
    formula::recalc_all(&mut back);
    assert_eq!(back.sheet(0).value(2, 4), Value::Number(98.));
}
#[test]
fn excel_getpivotdata_resolves_visible_groups_and_grand_total() {
    let mut wb = xlsx::load(&fixture("native-pivot-controls.xlsx")).unwrap();
    assert_eq!(wb.pivots.len(), 1);
    let p = &wb.pivots[0];
    let si = p.target_sheet;
    let src = wb.sheets.iter().find(|s| s.name == "Data").unwrap();
    let region = src.value(1, 0).display();
    let year = src.value(1, 1).display();
    let mut expected = 0.;
    let mut total = 0.;
    for r in 1..=4 {
        let Value::Number(n) = src.value(r, 2) else {
            panic!()
        };
        total += n;
        if src.value(r, 0).display() == region && src.value(r, 1).display() == year {
            expected += n;
        }
    }
    formula_cell(
        &mut wb,
        si,
        0,
        10,
        &format!(r#"=GETPIVOTDATA("Sales",B5,"Region","{region}","Year",{year})"#),
    );
    formula_cell(&mut wb, si, 1, 10, r#"=GETPIVOTDATA("Sales",B5)"#);
    formula_cell(
        &mut wb,
        si,
        2,
        10,
        r#"=GETPIVOTDATA("Sales",B5,"Region","missing")"#,
    );
    formula::recalc_all(&mut wb);
    assert_eq!(wb.sheet(si).value(0, 10), Value::Number(expected));
    assert_eq!(wb.sheet(si).value(1, 10), Value::Number(total));
    assert_eq!(
        wb.sheet(si).value(2, 10),
        Value::Error(formula::ErrKind::Ref)
    );
}

#[test]
fn native_pivot_objects_survive_rebuild() {
    let mut wb = xlsx::load(&fixture("native-pivot-controls.xlsx")).unwrap();
    let p = &wb.pivots[0];
    let si = p.target_sheet;
    assert_eq!(p.options.slicers.len(), 2);
    assert!(p.options.slicers.iter().any(|s| s.timeline));
    assert!(
        wb.sheet(si)
            .charts
            .iter()
            .any(|c| c.pivot_source.ends_with("!SalesPivot"))
    );
    wb.pivots[0].modified = true;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("analysis.xlsx");
    xlsx::save(&out, &wb).unwrap();
    let back = xlsx::load(&out).unwrap();
    assert_eq!(back.pivots.len(), 1);
    assert_eq!(back.pivots[0].options.slicers.len(), 2);
    assert_eq!(back.sheet(si).charts.len(), 1);
}

#[test]
fn newly_authored_workbook_has_native_controls_and_pivotchart() {
    use sheetcore::{
        model::Sheet,
        pivot_engine::{compute_table, write_table_styled},
    };
    let source = xlsx::load(&fixture("native-pivot-controls.xlsx")).unwrap();
    let sheet = source.sheets.iter().find(|s| s.name == "Data").unwrap();
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    for r in 0..5 {
        for c in 0..4 {
            wb.sheets[0].set(
                r,
                c,
                Cell {
                    value: sheet.value(r, c),
                    formula: None,
                },
            );
        }
    }
    let mut model = source.pivots[0].clone();
    model.target_sheet = 1;
    model.source_sheet_id = Some(wb.sheet(0).identity);
    model.imported_part = None;
    model.modified = true;
    for ctrl in &mut model.options.slicers {
        ctrl.display_sheet = None;
        ctrl.native_name.clear();
        ctrl.cache_name.clear();
    }
    let computed = compute_table(wb.sheet(0), &model);
    model.rect = write_table_styled(
        &mut wb.sheets[1],
        &mut wb.styles,
        model.anchor,
        &computed,
        &model,
    );
    model.last_meta = computed.meta;
    let mut chart = sheetcore::chart_write::chart_from_selection(
        wb.sheet(1),
        "Report",
        model.rect,
        "Sales",
        sheetcore::charts::ChartKind::Column,
    );
    chart.pivot_source = "[]Report!SalesPivot".into();
    wb.sheets[1].charts.push(chart);
    wb.sheets[1].charts_dirty = true;
    wb.pivots.push(model);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("new-pivot-controls.xlsx");
    xlsx::save(&out, &wb).unwrap();
    let back = xlsx::load(&out).unwrap();
    assert_eq!(back.pivots.len(), 1);
    assert_eq!(back.pivots[0].options.slicers.len(), 2);
    assert!(
        back.sheet(1).charts[0]
            .pivot_source
            .ends_with("!SalesPivot")
    );
}

#[test]
fn removing_last_timeline_and_slicer_does_not_resurrect_on_reopen() {
    let mut wb = xlsx::load(&fixture("native-pivot-controls.xlsx")).unwrap();
    wb.pivots[0].options.slicers.clear();
    wb.pivots[0].modified = true;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("removed.xlsx");
    xlsx::save(&out, &wb).unwrap();
    let back = xlsx::load(&out).unwrap();
    assert!(back.pivots[0].options.slicers.is_empty());
    let z = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
    assert!(
        !z.file_names()
            .flatten()
            .any(|n| n.starts_with("xl/slicerCaches/") || n.starts_with("xl/timelineCaches/"))
    );
}

#[test]
fn show_as_uses_the_selected_row_axis_and_explicit_member() {
    use sheetcore::{
        pivot_engine::{PivotRowKind, compute_table},
        pivot_multi::ShowAs,
    };
    let wb = xlsx::load(&fixture("native-pivot-controls.xlsx")).unwrap();
    let mut p = wb.pivots[0].clone();
    p.spec.cols.clear();
    p.spec.values[0].show_as = ShowAs::PercentDifferencePrev;
    let src = wb.sheets.iter().find(|s| s.name == "Data").unwrap();
    let reference = src.value(1, 0).display();
    p.spec.values[0].base = Some((0, reference.clone()));
    let result = compute_table(src, &p);
    let mut totals = std::collections::HashMap::<String, f64>::new();
    for r in 1..=4 {
        if let Value::Number(n) = src.value(r, 2) {
            *totals.entry(src.value(r, 0).display()).or_default() += n;
        }
    }
    let base = totals[&reference];
    for (i, kind) in result.row_kinds_data.iter().enumerate() {
        if *kind == PivotRowKind::Detail {
            let row = &result.grid.rows[i];
            let expected = (totals[&row[0].display()] - base) / base;
            assert_eq!(row[1], Value::Number(expected));
        }
    }
}

#[test]
fn editing_one_report_preserves_shared_pivot_cache_connections() {
    let mut wb = xlsx::load(&fixture("shared-native-pivots.xlsx")).unwrap();
    assert_eq!(wb.pivots.len(), 2);
    wb.pivots[0].modified = true;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("shared-pivot-result.xlsx");
    xlsx::save(&out, &wb).unwrap();
    let back = xlsx::load(&out).unwrap();
    assert_eq!(back.pivots.len(), 2);
    assert_eq!(back.pivots[0].imported_cache, back.pivots[1].imported_cache);
    assert!(back.pivots.iter().all(|p| p.options.slicers.len() == 2));
}

#[test]
fn excel_eta_reduced_aggregations_round_trip_and_recalculate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("eta.xlsx");
    let mut wb = Workbook::new_blank();
    for (r, group, axis, val) in [(0, "A", "Q1", 2.),(1,"A","Q1",3.),(2,"B","Q2",9.)] {
        for (c,value) in [Value::Text(group.into()),Value::Text(axis.into()),Value::Number(val)].into_iter().enumerate() {
            wb.sheet_mut(0).set(r,c as u32,Cell {value,formula:None});
        }
    }
    let formula = "_xlfn.PIVOTBY(A1:A3,B1:B3,C1:C3,_xleta.SUM,0,0,,0)";
    formula_cell(&mut wb,0,0,5,formula);
    formula_cell(&mut wb,0,0,10,"=GROUPBY(A1:A3,C1:C3,SUM,0,0)");
    formula::recalc_all(&mut wb);
    assert_eq!(wb.sheet(0).value(1,6), Value::Number(5.));
    assert_eq!(wb.sheet(0).value(0,11), Value::Number(5.));
    xlsx::save_atomic(&path,&wb).unwrap();
    let xml=String::from_utf8(xlsx::read_part(&path,"xl/worksheets/sheet1.xml").unwrap()).unwrap();
    assert!(xml.contains("_xlfn.GROUPBY(A1:A3,C1:C3,_xleta.SUM,0,0)"),"{xml}");
    assert!(xml.contains(formula), "{xml}");
    let mut reopened=xlsx::load(&path).unwrap();
    reopened.sheet_mut(0).set(0,2,Cell {value:Value::Number(17.),formula:None});
    formula::recalc_all(&mut reopened);
    assert_eq!(reopened.sheet(0).value(1,6), Value::Number(20.));
    assert_eq!(reopened.sheet(0).value(0,11), Value::Number(20.));
    assert_eq!(sheetcore::add_fn_prefixes("GROUPBY(A1:A2,B1:B2,HSTACK(SUM,MAX),0)"),
        "_xlfn.GROUPBY(A1:A2,B1:B2,_xlfn.HSTACK(_xleta.SUM,_xleta.MAX),0)");
}

#[test]
fn pivotby_default_key_sort_only_adds_the_grand_total() {
    let mut w=Workbook::new_blank();
    for (r,(parent,child,metric,v)) in [("A",1.,"x",10.),("B",2.,"y",20.),("B",3.,"y",30.)].into_iter().enumerate() {
        for (c,val) in [Value::Text(parent.into()),Value::Number(child),Value::Text(metric.into()),Value::Number(v)].into_iter().enumerate() {
            w.sheet_mut(0).set(r as u32,c as u32,Cell {value:val,formula:None});
        }
    }
    formula_cell(&mut w,0,0,6,"=PIVOTBY(A1:B3,C1:C3,D1:D3,SUM)");
    formula::recalc_all(&mut w);
    let sh=w.sheet(0);
    assert_eq!(sh.value(0,6),Value::Text("".into()));
    assert_eq!(sh.value(1,7),Value::Number(1.));
    assert_eq!(sh.value(1,9),Value::Text("".into()));
    assert_eq!(sh.value(2,7),Value::Number(2.));
    assert_eq!(sh.value(3,7),Value::Number(3.));
    assert_eq!(sh.value(4,6),Value::Text("总计".into()));
    assert_eq!(sh.value(4,10),Value::Number(60.));
    assert_eq!(sh.value(5,10),Value::Empty);
}

#[test]
fn excel_groupby_subtotals_leave_the_child_empty_and_hstack_names_its_reducers() {
    let mut wb = Workbook::new_blank();
    for (row, (region, product, amount)) in [
        ("North", "A", 10.),
        ("North", "B", 20.),
        ("South", "A", 40.),
    ]
    .into_iter()
    .enumerate()
    {
        for (col, value) in [
            Value::text(region),
            Value::text(product),
            Value::Number(amount),
        ]
        .into_iter()
        .enumerate()
        {
            wb.sheet_mut(0).set(
                row as u32,
                col as u32,
                Cell {
                    value,
                    formula: None,
                },
            );
        }
    }
    formula_cell(&mut wb, 0, 0, 4, "=GROUPBY(A1:B3,C1:C3,SUM,,2)");
    formula_cell(&mut wb, 0, 0, 9, "=GROUPBY(A1:A3,C1:C3,HSTACK(SUM,COUNT))");
    formula::recalc_all(&mut wb);
    let sheet = wb.sheet(0);
    assert_eq!(sheet.value(2, 4).display(), "North");
    assert_eq!(sheet.value(2, 5).display(), "");
    assert_eq!(sheet.value(2, 6), Value::Number(30.));
    assert_eq!(sheet.value(5, 4).display(), "总计");
    assert_eq!(sheet.value(5, 5).display(), "");
    assert_eq!(sheet.value(0, 9).display(), "");
    assert_eq!(sheet.value(0, 10).display(), "SUM");
    assert_eq!(sheet.value(0, 11).display(), "COUNT");
    assert_eq!(sheet.value(1, 9).display(), "North");
    assert_eq!(sheet.value(1, 10), Value::Number(30.));
    assert_eq!(sheet.value(1, 11), Value::Number(2.));
}

#[test]
fn real_excel_pivot_fixtures_resolve_dynamic_style_and_aligned_filter_buttons() {
    use sheetcore::pivot_engine::PivotFilterTarget;

    // 1. native-pivot-controls.xlsx: B5:F9, firstDataRow=2, PivotStyleLight16
    let wb = xlsx::load(&fixture("native-pivot-controls.xlsx")).unwrap();
    assert_eq!(wb.pivots.len(), 1);
    let p = &wb.pivots[0];
    assert_eq!(p.options.style_name.as_deref(), Some("PivotStyleLight16"));
    assert_eq!(p.last_meta.header_rows, 2);
    // 表头行（Row 5 = r=4, Row 6 = r=5）和总计行（Row 9 = r=8）应解析出浅蓝底色与加粗
    let h0 = p.render_cell_style(4, 1).expect("表头 B5 应有动态样式");
    assert!(h0.fill.is_some() && h0.bold);
    let h1 = p.render_cell_style(5, 1).expect("表头 B6 应有动态样式");
    assert!(h1.fill.is_some() && h1.bold);
    let gt = p.render_cell_style(8, 1).expect("总计行 B9 应有动态样式");
    assert!(gt.fill.is_some() && gt.bold);
    // 列字段筛选按钮应在首表头行 (r=4)，行字段筛选按钮应在末表头行 (r=5) — 不得漂移到数据行 r=6
    for fb in &p.last_meta.filter_buttons {
        match fb.target {
            PivotFilterTarget::ColField(_) => assert_eq!(fb.row, 4, "列字段筛选按钮应在 Row 5: {fb:?}"),
            PivotFilterTarget::RowField(_) => assert_eq!(fb.row, 5, "行字段筛选按钮应在 Row 6: {fb:?}"),
            PivotFilterTarget::PageFilter(_) => {}
        }
    }

    // 2. shared-native-pivots.xlsx: 两个透视表均带 PivotStyleLight16
    let shared = xlsx::load(&fixture("shared-native-pivots.xlsx")).unwrap();
    assert_eq!(shared.pivots.len(), 2);
    for sp in &shared.pivots {
        assert_eq!(sp.options.style_name.as_deref(), Some("PivotStyleLight16"));
        let top_hdr = sp
            .render_cell_style(sp.anchor.0 + sp.last_meta.page_filter_rows, sp.anchor.1)
            .expect("导入透视表首表头应有动态样式");
        assert!(top_hdr.fill.is_some() && top_hdr.bold);
    }
}
