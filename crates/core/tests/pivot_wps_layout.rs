use sheetcore::{
    Cell, Sheet, Value, Workbook,
    pivot::Agg,
    pivot_engine::{
        FieldSortMode, PivotRowKind, PivotTableModel, ReportLayout, TopNFilter, TopNKind,
        compute_table, default_value_aggregation, drill_down_row_indices, write_table_styled,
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
        native_name: "".into(),
        cache_name: "".into(),
        timeline: false,
        display_sheet: None,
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
