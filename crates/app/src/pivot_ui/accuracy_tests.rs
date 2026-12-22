//! 透视表数字准确性回归：筛选、撤销和源数据变化之后，报表必须与当前设置一致。
use super::refresh_tests::{number, report_app, text};
use super::*;
use crate::test_env::TestEnv;

/// Region / Item / Sales / Qty / Date，共 `n` 行，报表放在第二张表。
fn app_with_data(n: u32) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let sheet = &mut app.wb.sheets[0];
    sheet.name = "Data".into();
    for (c, h) in ["Region", "Item", "Sales", "Qty", "Date"].iter().enumerate() {
        sheet.set(0, c as u32, text(h));
    }
    for r in 1..=n {
        sheet.set(r, 0, text(["East", "West", "North"][(r % 3) as usize]));
        sheet.set(r, 1, text(["Pen", "Book"][(r % 2) as usize]));
        sheet.set(r, 2, number(f64::from(r)));
        sheet.set(r, 3, number(100.0 - f64::from(r)));
        sheet.set(r, 4, number(45992.0 + f64::from(r)));
    }
    app.wb.sheets.push(Sheet::new("Report"));
    app.sheet_idx = 1;
    app
}

fn add_report(app: &mut SheetApp, n: u32, rows: &[u32], values: &[u32]) -> u64 {
    let source_id = app.wb.sheet(0).identity;
    let spec = PivotSpec2 {
        source: (0, 0, n, 4),
        rows: rows.iter().map(|&c| AxisField::plain(c)).collect(),
        cols: Vec::new(),
        values: values.iter().map(|&col| ValueField { col, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }).collect(),
        filters: Vec::new(),
        layout: Default::default(),
    };
    let mut model = PivotTableModel::new("P".into(), "Data".into(), Some(source_id), 1, (0, 0), spec);
    model.options.report_layout = ReportLayout::Tabular;
    model.ensure_ext_synced();
    let id = model.id;
    app.wb.pivots.push(model);
    app.recompute_pivot_by_id(id, "init", false);
    app.finish_pivot_refreshes_before_park();
    id
}

fn edit(app: &mut SheetApp, label: &str, change: impl FnOnce(&mut PivotTableModel)) {
    let mut model = app.wb.pivots[0].clone();
    change(&mut model);
    app.apply_pivot_field_layout(0, model, label, false);
}

/// 点一次切片器：与界面走同一入口。
fn click_slicer(app: &mut SheetApp, col: u32, keep: &[&str]) {
    let id = app.wb.pivots[0].id;
    app.capture_pivot_undo_before();
    slicer_ui::set_slicer_keep_non_intrusive(&mut app.wb.pivots[0], col, keep.iter().map(|k| (*k).to_owned()).collect());
    app.recompute_pivot_by_id(id, "切片器筛选透视表", true);
}

fn slicer(col: u32) -> PivotSlicerSpec {
    PivotSlicerSpec { id: next_pivot_id(), col, title: "S".into(), ..Default::default() }
}

/// 报表所在表上全部非空内容，按行拼接；残留的旧行也会出现在这里。
fn lines(app: &SheetApp) -> Vec<String> {
    let sheet = app.wb.sheet(1);
    let Some((_, _, r2, c2)) = sheet.used_bounds() else { return Vec::new() };
    (0..=r2)
        .map(|r| (0..=c2).map(|c| sheet.value(r, c).display()).collect::<Vec<_>>().join("|"))
        .filter(|line| line.chars().any(|c| c != '|'))
        .collect()
}

fn total(app: &SheetApp) -> f64 {
    let rect = app.wb.pivots[0].rect;
    match app.wb.sheet(1).value(rect.2, rect.3) {
        Value::Number(n) => n,
        other => panic!("total is {other:?}\n{:#?}", lines(app)),
    }
}

/// 重新完整计算一次，确认屏幕上的单元格与模型一致。
fn assert_matches_model(app: &SheetApp) {
    let model = &app.wb.pivots[0];
    let computed = sheetcore::formula::with_date_system(app.wb.date_system, || {
        compute_table_with_styles(app.wb.sheet(0), &app.wb.styles, model)
    });
    let (mut sheet, mut styles) = (Sheet::new("expected"), app.wb.styles.clone());
    let rect = SheetApp::write_pivot_report(&mut sheet, &mut styles, model, &computed);
    assert_eq!(rect, model.rect);
    let bounds = app.wb.sheet(1).used_bounds().unwrap();
    for r in 0..=bounds.2.max(rect.2) {
        for c in 0..=bounds.3.max(rect.3) {
            assert_eq!(app.wb.sheet(1).value(r, c), sheet.value(r, c), "R{}C{}\n{:#?}", r + 1, c + 1, lines(app));
        }
    }
}

#[test]
fn undo_during_background_refresh_takes_back_the_pending_edit() {
    let _env = TestEnv::new("pivot-undo-bg");
    let mut app = app_with_data(9000);
    add_report(&mut app, 9000, &[0], &[2]);
    edit(&mut app, "排序", |m| m.options.row_ext[0].sort = FieldSortMode::ValueDesc(0));
    app.finish_pivot_refreshes_before_park();
    let sorted = lines(&app);
    edit(&mut app, "加字段", |m| {
        m.spec.rows.push(AxisField::plain(1));
        m.ensure_ext_synced();
    });
    assert!(app.pivot_ui.bg_rx.is_some(), "the refresh must still be running");
    app.do_undo(false);
    app.finish_pivot_refreshes_before_park();
    assert_eq!(app.wb.pivots[0].spec.rows.len(), 1);
    assert_eq!(app.wb.pivots[0].options.row_ext[0].sort, FieldSortMode::ValueDesc(0));
    assert_eq!(lines(&app), sorted);
    assert_matches_model(&app);
    app.do_undo(true);
    app.finish_pivot_refreshes_before_park();
    assert_eq!(app.wb.pivots[0].spec.rows.len(), 2);
    assert_matches_model(&app);
}

#[test]
fn undo_after_the_report_grew_by_itself_leaves_no_stale_rows() {
    let _env = TestEnv::new("pivot-undo-growth");
    let mut app = report_app(true);
    edit(&mut app, "倒序", |m| m.options.row_ext[0].sort = FieldSortMode::PinyinDesc);
    app.sheet_idx = 0;
    for (c, value) in [(0u32, "South"), (1, "7")] {
        app.sel = (2, c);
        app.sel_end = app.sel;
        app.begin_edit(Some(value.to_owned()));
        assert!(app.commit_edit(None));
    }
    let id = app.wb.pivots[0].id;
    app.recompute_pivot_by_id(id, "源数据变动自动刷新透视表", false);
    let grown = app.wb.pivots[0].rect;
    let steps = app.undo.depth().0;
    assert!(steps >= 3);
    app.apply_undo_steps(false, steps);
    let rect = app.wb.pivots[0].rect;
    assert!(rect.2 < grown.2, "the original report is smaller");
    assert_eq!(app.wb.sheet(1).used_bounds().unwrap().2, rect.2, "{:#?}", lines(&app));
    app.recompute_pivot_by_id(id, "源数据变动自动刷新透视表", false);
    assert_matches_model(&app);
}

#[test]
fn undo_keeps_other_reports_as_they_were_last_refreshed() {
    let _env = TestEnv::new("pivot-undo-others");
    let mut app = app_with_data(12);
    add_report(&mut app, 12, &[0], &[2]);
    let mut other = app.wb.pivots[0].clone();
    other.id = next_pivot_id();
    other.name = "Q".into();
    other.anchor = (0, 8);
    other.rect = (0, 8, 0, 8);
    let other_id = other.id;
    app.wb.pivots.push(other);
    app.recompute_pivot_by_id(other_id, "init", false);
    edit(&mut app, "倒序", |m| m.options.row_ext[0].sort = FieldSortMode::PinyinDesc);
    app.wb.sheets[0].set(3, 0, text("South"));
    app.recompute_pivot_by_id(other_id, "源数据变动自动刷新透视表", false);
    let rect = app.wb.pivots[1].rect;
    app.do_undo(false);
    assert_eq!(app.wb.pivots[1].rect, rect);
    assert_eq!(app.wb.sheet(1).value(rect.2, rect.3), Value::Number(78.0));
}

#[test]
fn changing_the_source_moves_slicers_with_their_field() {
    let _env = TestEnv::new("pivot-source-slicer");
    let mut app = app_with_data(12);
    let id = add_report(&mut app, 12, &[1], &[2]);
    app.wb.pivots[0].options.slicers.push(slicer(0));
    click_slicer(&mut app, 0, &["East"]);
    assert_eq!(total(&app), 30.0);
    let mut moved = Sheet::new("Data2");
    for r in 0..=12 {
        for c in 0..5 {
            if let Some(cell) = app.wb.sheet(0).get(r, c).map(|x| x.into_owned()) {
                moved.set(r, c + 2, cell);
            }
        }
    }
    app.wb.sheets.push(moved);
    app.apply_pivot_source_change(id, 0, "Data2!C1:G13", false).unwrap();
    let options = &app.wb.pivots[0].options;
    assert_eq!(options.slicers[0].col, 2);
    assert_eq!(options.slicer_filters.get(&2), Some(&vec!["East".to_owned()]));
    assert!(!options.slicer_filters.contains_key(&0));
    assert_eq!(total(&app), 30.0);
}

#[test]
fn a_sliced_field_keeps_its_selection_in_the_filter_area() {
    let _env = TestEnv::new("pivot-slicer-to-filter");
    let mut app = app_with_data(12);
    add_report(&mut app, 12, &[1], &[2]);
    app.wb.pivots[0].options.slicers.push(slicer(0));
    click_slicer(&mut app, 0, &["East"]);
    let mut model = app.wb.pivots[0].clone();
    let payload = PivotDragPayload { col: 0, source: PivotDragSource::FieldList(0), label: "Region".into() };
    assert!(fields::apply_field_drop(&mut model, &payload, PivotZone::Filter, None, app.wb.sheet(0), &app.wb.styles));
    app.apply_pivot_field_layout(0, model, "拖入筛选", false);
    assert_eq!(app.wb.pivots[0].spec.filters[0].keep, ["East"]);
    assert_eq!(slicer_ui::slicer_active_keep(&app.wb.pivots[0], 0), ["East"]);
    assert_eq!(total(&app), 30.0);
    // 之后在筛选区选“全部”必须真的恢复全部，不能被旧的切片器选择挡住。
    edit(&mut app, "全部", |m| m.spec.filters[0].keep.clear());
    assert_eq!(total(&app), 78.0);
    let id = app.wb.pivots[0].id;
    app.recompute_pivot_by_id(id, "刷新", true);
    assert_eq!(total(&app), 78.0);
}

#[test]
fn slicer_and_item_list_of_one_field_share_a_selection() {
    let _env = TestEnv::new("pivot-slicer-shared");
    let mut app = app_with_data(12);
    add_report(&mut app, 12, &[0], &[2]);
    app.wb.pivots[0].options.slicers.push(slicer(0));
    edit(&mut app, "下拉筛选", |m| m.options.row_ext[0].hidden_items = vec!["West".into(), "North".into()]);
    assert_eq!(total(&app), 30.0);
    assert_eq!(slicer_ui::slicer_active_keep(&app.wb.pivots[0], 0), ["East"]);
    click_slicer(&mut app, 0, &["West"]);
    assert_eq!(total(&app), 22.0);
    let mut hidden = app.wb.pivots[0].options.row_ext[0].hidden_items.clone();
    hidden.sort();
    assert_eq!(hidden, ["East", "North"]);
    edit(&mut app, "清除", |m| m.options.row_ext[0].hidden_items.clear());
    assert!(app.wb.pivots[0].options.slicer_filters.is_empty());
    assert_eq!(total(&app), 78.0);
    app.do_undo(false);
    assert_eq!(total(&app), 22.0);
    assert_eq!(slicer_ui::slicer_active_keep(&app.wb.pivots[0], 0), ["West"]);
}

#[test]
fn timeline_picks_up_new_dates_until_its_selection_is_replaced() {
    let _env = TestEnv::new("pivot-timeline-new-rows");
    let mut app = app_with_data(12);
    let format = app.wb.styles.intern(sheetcore::style::CellStyle { format: "yyyy-mm-dd".into(), ..Default::default() });
    app.wb.sheets[0].set_style_rect(1, 4, 13, 4, format);
    let id = add_report(&mut app, 13, &[0], &[2]);
    let key = |day: f64| sheetcore::pivot::typed_member_key(&Value::Number(day), &GroupBy::None, true);
    let mut timeline = slicer(4);
    timeline.timeline = true;
    app.wb.pivots[0].options.slicers.push(timeline);
    // 2025-12-02 至 2025-12-04
    app.capture_pivot_undo_before();
    let model = &mut app.wb.pivots[0];
    slicer_ui::set_slicer_keep_non_intrusive(model, 4, vec![key(45993.0), key(45994.0), key(45995.0)]);
    model.options.slicers[0].timeline_range = Some(("2025-12-02".into(), "2025-12-04".into()));
    app.recompute_pivot_by_id(id, "日程表", true);
    assert_eq!(total(&app), 6.0);
    app.wb.sheets[0].set(13, 0, text("East"));
    app.wb.sheets[0].set(13, 2, number(1000.0));
    app.wb.sheets[0].set(13, 4, number(45994.5));
    app.recompute_pivot_by_id(id, "刷新", true);
    assert_eq!(total(&app), 1006.0);
    // 在字段列表里改选某一天之后，日程表的范围不再适用。
    edit(&mut app, "加入筛选", |m| {
        m.options.slicer_filters.clear();
        m.spec.filters.push(FilterField { col: 4, keep: vec![key(45993.0)] });
    });
    assert_eq!(app.wb.pivots[0].options.slicers[0].timeline_range, None);
    app.recompute_pivot_by_id(id, "刷新", true);
    assert_eq!(total(&app), 1.0);
}

#[test]
fn deleting_a_source_column_drops_rankings_that_used_it() {
    let _env = TestEnv::new("pivot-delete-ranked-column");
    let mut app = app_with_data(12);
    let id = add_report(&mut app, 12, &[0], &[2, 3, 4]);
    edit(&mut app, "前 1 项", |m| m.options.row_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 1, 1)));
    let shown = lines(&app)[1].split('|').next().unwrap().to_owned();
    app.sheet_idx = 0;
    app.sel = (0, 2);
    app.sel_end = app.sel;
    app.structural(sheetcore::structural::Structural::DeleteCols { at: 2, n: 1 });
    app.recompute_pivot_by_id(id, "刷新", false);
    let model = &app.wb.pivots[0];
    assert_eq!(model.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(), [2, 3]);
    assert_eq!(model.options.row_ext[0].top_n.unwrap().value_idx, 0, "still ranked by Qty");
    assert_eq!(lines(&app)[1].split('|').next().unwrap(), shown);
    app.structural(sheetcore::structural::Structural::DeleteCols { at: 2, n: 1 });
    app.recompute_pivot_by_id(id, "刷新", false);
    assert_eq!(app.wb.pivots[0].options.row_ext[0].top_n, None, "its value field is gone");
}

#[test]
fn removing_a_calculated_field_does_not_move_rankings_to_its_neighbour() {
    let _env = TestEnv::new("pivot-delete-calc-rank");
    let mut app = app_with_data(12);
    add_report(&mut app, 12, &[0], &[2]);
    let options = &mut app.wb.pivots[0].options;
    options.calc_fields = vec![("a".into(), "Sales*2".into()), ("b".into(), "Qty*2".into())];
    options.row_ext[0].sort = FieldSortMode::ValueDesc(2);
    options.row_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 1, 1));
    options.remove_calc_field(0, 1);
    assert_eq!(options.row_ext[0].sort, FieldSortMode::ValueDesc(1));
    assert_eq!(options.row_ext[0].top_n, None);
}

#[test]
fn reordered_source_columns_are_followed_by_header() {
    let _env = TestEnv::new("pivot-reordered-columns");
    let mut app = app_with_data(12);
    let id = add_report(&mut app, 12, &[0], &[2]);
    let before = lines(&app);
    for r in 0..=12 {
        for (a, b) in [(0, 1), (2, 3)] {
            let x = app.wb.sheet(0).get(r, a).unwrap().into_owned();
            let y = app.wb.sheet(0).get(r, b).unwrap().into_owned();
            app.wb.sheets[0].set(r, a, y);
            app.wb.sheets[0].set(r, b, x);
        }
    }
    app.recompute_pivot_by_id(id, "刷新", false);
    assert_eq!(lines(&app), before);
    let spec = &app.wb.pivots[0].spec;
    assert_eq!((spec.rows[0].col, spec.values[0].col), (1, 3));
    // 只是改名的列仍留在原处。
    app.wb.sheets[0].set(0, 3, text("Revenue"));
    app.recompute_pivot_by_id(id, "刷新", false);
    assert_eq!(app.wb.pivots[0].spec.values[0].col, 3);
    assert_eq!(total(&app), 78.0);
}
