use sheetcore::{
    Cell, Sheet, Value, Workbook,
    pivot::Agg,
    pivot_engine::{
        FieldSortMode, PivotRowKind, PivotTableModel, ReportLayout, TopNFilter, TopNKind,
        compute_table, compute_table_with_styles, default_value_aggregation,
        drill_down_row_indices, write_table_styled,
    },
    pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField},
    xlsx,
};

fn put(sheet: &mut Sheet, row: u32, col: u32, value: Value) {
    sheet.set(
        row,
        col,
        Cell {
            value,
            formula: None,
        },
    );
}

fn sales() -> (Workbook, PivotTableModel) {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    let source = &mut wb.sheets[0];
    for (i, name) in ["Region", "Item", "Sale"].into_iter().enumerate() {
        put(source, 0, i as u32, Value::text(name));
    }
    for (i, (region, item, amount)) in [
        ("North", "A", 10.0),
        ("North", "B", 3.0),
        ("South", "A", 1.0),
        ("South", "B", 6.0),
    ]
    .into_iter()
    .enumerate()
    {
        put(source, i as u32 + 1, 0, Value::text(region));
        put(source, i as u32 + 1, 1, Value::text(item));
        put(source, i as u32 + 1, 2, Value::Number(amount));
    }
    let mut pivot = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(source.identity),
        1,
        (2, 1),
        PivotSpec2 {
            source: (0, 0, 4, 2),
            rows: vec![],
            cols: vec![],
            values: vec![],
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    pivot.options.report_layout = ReportLayout::Compact;
    (wb, pivot)
}

fn measure(agg: Agg) -> ValueField {
    ValueField {
        col: 2,
        agg,
        label: None,
        show_as: ShowAs::Normal,
        base: None,
    }
}

fn roundtrip(mut wb: Workbook, mut pivot: PivotTableModel) -> Workbook {
    pivot.ensure_ext_synced();
    let result = compute_table(wb.sheet(0), &pivot);
    pivot.rect = write_table_styled(
        &mut wb.sheets[1],
        &mut wb.styles,
        pivot.anchor,
        &result,
        &pivot,
    );
    assert_eq!(pivot.rect, result.meta.rect);
    pivot.last_meta = result.meta;
    wb.pivots.push(pivot);
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("report.xlsx");
    xlsx::save(&path, &wb).unwrap();
    xlsx::load(&path).unwrap()
}

#[test]
fn source_errors_reach_subtotals_and_native_error_and_missing_captions_survive_refresh() {
    use sheetcore::formula::ErrKind;
    let (mut wb, mut p) = sales();
    let src = &mut wb.sheets[0];
    put(src, 1, 2, Value::Error(ErrKind::Div0));
    put(src, 2, 2, Value::text("x"));
    src.remove(4, 2);
    p.spec.rows.push(AxisField::plain(0));
    p.spec.cols.push(AxisField::plain(1));
    p.spec.values.push(measure(Agg::Sum));
    let r = compute_table(src, &p);
    assert_eq!(r.grid.rows[0][1], Value::Error(ErrKind::Div0));
    assert_eq!(r.grid.rows[0][2], Value::Number(0.));
    assert_eq!(r.grid.rows[1][2], Value::Empty);
    assert_eq!(r.grid.rows.last().unwrap().last(), Some(&Value::Error(ErrKind::Div0)));
    p.spec.values[0].agg = Agg::Count;
    assert_eq!(compute_table(src, &p).grid.rows[0][1], Value::Number(1.));
    p.spec.values[0].agg = Agg::CountNums;
    assert_eq!(compute_table(src, &p).grid.rows[0][1], Value::Error(ErrKind::Div0));
    p.spec.values[0].agg = Agg::Sum;
    p.options.error_cell_text = Some("有错误".into());
    p.options.empty_cell_text = "无记录".into();
    p.options.autofit_cols = false;
    let back = roundtrip(wb,p);
    let p = &back.pivots[0];
    assert!(!p.options.autofit_cols);
    let r = compute_table(back.sheet(0), p);
    assert_eq!(r.grid.rows[0][1], Value::text("有错误"));
    assert_eq!(r.grid.rows[1][2], Value::text("无记录"));
}

#[test]
fn first_field_in_each_area_matches_wps_range_and_grand_totals() {
    let (wb, mut p) = sales();
    p.spec.rows.push(AxisField::plain(0));
    let report = compute_table(wb.sheet(0), &p);
    assert_eq!(report.meta.rect, (2, 1, 5, 1));
    assert_eq!(report.grid.headers[0], ["行标签"]);
    assert_eq!(
        report
            .grid
            .rows
            .iter()
            .map(|r| r[0].display())
            .collect::<Vec<_>>(),
        ["North", "South", "总计"]
    );
    assert!(report.meta.drill_filter_at(3, 1).is_none());

    p.spec.cols = std::mem::take(&mut p.spec.rows);
    let report = compute_table(wb.sheet(0), &p);
    assert_eq!(report.meta.rect, (2, 1, 3, 3));
    assert_eq!(report.grid.headers[0], ["列标签", "", ""]);
    assert_eq!(report.grid.headers[1], ["North", "South", "总计"]);
    assert!(report.grid.rows.is_empty());
    let back = roundtrip(wb.clone(), p.clone());
    assert_eq!(back.pivots[0].last_meta.row_label_cols, 0);
    assert!(back.pivots[0].last_meta.col_is_grand_total[2]);
    assert!(
        back.pivots[0]
            .last_meta
            .col_value_idx
            .iter()
            .all(Option::is_none)
    );

    p.spec.values.push(measure(Agg::Sum));
    let report = compute_table(wb.sheet(0), &p);
    assert_eq!(report.grid.headers[0], ["", "列标签", "", ""]);
    assert_eq!(report.grid.headers[1], ["", "North", "South", "总计"]);
    assert_eq!(
        report.grid.rows[0],
        [
            Value::text("求和项:Sale"),
            Value::Number(13.),
            Value::Number(7.),
            Value::Number(20.)
        ]
    );
    p.spec.cols.clear();
    p.options.auto_refresh = false;
    p.options.auto_expand_source = false;
    let back = roundtrip(wb.clone(), p.clone());
    let pivot = &back.pivots[0];
    assert_eq!(pivot.rect, (2, 1, 3, 1));
    assert!(pivot.last_meta.drill_filter_at(3, 1).is_some());
    assert_eq!(back.sheet(1).value(3, 1), Value::Number(20.));
    assert!(
        !pivot.options.auto_refresh
            && !pivot.options.auto_expand_source
            && !pivot.options.refresh_on_load
    );

    p.spec.values.clear();
    p.spec.filters.push(FilterField {
        col: 0,
        keep: vec!["South".into()],
    });
    let back = roundtrip(wb, p);
    assert_eq!(back.sheet(1).value(2, 1), Value::text("Region"));
    assert_eq!(back.sheet(1).value(2, 2), Value::text("South"));
    assert_eq!(back.pivots[0].last_meta.filter_buttons[0].row, 2);
}

#[test]
fn default_aggregation_and_numeric_aggregations_respect_typed_source_cells() {
    let (mut wb, mut p) = sales();
    let source = &mut wb.sheets[0];
    source.remove(4, 2);
    assert_eq!(
        default_value_aggregation(source, &wb.styles, p.spec.source, 2),
        Agg::Sum
    );
    put(source, 5000, 2, Value::text("0004"));
    p.spec.source.2 = 5000;
    assert_eq!(
        default_value_aggregation(source, &wb.styles, p.spec.source, 2),
        Agg::Count
    );
    p.spec.values = [Agg::Sum, Agg::Count, Agg::CountNums, Agg::Sum]
        .map(measure)
        .to_vec();
    let expected = vec![
        Value::Number(14.),
        Value::Number(4.),
        Value::Number(3.),
        Value::Number(14.),
    ];
    let result = compute_table(source, &p);
    assert_eq!(result.grid.rows[0], expected);
    assert_eq!(
        result.grid.headers[0],
        [
            "求和项:Sale",
            "计数项:Sale",
            "数值计数项:Sale",
            "求和项:Sale2"
        ]
    );
    let back = roundtrip(wb, p);
    let result = compute_table(back.sheet(0), &back.pivots[0]);
    assert_eq!(result.grid.rows[0], expected);
    assert_eq!(result.grid.headers[0][3], "求和项:Sale2");
    assert_eq!(back.pivots[0].spec.values[3].label, None);
}

#[test]
fn row_and_column_grand_total_switches_follow_native_axes() {
    let (wb, mut p) = sales();
    p.spec.rows.push(AxisField::plain(0));
    p.spec.cols.push(AxisField::plain(1));
    p.spec.values.push(measure(Agg::Sum));
    p.options.row_grand_totals = false;
    let res = compute_table(wb.sheet(0), &p);
    assert!(!res.meta.col_is_grand_total.contains(&true));
    assert_eq!(res.meta.row_kinds.last(), Some(&PivotRowKind::GrandTotal));
    p.options.row_grand_totals = true;
    p.options.col_grand_totals = false;
    let back = roundtrip(wb, p);
    let res = compute_table(back.sheet(0), &back.pivots[0]);
    assert_eq!(res.meta.col_is_grand_total.last(), Some(&true));
    assert!(!res.meta.row_kinds.contains(&PivotRowKind::GrandTotal));
}

#[test]
fn nested_value_filters_rank_each_parent_and_drill_the_visible_contributors() {
    let (wb, mut p) = sales();
    p.spec.rows = vec![AxisField::plain(0), AxisField::plain(1)];
    p.spec.values.push(measure(Agg::Sum));
    p.ensure_ext_synced();
    let filter = TopNFilter::items(TopNKind::Top, 1, 0);
    p.options.row_ext[1].sort = FieldSortMode::ValueDesc(0);
    p.options.row_ext[1].top_n = Some(filter);
    p.options.auto_refresh = true;
    p.options.auto_expand_source = false;
    p.options.refresh_on_load = true;
    let back = roundtrip(wb, p);
    let p = &back.pivots[0];
    assert_eq!(p.options.row_ext[1].top_n, Some(filter));
    assert_eq!(p.options.row_ext[1].sort, FieldSortMode::ValueDesc(0));
    assert!(p.options.auto_refresh && p.options.refresh_on_load && !p.options.auto_expand_source);
    let res = compute_table(back.sheet(0), p);
    assert_eq!(res.meta.matched_row_count, 2);
    assert_eq!(res.grid.rows.last().unwrap()[1], Value::Number(16.));
    let drill = res
        .meta
        .drill_filter_at(res.meta.rect.2, res.meta.rect.3)
        .unwrap();
    assert_eq!(drill_down_row_indices(back.sheet(0), p, &drill), [1, 4]);
}

#[test]
fn native_value_fields_retain_custom_number_formats_even_without_rendered_cells() {
    let (mut wb, mut p) = sales();
    p.spec.values.push(measure(Agg::Sum));
    p.ensure_ext_synced();
    let format = r#""到账 "0.00;[Red]"支出 "0.00"#;
    p.options.val_ext[0].num_format = Some(format.into());
    wb.pivots.push(p);
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("number-format.xlsx");
    xlsx::save(&path, &wb).unwrap();
    let back = xlsx::load(&path).unwrap();
    let model = &back.pivots[0];
    assert_eq!(model.options.val_ext[0].num_format.as_deref(), Some(format));
    assert_eq!(
        compute_table(back.sheet(0), model).value_formats[0].as_deref(),
        Some(format)
    );
    let table =
        String::from_utf8(xlsx::read_part(&path, "xl/pivotTables/pivotTable1.xml").unwrap())
            .unwrap();
    let styles = String::from_utf8(xlsx::read_part(&path, "xl/styles.xml").unwrap()).unwrap();
    let table = roxmltree::Document::parse(&table).unwrap();
    let styles = roxmltree::Document::parse(&styles).unwrap();
    let id = table
        .descendants()
        .find(|n| n.has_tag_name("dataField"))
        .unwrap()
        .attribute("numFmtId")
        .unwrap();
    assert!(styles.descendants().any(|n| n.has_tag_name("numFmt")
        && n.attribute("numFmtId") == Some(id)
        && n.attribute("formatCode") == Some(format)));
}

#[test]
fn custom_data_caption_stays_on_the_values_row_after_refresh_and_save() {
    let (wb, mut p) = sales();
    p.spec.rows.push(AxisField::plain(0));
    p.spec.values = vec![measure(Agg::Sum), measure(Agg::Count)];
    p.options.data_caption = "汇总值".into();
    p.options.hide_values_row = false;
    let back = roundtrip(wb, p);
    let p = &back.pivots[0];
    assert_eq!(p.options.data_caption, "汇总值");
    assert!(!p.options.hide_values_row);
    let result = compute_table(back.sheet(0), p);
    assert_eq!(result.grid.headers[0], ["", "汇总值", ""]);
    assert_eq!(
        result.grid.headers[1],
        ["行标签", "求和项:Sale", "计数项:Sale"]
    );
    assert_eq!(result.meta.filter_buttons[0].row, p.anchor.0 + 1);
}

#[test]
fn unsupported_workbook_aggregation_names_the_field_and_keeps_the_saved_file() {
    let (mut wb, mut p) = sales();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("financial-report.xlsx");
    xlsx::save(&path, &wb).unwrap();
    let original = std::fs::read(&path).unwrap();
    p.spec.values.push(measure(Agg::Median));
    wb.pivots.push(p);
    for agg in [Agg::Median, Agg::DistinctCount] {
        assert!(!Agg::NATIVE.contains(&agg));
        wb.pivots[0].spec.values[0].agg = agg;
        let error = format!("{:#}", xlsx::save(&path, &wb).unwrap_err());
        assert!(
            error.contains("Sales") && error.contains("Sale") && error.contains(agg.label()),
            "{error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
    wb.pivots[0].spec.values[0].agg = Agg::Count;
    xlsx::save(&path, &wb).unwrap();
    assert_eq!(
        xlsx::load(&path).unwrap().pivots[0].spec.values[0].agg,
        Agg::Count
    );
}

#[test]
fn three_column_fields_merge_subtotal_headers_and_repeat_only_visible_leaf_labels() {
    let (mut wb, mut p) = sales();
    for (i, name) in ["Bucket", "Region", "Team", "Item", "Amount"]
        .into_iter()
        .enumerate()
    {
        put(&mut wb.sheets[0], 0, i as u32, Value::text(name));
    }
    for (i, (region, team, item)) in [
        ("A", "X", "P"),
        ("A", "X", "Q"),
        ("A", "Y", "P"),
        ("B", "X", "P"),
        ("B", "X", "Q"),
        ("B", "Y", "P"),
    ]
    .into_iter()
    .enumerate()
    {
        for (j, v) in ["W", region, team, item].into_iter().enumerate() {
            put(&mut wb.sheets[0], i as u32 + 1, j as u32, Value::text(v));
        }
        put(
            &mut wb.sheets[0],
            i as u32 + 1,
            4,
            Value::Number(i as f64 + 1.0),
        );
    }
    p.spec.source = (0, 0, 6, 4);
    p.anchor = (3, 1);
    p.spec.rows = vec![AxisField::plain(0)];
    p.spec.cols = vec![
        AxisField::plain(1),
        AxisField::plain(2),
        AxisField::plain(3),
    ];
    p.spec.values = vec![
        ValueField {
            col: 4,
            label: Some("Sales".into()),
            ..measure(Agg::Sum)
        },
        ValueField {
            col: 4,
            label: Some("Entries".into()),
            ..measure(Agg::Count)
        },
    ];
    p.ensure_ext_synced();
    p.options.merge_labels = true;
    let result = compute_table(wb.sheet(0), &p);
    let heads = &result.grid.headers;
    assert_eq!(heads[0][1], "列标签");
    assert_eq!(heads[0][2], "");
    assert_eq!(
        (heads[1][11].as_str(), heads[1][12].as_str()),
        ("A Sales", "A Entries")
    );
    assert_eq!(heads[2][5], "X Sales");
    assert_eq!(heads[4][5], "");
    assert_eq!(heads[1][25], "Sales汇总");
    let actual = result
        .meta
        .label_merge_ranges()
        .collect::<std::collections::BTreeSet<_>>();
    let expected = [
        "C5:L5", "C6:F6", "C7:D7", "E7:F7", "G6:G8", "H6:H8", "I6:J6", "I7:J7", "K6:K8", "L6:L8",
        "M5:M8", "N5:N8", "O5:X5", "O6:R6", "O7:P7", "Q7:R7", "S6:S8", "T6:T8", "U6:V6", "U7:V7",
        "W6:W8", "X6:X8", "Y5:Y8", "Z5:Z8", "AA5:AA8", "AB5:AB8",
    ]
    .map(|r| sheetcore::pivot_parse::parse_a1_range(r).unwrap())
    .into_iter()
    .collect();
    assert_eq!(actual, expected);
    let back = roundtrip(wb.clone(), p.clone());
    assert_eq!(
        back.pivots[0]
            .last_meta
            .label_merge_ranges()
            .collect::<std::collections::BTreeSet<_>>(),
        expected
    );
    p.options.col_ext[1].collapsed_items.push("X".into());
    let folded = compute_table(wb.sheet(0), &p);
    assert_eq!(folded.meta.rect, (3, 1, 9, 19));
    assert!(
        folded
            .meta
            .label_merge_ranges()
            .any(|rect| Some(rect) == sheetcore::pivot_parse::parse_a1_range("C7:D7"))
    );
    assert_eq!(folded.grid.headers[2][1], "X");
    assert_eq!(folded.grid.headers[3][1], "");
    assert_eq!(folded.grid.headers[4][2], "Entries");
    p.options.merge_labels = false;
    p.options.col_ext[1].collapsed_items.clear();
    p.options.repeat_labels = true;
    let repeated = compute_table(wb.sheet(0), &p);
    assert!(repeated.meta.label_merges.is_empty());
    assert_eq!(repeated.grid.headers[1][10], "A");
    assert_eq!(repeated.grid.headers[2][4], "X");
    assert_eq!(repeated.grid.headers[3][2], "P");
    assert_eq!(repeated.grid.headers[1][11], "A Sales");
    let back = roundtrip(wb.clone(), p.clone());
    assert!(back.pivots[0].options.repeat_labels);
    assert!(back.pivots[0].options.col_ext.iter().all(|f| f.repeat_labels));
    p.options.repeat_labels = false;
    p.options.col_ext[0].repeat_labels = true;
    let partial = roundtrip(wb, p);
    let restored = &partial.pivots[0];
    assert!(!restored.options.repeat_labels);
    let heads = compute_table(partial.sheet(0), restored).grid.headers;
    assert_eq!(heads[1][10], "A");
    assert_eq!(heads[2][4], "");
}

#[test]
fn homonymous_members_keep_typed_headers_drill_rows_and_formula_results() {
    use sheetcore::{
        formula::{self, ErrKind, FValue},
        pivot::{GroupBy, member_key},
        pivot_engine::distinct_field_items_with_styles,
    };
    let (mut wb, mut p) = sales();
    let items = [
        Value::Number(1.),
        Value::text("1"),
        Value::text("TRUE"),
        Value::Bool(true),
        Value::Empty,
        Value::text("(空白)"),
        Value::Error(ErrKind::Div0),
    ];
    for (i, item) in items.iter().enumerate() {
        let row = i as u32 + 1;
        put(&mut wb.sheets[0], row, 0, item.clone());
        put(&mut wb.sheets[0], row, 2, Value::Number(row as f64));
    }
    p.spec.source.2 = items.len() as u32;
    p.spec.rows = vec![AxisField::plain(0)];
    p.spec.values = vec![measure(Agg::Sum)];
    p.ensure_ext_synced();
    let choices =
        distinct_field_items_with_styles(wb.sheet(0), None, p.spec.source, 0, &GroupBy::None);
    assert_eq!(choices.len(), 7);
    assert_eq!(
        choices
            .iter()
            .map(|it| it.key.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        7
    );
    let ordered = [0, 5, 1, 2, 3, 6, 4];
    let mut back = roundtrip(wb.clone(), p.clone());
    let loaded = &back.pivots[0];
    for (i, source) in ordered.iter().copied().enumerate() {
        let row = loaded.anchor.0 + 1 + i as u32;
        let col = loaded.anchor.1;
        let expected = if items[source] == Value::Empty {
            Value::text("(空白)")
        } else {
            items[source].clone()
        };
        assert_eq!(back.sheet(1).value(row, col), expected);
        assert_eq!(
            back.sheet(1).value(row, col + 1),
            Value::Number((source + 1) as f64)
        );
        let drill = loaded.last_meta.drill_filter_at(row, col + 1).unwrap();
        assert_eq!(
            drill_down_row_indices(back.sheet(0), loaded, &drill),
            [source as u32 + 1]
        );
    }
    for (arg, expected) in [("1", 1.), ("\"1\"", 2.), ("\"TRUE\"", 3.), ("TRUE", 4.)] {
        let f = format!("GETPIVOTDATA(\"Sale\",B3,\"Region\",{arg})");
        assert_eq!(
            formula::eval_formula(&back, 1, &f),
            FValue::Number(expected),
            "{f}"
        );
    }
    p.options.row_ext[0].hidden_items = vec![member_key(&items[1], &GroupBy::None)];
    let report = compute_table(wb.sheet(0), &p);
    assert_eq!(report.grid.rows.last().unwrap()[1], Value::Number(26.));
    p.options.row_ext[0].hidden_items = vec!["1".into()];
    assert_eq!(
        compute_table(wb.sheet(0), &p).grid.rows.last().unwrap()[1],
        Value::Number(25.)
    );

    p.spec.cols = std::mem::take(&mut p.spec.rows);
    p.options.row_ext.clear();
    back = roundtrip(wb, p);
    let p = &back.pivots[0];
    let (row, col) = p.anchor;
    for (i, source) in ordered.iter().copied().enumerate() {
        let col = col + 1 + i as u32;
        let expected = if items[source] == Value::Empty {
            Value::text("(空白)")
        } else {
            items[source].clone()
        };
        assert_eq!(back.sheet(1).value(row + 1, col), expected);
        let drill = p.last_meta.drill_filter_at(row + 2, col).unwrap();
        assert_eq!(
            drill_down_row_indices(back.sheet(0), p, &drill),
            [source as u32 + 1]
        );
    }
}

#[test]
fn legacy_page_filter_keeps_both_types_and_a_slicer_can_select_the_numeric_member() {
    use sheetcore::{
        pivot::{GroupBy, member_key},
        pivot_engine::{PivotSlicerSpec, next_pivot_id},
    };
    let (mut wb, mut p) = sales();
    put(&mut wb.sheets[0], 1, 0, Value::Number(1.));
    put(&mut wb.sheets[0], 2, 0, Value::text("1"));
    p.spec.filters.push(FilterField {
        col: 0,
        keep: vec!["1".into()],
    });
    p.spec.values.push(measure(Agg::Sum));
    let result = compute_table(wb.sheet(0), &p);
    assert_eq!(result.grid.page_filters[0].1, "(多项：2 项)");
    assert_eq!(result.grid.rows[0], [Value::Number(13.)]);
    let numeric = member_key(&Value::Number(1.), &GroupBy::None);
    p.spec.filters[0].keep = vec![numeric.clone()];
    p.options.slicers.push(PivotSlicerSpec {
        id: next_pivot_id(),
        col: 0,
        title: "地区".into(),
        pos: [30., 40.],
        width: 160.,
        columns: 1,
        ..Default::default()
    });
    let back = roundtrip(wb, p);
    let p = &back.pivots[0];
    assert_eq!(p.options.slicers.len(), 1);
    assert_eq!(p.spec.filters[0].keep, [numeric]);
    let result = compute_table(back.sheet(0), p);
    assert_eq!(result.grid.rows[0], [Value::Number(10.)]);
}

#[test]
fn rank_filters_support_count_percent_and_sum_for_each_parent() {
    use sheetcore::pivot_engine::TopNKind::{Bottom, Top};
    use sheetcore::pivot_engine::TopNMode::{Items, Percent, Sum};
    let (mut book, mut model) = sales();
    let groups = [
        ("East", [100., 60., 40., 10., 5.]),
        ("West", [10., 60., 20., 10., 0.]),
    ];
    let mut row = 1;
    for (region, amounts) in groups {
        for (product, n) in ["A", "B", "C", "D", "E"].into_iter().zip(amounts) {
            put(&mut book.sheets[0], row, 0, Value::text(region));
            put(&mut book.sheets[0], row, 1, Value::text(product));
            put(&mut book.sheets[0], row, 2, Value::Number(n));
            row += 1;
        }
    }
    model.spec.source.2 = row - 1;
    model.spec.rows = vec![AxisField::plain(0), AxisField::plain(1)];
    model.spec.values = vec![measure(Agg::Count), measure(Agg::Sum)];
    model.ensure_ext_synced();
    for (kind, mode, threshold, total, contributors) in [
        (Top, Items, 2.6, 240., vec![1, 2, 7, 8]),
        (Top, Percent, 50., 220., vec![1, 2, 7]),
        (Top, Sum, 75., 180., vec![1, 7, 8]),
        (Bottom, Percent, 25., 95., vec![3, 4, 5, 6, 8, 9, 10]),
        (Bottom, Sum, 5., 25., vec![5, 6, 9, 10]),
        (Top, Sum, 100.5, 260., vec![1, 2, 6, 7, 8, 9, 10]),
    ] {
        let filter = TopNFilter {
            kind,
            mode,
            threshold,
            value_idx: 1,
        };
        model.options.row_ext[1].top_n = Some(filter);
        let back = roundtrip(book.clone(), model.clone());
        let model = &back.pivots[0];
        assert_eq!(model.options.row_ext[1].top_n, Some(filter));
        let res = compute_table(back.sheet(0), model);
        assert_eq!(
            res.grid.rows.last().unwrap()[2],
            Value::Number(total),
            "{filter:?}"
        );
        let drill = res
            .meta
            .drill_filter_at(res.meta.rect.2, res.meta.rect.3)
            .unwrap();
        assert_eq!(
            drill_down_row_indices(back.sheet(0), model, &drill),
            contributors,
            "{filter:?}"
        );
    }
    assert_eq!(Percent.parse_threshold(" 17.5 "), Some(17.5));
    assert_eq!(Percent.parse_threshold("100.1"), None);
    assert_eq!(Sum.parse_threshold("-1"), None);
    assert_eq!(Sum.parse_threshold("NaN"), None);
    assert_eq!(Items.parse_threshold("0"), Some(0.));
}

#[test]
fn ranking_places_empty_measures_after_negative_numbers_and_honors_ties() {
    use sheetcore::pivot_engine::{
        TopNKind::{Bottom, Top},
        TopNMode::{Items, Percent, Sum},
    };
    let (mut book, mut model) = sales();
    for (i, amount) in [Some(10.), Some(0.), Some(-3.), Some(-9.), None]
        .into_iter()
        .enumerate()
    {
        let row = i as u32 + 1;
        put(
            &mut book.sheets[0],
            row,
            0,
            Value::text(format!("Item{row}")),
        );
        put(
            &mut book.sheets[0],
            row,
            2,
            amount.map_or(Value::Empty, Value::Number),
        );
    }
    model.spec.source.2 = 5;
    model.spec.rows.push(AxisField::plain(0));
    model.spec.values.push(measure(Agg::Sum));
    model.ensure_ext_synced();
    for (kind, unit, n, count, total) in [
        (Top, Items, 2., 2, 10.),
        (Bottom, Items, 2., 2, -12.),
        (Top, Percent, 100., 1, 10.),
        (Bottom, Percent, 100., 4, -2.),
        (Bottom, Sum, 1., 5, -2.),
    ] {
        model.options.row_ext[0].top_n = Some(TopNFilter {
            kind,
            mode: unit,
            threshold: n,
            value_idx: 0,
        });
        let res = compute_table(book.sheet(0), &model);
        assert_eq!(res.meta.matched_row_count, count);
        assert_eq!(res.grid.rows.last().unwrap()[1], Value::Number(total));
    }
}

#[test]
fn show_as_percent_of_parent_and_collapsed_parent_row_roundtrip() {
    let (mut wb, mut p) = sales();
    // Add a 3rd hierarchy level (City) so we can distinguish baseField=Region vs baseField=City!
    let src = &mut wb.sheets[0];
    put(src, 0, 3, Value::text("City"));
    put(src, 1, 3, Value::text("C1")); // North, A, 10
    put(src, 2, 3, Value::text("C2")); // North, B, 3
    put(src, 3, 3, Value::text("C3")); // South, A, 1
    put(src, 4, 3, Value::text("C3")); // South, B, 6
    p.spec.source = (0, 0, 4, 3);
    p.spec.rows = vec![AxisField::plain(0), AxisField::plain(3), AxisField::plain(1)];
    p.spec.values = vec![ValueField {
        col: 2,
        agg: Agg::Sum,
        label: Some("父级占比".into()),
        show_as: ShowAs::PercentOfParent,
        base: Some((0, String::new())),
    }];
    p.options.report_layout = ReportLayout::Tabular;
    p.ensure_ext_synced();
    let res = compute_table(wb.sheet(0), &p);
    // North total = 13 (C1/A=10, C2/B=3); South total = 7 (C3/A=1, C3/B=6); Grand = 20.
    // With baseField = Region (col 0): leaf (North, C1, A) divides by Region North (13) -> 10/13!
    // And Region subtotal (North) divides by Grand Total (20) -> 13/20!
    let north_c1_a = res.grid.rows.iter().find(|r| r[2] == Value::text("A") && r[1] == Value::text("C1")).unwrap()[3].clone();
    assert!((match north_c1_a { Value::Number(n) => n, _ => 0.0 } - 10.0 / 13.0).abs() < 1e-9);
    let north_sub = res.grid.rows.iter().find(|r| r[0] == Value::text("North 汇总")).unwrap()[3].clone();
    assert!((match north_sub { Value::Number(n) => n, _ => 0.0 } - 13.0 / 20.0).abs() < 1e-9);
    // With baseField = City (col 3): leaf (North, C1, A) divides by City C1 (10) -> 10/10 = 1.0!
    p.spec.values[0].base = Some((3, String::new()));
    let res2 = compute_table(wb.sheet(0), &p);
    let north_c1_a2 = res2.grid.rows.iter().find(|r| r[2] == Value::text("A") && r[1] == Value::text("C1")).unwrap()[3].clone();
    assert!((match north_c1_a2 { Value::Number(n) => n, _ => 0.0 } - 1.0).abs() < 1e-9);
    // Collapsed intermediate row with PercentOfParentRow must divide by Grand Total (13/20 = 0.65), not 1.0!
    let mut p_col = p.clone();
    p_col.spec.rows = vec![AxisField::plain(0), AxisField::plain(1)];
    p_col.spec.values[0].show_as = ShowAs::PercentOfParentRow;
    p_col.spec.values[0].base = None;
    p_col.options.collapsed_rows = vec![vec!["North".into()]];
    p_col.ensure_ext_synced();
    let res3 = compute_table(wb.sheet(0), &p_col);
    let north_collapsed = res3.grid.rows.iter().find(|r| r[0] == Value::text("North")).unwrap()[2].clone();
    assert!((match north_collapsed { Value::Number(n) => n, _ => 0.0 } - 13.0 / 20.0).abs() < 1e-9);
    // Roundtrip PercentOfParent through XLSX
    let back = roundtrip(wb, p);
    assert_eq!(back.pivots[0].spec.values[0].show_as, ShowAs::PercentOfParent);
}

#[test]
fn numeric_bucket_sort_and_time_day_interval_grouping_roundtrip() {
    use sheetcore::pivot::GroupBy;
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    let src = &mut wb.sheets[0];
    put(src, 0, 0, Value::text("Score"));
    put(src, 0, 1, Value::text("Timestamp"));
    put(src, 0, 2, Value::text("Val"));
    let date_sid = wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd hh:mm:ss".into(),
        ..Default::default()
    });
    // 45292.0 = 2024-01-01 00:00:00
    for (i, (score, ts, val)) in [
        (105.0, 45292.0 + 9.0 / 24.0 + 15.0 / 1440.0, 10.0),
        (25.0, 45292.0 + 14.0 / 24.0 + 30.0 / 1440.0, 20.0),
        (5.0, 45300.0 + 9.0 / 24.0 + 45.0 / 1440.0, 30.0),
    ]
    .into_iter()
    .enumerate()
    {
        let r = i as u32 + 1;
        put(src, r, 0, Value::Number(score));
        put(src, r, 1, Value::Number(ts));
        src.set_style(r, 1, date_sid);
        put(src, r, 2, Value::Number(val));
    }
    let mut p = PivotTableModel::new(
        "Buckets".into(),
        "Data".into(),
        Some(wb.sheets[0].identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 3, 2),
            rows: vec![AxisField { col: 0, group: GroupBy::Bucket(10.0) }],
            cols: vec![],
            values: vec![measure(Agg::Sum)],
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    let res = compute_table_with_styles(wb.sheet(0), &wb.styles, &p);
    let labels: Vec<String> = res.grid.rows.iter().take(3).map(|r| r[0].display()).collect();
    assert_eq!(labels, vec!["0~10", "20~30", "100~110"]);

    // Hours grouping roundtrip
    p.spec.rows = vec![AxisField { col: 1, group: GroupBy::Hours }];
    let back_hr = roundtrip(wb.clone(), p.clone());
    assert_eq!(back_hr.pivots[0].spec.rows[0].group, GroupBy::Hours);

    // DayInterval (7 days) grouping roundtrip
    p.spec.rows = vec![AxisField {
        col: 1,
        group: GroupBy::DayInterval {
            start: 45292.0,
            end: 45310.0,
            step_days: 7,
            auto_start: true,
            auto_end: true,
        },
    }];
    let back_di = roundtrip(wb.clone(), p.clone());
    assert!(matches!(
        back_di.pivots[0].spec.rows[0].group,
        GroupBy::DayInterval { step_days: 7, .. }
    ));

    // Manual grouping on date column roundtrip
    let k1 = sheetcore::pivot::typed_member_key(&Value::Number(45292.0 + 9.0 / 24.0 + 15.0 / 1440.0), &GroupBy::None, true);
    let mut manual_map = std::collections::BTreeMap::new();
    manual_map.insert(k1, "早期".into());
    p.spec.rows = vec![AxisField {
        col: 1,
        group: GroupBy::Manual(std::sync::Arc::new(manual_map)),
    }];
    let back_man = roundtrip(wb, p);
    assert!(matches!(back_man.pivots[0].spec.rows[0].group, GroupBy::Manual(_)));
    let res_man = compute_table_with_styles(back_man.sheet(0), &back_man.styles, &back_man.pivots[0]);
    assert!(res_man.grid.rows.iter().any(|r| r[0] == Value::text("早期") && r[1] == Value::Number(10.0)));
}

#[test]
fn calc_items_parentheses_constants_div0_and_xlsx_roundtrip() {
    let (wb, mut p) = sales();
    p.spec.rows = vec![AxisField::plain(0)];
    p.spec.values = vec![measure(Agg::Sum)];
    p.options.calc_items = vec![
        ("加权差".into(), "(North - South) * 2 + 5".into()),
        ("除零项".into(), "North / 0".into()),
    ];
    p.options.calc_fields = vec![("坏公式".into(), "NonExistent + 1".into())];
    p.ensure_ext_synced();
    let res = compute_table(wb.sheet(0), &p);
    let weighted = res.grid.rows.iter().find(|r| r[0] == Value::text("加权差")).unwrap();
    assert_eq!(weighted[1], Value::Number((13.0 - 7.0) * 2.0 + 5.0));
    let div0 = res.grid.rows.iter().find(|r| r[0] == Value::text("除零项")).unwrap();
    assert_eq!(div0[1], Value::Error(sheetcore::formula::ErrKind::Div0));

    let back = roundtrip(wb, p);
    assert_eq!(back.pivots[0].options.calc_items.len(), 2);
    assert_eq!(back.pivots[0].options.calc_items[0].0, "加权差");
    let res_after = compute_table(back.sheet(0), &back.pivots[0]);
    let weighted2 = res_after.grid.rows.iter().find(|r| r[0] == Value::text("加权差")).unwrap();
    assert_eq!(weighted2[1], Value::Number(17.0));
}

#[test]
fn getpivotdata_default_caption_grouped_fields_and_blank_items() {
    use sheetcore::pivot::GroupBy;
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    let date_sid = wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    {
        let src = &mut wb.sheets[0];
        put(src, 0, 0, Value::text("Date"));
        put(src, 0, 1, Value::text("Region"));
        put(src, 0, 2, Value::text("Sale"));
        // 45658 = 2025-01-01, 45717 = 2025-03-01
        put(src, 1, 0, Value::Number(45658.0));
        src.set_style(1, 0, date_sid);
        put(src, 1, 1, Value::text("North"));
        put(src, 1, 2, Value::Number(42.0));
        put(src, 2, 0, Value::Number(45717.0));
        src.set_style(2, 0, date_sid);
        put(src, 2, 1, Value::Empty);
        put(src, 2, 2, Value::Number(18.0));
    }
    let mut p = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(wb.sheets[0].identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 2, 2),
            rows: vec![
                AxisField { col: 0, group: GroupBy::Year },
                AxisField { col: 0, group: GroupBy::Month },
                AxisField::plain(1),
            ],
            cols: vec![],
            values: vec![measure(Agg::Sum)],
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    p.options.report_layout = ReportLayout::Tabular;
    p.ensure_ext_synced();
    let res = compute_table_with_styles(wb.sheet(0), &wb.styles, &p);
    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res, &p);
    p.last_meta = res.meta;
    wb.pivots.push(p);
    wb.sheets[1].set(0, 6, Cell { value: Value::Empty, formula: Some(r#"=GETPIVOTDATA("求和项:Sale",$A$1)"#.into()) });
    wb.sheets[1].set(1, 6, Cell { value: Value::Empty, formula: Some(r#"=GETPIVOTDATA("Sale",$A$1,"年","2025","月份","2025-01","Region","North")"#.into()) });
    wb.sheets[1].set(2, 6, Cell { value: Value::Empty, formula: Some(r#"=GETPIVOTDATA("Sale",$A$1,"年","2025","月份","2025-03","Region","")"#.into()) });
    sheetcore::formula::recalc_all(&mut wb);
    assert_eq!(wb.sheet(1).value(0, 6), Value::Number(60.0));
    assert_eq!(wb.sheet(1).value(1, 6), Value::Number(42.0));
    assert_eq!(wb.sheet(1).value(2, 6), Value::Number(18.0));
}

#[test]
fn sheet_rename_and_undo_rewrites_pivot_chart_source() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Report".into();
    let mut ch = sheetcore::charts::Chart::default();
    ch.pivot_source = "[]Report!Sales".into();
    wb.sheets[0].charts.push(ch);
    let mut history = sheetcore::undo::UndoStack::new();
    assert!(history.rename_sheet(&mut wb, 0, "Q1 Report", (0, 0, 0)));
    assert_eq!(wb.sheets[0].charts[0].pivot_source, "'[]Q1 Report'!Sales");
    history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(wb.sheets[0].charts[0].pivot_source, "[]Report!Sales");
    history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(wb.sheets[0].charts[0].pivot_source, "'[]Q1 Report'!Sales");
}

#[test]
fn outline_layout_merges_subtotal_and_header_toggles_apply() {
    let (mut wb, mut p) = sales();
    p.spec.rows = vec![AxisField::plain(0), AxisField::plain(1)];
    p.spec.values = vec![measure(Agg::Sum)];
    p.options.report_layout = ReportLayout::Outline;
    p.options.merge_labels = true;
    p.options.show_col_headers = false;
    p.options.show_row_headers = false;
    p.ensure_ext_synced();
    let res = compute_table(wb.sheet(0), &p);
    // Outline layout with merge_labels=true should merge subtotal/grand total horizontally across label cols
    assert!(
        res.meta.label_merges.iter().any(|&(r1, c1, r2, c2)| r1 == r2 && c1 == 0 && c2 == 1),
        "expected horizontal subtotal/grand-total merge in Outline layout: {:?}",
        res.meta.label_merges
    );
    write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res, &p);
    let hdr_sid = wb.sheets[1].style_of(p.anchor.0, p.anchor.1);
    assert!(wb.styles.get(hdr_sid).fill.is_none(), "show_col_headers=false should omit header fill");
}

#[test]
fn values_on_rows_and_interleaved_positions_getpivotdata_and_xlsx_roundtrip() {
    let (mut wb, mut p) = sales();
    p.options.report_layout = ReportLayout::Tabular;
    p.spec.rows = vec![AxisField::plain(0)];
    p.spec.cols = vec![AxisField::plain(1)];
    p.spec.values = vec![
        ValueField { col: 2, agg: Agg::Sum, label: Some("总金额".into()), show_as: ShowAs::Normal, base: None },
        ValueField { col: 2, agg: Agg::Sum, label: Some("列占比".into()), show_as: ShowAs::PercentOfColumn, base: None },
    ];
    p.options.values_axis = sheetcore::pivot_engine::ValuesAxis::Row;
    p.options.values_pos = Some(1);
    p.ensure_ext_synced();

    let res = compute_table(wb.sheet(0), &p);
    assert_eq!(res.meta.row_label_cols, 2, "Tabular [Region, Σ 值] needs 2 label cols");
    assert!(res.meta.row_value_idx.iter().any(|&v| v == Some(0)));
    assert!(res.meta.row_value_idx.iter().any(|&v| v == Some(1)));
    // Write to sheet 1 and verify drill_filter_at + GETPIVOTDATA + number format per row
    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res, &p);
    p.last_meta = res.meta.clone();
    // First data row is North / 总金额, second is North / 列占比
    let data_r = p.anchor.0 + p.last_meta.header_rows;
    let first_data_c = p.anchor.1 + p.last_meta.row_label_cols;
    assert!(p.last_meta.drill_filter_at(data_r, first_data_c).is_some(), "drill down must work when values are on rows");
    let pct_sid = wb.sheets[1].style_of(data_r + 1, first_data_c);
    assert_eq!(wb.styles.get(pct_sid).format, "0.0%", "percent row must receive 0.0% format");

    wb.pivots = vec![p.clone()];
    wb.sheets[1].set(0, 8, Cell { value: Value::Empty, formula: Some(r#"=GETPIVOTDATA("总金额",$B$3,"Region","North")"#.into()) });
    wb.sheets[1].set(1, 8, Cell { value: Value::Empty, formula: Some(r#"=GETPIVOTDATA("列占比",$B$3,"Region","North")"#.into()) });
    sheetcore::formula::recalc_all(&mut wb);
    assert_eq!(wb.sheet(1).value(0, 8), Value::Number(13.0));
    match wb.sheet(1).value(1, 8) {
        Value::Number(v) => assert!((v - 13.0 / 20.0).abs() < 1e-6, "got {v}"),
        other => panic!("expected numeric ratio, got {other:?}"),
    }

    // XLSX roundtrip preserves dataOnRows & values_pos
    let back = roundtrip(wb.clone(), p.clone());
    let bp = &back.pivots[0];
    assert_eq!(bp.options.values_axis, sheetcore::pivot_engine::ValuesAxis::Row);
    assert_eq!(bp.options.values_pos, Some(1));
    let res_back = compute_table(back.sheet(0), bp);
    assert_eq!(res_back.grid.rows, res.grid.rows);

    // Interleaved [Σ 值, Region] (values_pos = 0 on rows)
    let mut p_lead = p.clone();
    p_lead.options.values_pos = Some(0);
    let res_lead = compute_table(wb.sheet(0), &p_lead);
    assert_eq!(res_lead.grid.headers.last().unwrap()[0], "值");
    assert_eq!(res_lead.grid.headers.last().unwrap()[1], "Region");
    assert_eq!(res_lead.grid.rows[0][0], Value::text("总金额"));

    // Interleaved [Σ 值, Item] (values_pos = 0 on cols)
    let mut p_col_lead = p.clone();
    p_col_lead.options.values_axis = sheetcore::pivot_engine::ValuesAxis::Col;
    p_col_lead.options.values_pos = Some(0);
    let res_cl = compute_table(wb.sheet(0), &p_col_lead);
    assert_eq!(res_cl.grid.headers[0][1], "值");
    assert_eq!(res_cl.grid.headers[1][1], "总金额");
    wb.pivots.clear();
    let back_cl = roundtrip(wb, p_col_lead);
    assert_eq!(back_cl.pivots[0].options.values_axis, sheetcore::pivot_engine::ValuesAxis::Col);
    assert_eq!(back_cl.pivots[0].options.values_pos, Some(0));
}

#[test]
fn manual_item_sort_custom_captions_and_xlsx_roundtrip() {
    let (mut wb, mut p) = sales();
    p.options.report_layout = ReportLayout::Tabular;
    p.spec.rows = vec![AxisField::plain(0)];
    p.spec.values = vec![measure(Agg::Sum)];
    p.ensure_ext_synced();
    p.options.row_ext[0].sort = sheetcore::pivot_engine::FieldSortMode::Manual;
    p.options.row_ext[0].manual_order = vec!["South".into(), "North".into()];
    p.options.row_ext[0].custom_caption = Some("销售大区".into());
    p.options.row_ext[0].item_captions.insert("South".into(), "南部区".into());
    p.options.grand_total_caption = Some("全部总计".into());

    let res = compute_table(wb.sheet(0), &p);
    assert_eq!(res.grid.headers[0][0], "销售大区");
    assert_eq!(res.grid.rows[0][0], Value::text("南部区"));
    assert_eq!(res.grid.rows[1][0], Value::text("North"));
    assert_eq!(res.grid.rows[2][0], Value::text("全部总计"));

    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res, &p);
    p.last_meta = res.meta.clone();
    wb.pivots = vec![p.clone()];
    wb.sheets[1].set(0, 5, Cell { value: Value::Empty, formula: Some(r#"=GETPIVOTDATA("求和项:Sale",$B$3,"销售大区","南部区")"#.into()) });
    sheetcore::formula::recalc_all(&mut wb);
    assert_eq!(wb.sheet(1).value(0, 5), Value::Number(7.0));

    let back = roundtrip(wb, p);
    let bp = &back.pivots[0];
    assert_eq!(bp.options.row_ext[0].sort, sheetcore::pivot_engine::FieldSortMode::Manual);
    assert_eq!(bp.options.row_ext[0].manual_order, vec!["South".to_string(), "North".to_string()]);
    assert_eq!(bp.options.row_ext[0].custom_caption.as_deref(), Some("销售大区"));
    assert_eq!(bp.options.row_ext[0].item_captions.get("South").map(String::as_str), Some("南部区"));
    assert_eq!(bp.options.grand_total_caption.as_deref(), Some("全部总计"));
}

#[test]
fn preserve_formatting_follows_semantic_cells_across_refresh_and_sort() {
    let (mut wb, mut p) = sales();
    p.spec.rows = vec![AxisField::plain(0)];
    p.spec.values = vec![measure(Agg::Sum)];
    p.options.preserve_formatting = true;
    p.ensure_ext_synced();

    let res1 = compute_table(wb.sheet(0), &p);
    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res1, &p);
    p.last_meta = res1.meta;
    p.last_meta.record_written_styles(&wb.sheets[1]);

    // Row 1 is East (asc), Row 2 is West. Apply red fill to East's value cell (r=1, c=1).
    let east_r = p.anchor.0 + 1;
    let val_c = p.anchor.1 + 1;
    let mut custom = wb.styles.get(wb.sheets[1].style_of(east_r, val_c)).clone();
    custom.fill = Some([255, 200, 200]);
    let red_sid = wb.styles.intern(custom);
    wb.sheets[1].set_style(east_r, val_c, red_sid);

    // Snapshot overrides, reverse sort to Desc (now West is row 1, East moves to row 2), re-write.
    p.snapshot_user_style_overrides(&wb.sheets[1], &wb.styles);
    p.options.row_ext[0].sort = sheetcore::pivot_engine::FieldSortMode::PinyinDesc;
    let res2 = compute_table(wb.sheet(0), &p);
    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res2, &p);

    // Verify red fill moved with East to row 2, while row 1 (West) does NOT have red fill!
    assert_ne!(wb.styles.get(wb.sheets[1].style_of(east_r, val_c)).fill, Some([255, 200, 200]));
    assert_eq!(wb.styles.get(wb.sheets[1].style_of(east_r + 1, val_c)).fill, Some([255, 200, 200]));
}

#[test]
fn show_drill_and_show_headers_toggles_roundtrip() {
    let (mut wb, mut p) = sales();
    p.options.report_layout = ReportLayout::Tabular;
    p.spec.rows = vec![AxisField::plain(0), AxisField::plain(1)];
    p.spec.values = vec![measure(Agg::Sum)];
    p.options.show_drill = false;
    p.options.show_headers = false;
    p.ensure_ext_synced();
    let res = compute_table(wb.sheet(0), &p);
    assert!(res.meta.collapse_buttons.is_empty(), "show_drill=false must hide +/- buttons");
    assert!(res.meta.filter_buttons.is_empty(), "show_headers=false must hide row/col filter dropdowns");
    assert!(res.grid.headers[0][0].is_empty() && res.grid.headers[0][1].is_empty());

    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res, &p);
    p.last_meta = res.meta;
    let back = roundtrip(wb, p);
    assert!(!back.pivots[0].options.show_drill);
    assert!(!back.pivots[0].options.show_headers);
}

#[test]
fn custom_multi_function_subtotals_rows_cols_and_xlsx_roundtrip() {
    use sheetcore::pivot_engine::SubtotalMode;
    let (mut wb, mut p) = sales();
    p.options.report_layout = ReportLayout::Tabular;
    p.spec.rows = vec![AxisField::plain(0), AxisField::plain(1)];
    p.spec.values = vec![measure(Agg::Sum)];
    p.ensure_ext_synced();
    p.options.row_ext[0].set_subtotal_mode(SubtotalMode::Custom(vec![
        Agg::Sum,
        Agg::Avg,
        Agg::Max,
    ]));

    let res = compute_table(wb.sheet(0), &p);
    // North has A=10, B=3 -> Sum=13, Avg=6.5, Max=10
    let find_sub = |lbl: &str| {
        res.grid
            .rows
            .iter()
            .find(|r| r[0] == Value::text(lbl))
            .unwrap_or_else(|| panic!("missing subtotal row {lbl}: {:?}", res.grid.rows))
            [2]
            .clone()
    };
    assert_eq!(find_sub("North 求和"), Value::Number(13.0));
    assert_eq!(find_sub("North 平均值"), Value::Number(6.5));
    assert_eq!(find_sub("North 最大值"), Value::Number(10.0));
    assert_eq!(find_sub("South 求和"), Value::Number(7.0));
    assert_eq!(find_sub("South 平均值"), Value::Number(3.5));
    assert_eq!(find_sub("South 最大值"), Value::Number(6.0));

    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res, &p);
    p.last_meta = res.meta;
    let back = roundtrip(wb, p);
    assert_eq!(
        back.pivots[0].options.row_ext[0].effective_subtotal_mode(),
        SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg, Agg::Max])
    );
}

#[test]
fn six_tab_options_page_wrap_custom_list_sort_subtotal_hidden_print_titles_and_roundtrip() {
    // 1) Custom list sort (Chinese months)
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    put(&mut wb.sheets[0], 0, 0, Value::text("Month"));
    put(&mut wb.sheets[0], 0, 1, Value::text("Item"));
    put(&mut wb.sheets[0], 0, 2, Value::text("Sale"));
    for (i, (m, it, v)) in [
        ("三月", "A", 30.0),
        ("一月", "A", 10.0),
        ("一月", "B", 5.0),
        ("十二月", "A", 120.0),
        ("二月", "A", 20.0),
    ]
    .into_iter()
    .enumerate()
    {
        let r = i as u32 + 1;
        put(&mut wb.sheets[0], r, 0, Value::text(m));
        put(&mut wb.sheets[0], r, 1, Value::text(it));
        put(&mut wb.sheets[0], r, 2, Value::Number(v));
    }
    let mut p = PivotTableModel::new(
        "Months".into(),
        "Data".into(),
        Some(wb.sheets[0].identity),
        1,
        (2, 1),
        PivotSpec2 {
            source: (0, 0, 5, 2),
            rows: vec![AxisField::plain(0), AxisField::plain(1)],
            cols: vec![],
            values: vec![measure(Agg::Sum)],
            filters: vec![
                FilterField { col: 0, keep: vec![] },
                FilterField { col: 1, keep: vec![] },
                FilterField { col: 2, keep: vec![] },
            ],
            layout: PivotLayout::default(),
        },
    );
    p.options.report_layout = ReportLayout::Tabular;
    p.options.page_over_then_down = true;
    p.options.page_wrap = 2;
    p.options.use_custom_lists = true;
    p.options.subtotal_hidden_items = true;
    p.options.compact_indent = 3;
    p.options.multiple_field_filters = false;
    p.options.classic_layout = true;
    p.options.show_empty_rows = true;
    p.options.show_empty_cols = true;
    p.options.field_list_sort_az = true;
    p.options.print_drill = true;
    p.options.item_print_titles = false;
    p.options.field_print_titles = true;
    p.options.save_data = false;
    p.options.enable_drill = false;
    p.options.missing_items_limit = Some(0);
    p.options.alt_title = "月度汇总".into();
    p.options.alt_desc = "按自然月排列的销售数据".into();
    p.ensure_ext_synced();
    // Hide item "B" (一月/B = 5) while subtotal_hidden_items = true
    p.options.row_ext[1].hidden_items = vec!["B".into()];

    let res = compute_table(wb.sheet(0), &p);
    // Page filters with over_then_down=true, page_wrap=2 -> (0,0,1), (0,3,4), (1,0,1)
    assert_eq!(res.meta.page_filter_offsets, vec![(0, 0, 1), (0, 3, 4), (1, 0, 1)]);
    assert_eq!(res.meta.page_filter_rows, 3); // 2 page rows + 1 blank
    // Natural month order: 一月 -> 二月 -> 三月 -> 十二月
    let months_order: Vec<String> = res
        .grid
        .rows
        .iter()
        .filter_map(|r| {
            let s = r[0].display();
            (!s.is_empty() && !s.contains("汇总") && s != "总计").then_some(s)
        })
        .collect();
    assert_eq!(months_order, vec!["一月", "二月", "三月", "十二月"]);
    // Subtotal for 一月 must include hidden item B (10 + 5 = 15), Grand Total = 185!
    let jan_sub = res
        .grid
        .rows
        .iter()
        .find(|r| r[0] == Value::text("一月 汇总"))
        .unwrap()[2]
        .clone();
    assert_eq!(jan_sub, Value::Number(15.0));
    let gt = res
        .grid
        .rows
        .iter()
        .find(|r| r[0] == Value::text("总计"))
        .unwrap()[2]
        .clone();
    assert_eq!(gt, Value::Number(185.0));

    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res, &p);
    p.last_meta = res.meta;
    // Verify multi-column page filter wrote 2nd page filter at col anchor.1 + 3
    assert_eq!(wb.sheets[1].value(p.anchor.0, p.anchor.1 + 3), Value::text("Item"));
    // Verify print::effective_page_setup automatically sets title_rows from field_print_titles
    wb.pivots.push(p.clone());
    let eff_print = sheetcore::print::effective_page_setup(&wb, 1);
    assert_eq!(
        eff_print.title_rows,
        Some((p.anchor.0 + p.last_meta.page_filter_rows, p.anchor.0 + p.last_meta.page_filter_rows))
    );
    wb.pivots.clear();

    let back = roundtrip(wb, p);
    let o = &back.pivots[0].options;
    assert_eq!(o.compact_indent, 3);
    assert!(o.page_over_then_down);
    assert_eq!(o.page_wrap, 2);
    assert!(!o.multiple_field_filters);
    assert!(o.subtotal_hidden_items);
    assert!(o.use_custom_lists);
    assert!(o.classic_layout);
    assert!(o.show_empty_rows);
    assert!(o.show_empty_cols);
    assert!(o.field_list_sort_az);
    assert!(o.print_drill);
    assert!(!o.item_print_titles);
    assert!(o.field_print_titles);
    assert!(!o.save_data);
    assert!(!o.enable_drill);
    assert_eq!(o.missing_items_limit, Some(0));
    assert_eq!(o.alt_title, "月度汇总");
    assert_eq!(o.alt_desc, "按自然月排列的销售数据");
}

#[test]
fn formula_calculated_fields_nested_calc_and_solve_order_roundtrip() {
    let (mut wb, mut p) = sales();
    p.options.report_layout = ReportLayout::Tabular;
    p.spec.rows = vec![AxisField::plain(0)];
    p.spec.values = vec![measure(Agg::Sum)];
    p.options.calc_fields = vec![
        ("Bonus".into(), "=IF(Sale>10, Sale*0.2, Sale*0.1)".into()),
        ("NetBonus".into(), "=ROUND(Bonus*0.9, 2)".into()),
    ];
    // Calc items referencing each other; solve_order ensures Mix runs before DoubleMix even though declared second
    p.options.calc_items = vec![
        ("DoubleMix".into(), "Mix*2".into()),
        ("Mix".into(), "North+South".into()),
    ];
    p.options.solve_order = vec![("Mix".into(), 1), ("DoubleMix".into(), 2)];
    p.ensure_ext_synced();

    let res = compute_table(wb.sheet(0), &p);
    // North: Sale=13 (>10) -> Bonus=2.6, NetBonus=2.34
    // South: Sale=7 (<=10) -> Bonus=0.7, NetBonus=0.63
    let row_of = |name: &str| {
        res.grid
            .rows
            .iter()
            .find(|r| r[0] == Value::text(name))
            .unwrap_or_else(|| panic!("missing row {name}: {:?}", res.grid.rows))
    };
    let north = row_of("North");
    assert_eq!(north[1], Value::Number(13.0));
    if let Value::Number(b) = north[2] {
        assert!((b - 2.6).abs() < 1e-9, "got {b}");
    } else {
        panic!("expected numeric Bonus: {:?}", north[2]);
    }
    if let Value::Number(nb) = north[3] {
        assert!((nb - 2.34).abs() < 1e-9, "got {nb}");
    } else {
        panic!("expected numeric NetBonus: {:?}", north[3]);
    }
    let south = row_of("South");
    if let Value::Number(b) = south[2] {
        assert!((b - 0.7).abs() < 1e-9, "got {b}");
    } else {
        panic!("expected numeric South Bonus: {:?}", south[2]);
    }
    assert_eq!(row_of("Mix")[1], Value::Number(20.0));
    assert_eq!(row_of("DoubleMix")[1], Value::Number(40.0));

    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res, &p);
    p.last_meta = res.meta;
    let back = roundtrip(wb, p);
    assert_eq!(back.pivots[0].options.calc_fields.len(), 2);
    assert_eq!(back.pivots[0].options.solve_order, vec![("Mix".into(), 1), ("DoubleMix".into(), 2)]);
}

#[test]
fn non_intrusive_slicer_filters_and_timeline_level_roundtrip() {
    use sheetcore::pivot_engine::{PivotSlicerSpec, drill_down_row_indices};
    let (mut wb, mut p) = sales();
    p.options.report_layout = ReportLayout::Tabular;
    p.spec.rows = vec![AxisField::plain(1)];
    p.spec.values = vec![measure(Agg::Sum)];
    p.options.slicer_filters.insert(0, vec!["North".into()]);
    p.options.slicers.push(PivotSlicerSpec {
        id: 77,
        col: 0,
        title: "Region Slicer".into(),
        pos: [320.0, 100.0],
        width: 210.0,
        height: 180.0,
        columns: 2,
        style_preset: 1,
        ..Default::default()
    });
    p.ensure_ext_synced();

    let res = compute_table(wb.sheet(0), &p);
    assert_eq!(res.meta.page_filter_rows, 0, "slicer_filters must NOT inject page filter rows");
    assert!(p.spec.filters.is_empty());
    let gt = res
        .grid
        .rows
        .iter()
        .find(|r| r[0] == Value::text("总计"))
        .unwrap()[1]
        .clone();
    assert_eq!(gt, Value::Number(13.0));

    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &res, &p);
    p.last_meta = res.meta;
    let drill = p.last_meta.drill_filter_at(p.rect.2, p.rect.3).unwrap();
    let rows = drill_down_row_indices(wb.sheet(0), &p, &drill);
    assert_eq!(rows, vec![1, 2], "drilldown must respect non-intrusive slicer_filters");

    let back = roundtrip(wb, p);
    assert!(back.pivots[0].spec.filters.is_empty(), "roundtrip must not turn slicer into page filter");
    assert_eq!(
        back.pivots[0].options.slicer_filters.get(&0).map(Vec::as_slice),
        Some(&["North".to_string()][..])
    );
    assert_eq!(back.pivots[0].options.slicers[0].style_preset, 1);
    assert!((back.pivots[0].options.slicers[0].height - 180.0).abs() < 2.0);
}
