use sheetcore::{Cell, Value, Workbook, cf, data_tools, dv, formula, table, xlinks, xlsx};
use tempfile::tempdir;
fn num(x: f64) -> Cell {
    Cell {
        formula: None,
        value: Value::Number(x),
    }
}
fn text(s: &str) -> Cell {
    Cell {
        formula: None,
        value: Value::Text(s.into()),
    }
}
#[test]
fn retarget_and_break_last_external_link_updates_the_persisted_package() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("预算.xlsx");
    let mut wb = Workbook::new_blank();
    wb.links.push(xlinks::ExternalBook {
        index: 1,
        target: "old.xlsx".into(),
        sheets: vec!["Sheet1".into()],
        ..Default::default()
    });
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            formula: Some("=[1]Sheet1!A1".into()),
            value: Value::Number(55.),
        },
    );
    xlsx::save_atomic(&path, &wb).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    assert_eq!(wb.links.len(), 1);
    let part = wb.links[0].part.clone();
    wb.links[0].target = "A&B's.xlsx".into();
    wb.dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    assert_eq!(wb.links[0].target, "A&B's.xlsx");
    let previous = wb.sheet(0).value(0, 0);
    assert_eq!(xlinks::break_link(&mut wb, 0), 1);
    xlsx::save_atomic(&path, &wb).unwrap();
    for name in [&part, "xl/externalLinks/_rels/externalLink1.xml.rels"] {
        assert!(xlsx::read_part(&path, name).is_none(), "{name}")
    }
    for name in [
        "xl/workbook.xml",
        "xl/_rels/workbook.xml.rels",
        "[Content_Types].xml",
    ] {
        let bytes = xlsx::read_part(&path, name).unwrap();
        let xml = String::from_utf8(bytes).unwrap();
        assert!(
            !xml.contains("externalLink") && !xml.contains("externalReference"),
            "{name}"
        );
    }
    let wb = xlsx::load(&path).unwrap();
    assert!(wb.links.is_empty());
    assert!(wb.sheet(0).formula_of(0, 0).is_none());
    assert_eq!(wb.sheet(0).value(0, 0), previous);
}
#[test]
fn multiselect_validates_all_values_and_preserves_punctuation_and_excel_dropdown() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("dv.xlsx");
    let mut wb = Workbook::new_blank();
    let rule = dv::DataValidation {
        kind: dv::DvKind::List,
        multi_select: true,
        ranges: vec![(0, 0, 8, 0)],
        f1: "=$B$1:$B$2".into(),
        ..Default::default()
    };
    for (r, s) in [r"甲;\组", "乙"].into_iter().enumerate() {
        wb.sheet_mut(0).set(r as u32, 1, text(s));
    }
    wb.sheet_mut(0).dv.push(rule);
    wb.sheet_mut(0).dv_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();
    let wb = xlsx::load(&path).unwrap();
    let d = &wb.sheet(0).dv[0];
    assert!(d.multi_select && d.show_dropdown);
    let a = dv::toggle_selected("", r"甲;\组");
    let both = dv::toggle_selected(&a, "乙");
    assert_eq!(dv::selected_items(&both), [r"甲;\组", "乙"]);
    assert_eq!(dv::toggle_selected(&both, "乙"), a);
    let valid = |text: &str| {
        dv::validate_wb(
            &wb,
            0,
            d,
            &Value::Text(text.into()),
            0,
            0,
            |_, _, _| unreachable!(),
        )
    };
    assert!(valid(&both));
    assert!(!valid(&dv::toggle_selected(&both, "丙")));
    assert!(!valid("乙; 乙"));
}
#[test]
fn combined_table_rows_and_calculated_column_survive_save_and_insert() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("table.xlsx");
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for (i, name) in ["数量", "金额"].into_iter().enumerate() {
        sh.set(0, i as u32, text(name))
    }
    sh.set(1, 0, num(3.));
    sh.set(1, 1, num(999.));
    sh.set(2, 0, num(5.));
    sh.set(2, 1, num(888.));
    sh.tables.push(table::Table {
        name: "Table1".into(),
        display: "Table1".into(),
        range: (0, 0, 2, 1),
        columns: vec!["数量".into(), "金额".into()],
        calculated_columns: [("金额".into(), "A2*2".into())].into(),
        ..Default::default()
    });
    sh.tables_dirty = true;
    assert_eq!(
        formula::eval_formula(&wb, 0, "=ROWS(Table1[[#Headers],[#Data],[金额]])"),
        formula::FValue::Number(3.)
    );
    xlsx::save_atomic(&path, &wb).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    assert_eq!(
        wb.sheet(0).tables[0]
            .calculated_columns
            .get("金额")
            .map(String::as_str),
        Some("A2*2")
    );
    wb.sheet_mut(0).insert_rows(3, 1);
    assert_eq!(wb.sheet(0).formula_of(3, 1), Some("=A4*2"));
    assert_eq!(wb.sheet(0).value(2, 1), Value::Number(888.));
}
#[test]
fn icon_sort_uses_visible_reversed_icon_and_preserves_equal_order() {
    for (asc, expected) in [(true, [9., 2., 5.]), (false, [2., 5., 9.])] {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        for (r, n) in [2., 9., 5.].into_iter().enumerate() {
            sh.set(r as u32, 0, num(n))
        }
        sh.cf.blocks.push(cf::CfBlock {
            ranges: vec![(0, 0, 2, 0)],
            rules: vec![cf::CfRule {
                priority: 1,
                stop: false,
                kind: cf::CfKind::IconSet {
                    set: "3Arrows".into(),
                    reverse: true,
                    show_value: true,
                    thresholds: vec![
                        cf::Cfvo::min(),
                        cf::Cfvo::new(cf::CfvoKind::Num, 4.),
                        cf::Cfvo::new(cf::CfvoKind::Num, 8.),
                    ],
                },
            }],
            pivot: false,
        });
        let key = data_tools::SortKey {
            col: 0,
            asc,
            ignore_case: false,
            mode: data_tools::SortMode::Icon {
                set: "3Arrows".into(),
                level: 0,
            },
        };
        let plan = data_tools::plan_sort_multi_with_styles(
            sh,
            None,
            0,
            (0, 0, 2, 0),
            &[key],
            false,
            false,
        )
        .unwrap();
        plan.apply(sh);
        for (r, n) in expected.into_iter().enumerate() {
            assert_eq!(sh.value(r as u32, 0), Value::Number(n))
        }
    }
}

#[test]
fn sort_by_conditional_fill_uses_cross_sheet_formula_and_native_rule_priority() {
    let mut wb = Workbook::new_blank();
    wb.sheets.push(sheetcore::Sheet::new("Limit"));
    wb.sheet_mut(1).set(0, 0, num(8.));
    let sh = wb.sheet_mut(0);
    for (r, n) in [2., 9., 5.].into_iter().enumerate() {
        sh.set(r as u32, 0, num(n))
    }
    let red = [230, 10, 20];
    sh.cf.dxfs.push(cf::Dxf {
        fill: Some(red),
        ..Default::default()
    });
    sh.cf.blocks.push(cf::CfBlock {
        ranges: vec![(0, 0, 2, 0)],
        rules: vec![cf::CfRule {
            priority: 1,
            stop: true,
            kind: cf::CfKind::Expr {
                formula: "A1>Limit!$A$1".into(),
                dxf: 0,
            },
        }],
        pivot: false,
    });
    let key = data_tools::SortKey {
        col: 0,
        asc: true,
        ignore_case: false,
        mode: data_tools::SortMode::FillColor(Some(red)),
    };
    let plan = data_tools::plan_sort_multi_with_context(
        wb.sheet(0),
        Some(&wb.styles),
        Some(&wb),
        0,
        (0, 0, 2, 0),
        &[key],
        false,
        false,
    )
    .unwrap();
    plan.apply(wb.sheet_mut(0));
    assert_eq!(wb.sheet(0).value(0, 0), Value::Number(9.));
    assert_eq!(wb.sheet(0).value(1, 0), Value::Number(2.));
}

#[test]
fn structural_edits_keep_the_calculated_column_anchored_at_the_first_data_row() {
    use sheetcore::structural::{apply_structural_wb,Structural};
    let mut wb=Workbook::new_blank();
    wb.sheet_mut(0).tables.push(table::Table{name:"Sales".into(),display:"Sales".into(),range:(0,0,2,1),columns:vec!["Qty".into(),"Total".into()],calculated_columns:[("Total".into(),"A2*2".into())].into(),..Default::default()});
    apply_structural_wb(&mut wb,0,&Structural::InsertCols{at:0,n:1});
    assert_eq!(wb.sheet(0).tables[0].calculated_columns["Total"],"B2*2");
    apply_structural_wb(&mut wb,0,&Structural::InsertRows{at:1,n:1});
    assert_eq!(wb.sheet(0).tables[0].calculated_columns["Total"],"B2*2");
    apply_structural_wb(&mut wb,0,&Structural::DeleteRows{at:1,n:1});
    assert_eq!(wb.sheet(0).tables[0].calculated_columns["Total"],"B2*2");
}
