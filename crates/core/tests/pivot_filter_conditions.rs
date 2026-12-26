use sheetcore::{
    Cell, Sheet, Value, Workbook,
    pivot::Agg,
    pivot_engine::{
        PIVOT_STYLE_GALLERY, PivotRowKind, PivotStyleTheme, PivotTableModel, ReportLayout, SubtotalMode,
        SubtotalPos, compute_table, drill_down_row_indices, write_table_styled,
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

/// 每个字段的联动计数都必须等于「只选中该项目」时报表实际汇总的源记录数。
#[test]
fn cascading_field_item_counts_match_rows_kept_by_every_other_filter() {
    use sheetcore::pivot::GroupBy;
    use sheetcore::pivot_engine::{
        AxisFieldExt, PivotFilterTarget as Target, TopNFilter, TopNKind, cascading_field_item_counts,
        compute_table_with_styles, distinct_field_items_with_styles, has_filter_outside_field,
    };
    use sheetcore::pivot_field_filter::date::{DateFilter, DateFilterKind};
    use sheetcore::pivot_multi::FilterField;

    let mut wb = Workbook::new_blank();
    let date_style = wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    let sh = wb.sheet_mut(0);
    sh.name = "Source".into();
    for (c, h) in ["地区", "客户", "日期", "渠道", "业务员", "金额"].into_iter().enumerate() {
        sh.set(0, c as u32, Cell { value: Value::text(h), formula: None });
    }
    // 第 300 行以外留空，数据跨越两个存储页，并保留空白项与数字型客户编号。
    for i in 0..300u32 {
        let r = i + 1;
        let mut put = |c: u32, value: Value| sh.set(r, c, Cell { value, formula: None });
        put(0, Value::text(["华东", "华南", "华北"][(i % 3) as usize]));
        match i % 11 {
            0 => {}
            1 => put(1, Value::Number(f64::from(i % 5))),
            n => put(1, Value::text(format!("客户{}", (n * 7 + i / 40) % 13).as_str())),
        }
        put(2, Value::Number(46000.0 + f64::from(i % 90)));
        put(3, Value::text(["线上", "门店"][(i / 7 % 2) as usize]));
        put(4, Value::text(format!("员工{}", i % 4).as_str()));
        put(5, Value::Number(f64::from(i * 37 % 101) + 1.0));
    }
    for r in 1..=300 {
        sh.set_style(r, 2, date_style);
    }
    let id = sh.identity;
    let mut base = PivotTableModel::new(
        "联动".into(),
        "Source".into(),
        Some(id),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 400, 5),
            rows: vec![
                AxisField::plain(0),
                AxisField::plain(1),
                AxisField { col: 2, group: GroupBy::Month },
            ],
            cols: vec![AxisField::plain(3)],
            values: vec![ValueField {
                col: 5,
                agg: Agg::Sum,
                label: None,
                show_as: Default::default(),
                base: None,
            }],
            filters: vec![FilterField { col: 4, keep: Vec::new() }],
            layout: Default::default(),
        },
    );
    base.ensure_ext_synced();
    let targets = [
        Target::RowField(0), Target::RowField(1), Target::RowField(2),
        Target::ColField(0), Target::PageFilter(0),
    ];
    for target in targets {
        assert!(!has_filter_outside_field(&base, target));
        assert!(cascading_field_item_counts(wb.sheet(0), &wb.styles, &base, target).is_none());
    }

    let mut cases: Vec<(&str, PivotTableModel)> = Vec::new();
    let mut add = |name, edit: &dyn Fn(&mut PivotTableModel)| {
        let mut model = base.clone();
        edit(&mut model);
        cases.push((name, model));
    };
    add("手动隐藏", &|m| m.options.row_ext[0].hidden_items = vec!["华东".into(), "华北".into()]);
    add("页筛选", &|m| m.spec.filters[0].keep = vec!["员工1".into()]);
    add("切片器", &|m| {
        m.options.slicer_filters.insert(4, vec!["员工0".into()]);
        m.options.slicer_filters.insert(3, vec!["门店".into()]);
    });
    add("标签筛选", &|m| {
        m.options.row_ext[1].label_filter = Some(PivotPredicate::new(CmpOp::Contains, "客户1"));
    });
    add("值筛选", &|m| {
        m.options.row_ext[1].value_filter = Some((0, PivotPredicate::new(CmpOp::Gt, "700")));
    });
    add("前 N 项", &|m| {
        m.options.row_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 1, 0));
    });
    add("日期筛选", &|m| {
        m.options.row_ext[2].date_filter = Some(DateFilter {
            kind: DateFilterKind::Between,
            first: Some(46010.0),
            last: Some(46040.0),
        });
    });
    add("多重条件", &|m| {
        m.options.col_ext[0].hidden_items = vec!["线上".into()];
        m.options.row_ext[0].hidden_items = vec!["华南".into()];
        m.spec.filters[0].keep = vec!["员工1".into(), "员工2".into()];
    });

    let mut narrowed = 0;
    for (name, model) in &cases {
        for target in targets {
            let (col, group) = match target {
                Target::RowField(i) => (model.spec.rows[i].col, model.spec.rows[i].group.clone()),
                Target::ColField(i) => (model.spec.cols[i].col, model.spec.cols[i].group.clone()),
                Target::PageFilter(i) => (model.spec.filters[i].col, GroupBy::None),
            };
            let counts = cascading_field_item_counts(wb.sheet(0), &wb.styles, model, target);
            assert_eq!(counts.is_some(), has_filter_outside_field(model, target), "{name} {target:?}");
            let Some(counts) = counts else { continue };
            let items = distinct_field_items_with_styles(
                wb.sheet(0), Some(&wb.styles), model.spec.source, col, &group,
            );
            assert!(counts.keys().all(|k| items.iter().any(|it| it.key == *k)), "{name} {target:?}");
            narrowed += usize::from(counts.len() < items.len());
            for item in &items {
                // 对照：清掉目标字段自己的条件，只留这一项，直接看报表汇总了多少行。
                let mut only = model.clone();
                // 同字段的切片器与下拉是同一份选择，改了下拉，切片器随之更新。
                if group == GroupBy::None {
                    only.options.slicer_filters.remove(&col);
                }
                let others = || items.iter().filter(|it| it.key != item.key).map(|it| it.key.clone());
                let clear = |ext: &mut AxisFieldExt| {
                    ext.top_n = None;
                    ext.label_filter = None;
                    ext.value_filter = None;
                    ext.date_filter = None;
                };
                match target {
                    Target::RowField(i) => {
                        clear(&mut only.options.row_ext[i]);
                        only.options.row_ext[i].hidden_items = others().collect();
                    }
                    Target::ColField(i) => {
                        clear(&mut only.options.col_ext[i]);
                        only.options.col_ext[i].hidden_items = others().collect();
                    }
                    Target::PageFilter(i) => only.spec.filters[i].keep = vec![item.key.clone()],
                }
                // 值筛选和前 N 项会随目标字段的取舍重新排名，单选一项不能作为对照。
                if matches!(*name, "值筛选" | "前 N 项") {
                    continue;
                }
                let rows = compute_table_with_styles(wb.sheet(0), &wb.styles, &only).meta.matched_row_count;
                assert_eq!(
                    counts.get(&item.key).copied().unwrap_or(0) as usize, rows,
                    "{name} {target:?} {}", item.label
                );
            }
        }
    }
    assert!(narrowed >= 6, "联动用例应当真的缩小候选列表，实际 {narrowed}");

    // 排名条件：第一名地区之外的客户不再计入，地区列表自身仍完整可选。
    let ranked = &cases.iter().find(|(name, _)| *name == "前 N 项").unwrap().1;
    let shown = compute_table_with_styles(wb.sheet(0), &wb.styles, ranked).meta.matched_row_count;
    let customers =
        cascading_field_item_counts(wb.sheet(0), &wb.styles, ranked, Target::RowField(1)).unwrap();
    assert_eq!(customers.values().map(|&n| n as usize).sum::<usize>(), shown);
    assert_eq!(shown, 100);
    assert!(cascading_field_item_counts(wb.sheet(0), &wb.styles, ranked, Target::RowField(0)).is_none());
}

/// 大数据量手工测速：`cargo test --release -p sheetcore --test core_pivot cascading -- --ignored --nocapture`
#[test]
#[ignore]
fn cascading_field_item_counts_large_source_timing() {
    use sheetcore::pivot_engine::{PivotFilterTarget, TopNFilter, TopNKind, cascading_field_item_counts};
    let (mut wb, mut model) = sales();
    const ROWS: u32 = 1_000_000;
    let sh = wb.sheet_mut(0);
    for r in 1..=ROWS {
        sh.set(r, 0, Cell { value: Value::text(format!("R{}", r % 40).as_str()), formula: None });
        sh.set(r, 1, Cell { value: Value::text(format!("I{}", r % 60_000).as_str()), formula: None });
        sh.set(r, 2, Cell { value: Value::Number(f64::from(r % 977)), formula: None });
    }
    model.spec.source = (0, 0, ROWS, 2);
    model.options.row_ext[0].hidden_items = vec!["R1".into()];
    let time = |label: &str, model: &PivotTableModel| {
        let start = std::time::Instant::now();
        let counts =
            cascading_field_item_counts(wb.sheet(0), &wb.styles, model, PivotFilterTarget::RowField(1));
        println!("{label}: {:?}, {} items", start.elapsed(), counts.unwrap().len());
    };
    time("hidden", &model);
    model.options.row_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 5, 0));
    time("top-n", &model);
}

/// 两个底色最明显的通道差；低于 10 时在屏幕上基本看不出区别。
fn fill_gap(a: [u8; 3], b: [u8; 3]) -> u8 {
    (0..3).map(|i| a[i].abs_diff(b[i])).max().unwrap()
}

#[test]
fn subtotal_rows_stand_out_from_details_in_every_builtin_style() {
    const WHITE: [u8; 3] = [255; 3];
    let palettes = PIVOT_STYLE_GALLERY.iter().map(|p| (p.ooxml_name, p.palette)).chain(
        [
            PivotStyleTheme::Blue, PivotStyleTheme::Green, PivotStyleTheme::Slate,
            PivotStyleTheme::Amber, PivotStyleTheme::Dark, PivotStyleTheme::Minimal,
        ]
        .map(|t| ("theme", t.palette())),
    );
    for (name, pal) in palettes {
        let fill = pal.subtotal_row_bg();
        assert!(fill_gap(fill, WHITE) >= 12, "{name}: {fill:?} 与空白底太接近");
        assert!(fill_gap(fill, pal.banded_bg) >= 10, "{name}: {fill:?} 与隔行底纹 {:?} 太接近", pal.banded_bg);
    }

    // 导入报表没有写死的底色，由样式名实时解析。
    let (wb, mut model) = sales();
    for pos in [SubtotalPos::Top, SubtotalPos::Bottom] {
        model.options.subtotal_pos = pos;
        model.options.banded_rows = true;
        model.last_meta = compute_table(wb.sheet(0), &model).meta;
        let kinds = model.last_meta.row_kinds.clone();
        let (r0, c0) = model.last_meta.anchor;
        for (tier, n) in ["Light", "Medium", "Dark"].iter().flat_map(|t| (1..=28).map(move |n| (*t, n))) {
            let name = format!("PivotStyle{tier}{n}");
            model.options.style_name = Some(name.clone());
            let fill = |row: usize| model.render_cell_style(r0 + row as u32, c0).and_then(|v| v.fill);
            let subtotal = kinds.iter().position(|k| matches!(k, PivotRowKind::Subtotal(_))).unwrap();
            let subtotal = fill(subtotal).unwrap_or_else(|| panic!("{name} 汇总行没有底色"));
            assert!(fill_gap(subtotal, WHITE) >= 12, "{name}");
            for (row, _) in kinds.iter().enumerate().filter(|(_, k)| **k == PivotRowKind::Detail) {
                assert!(fill_gap(subtotal, fill(row).unwrap_or(WHITE)) >= 10, "{name} {pos:?}");
            }
        }
        model.options.style_name = Some("None".into());
        assert!((0..kinds.len()).all(|r| model.render_cell_style(r0 + r as u32, c0).is_none()));
    }
}

#[test]
fn refreshed_reports_write_a_visible_subtotal_fill_and_keep_none_style_plain() {
    let (mut wb, mut model) = sales();
    for (style, shaded) in [(None, true), (Some("None"), false)] {
        model.options.style_name = style.map(Into::into);
        let computed = compute_table(wb.sheet(0), &model);
        write_table_styled(&mut wb.sheets[1], &mut wb.styles, computed.meta.anchor, &computed, &model);
        let meta = &computed.meta;
        let fill = |kind: fn(&PivotRowKind) -> bool| {
            let row = meta.row_kinds.iter().position(kind).unwrap() as u32 + meta.anchor.0;
            wb.styles.get(wb.sheet(1).style_of(row, meta.anchor.1)).fill.unwrap_or([255; 3])
        };
        let subtotal = fill(|k| matches!(k, PivotRowKind::Subtotal(_)));
        assert_eq!(fill_gap(subtotal, [255; 3]) >= 12, shaded, "{style:?} {subtotal:?}");
        assert_eq!(fill_gap(subtotal, fill(|k| *k == PivotRowKind::Detail)) >= 10, shaded, "{style:?}");
    }
}

#[test]
fn imported_top_subtotals_on_group_headers_are_shaded_like_subtotals() {
    let (wb, mut model) = sales();
    model.last_meta = compute_table(wb.sheet(0), &model).meta;
    let row = model.last_meta.row_kinds.iter().position(|k| *k == PivotRowKind::Subtotal(0)).unwrap();
    let (r, c) = (model.last_meta.anchor.0 + row as u32, model.last_meta.anchor.1);
    let refreshed = model.render_cell_style(r, c);
    assert!(refreshed.is_some_and(|v| v.fill.is_some()));

    // Excel 把组顶部汇总写在分组标题行上，读入后、刷新前就是 GroupHeader。
    model.last_meta.row_kinds[row] = PivotRowKind::GroupHeader(0);
    assert_eq!(model.render_cell_style(r, c), refreshed);

    // 汇总不在这一行时，分组标题不加底色。
    let fill = |m: &PivotTableModel| m.render_cell_style(r, c).and_then(|v| v.fill);
    let mut other = model.clone();
    other.options.subtotal_pos = SubtotalPos::Bottom;
    assert_eq!(fill(&other), None);
    let mut other = model.clone();
    other.options.row_ext[0].show_subtotal = false;
    assert_eq!(fill(&other), None);
    let mut other = model.clone();
    other.options.row_ext[0].subtotal_mode = SubtotalMode::Custom(vec![Agg::Sum, Agg::Max]);
    assert_eq!(fill(&other), None);
}

/// Every number in the report is the sum of the source rows its drill-down lists.
fn assert_drill_down_matches_report(source: &Sheet, model: &mut PivotTableModel, case: &str) -> usize {
    model.last_meta = Default::default();
    let computed = compute_table(source, model);
    let rect = computed.meta.rect;
    model.last_meta = computed.meta.clone();
    // A table read from a file or a room starts without the computed details.
    let mut reopened = model.clone();
    reopened.last_meta = Default::default();
    let mut checked = 0;
    let first_row = rect.2 + 1 - computed.grid.rows.len() as u32;
    for r in first_row..=rect.2 {
        for c in rect.1..=rect.3 {
            let Some(drill) = computed.meta.drill_filter_at(r, c) else { continue };
            let shown = match &computed.grid.rows[(r - first_row) as usize][(c - rect.1) as usize] {
                Value::Number(n) => *n,
                Value::Empty => 0.0,
                other => panic!("{case}: {other:?}"),
            };
            let rows = drill_down_row_indices(source, model, &drill);
            let listed: f64 = rows
                .iter()
                .map(|&row| match source.value(row, 4) {
                    Value::Number(n) => n,
                    other => panic!("{other:?}"),
                })
                .sum();
            assert_eq!(listed, shown, "{case}: {drill:?}");
            // Each of these computes the whole report again.
            if checked % 9 == 0 {
                assert_eq!(drill_down_row_indices(source, &reopened, &drill), rows, "{case}: {drill:?}");
            }
            checked += 1;
        }
    }
    checked
}

#[test]
fn drill_down_adds_up_to_the_report_with_hidden_items_and_top_n() {
    use sheetcore::pivot_engine::{TopNFilter, TopNKind, TopNMode};

    let mut source = Sheet::new("Source");
    let mut put = |r: u32, c: u32, value: Value| source.set(r, c, Cell { value, formula: None });
    for (c, name) in ["Region", "Item", "Year", "Half", "Sales"].into_iter().enumerate() {
        put(0, c as u32, Value::text(name));
    }
    for r in 1..=90u32 {
        put(r, 0, Value::text(["North", "South", "East", "West"][(r * 7 % 11 % 4) as usize]));
        put(r, 1, Value::text(["A", "B", "C"][(r * 5 % 7 % 3) as usize]));
        put(r, 2, Value::text(["Y1", "Y2", "Y3"][(r * 3 % 13 % 3) as usize]));
        put(r, 3, Value::text(["H1", "H2"][(r % 2) as usize]));
        put(r, 4, Value::Number(f64::from(r * r % 101 + 1)));
    }

    let (_, template) = sales();
    let mut spec = template.spec;
    spec.source = (0, 0, 90, 4);
    spec.cols = vec![AxisField::plain(2), AxisField::plain(3)];
    spec.values[0].col = 4;
    let base = PivotTableModel::new("P".into(), "Source".into(), None, 1, (0, 0), spec);

    let top = |kind, mode, threshold| Some(TopNFilter { kind, mode, threshold, value_idx: 0 });
    let mut checked = 0;
    for include_hidden in [false, true] {
        for hidden in ["", "row0", "row1", "col0", "col1", "row0 row1 col0"] {
            for filter in ["", "row0", "row1", "col0", "row0 row1 col0", "percent", "value", "label"] {
                for collapsed in [false, true] {
                    let mut model = base.clone();
                    model.ensure_ext_synced();
                    let o = &mut model.options;
                    o.subtotal_hidden_items = include_hidden;
                    for (name, item) in [("row0", "North"), ("row1", "B"), ("col0", "Y2"), ("col1", "H1")] {
                        let ext = match name {
                            "row0" => &mut o.row_ext[0],
                            "row1" => &mut o.row_ext[1],
                            "col0" => &mut o.col_ext[0],
                            _ => &mut o.col_ext[1],
                        };
                        if hidden.contains(name) {
                            ext.hidden_items.push(item.into());
                        }
                        if filter.contains(name) {
                            ext.top_n = top(TopNKind::Top, TopNMode::Items, 1.0);
                        }
                    }
                    match filter {
                        "percent" => o.row_ext[0].top_n = top(TopNKind::Bottom, TopNMode::Percent, 40.0),
                        "value" => o.row_ext[1].value_filter = Some((0, PivotPredicate::new(CmpOp::Gt, "300"))),
                        "label" => o.row_ext[0].label_filter = Some(PivotPredicate::new(CmpOp::Contains, "st")),
                        _ => {}
                    }
                    if collapsed {
                        o.collapsed_rows.push(vec!["East".into()]);
                    }
                    let case = format!(
                        "include_hidden={include_hidden} hidden={hidden:?} filter={filter:?} collapsed={collapsed}"
                    );
                    checked += assert_drill_down_matches_report(&source, &mut model, &case);
                }
            }
        }
    }
    assert!(checked > 5_000, "only {checked} cells were checked");
}
