use sheetcore::{
    Cell, Sheet, Value, Workbook,
    pivot::Agg,
    pivot_engine::{
        PivotTableModel, ReportLayout, SubtotalPos, compute_table, drill_down_row_indices,
        write_table_styled,
    },
    pivot_field_filter::PivotPredicate,
    pivot_multi::{AxisField, PivotSpec2, ValueField},
    sort_filter::CmpOp,
    xlsx,
};

fn sales() -> (Workbook, PivotTableModel) {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.name = "Source".into();
    for (r, (region, item, amount)) in [
        ("Region", "Item", None),
        ("North", "A", Some(10.0)),
        ("North", "B", Some(3.0)),
        ("South", "A", Some(1.0)),
        ("South", "B", Some(6.0)),
    ]
    .into_iter()
    .enumerate()
    {
        for (col, value) in [
            Value::text(region),
            Value::text(item),
            amount
                .map(Value::Number)
                .unwrap_or_else(|| Value::text("Sales")),
        ]
        .into_iter()
        .enumerate()
        {
            sh.set(
                r as u32,
                col as u32,
                Cell {
                    value,
                    formula: None,
                },
            );
        }
    }
    let id = sh.identity;
    wb.sheets.push(Sheet::new("Report"));
    let mut model = PivotTableModel::new(
        "ReportTable".into(),
        "Source".into(),
        Some(id),
        1,
        (1, 0),
        PivotSpec2 {
            source: (0, 0, 4, 2),
            rows: vec![AxisField::plain(0), AxisField::plain(1)],
            cols: vec![],
            values: vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: None,
                show_as: Default::default(),
                base: None,
            }],
            filters: vec![],
            layout: Default::default(),
        },
    );
    model.options.report_layout = ReportLayout::Compact;
    model.options.subtotal_pos = SubtotalPos::Top;
    model.ensure_ext_synced();
    (wb, model)
}

fn check(source: &Sheet, model: &mut PivotTableModel, total: f64, detail: &[u32]) {
    let computed = compute_table(source, model);
    assert_eq!(
        computed.grid.rows.last().unwrap().last(),
        Some(&Value::Number(total))
    );
    assert_eq!(computed.meta.matched_row_count, detail.len());
    let (r, c) = (computed.meta.rect.2, computed.meta.rect.3);
    let drill = computed.meta.drill_filter_at(r, c).unwrap();
    model.last_meta = computed.meta;
    assert_eq!(drill_down_row_indices(source, model, &drill), detail);
}

#[test]
fn renamed_axis_filters_match_preview_and_drill_through() {
    for is_row in [true, false] {
        let (wb, mut model) = sales();
        model.spec.rows.truncate(1);
        if !is_row {
            model.spec.cols = std::mem::take(&mut model.spec.rows);
        }
        model.ensure_ext_synced();
        let ext = if is_row {
            &mut model.options.row_ext[0]
        } else {
            &mut model.options.col_ext[0]
        };
        ext.item_captions.insert("North".into(), "一区".into());
        ext.label_filter = Some(PivotPredicate::new(CmpOp::Eq, "一区"));
        check(wb.sheet(0), &mut model, 13.0, &[1, 2]);

        // Showing empty categories must not reintroduce labels rejected by the predicate.
        let ext = if is_row {
            &mut model.options.row_ext[0]
        } else {
            &mut model.options.col_ext[0]
        };
        ext.show_all_items = true;
        check(wb.sheet(0), &mut model, 13.0, &[1, 2]);
        model.options.subtotal_hidden_items = true;
        let ext = if is_row {
            &mut model.options.row_ext[0]
        } else {
            &mut model.options.col_ext[0]
        };
        ext.hidden_items.push("South".into());
        check(wb.sheet(0), &mut model, 13.0, &[1, 2]);
    }
}

#[test]
fn mixed_week_labels_have_a_stable_custom_order() {
    use sheetcore::pivot_engine::{FieldSortMode, custom_list_rank, pivot_caption_sort_key};
    assert_eq!(custom_list_rank("Week 2"), Some((12, 2)));
    assert_eq!(custom_list_rank("week 10"), Some((12, 10)));
    assert_eq!(custom_list_rank("2025-Week 2"), custom_list_rank("2025-W02"));
    let (mut wb, mut model) = sales();
    model.spec.rows.truncate(1);
    model.ensure_ext_synced();
    model.options.use_custom_lists = true;
    for mut labels in [
        ["W2", "W10", "W15a", "W9"],
        ["W15a", "W10", "W9", "W2"],
        ["Week 10", "Week 15a", "Week 2", "Week 9"],
    ] {
        let expected = if labels[0].starts_with("Week") {
            ["Week 2", "Week 9", "Week 10", "Week 15a"]
        } else {
            ["W2", "W9", "W10", "W15a"]
        };
        for (index, &label) in labels.iter().enumerate() {
            wb.sheet_mut(0).set(index as u32 + 1, 0, Cell {
                value: Value::text(label),
                formula: None,
            });
        }
        labels.sort_by_cached_key(|label| pivot_caption_sort_key(label, true));
        assert_eq!(labels, expected);
        for mode in [FieldSortMode::PinyinAsc, FieldSortMode::PinyinDesc] {
            model.options.row_ext[0].sort = mode;
            let result = compute_table(wb.sheet(0), &model);
            let mut actual: Vec<_> = result.meta.row_paths_by_grid_row.iter().flatten()
                .filter_map(|path| path.first().map(String::as_str))
                .collect();
            if mode == FieldSortMode::PinyinDesc {
                actual.reverse();
            }
            assert_eq!(actual, expected);
        }
    }
}

#[test]
fn caption_and_nested_metric_filter_use_aggregates_and_survive_xlsx_refresh() {
    let (mut wb, mut p) = sales();
    p.options.row_ext[1].label_filter = Some(PivotPredicate::new(CmpOp::Contains, "a"));
    check(wb.sheet(0), &mut p, 11.0, &[1, 3]);
    p.options.row_ext[1].label_filter = None;
    p.options.row_ext[1].value_filter = Some((0, PivotPredicate::new(CmpOp::Gt, "5")));
    check(wb.sheet(0), &mut p, 16.0, &[1, 4]);
    p.options.row_ext[0].label_filter = Some(PivotPredicate::new(CmpOp::Ends, "orth"));
    check(wb.sheet(0), &mut p, 10.0, &[1]);
    let computed = compute_table(wb.sheet(0), &p);
    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &computed, &p);
    wb.pivots.push(p.clone());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conditions.xlsx");
    xlsx::save(&path, &wb).unwrap();
    let mut back = xlsx::load(&path).unwrap();
    let mut reopened = back.pivots.remove(0);
    assert_eq!(
        reopened.options.row_ext[0].label_filter,
        p.options.row_ext[0].label_filter
    );
    assert_eq!(
        reopened.options.row_ext[1].value_filter,
        p.options.row_ext[1].value_filter
    );
    back.sheet_mut(0).set(
        2,
        2,
        Cell {
            value: Value::Number(8.0),
            formula: None,
        },
    );
    check(back.sheet(0), &mut reopened, 18.0, &[1, 2]);
}

#[test]
fn column_value_between_and_caption_not_between_work_with_parent_totals() {
    let (wb, mut p) = sales();
    p.spec.rows.clear();
    p.spec.cols = vec![AxisField::plain(0), AxisField::plain(1)];
    p.ensure_ext_synced();
    let mut condition = PivotPredicate::new(CmpOp::Between, "3");
    condition.rule.val2 = Some("7".into());
    p.options.col_ext[1].value_filter = Some((0, condition));
    check(wb.sheet(0), &mut p, 9.0, &[2, 4]);
    let mut caption = PivotPredicate::new(CmpOp::Between, "A");
    caption.rule.val2 = Some("A".into());
    caption.inverted = true;
    p.options.col_ext[1].label_filter = Some(caption);
    check(wb.sheet(0), &mut p, 9.0, &[2, 4]);
}

#[test]
fn relative_date_rows_and_columns_reopen_the_cached_report_and_advance_on_refresh() {
    use sheetcore::formula::{
        date_to_serial_in,
        functions::{now_snapshot, set_now_snapshot},
        with_date_system,
    };
    use sheetcore::model::DateSystem;
    use sheetcore::pivot_engine::compute_table_with_styles;
    use sheetcore::pivot_field_filter::date::{DateFilter, DateFilterKind, DateUnit};
    struct Reset(Option<f64>);
    impl Drop for Reset {
        fn drop(&mut self) {
            set_now_snapshot(self.0)
        }
    }
    let _restore = Reset(now_snapshot());
    for sys in [DateSystem::D1900, DateSystem::D1904] {
        for row_axis in [true, false] {
            with_date_system(sys, || {
                let (mut wb, mut p) = sales();
                wb.date_system = sys;
                let numeric = |y, m, d| date_to_serial_in(sys, y, m, d).unwrap();
                let style = wb.styles.intern(sheetcore::style::CellStyle {
                    format: "yyyy-mm-dd hh:mm".into(),
                    ..Default::default()
                });
                for (i, n) in [
                    numeric(2026, 12, 31) + 0.75,
                    numeric(2027, 1, 1),
                    numeric(2027, 1, 31),
                    numeric(2027, 2, 1),
                ]
                .into_iter()
                .enumerate()
                {
                    wb.sheets[0].set(
                        i as u32 + 1,
                        1,
                        Cell {
                            value: Value::Number(n),
                            formula: None,
                        },
                    );
                    wb.sheets[0].set_style(i as u32 + 1, 1, style);
                }
                p.spec.rows = if row_axis {
                    vec![AxisField::plain(1)]
                } else {
                    vec![]
                };
                p.spec.cols = if row_axis {
                    vec![]
                } else {
                    vec![AxisField::plain(1)]
                };
                p.ensure_ext_synced();
                let dates = DateFilter {
                    kind: DateFilterKind::Relative(DateUnit::Month, -1),
                    first: None,
                    last: None,
                };
                let ext = if row_axis {
                    &mut p.options.row_ext
                } else {
                    &mut p.options.col_ext
                };
                ext[0].date_filter = Some(dates);
                set_now_snapshot(Some(numeric(2027, 1, 15)));
                let first = compute_table_with_styles(wb.sheet(0), &wb.styles, &p);
                assert_eq!(
                    first.grid.rows.last().unwrap().last(),
                    Some(&Value::Number(10.))
                );
                p.last_meta = first.meta.clone();
                p.rect =
                    write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &first, &p);
                wb.pivots.push(p);
                let tmp = tempfile::tempdir().unwrap();
                let file = tmp.path().join("native-date.xlsx");
                // A later save must describe the rows still displayed on screen.
                set_now_snapshot(Some(numeric(2027, 2, 15)));
                xlsx::save(&file, &wb).unwrap();
                let back = xlsx::load(&file).unwrap();
                let mut p = back.pivots[0].clone();
                let ext = if row_axis {
                    &p.options.row_ext
                } else {
                    &p.options.col_ext
                };
                assert_eq!(ext[0].date_filter, Some(dates));
                let drill = |p: &PivotTableModel| {
                    let (.., r, c) = p.last_meta.rect;
                    drill_down_row_indices(
                        back.sheet(0),
                        p,
                        &p.last_meta.drill_filter_at(r, c).unwrap(),
                    )
                };
                assert_eq!(drill(&p), [1]);
                let refreshed = compute_table_with_styles(back.sheet(0), &back.styles, &p);
                assert_eq!(
                    refreshed.grid.rows.last().unwrap().last(),
                    Some(&Value::Number(4.))
                );
                p.last_meta = refreshed.meta;
                assert_eq!(drill(&p), [2, 3]);
            });
        }
    }
}

#[test]
fn dates_exclude_general_numbers_with_the_same_serial_and_keep_native_cache_types() {
    use sheetcore::pivot_engine::compute_table_with_styles;
    use sheetcore::pivot_field_filter::date::{DateFilter, DateFilterKind, parse_input};
    use std::io::Read;

    let (mut wb, mut p) = sales();
    let today = parse_input(wb.date_system, "2026-12-02").unwrap();
    let date_style = wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    for (i, (value, is_date)) in [
        (Value::Number(today + 1.), false),
        (Value::Number(today + 1.), true),
        (Value::Number(today), true),
        (Value::text("unknown"), false),
    ]
    .into_iter()
    .enumerate()
    {
        let row = i as u32 + 1;
        wb.sheets[0].set(
            row,
            1,
            Cell {
                value,
                formula: None,
            },
        );
        if is_date {
            wb.sheets[0].set_style(row, 1, date_style);
        }
    }
    wb.sheets[0].set(
        5,
        2,
        Cell {
            value: Value::Number(100.),
            formula: None,
        },
    );
    p.spec.source.2 = 5;
    p.spec.rows = vec![AxisField::plain(1)];
    p.ensure_ext_synced();
    p.options.row_ext[0].date_filter = Some(DateFilter {
        kind: DateFilterKind::NotEqual,
        first: Some(today),
        last: None,
    });
    let calc = compute_table_with_styles(wb.sheet(0), &wb.styles, &p);
    assert_eq!(
        calc.grid.rows.last().unwrap().last(),
        Some(&Value::Number(3.))
    );
    p.last_meta = calc.meta.clone();
    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &calc, &p);
    wb.pivots.push(p);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed-date.xlsx");
    xlsx::save(&path, &wb).unwrap();
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    let mut cache = String::new();
    zip.by_name("xl/pivotCache/pivotCacheDefinition1.xml")
        .unwrap()
        .read_to_string(&mut cache)
        .unwrap();
    let xml = roxmltree::Document::parse(&cache).unwrap();
    let field = xml
        .descendants()
        .find(|n| n.has_tag_name("cacheField") && n.attribute("name") == Some("Item"))
        .unwrap();
    let items = field
        .children()
        .find(|n| n.has_tag_name("sharedItems"))
        .unwrap();
    assert_eq!(
        items
            .children()
            .filter(|n| n.is_element())
            .map(|n| n.tag_name().name())
            .collect::<Vec<_>>(),
        ["n", "d", "d", "s", "m"]
    );
    assert_eq!(items.attribute("containsDate"), Some("1"));
    assert_eq!(items.attribute("containsMixedTypes"), Some("1"));
    let back = xlsx::load(&path).unwrap();
    let p = &back.pivots[0];
    let (.., r, c) = p.last_meta.rect;
    assert_eq!(
        drill_down_row_indices(
            back.sheet(0),
            p,
            &p.last_meta.drill_filter_at(r, c).unwrap()
        ),
        [2]
    );
}

#[test]
fn manual_numeric_and_calendar_members_sharing_a_serial_roundtrip_on_each_axis() {
    use sheetcore::pivot::{GroupBy, typed_member_key};
    use sheetcore::pivot_engine::{compute_table_with_styles, distinct_field_items_with_styles};
    use sheetcore::pivot_multi::FilterField;

    for zone in ["row", "column", "page"] {
        for (date, amount, expected_row) in [(false, 11., 1), (true, 22., 2)] {
            let (mut wb, mut p) = sales();
            let calendar = wb.styles.intern(sheetcore::style::CellStyle {
                format: "yyyy-mm-dd".into(),
                ..Default::default()
            });
            for (row, serial, value, styled) in [
                (1, 46359., 11., false),
                (2, 46359., 22., true),
                (3, 46358., 44., true),
            ] {
                wb.sheets[0].set(
                    row,
                    1,
                    Cell {
                        value: Value::Number(serial),
                        formula: None,
                    },
                );
                wb.sheets[0].set(
                    row,
                    2,
                    Cell {
                        value: Value::Number(value),
                        formula: None,
                    },
                );
                if styled {
                    wb.sheets[0].set_style(row, 1, calendar);
                }
            }
            p.spec.source.2 = 3;
            p.spec.rows.clear();
            let items = distinct_field_items_with_styles(
                wb.sheet(0),
                Some(&wb.styles),
                p.spec.source,
                1,
                &GroupBy::None,
            );
            assert_eq!(
                items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(),
                ["46359", "2026/12/2", "2026/12/3"]
            );
            let wanted = typed_member_key(&Value::Number(46359.), &GroupBy::None, date);
            let axis = AxisField::plain(1);
            match zone {
                "row" => p.spec.rows.push(axis),
                "column" => p.spec.cols.push(axis),
                _ => p.spec.filters.push(FilterField {
                    col: 1,
                    keep: vec![wanted.clone()],
                }),
            }
            p.ensure_ext_synced();
            if let Some(ext) = p
                .options
                .row_ext
                .first_mut()
                .or(p.options.col_ext.first_mut())
            {
                ext.hidden_items = items
                    .iter()
                    .filter(|i| i.key != wanted)
                    .map(|i| i.key.clone())
                    .collect();
            }
            let result = compute_table_with_styles(wb.sheet(0), &wb.styles, &p);
            assert_eq!(
                result.grid.rows.last().unwrap().last(),
                Some(&Value::Number(amount))
            );
            p.last_meta = result.meta.clone();
            p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &result, &p);
            wb.pivots.push(p);
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("date-number.xlsx");
            xlsx::save(&file, &wb).unwrap();
            let back = xlsx::load(&file).unwrap();
            let p = &back.pivots[0];
            let r = p.last_meta.rect.2;
            let c = p.anchor.1 + p.last_meta.body_cols - 1;
            let selected = drill_down_row_indices(
                back.sheet(0),
                p,
                &p.last_meta.drill_filter_at(r, c).unwrap(),
            );
            assert_eq!(selected, [expected_row], "{zone} {date}");
            assert_eq!(
                compute_table_with_styles(back.sheet(0), &back.styles, p)
                    .grid
                    .rows
                    .last()
                    .unwrap()
                    .last(),
                Some(&Value::Number(amount))
            );
            if zone == "row" {
                use sheetcore::formula::{ErrKind, FValue, eval_formula};
                for (argument, is_date) in [
                    ("46359", false),
                    ("DATE(2026,12,3)", false),
                    ("\"12/3/2026\"", true),
                ] {
                    let query = format!("GETPIVOTDATA(\"Sales\",A2,\"Item\",{argument})");
                    let value = if date == is_date {
                        FValue::Number(amount)
                    } else {
                        FValue::Error(ErrKind::Ref)
                    };
                    assert_eq!(eval_formula(&back, 1, &query), value, "{query}");
                }
            }
            if zone == "page" {
                for legacy in ["46359", "\u{e000}pt:n46359"] {
                    let mut old = p.clone();
                    old.spec.filters[0].keep = vec![legacy.into()];
                    assert_eq!(
                        compute_table_with_styles(back.sheet(0), &back.styles, &old)
                            .grid
                            .rows
                            .last()
                            .unwrap()
                            .last(),
                        Some(&Value::Number(33.))
                    );
                }
            }
        }
    }
}

#[test]
fn custom_list_sort_wildcard_search_counts_and_calc_field_value_sort_filter() {
    use sheetcore::pivot::GroupBy;
    use sheetcore::pivot_engine::{
        DistinctFieldItem, FieldSortMode, TopNFilter, TopNKind, distinct_field_item_counts,
        pivot_item_matches_query,
    };

    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.name = "收款".into();
    for (c, h) in ["月份", "周数", "晨辉OCBC", "豪朗泰OCBC"].into_iter().enumerate() {
        sh.set(0, c as u32, Cell { value: Value::text(h), formula: None });
    }
    let rows_data = [
        ("2025-10月", "10周", 100.0, 40.0),
        ("2025-2月", "2周", 300.0, 20.0),
        ("2025-1月", "1周", 50.0, 10.0),
        ("2025-12月", "30周", 200.0, 80.0),
        ("2025-9月", "9周", 150.0, 15.0),
        ("2025-12月", "30周", 50.0, 20.0),
    ];
    for (i, (m, w, a, b)) in rows_data.into_iter().enumerate() {
        let r = i as u32 + 1;
        sh.set(r, 0, Cell { value: Value::text(m), formula: None });
        sh.set(r, 1, Cell { value: Value::text(w), formula: None });
        sh.set(r, 2, Cell { value: Value::Number(a), formula: None });
        sh.set(r, 3, Cell { value: Value::Number(b), formula: None });
    }
    let id = sh.identity;
    wb.sheets.push(Sheet::new("透视"));
    let mut model = PivotTableModel::new(
        "收款透视".into(),
        "收款".into(),
        Some(id),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 6, 3),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            values: vec![
                ValueField { col: 2, agg: Agg::Sum, label: None, show_as: Default::default(), base: None },
                ValueField { col: 3, agg: Agg::Sum, label: None, show_as: Default::default(), base: None },
            ],
            filters: vec![],
            layout: Default::default(),
        },
    );
    model.options.calc_fields.push(("小计".into(), "=晨辉OCBC+豪朗泰OCBC".into()));
    model.options.use_custom_lists = true;
    model.ensure_ext_synced();

    // 1. all_value_captions includes calculated field at slot 2
    let caps = model.all_value_captions(wb.sheet(0));
    assert_eq!(caps, ["求和项:晨辉OCBC", "求和项:豪朗泰OCBC", "小计"]);

    // 2. Chronological Year-Month sort (2025-1月 < 2025-2月 < 2025-9月 < 2025-10月 < 2025-12月)
    let extract_row_labels = |m: &PivotTableModel| -> Vec<String> {
        let c = compute_table(wb.sheet(0), m);
        c.meta
            .row_paths_by_grid_row
            .iter()
            .flatten()
            .filter_map(|p| p.first().cloned())
            .collect()
    };
    assert_eq!(
        extract_row_labels(&model),
        ["2025-1月", "2025-2月", "2025-9月", "2025-10月", "2025-12月"]
    );
    model.options.row_ext[0].sort = FieldSortMode::PinyinDesc;
    assert_eq!(
        extract_row_labels(&model),
        ["2025-12月", "2025-10月", "2025-9月", "2025-2月", "2025-1月"]
    );

    // 3. Week numbers also sort naturally when use_custom_lists is true
    model.spec.rows = vec![AxisField::plain(1)];
    model.options.row_ext[0].sort = FieldSortMode::PinyinAsc;
    assert_eq!(extract_row_labels(&model), ["1周", "2周", "9周", "10周", "30周"]);

    // 4. Sort and Top-N filter by calculated field (slot 2 = 小计)
    model.spec.rows = vec![AxisField::plain(0)];
    model.options.row_ext[0].sort = FieldSortMode::ValueDesc(2);
    // 小计 totals: 2025-12月=350, 2025-2月=320, 2025-9月=165, 2025-10月=140, 2025-1月=60
    assert_eq!(
        extract_row_labels(&model),
        ["2025-12月", "2025-2月", "2025-9月", "2025-10月", "2025-1月"]
    );
    model.options.row_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 2, 2));
    assert_eq!(extract_row_labels(&model), ["2025-12月", "2025-2月"]);

    // 5. Wildcard search and distinct item counts
    let item = DistinctFieldItem { key: "2025-12月".into(), label: "2025-12月".into() };
    assert!(pivot_item_matches_query(&item, "2025-1?月"));
    assert!(pivot_item_matches_query(&item, "*12*"));
    assert!(!pivot_item_matches_query(&item, "2025-2*"));

    let counts = distinct_field_item_counts(
        wb.sheet(0),
        Some(&wb.styles),
        (0, 0, 6, 3),
        0,
        &GroupBy::None,
        10_000,
    );
    assert_eq!(counts.get("2025-12月"), Some(&2));
    assert_eq!(counts.get("2025-1月"), Some(&1));
}
