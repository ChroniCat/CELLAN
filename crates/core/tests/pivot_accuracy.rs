//! 透视表保存与计算的准确性回归：文件必须是 Excel 能打开的写法，重开后数字不变。
use sheetcore::formula::ErrKind;
use sheetcore::pivot::{Agg, GroupBy, typed_member_key};
use sheetcore::pivot_engine::*;
use sheetcore::pivot_multi::*;
use sheetcore::style::CellStyle;
use sheetcore::{Cell, Sheet, Value, Workbook, xlsx};
use std::io::Read;

fn set(sheet: &mut Sheet, r: u32, c: u32, value: Value) {
    sheet.set(r, c, Cell { value, formula: None });
}

/// 地区 / 产品 / 日期 / 数量，12 行；日期从 2025-11-20 起每 40 天一条。
fn book() -> Workbook {
    let mut wb = Workbook::new_blank();
    let date = wb.styles.intern(CellStyle { format: "yyyy-mm-dd".into(), ..Default::default() });
    let sheet = &mut wb.sheets[0];
    sheet.name = "Data".into();
    for (c, h) in ["地区", "产品", "日期", "数量"].into_iter().enumerate() {
        set(sheet, 0, c as u32, Value::text(h));
    }
    for i in 0..12u32 {
        set(sheet, i + 1, 0, Value::text(["华东", "华南"][(i % 2) as usize]));
        set(sheet, i + 1, 1, Value::text(["苹果", "梨", "橙子"][(i % 3) as usize]));
        set(sheet, i + 1, 2, Value::Number(45981.0 + 40.0 * f64::from(i)));
        sheet.set_style(i + 1, 2, date);
        set(sheet, i + 1, 3, Value::Number(f64::from(i) + 1.0));
    }
    wb.sheets.push(Sheet::new("Report"));
    wb
}

fn value(col: u32) -> ValueField {
    ValueField { col, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }
}

fn model(rows: Vec<AxisField>, cols: Vec<AxisField>, col: u32) -> PivotTableModel {
    let spec = PivotSpec2 { source: (0, 0, 12, 3), rows, cols, values: vec![value(col)], filters: Vec::new(), layout: Default::default() };
    let mut model = PivotTableModel::new("P".into(), "Data".into(), None, 1, (4, 1), spec);
    model.options.report_layout = ReportLayout::Tabular;
    model.ensure_ext_synced();
    model
}

fn plain(cols: &[u32]) -> Vec<AxisField> {
    cols.iter().map(|&col| AxisField::plain(col)).collect()
}

fn put(wb: &mut Workbook, mut model: PivotTableModel) {
    model.ensure_ext_synced();
    let computed = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
    let mut styles = wb.styles.clone();
    model.rect = write_table_styled(&mut wb.sheets[1], &mut styles, model.anchor, &computed, &model);
    wb.styles = styles;
    model.last_meta = computed.meta;
    wb.pivots.push(model);
}

/// 按模型重新计算出的报表内容。
fn grid(wb: &Workbook, index: usize) -> Vec<Vec<Value>> {
    let mut model = wb.pivots[index].clone();
    model.ensure_ext_synced();
    let computed = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
    let (mut out, mut styles) = (Sheet::new("out"), wb.styles.clone());
    let rect = write_table_styled(&mut out, &mut styles, (0, 0), &computed, &model);
    (0..=rect.2).map(|r| (0..=rect.3).map(|c| out.value(r, c)).collect()).collect()
}

fn row<'a>(grid: &'a [Vec<Value>], label: &str) -> &'a [Value] {
    grid.iter().find(|r| r[0].display() == label).unwrap_or_else(|| panic!("no row {label}: {grid:?}"))
}

fn save_and_open(wb: &Workbook) -> (Workbook, impl Fn(&str) -> String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.xlsx");
    xlsx::save(&path, wb).unwrap();
    let loaded = xlsx::load(&path).unwrap();
    assert_eq!(loaded.pivots.len(), wb.pivots.len());
    let part = move |name: &str| {
        let _keep = &dir;
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let mut text = String::new();
        zip.by_name(name).unwrap().read_to_string(&mut text).unwrap();
        text
    };
    (loaded, part)
}

fn cache(part: &impl Fn(&str) -> String) -> String {
    part("xl/pivotCache/pivotCacheDefinition1.xml")
}

fn table(part: &impl Fn(&str) -> String) -> String {
    part("xl/pivotTables/pivotTable1.xml")
}

/// 缓存字段的 `<sharedItems …>` 开始标签。
fn shared_items(cache: &str, field: &str) -> String {
    let at = cache.find(&format!("name=\"{field}\"")).unwrap();
    let start = at + cache[at..].find("<sharedItems").unwrap();
    cache[start..start + cache[start..].find('>').unwrap() + 1].to_owned()
}

#[test]
fn blank_numbers_are_not_declared_as_a_purely_numeric_field() {
    for rows in [vec![1], vec![3]] {
        let mut wb = book();
        wb.sheets[0].remove(5, 3);
        put(&mut wb, model(plain(&rows), Vec::new(), 2));
        let (loaded, part) = save_and_open(&wb);
        let tag = shared_items(&cache(&part), "数量");
        assert!(tag.contains("containsBlank=\"1\"") && tag.contains("containsNumber=\"1\""), "{tag}");
        assert!(!tag.contains("containsSemiMixedTypes=\"0\""), "{tag}");
        assert_eq!(grid(&loaded, 0), grid(&wb, 0));
    }
}

#[test]
fn hidden_subtotals_write_no_default_item() {
    let mut wb = book();
    let mut p = model(plain(&[0, 1]), Vec::new(), 3);
    p.options.subtotal_pos = SubtotalPos::Off;
    put(&mut wb, p);
    let (loaded, part) = save_and_open(&wb);
    let xml = table(&part);
    assert!(xml.contains("defaultSubtotal=\"0\""));
    let fields = &xml[xml.find("<pivotFields").unwrap()..xml.find("</pivotFields>").unwrap()];
    assert!(!fields.contains("t=\"default\""), "{fields}");
    assert_eq!(grid(&loaded, 0), grid(&wb, 0));
}

#[test]
fn several_date_levels_point_at_their_parent_field() {
    for levels in [vec![GroupBy::Year, GroupBy::Month], vec![GroupBy::Year, GroupBy::Quarter, GroupBy::Month]] {
        let mut wb = book();
        let rows = levels.iter().map(|group| AxisField { col: 2, group: group.clone() }).collect();
        put(&mut wb, model(rows, Vec::new(), 3));
        let (loaded, part) = save_and_open(&wb);
        let xml = cache(&part);
        assert!(xml.contains("<fieldGroup par=\""), "{xml}");
        assert_eq!(loaded.pivots[0].spec.rows.len(), levels.len());
        assert_eq!(grid(&loaded, 0), grid(&wb, 0));
    }
}

#[test]
fn letter_case_does_not_split_an_item() {
    let mut wb = book();
    set(&mut wb.sheets[0], 5, 1, Value::text("abc"));
    set(&mut wb.sheets[0], 6, 1, Value::text("ABC"));
    let mut p = model(plain(&[1]), Vec::new(), 3);
    p.options.row_ext[0].hidden_items = vec!["ABC".into()];
    put(&mut wb, p.clone());
    let hidden = grid(&wb, 0);
    assert!(!hidden.iter().any(|r| r[0].display().eq_ignore_ascii_case("abc")));
    assert_eq!(hidden.last().unwrap()[1], Value::Number(67.0));
    wb.pivots[0].options.row_ext[0].hidden_items.clear();
    let shown = grid(&wb, 0);
    assert_eq!(row(&shown, "abc")[1], Value::Number(11.0));
    let (loaded, part) = save_and_open(&wb);
    assert_eq!(cache(&part).to_lowercase().matches("v=\"abc\"").count(), 1);
    assert_eq!(grid(&loaded, 0), shown);
    // 源数据本身保持原样。
    assert_eq!(loaded.sheets[0].value(6, 1), Value::text("ABC"));
}

#[test]
fn unusual_items_use_the_types_excel_writes() {
    let long = "长".repeat(300);
    let mut wb = book();
    let sheet = &mut wb.sheets[0];
    set(sheet, 1, 1, Value::Error(ErrKind::Na));
    set(sheet, 2, 1, Value::text(long.as_str()));
    set(sheet, 3, 1, Value::text("a\u{1}b"));
    set(sheet, 4, 1, Value::text("a\nb"));
    set(sheet, 5, 1, Value::text("_x000D_"));
    set(sheet, 6, 3, Value::Number(1e300));
    put(&mut wb, model(plain(&[1]), Vec::new(), 3));
    let (loaded, part) = save_and_open(&wb);
    let xml = cache(&part);
    assert!(xml.contains("<e v=\"#N/A\"") && xml.contains("longText=\"1\""), "{xml}");
    assert!(xml.contains("a_x0001_b"), "{xml}");
    assert!(!xml.contains(&"0".repeat(50)), "large numbers use exponents");
    assert_eq!(grid(&loaded, 0), grid(&wb, 0));
}

#[test]
fn reports_with_different_calculated_fields_keep_their_own() {
    let mut wb = book();
    put(&mut wb, model(plain(&[0]), Vec::new(), 3));
    let mut second = model(plain(&[0]), Vec::new(), 3);
    second.name = "Q".into();
    second.anchor = (4, 8);
    put(&mut wb, second);
    let (mut wb, _) = save_and_open(&wb);
    wb.pivots[0].options.calc_fields.push(("加倍".into(), "数量*2".into()));
    wb.pivots[0].modified = true;
    let (mut wb, _) = save_and_open(&wb);
    assert!(wb.pivots[1].options.calc_fields.is_empty());
    wb.pivots[1].options.calc_fields.push(("三倍".into(), "数量*3".into()));
    wb.pivots[1].modified = true;
    let (wb, _) = save_and_open(&wb);
    let names: Vec<Vec<&str>> = wb.pivots.iter()
        .map(|p| p.options.calc_fields.iter().map(|f| f.0.as_str()).collect()).collect();
    assert_eq!(names, [["加倍"], ["三倍"]]);
    assert_eq!(grid(&wb, 0).last().unwrap()[2], Value::Number(156.0));
    assert_eq!(grid(&wb, 1).last().unwrap()[2], Value::Number(234.0));
}

#[test]
fn fractional_steps_put_edges_in_their_own_bucket() {
    let mut wb = book();
    for i in 1..=12u32 {
        set(&mut wb.sheets[0], i, 3, Value::Number(f64::from(i) / 10.0));
    }
    let mut p = model(vec![AxisField { col: 3, group: GroupBy::Bucket(0.1) }], Vec::new(), 2);
    p.spec.values[0].agg = Agg::Count;
    put(&mut wb, p);
    let shown = grid(&wb, 0);
    assert_eq!(shown.len(), 14, "header, twelve buckets and a total: {shown:?}");
    assert!(shown[1..13].iter().all(|r| r[1] == Value::Number(1.0)), "{shown:?}");
}

#[test]
fn manual_order_keeps_the_base_item_after_reopening() {
    let mut wb = book();
    let mut p = model(plain(&[1]), Vec::new(), 3);
    p.options.row_ext[0].sort = FieldSortMode::Manual;
    p.options.row_ext[0].manual_order = vec!["橙子".into(), "苹果".into(), "梨".into()];
    p.spec.values[0].show_as = ShowAs::DifferencePrev;
    p.spec.values[0].base = Some((1, "苹果".into()));
    put(&mut wb, p);
    let before = grid(&wb, 0);
    assert_eq!(row(&before, "梨")[1], Value::Number(4.0));
    let (loaded, _) = save_and_open(&wb);
    assert_eq!(loaded.pivots[0].spec.values[0].base, Some((1, "苹果".into())));
    assert_eq!(grid(&loaded, 0), before);
}

#[test]
fn percent_of_column_survives_a_round_trip() {
    let mut wb = book();
    let mut p = model(plain(&[1]), plain(&[0]), 3);
    p.spec.values[0].show_as = ShowAs::PercentOfColumn;
    put(&mut wb, p);
    let (loaded, part) = save_and_open(&wb);
    assert!(table(&part).contains("showDataAs=\"percentOfCol\""));
    assert_eq!(loaded.pivots[0].spec.values[0].show_as, ShowAs::PercentOfColumn);
    assert_eq!(grid(&loaded, 0), grid(&wb, 0));
}

#[test]
fn calculated_items_are_native_and_count_in_totals() {
    let mut wb = book();
    let mut p = model(plain(&[1]), Vec::new(), 3);
    p.options.calc_items.push(("两样".into(), "苹果+梨*2".into()));
    put(&mut wb, p);
    let shown = grid(&wb, 0);
    // 苹果 22、梨 26、橙子 30
    assert_eq!(row(&shown, "两样")[1], Value::Number(74.0));
    assert_eq!(shown.last().unwrap()[1], Value::Number(152.0));
    let (mut loaded, part) = save_and_open(&wb);
    let xml = cache(&part);
    assert!(xml.contains("<calculatedItem ") && xml.contains("f=\"1\""), "{xml}");
    assert_eq!(grid(&loaded, 0), shown);
    // 源数据增加后，计算项随之更新。
    set(&mut loaded.sheets[0], 1, 3, Value::Number(101.0));
    assert_eq!(row(&grid(&loaded, 0), "两样")[1], Value::Number(174.0));
}

#[test]
fn date_limits_group_outside_dates_apart() {
    let mut wb = book();
    let bounds = GroupBy::DateBounds { part: Box::new(GroupBy::Month), start: Some(46023.0), end: Some(46204.0) };
    put(&mut wb, model(vec![AxisField { col: 2, group: bounds.clone() }], Vec::new(), 3));
    let before = grid(&wb, 0);
    assert!(matches!(&before[1][0], Value::Text(t) if t.starts_with('<')), "{before:?}");
    assert_eq!(before.last().unwrap()[1], Value::Number(78.0));
    let (loaded, part) = save_and_open(&wb);
    assert!(cache(&part).contains("autoStart=\"0\""));
    assert_eq!(loaded.pivots[0].spec.rows[0].group, bounds);
    assert_eq!(grid(&loaded, 0), before);
}

#[test]
fn timeline_and_automatic_ranges_follow_new_records() {
    let mut wb = book();
    let mut p = model(plain(&[0]), Vec::new(), 3);
    p.spec.source.2 = 13;
    let key = |day: f64| typed_member_key(&Value::Number(day), &GroupBy::None, true);
    p.options.slicers.push(PivotSlicerSpec {
        id: 1, col: 2, title: "日期".into(), timeline: true,
        timeline_range: Some(("2026-01-01".into(), "2026-03-31".into())), ..Default::default()
    });
    p.options.slicer_filters.insert(2, vec![key(46061.0), key(46101.0)]);
    let style = wb.sheets[0].style_of(1, 2);
    put(&mut wb, p);
    assert_eq!(grid(&wb, 0).last().unwrap()[1], Value::Number(7.0));
    for (c, v) in [Value::text("华东"), Value::text("梨"), Value::Number(46070.0), Value::Number(1000.0)].into_iter().enumerate() {
        set(&mut wb.sheets[0], 13, c as u32, v);
    }
    wb.sheets[0].set_style(13, 2, style);
    let after = grid(&wb, 0);
    assert_eq!(after.last().unwrap()[1], Value::Number(1007.0));
    let (loaded, part) = save_and_open(&wb);
    assert_eq!(grid(&loaded, 0), after);
    // Excel takes the range from a filter in the report when it refreshes.
    assert!(table(&part).contains(r#"fld="2" id="1" type="dateBetween""#), "{}", table(&part));
}

#[test]
fn timeline_on_a_row_field_is_not_imported_as_a_second_filter() {
    let mut wb = book();
    let mut p = model(plain(&[2]), Vec::new(), 3);
    let key = |day: f64| typed_member_key(&Value::Number(day), &GroupBy::None, true);
    p.options.slicers.push(PivotSlicerSpec {
        id: 1, col: 2, title: "日期".into(), timeline: true,
        timeline_range: Some(("2026-01-01".into(), "2026-03-31".into())), ..Default::default()
    });
    p.options.slicer_filters.insert(2, vec![key(46061.0), key(46101.0)]);
    put(&mut wb, p);
    let (loaded, _) = save_and_open(&wb);
    assert_eq!(loaded.pivots[0].options.row_ext[0].date_filter, None);
    assert_eq!(grid(&loaded, 0), grid(&wb, 0));
}

#[test]
fn slicers_work_with_blank_repeated_and_multi_line_headers() {
    for header in [Value::Empty, Value::text("产\n品"), Value::text("地区")] {
        let mut wb = book();
        set(&mut wb.sheets[0], 0, 1, header.clone());
        let mut p = model(plain(&[0]), Vec::new(), 3);
        p.options.slicers.push(PivotSlicerSpec { id: 1, col: 1, title: "切".into(), ..Default::default() });
        p.options.slicer_filters.insert(1, vec!["梨".into()]);
        put(&mut wb, p);
        let (loaded, _) = save_and_open(&wb);
        assert_eq!(loaded.pivots[0].options.slicers[0].col, 1, "{header:?}");
        assert_eq!(grid(&loaded, 0), grid(&wb, 0), "{header:?}");
    }
}

#[test]
fn month_groups_stay_in_calendar_order() {
    for group in [GroupBy::MonthOfYear, GroupBy::Month] {
        let mut wb = book();
        put(&mut wb, model(vec![AxisField { col: 2, group: group.clone() }], Vec::new(), 3));
        let shown = grid(&wb, 0);
        let first = shown[1][0].display();
        assert!(first == "02月" || first == "2025-11", "{group:?}: {shown:?}");
        // Excel sorts the captions as text when the field asks for ascending order.
        let (loaded, part) = save_and_open(&wb);
        assert!(!part("xl/pivotTables/pivotTable1.xml").contains("sortType=\"ascending\""), "{group:?}");
        assert_eq!(grid(&loaded, 0), shown, "{group:?}");
    }
}
