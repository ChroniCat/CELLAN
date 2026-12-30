use crate::formula::with_date_system;
use crate::model::{Cell, Sheet, Value, Workbook};
use crate::pivot::{Agg, GroupBy, group_key, parse_date_ymd, parse_datetime_hms};
use crate::pivot_engine::{
    FieldSortMode, PivotTableModel, ReportLayout, SubtotalMode, SubtotalPos, ValuesAxis, compute_table_with_styles,
    detect_expanded_source_excluding, write_table_styled,
};
use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};

fn put(sheet: &mut Sheet, row: u32, col: u32, text: &str) {
    let value = text.parse().map_or_else(|_| Value::Text(text.into()), Value::Number);
    sheet.set(row, col, Cell { value, formula: None });
}

fn book(rows: &[&[&str]]) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "明细".into();
    for (r, row) in rows.iter().enumerate() {
        for (c, text) in row.iter().enumerate() {
            put(&mut wb.sheets[0], r as u32, c as u32, text);
        }
    }
    wb.sheets.push(Sheet::new("报表"));
    wb
}

fn model(wb: &Workbook, rows: &[(u32, GroupBy)], values: &[(u32, Agg)]) -> PivotTableModel {
    let src = wb.sheet(0);
    let mut p = PivotTableModel::new(
        "透视1".into(),
        src.name.clone(),
        Some(src.identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: src.used_bounds().unwrap(),
            rows: rows.iter().map(|(col, group)| AxisField { group: group.clone(), ..AxisField::plain(*col) }).collect(),
            cols: Vec::new(),
            values: values
                .iter()
                .map(|&(col, agg)| ValueField { col, agg, show_as: ShowAs::Normal, label: None, base: None })
                .collect(),
            filters: Vec::new(),
            layout: PivotLayout::default(),
        },
    );
    p.ensure_ext_synced();
    p
}

fn grid(wb: &Workbook, p: &PivotTableModel) -> Vec<Vec<String>> {
    with_date_system(wb.date_system, || compute_table_with_styles(wb.sheet(0), &wb.styles, p))
        .grid
        .rows
        .iter()
        .map(|row| row.iter().map(Value::display).collect())
        .collect()
}

fn saved_and_reopened(mut wb: Workbook, mut p: PivotTableModel, name: &str) -> Workbook {
    let mut computed = with_date_system(wb.date_system, || compute_table_with_styles(wb.sheet(0), &wb.styles, &p));
    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &computed, &p);
    computed.meta.rect = p.rect;
    p.last_meta = computed.meta;
    p.last_source_rev = wb.sheet(0).cell_revision();
    p.modified = true;
    wb.pivots.push(p);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    crate::xlsx::save(&path, &wb).unwrap();
    crate::xlsx::load(&path).unwrap()
}

fn bucket_rows(values: [f64; 2], group: GroupBy) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    let mut wb = book(&[&["单价", "金额"], &["", "100"], &["", "200"]]);
    for (row, v) in values.into_iter().enumerate() {
        wb.sheets[0].set(row as u32 + 1, 0, Cell { value: Value::Number(v), formula: None });
    }
    let p = model(&wb, &[(0, group)], &[(1, Agg::Sum)]);
    let shown = grid(&wb, &p);
    let reopened = saved_and_reopened(wb, p, "bucket.xlsx");
    (shown, grid(&reopened, &reopened.pivots[0]))
}

fn rows(expected: &[[&str; 2]]) -> Vec<Vec<String>> {
    expected.iter().map(|r| r.iter().map(|s| s.to_string()).collect()).collect()
}

#[test]
fn m5p1_1230_large_values_stay_in_their_own_interval() {
    let cases: [([f64; 2], f64, &str); 4] = [
        ([1_000_000_000.25, 1_000_000_000.75], 1.0, "1000000000~1000000001"),
        ([-1_000_000_000.75, -1_000_000_000.25], 1.0, "-1000000001~-1000000000"),
        ([10_000_000.002, 10_000_000.007], 0.01, "10000000~10000000.01"),
        ([10.25, 10.75], 1.0, "10~11"),
    ];
    for (values, step, label) in cases {
        let (shown, reopened) = bucket_rows(values, GroupBy::Bucket(step));
        let want = rows(&[[label, "300"], ["总计", "300"]]);
        assert_eq!(shown, want, "步长 {step} 的 {values:?} 应同档合计 300");
        assert_eq!(reopened, want, "步长 {step} 的 {values:?} 保存重开后应同档合计 300");
    }
}

#[test]
fn m5p1_1230_exact_edges_still_open_the_next_interval() {
    let edge = |n: f64, group: &GroupBy| group_key(&Value::Number(n), group);
    assert_eq!(edge(0.3, &GroupBy::Bucket(0.1)), "0.3~0.4");
    assert_eq!(edge(0.31, &GroupBy::Bucket(0.1)), "0.3~0.4");
    assert_eq!(edge(0.7, &GroupBy::Bucket(0.1)), "0.7~0.8");
    assert_eq!(edge(10_000_000.07, &GroupBy::Bucket(0.01)), "10000000.07~10000000.08");
    assert_eq!(edge(1_000_000_001.0, &GroupBy::Bucket(1.0)), "1000000001~1000000002");
    // The origin and the value cancel out, so their own rounding decides how close an edge is.
    let shifted = |end| GroupBy::BoundedBucket {
        start: 1_000_000_000.0, end, step: 0.1, auto_start: false, auto_end: false,
    };
    assert_eq!(edge(1_000_000_000.3, &shifted(1_000_000_001.0)), "1000000000.3~1000000000.4");
    assert_eq!(edge(1_000_000_000.35, &shifted(1_000_000_001.0)), "1000000000.3~1000000000.4");
    // The end value belongs to the last interval instead of opening one more.
    assert_eq!(edge(1_000_000_001.0, &shifted(1_000_000_001.0)), "1000000000.9~1000000001");
    let closed = GroupBy::BoundedBucket { start: 0.0, end: 12.0, step: 1.0, auto_start: false, auto_end: false };
    assert_eq!(edge(12.0, &closed), "11~12");
}

#[test]
fn m5p1_1406_a_pending_day_is_not_the_first_of_the_month() {
    let source: &[&[&str]] = &[
        &["日期", "金额"],
        &["2025-03-待定", "10"],
        &["2025-03-01", "1"],
        &["2025-03-02", "2"],
        &["2025-02-31", "5"],
        &["pending", "100"],
    ];
    let wb = book(source);
    let shown = grid(&wb, &model(&wb, &[(0, GroupBy::Day)], &[(1, Agg::Sum)]));
    let amount = |label: &str| shown.iter().find(|r| r[0] == label).map(|r| r[1].as_str());
    assert_eq!(amount("2025-03-01"), Some("1"), "待定的 10 不得计入 3 月 1 日：{shown:?}");
    assert_eq!(amount("2025-03-02"), Some("2"));
    assert_eq!(amount("2025-03-待定"), Some("10"), "待定金额应单列：{shown:?}");
    assert_eq!(amount("2025-02-31"), Some("5"));
    assert_eq!(amount("总计"), Some("118"));

    // The month report has no day to put it on either.
    let by_month = grid(&wb, &model(&wb, &[(0, GroupBy::Month)], &[(1, Agg::Sum)]));
    let month = |label: &str| by_month.iter().find(|r| r[0] == label).map(|r| r[1].as_str());
    assert_eq!(month("2025-03"), Some("3"), "{by_month:?}");
    assert_eq!(month("2025-02-31"), Some("5"), "不存在的日期不归入 2 月：{by_month:?}");

    let ymd = |s: &str| parse_date_ymd(&Value::text(s));
    assert_eq!(ymd("2025-03"), Some((2025, 3, 1)), "只写到月的日期仍按当月计");
    assert_eq!(ymd("2025年3月"), Some((2025, 3, 1)));
    assert_eq!(ymd("2025/3/7 08:30"), Some((2025, 3, 7)));
    assert_eq!(ymd("2025年3月7日"), Some((2025, 3, 7)));
    assert_eq!(ymd("2024-02-29"), Some((2024, 2, 29)));
    for bad in ["2025-03-待定", "2025-03-0", "2025-03-32", "2025-02-30", "2025-04-31", "2025-待定-01", "2025/3/?"] {
        assert_eq!(ymd(bad), None, "{bad}");
    }
    let hms = |s: &str| parse_datetime_hms(&Value::text(s));
    assert_eq!(hms("10:30"), Some((10, 30, 0)));
    assert_eq!(hms("10:30:15.5"), Some((10, 30, 15)));
    assert_eq!(hms("10:30:待定"), None, "秒写错的时间不补成 0 秒");
}

#[test]
fn m5p1_1233_calculated_item_ignores_shop_order_and_subtotal_display() {
    let wb = book(&[
        &["大区", "门店", "金额"],
        &["East", "A", "1"],
        &["East", "B", "10"],
        &["West", "A", "2"],
        &["West", "B", "20"],
    ]);
    let run = |agg: Agg, pos: SubtotalPos, sort: FieldSortMode, layout: ReportLayout, on_rows: bool, mode: SubtotalMode| {
        let values: &[(u32, Agg)] = if on_rows { &[(2, agg), (2, Agg::Count)] } else { &[(2, agg)] };
        let mut p = model(&wb, &[(0, GroupBy::None), (1, GroupBy::None)], values);
        p.options.calc_items.push(("Both".into(), "East+West".into()));
        p.options.calc_items.push(("Twice".into(), "Both*2".into()));
        p.options.subtotal_pos = pos;
        p.options.row_ext[1].sort = sort;
        p.options.row_ext[0].set_subtotal_mode(mode);
        p.options.report_layout = layout;
        if on_rows {
            p.options.values_axis = ValuesAxis::Row;
        }
        let shown = grid(&wb, &p);
        let at = |name: &str| {
            let i = shown.iter().position(|r| r[0] == name).unwrap_or_else(|| panic!("缺少 {name}：{shown:?}"));
            shown[i..].iter().map(|r| r.last().unwrap().clone()).find(|v| !v.is_empty()).unwrap()
        };
        let total = shown.iter().find(|r| r[0].starts_with("总计")).unwrap().last().unwrap().clone();
        (at("Both"), at("Twice"), total)
    };
    for layout in [ReportLayout::Tabular, ReportLayout::Outline, ReportLayout::Compact] {
        for on_rows in [false, true] {
            for pos in [SubtotalPos::Bottom, SubtotalPos::Top, SubtotalPos::Off] {
                for sort in [FieldSortMode::PinyinAsc, FieldSortMode::PinyinDesc] {
                    for mode in [SubtotalMode::Auto, SubtotalMode::None, SubtotalMode::Custom(vec![Agg::Count])] {
                        let case = format!("{layout:?} 值在行={on_rows} 小计={pos:?} 排序={sort:?} 方式={mode:?}");
                        let max = run(Agg::Max, pos, sort.clone(), layout, on_rows, mode.clone());
                        assert_eq!(max, ("30".into(), "60".into(), "20".into()), "{case}");
                        let min = run(Agg::Min, pos, sort.clone(), layout, on_rows, mode);
                        assert_eq!(min, ("3".into(), "6".into(), "1".into()), "{case}");
                    }
                }
            }
        }
    }
    let avg = run(Agg::Avg, SubtotalPos::Off, FieldSortMode::PinyinAsc, ReportLayout::Tabular, false, SubtotalMode::Auto);
    assert_eq!(avg.0, "16.5", "East 平均 5.5 加 West 平均 11");
}

fn growing(last_row: u32) -> Sheet {
    let mut sheet = Sheet::new("明细");
    put(&mut sheet, 0, 0, "金额");
    for row in 1..=last_row {
        sheet.set(row, 0, Cell { value: Value::Number(1.0), formula: None });
    }
    sheet
}

#[test]
fn m5p1_1410_source_growth_is_read_to_its_end() {
    let source = (0, 0, 1, 0);
    let grown = |sheet: &Sheet, excluded: &[_]| detect_expanded_source_excluding(sheet, source, excluded).map(|r| r.2);
    assert_eq!(grown(&growing(50_001), &[]), Some(50_001), "追加 50000 行");
    let mut sheet = growing(50_002);
    assert_eq!(grown(&sheet, &[]), Some(50_002), "追加 50001 行时最后一行不得漏掉");
    // Another report below the data ends it, wherever it starts.
    assert_eq!(grown(&sheet, &[(50_002, 0, 50_010, 3)]), Some(50_001));
    assert_eq!(grown(&sheet, &[(50_002, 1, 50_010, 3)]), Some(50_002), "不在来源列内的报表不影响");
    // So does an empty row.
    sheet.set(50_001, 0, Cell::default());
    assert_eq!(grown(&sheet, &[]), Some(50_000));
}
