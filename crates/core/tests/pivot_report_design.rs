use sheetcore::{
    model::{Cell, Sheet, Value, Workbook},
    pivot::Agg,
    pivot_engine::{
        PivotRowKind, PivotTableModel, ReportLayout, SubtotalPos, compute_table, write_table_styled,
    },
    pivot_multi::{AxisField, PivotSpec2, ShowAs, ValueField},
    xlsx,
};

#[test]
fn three_levels_keep_inner_subtotals_repeat_blank_rows_collapse_and_merged_labels_on_refresh() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    let src = &mut wb.sheets[0];
    for (i, name) in ["Region", "City", "Team", "Sale"].iter().enumerate() {
        src.set(
            0,
            i as u32,
            Cell {
                value: Value::text(*name),
                formula: None,
            },
        );
    }
    for (i, (region, city, team, sale)) in [
        ("East", "A", "i", 10.),
        ("East", "A", "j", 20.),
        ("East", "B", "k", 30.),
        ("West", "C", "l", 40.),
    ]
    .into_iter()
    .enumerate()
    {
        for (c, value) in [
            Value::text(region),
            Value::text(city),
            Value::text(team),
            Value::Number(sale),
        ]
        .into_iter()
        .enumerate()
        {
            src.set(
                1 + i as u32,
                c as u32,
                Cell {
                    value,
                    formula: None,
                },
            );
        }
    }
    let mut p = PivotTableModel::new(
        "Report1".into(),
        "Data".into(),
        Some(src.identity),
        1,
        (2, 0),
        PivotSpec2 {
            source: (0, 0, 4, 3),
            rows: (0..3).map(AxisField::plain).collect(),
            cols: Vec::new(),
            filters: Vec::new(),
            values: vec![ValueField {
                col: 3,
                agg: Agg::Sum,
                label: Some("Total".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            layout: Default::default(),
        },
    );
    p.options.report_layout = ReportLayout::Tabular;
    p.options.merge_labels = true;
    p.options.subtotal_pos = SubtotalPos::Bottom;
    p.options.row_ext[1].repeat_labels = true;
    p.options.row_ext[0].blank_line = true;
    let result = compute_table(wb.sheet(0), &p);
    let rows = &result.grid.rows;
    assert_eq!(rows[1][1], Value::text("A"));
    assert_eq!(rows[2][1], Value::text("A 汇总"));
    assert_eq!(rows[2][3], Value::Number(30.));
    assert_eq!(rows[5][0], Value::text("East 汇总"));
    assert_eq!(result.row_kinds_data[6], PivotRowKind::Blank);
    assert!(result.meta.drill_filter_at(9, 3).is_none());
    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &result, &p);
    p.last_meta = result.meta;
    assert!(wb.sheet(1).merges.contains(&(3, 0, 7, 0)));
    assert!(wb.sheet(1).merges.contains(&(5, 1, 5, 2)));
    p.options.row_ext[1].collapsed_items.push("A".into());
    wb.pivots.push(p);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("design.xlsx");
    xlsx::save(&path, &wb).unwrap();
    let wb = xlsx::load(&path).unwrap();
    let p = &wb.pivots[0];
    assert!(
        p.options.merge_labels
            && p.options.row_ext[0].blank_line
            && p.options.row_ext[1].repeat_labels
    );
    assert!(!p.options.row_ext[0].repeat_labels);
    let r = compute_table(wb.sheet(0), p);
    assert_eq!(r.grid.rows[0][1], Value::text("A"));
    assert_eq!(r.grid.rows[0][3], Value::Number(30.));
    assert!(
        r.meta
            .collapse_buttons
            .iter()
            .any(|b| b.path == ["East", "A"] && b.collapsed)
    );
}
