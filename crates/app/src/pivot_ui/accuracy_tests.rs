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
fn calculation_dialogs_fit_lists_and_actions_on_wide_and_narrow_screens() {
    use crate::i18n::pick;
    let _env = TestEnv::new("pivot-calc-dialog-layout");
    let mut app = app_with_data(12);
    let pid = add_report(&mut app, 12, &[0, 1], &[2]);
    let options = &mut app.wb.pivots[0].options;
    options.calc_fields.push(("Margin".into(), "Sales-Qty".into()));
    options.calc_items = vec![
        ("South".into(), "East+West".into()),
        ("All".into(), "North+".repeat(40) + "South"),
    ];
    let before = (app.undo.depth(), app.wb.dirty);
    for mode in 0..3 {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let draw: fn(&mut SheetApp, &egui::Context) = match mode {
            0 => {
                app.open_pivot_calc_field_dialog(pid);
                app.pivot_ui.calc_field_dialog.as_mut().unwrap().selected_field_idx = 2;
                SheetApp::draw_pivot_calc_field_dialog
            }
            1 => {
                app.open_pivot_calc_item_dialog(pid);
                SheetApp::draw_pivot_calc_item_dialog
            }
            _ => {
                app.open_pivot_solve_order_dialog(pid);
                SheetApp::draw_pivot_solve_order_dialog
            }
        };
        for (w, h) in [(1366.0, 768.0), (400.0, 720.0), (320.0, 850.0)] {
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
            let frame = |app: &mut SheetApp, events| {
                ctx.run(egui::RawInput {
                    screen_rect: Some(screen), events, ..Default::default()
                }, |ctx| draw(app, ctx))
            };
            for _ in 0..3 { frame(&mut app, vec![]); }
            let out = frame(&mut app, vec![]);
            let visible = |label: &str| {
                let (r, clip) = out.shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == label =>
                        Some((Rect::from_min_size(t.pos, t.galley.size()), s.clip_rect)),
                    _ => None,
                }).unwrap_or_else(|| panic!("{w}x{h} missing {label}"));
                assert!(screen.contains_rect(r) && clip.expand(1.0).contains_rect(r),
                    "{w}x{h} {label} {r:?} outside {clip:?}");
                r
            };
            visible(pick("关闭", "Close"));
            visible(pick("删除(L)", "Delete"));
            if mode == 2 {
                visible(pick("上移(U)", "Move Up"));
                visible(pick("下移(D)", "Move Down"));
                continue;
            }
            visible(pick("添加(A)", "Add"));
            let fields = visible("Region");
            let insert = if mode == 0 {
                visible(pick("已有字段", "Existing"));
                visible(pick("插入字段(I)", "Insert Field"))
            } else {
                visible(pick("已有项", "Existing"));
                let items = visible("East");
                assert!(fields.right() < items.left() || fields.bottom() < items.top());
                visible(pick("插入项(I)", "Insert Item"))
            };
            assert!(fields.right() < insert.left() || fields.bottom() < insert.top());
            if w == 320.0 {
                let pos = insert.center();
                frame(&mut app, vec![egui::Event::PointerMoved(pos)]);
                for pressed in [true, false] {
                    frame(&mut app, vec![egui::Event::PointerButton {
                        pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
                    }]);
                }
                if mode == 0 {
                    assert!(app.pivot_ui.calc_field_dialog.as_ref().unwrap().formula.contains("Sales"));
                } else {
                    assert_ne!(app.pivot_ui.calc_item_dialog.as_ref().unwrap().formula, "= 0");
                }
            }
        }
    }
    assert_eq!((app.undo.depth(), app.wb.dirty), before);
}

#[test]
fn calculated_field_add_then_ok_does_not_insert_the_zero_template() {
    let _env = TestEnv::new("pivot-calculated-field-ok");
    let mut app = app_with_data(12);
    let pid = add_report(&mut app, 12, &[0], &[2]);
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    app.open_pivot_calc_field_dialog(pid);
    let dialog = app.pivot_ui.calc_field_dialog.as_mut().unwrap();
    dialog.name = "Margin".into();
    dialog.formula = "=Sales-Qty".into();
    let frame = |app: &mut SheetApp, events| {
        ctx.run(egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 850.0))),
            events,
            ..Default::default()
        }, |ctx| app.draw_pivot_calc_field_dialog(ctx))
    };
    let click = |app: &mut SheetApp, caption: &str| {
        for _ in 0..3 { frame(app, vec![]); }
        let out = frame(app, vec![]);
        let pos = out.shapes.iter().find_map(|shape| {
            if let egui::Shape::Text(t) = &shape.shape && t.galley.text() == caption {
                return Some(t.pos + t.galley.size() * 0.5);
            }
            None
        }).unwrap_or_else(|| panic!("missing {caption}"));
        frame(app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(app, vec![egui::Event::PointerButton {
                pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
            }]);
        }
    };
    click(&mut app, crate::i18n::pick("添加(A)", "Add"));
    let expected = vec![("Margin".to_owned(), "Sales-Qty".to_owned())];
    assert_eq!(app.wb.pivots[0].options.calc_fields, expected);
    let history = app.undo.depth();
    assert!(app.pivot_ui.calc_field_dialog.is_some());
    click(&mut app, crate::i18n::pick("确定", "OK"));
    assert!(app.pivot_ui.calc_field_dialog.is_none());
    assert_eq!(app.wb.pivots[0].options.calc_fields, expected);
    assert_eq!(app.undo.depth(), history);
    app.do_undo(false);
    assert!(app.wb.pivots[0].options.calc_fields.is_empty());

    // OK still creates a field when the user actually edits the next formula.
    app.open_pivot_calc_field_dialog(pid);
    app.pivot_ui.calc_field_dialog.as_mut().unwrap().selected_field_idx = 2;
    click(&mut app, crate::i18n::pick("插入字段(I)", "Insert Field"));
    click(&mut app, crate::i18n::pick("确定", "OK"));
    assert_eq!(app.wb.pivots[0].options.calc_fields.len(), 1);
    assert_eq!(app.wb.pivots[0].options.calc_fields[0].1, "Sales");
}

#[test]
fn deferred_fields_keep_current_slicer_geometry_but_reject_conflicting_filters() {
    let _env = TestEnv::new("pivot-defer-slicer");
    let mut app = app_with_data(12);
    let pid = add_report(&mut app, 12, &[0], &[2]);
    app.wb.pivots[0].options.defer_layout_update = true;
    app.wb.pivots[0].options.slicers.push(slicer(0));
    let before = app.undo.depth();
    edit(&mut app, "加字段", |m| m.spec.rows.push(AxisField::plain(1)));
    let pending = app.pivot_field_layout(0);
    let control = &mut app.wb.pivots[0].options.slicers[0];
    control.pos = [102.0, 48.0];
    control.width = 240.0;
    control.height = 172.0;
    control.multi_select = true;
    let expected = control.clone();
    assert!(!app.discard_stale_field_layout(0));
    assert_eq!(app.pivot_field_layout(0).options.slicers[0], expected);
    assert_eq!(app.pivot_field_layout(0).spec.rows.len(), 2);
    assert_eq!(app.wb.pivots[0].spec.rows.len(), 1);
    assert_eq!(app.undo.depth(), before);
    app.apply_pivot_field_layout(0, pending, "更新", true);
    assert_eq!(app.wb.pivots[0].spec.rows.len(), 2);
    assert_eq!(app.wb.pivots[0].options.slicers[0], expected);
    assert_matches_model(&app);
    app.do_undo(false);
    assert_eq!(app.wb.pivots[0].spec.rows.len(), 1);
    assert_eq!(app.wb.pivots[0].options.slicers[0], expected);

    edit(&mut app, "加字段", |m| m.spec.rows.push(AxisField::plain(1)));
    assert!(app.pivot_ui.deferred_field_layouts.contains_key(&pid));
    app.wb.pivots[0].options.slicer_filters.insert(0, vec!["East".into()]);
    assert!(app.discard_stale_field_layout(0));
    assert!(!app.pivot_ui.deferred_field_layouts.contains_key(&pid));
    assert_eq!(app.wb.pivots[0].spec.rows.len(), 1);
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

fn select_row(app: &mut SheetApp, label: &str, col: u32) {
    let row = (0..200).find(|&r| (0..col).any(|c| app.wb.sheet(1).value(r, c).display() == label)).unwrap();
    app.sel = (row, col);
    app.sel_end = app.sel;
}

#[test]
fn sorting_a_value_orders_the_level_of_the_clicked_row() {
    let _env = TestEnv::new("pivot-sort-level");
    let mut app = app_with_data(12);
    add_report(&mut app, 12, &[0, 1], &[2]);
    let sorts = |app: &SheetApp| app.wb.pivots[0].options.row_ext.iter().map(|e| e.sort).collect::<Vec<_>>();
    let start = sorts(&app);
    select_row(&mut app, "Pen", 2);
    app.pivot_quick_sort(FieldSortMode::ValueDesc(0));
    assert_eq!(sorts(&app), [start[0], FieldSortMode::ValueDesc(0)]);
    assert_matches_model(&app);
    select_row(&mut app, "East 汇总", 2);
    app.pivot_quick_sort(FieldSortMode::ValueAsc(0));
    assert_eq!(sorts(&app), [FieldSortMode::ValueAsc(0), FieldSortMode::ValueDesc(0)]);
    assert_matches_model(&app);
}

#[test]
fn duplicating_a_sheet_copies_its_report_and_can_be_undone() {
    let _env = TestEnv::new("pivot-duplicate-sheet");
    let mut app = app_with_data(12);
    add_report(&mut app, 12, &[0], &[2]);
    let shown = lines(&app);
    app.duplicate_sheet(1);
    assert_eq!(app.wb.pivots.iter().map(|p| p.target_sheet).collect::<Vec<_>>(), [1, 2]);
    let copy = app.wb.pivots[1].id;
    app.wb.sheets[0].set(1, 2, number(1001.0));
    app.recompute_pivot_by_id(copy, "刷新", false);
    let rect = app.wb.pivots[1].rect;
    assert_eq!(app.wb.sheet(2).value(rect.2, rect.3), Value::Number(1078.0), "the copy refreshes by itself");
    assert_eq!(lines(&app), shown, "the original stays as it was");
    app.wb.sheets[0].set(1, 2, number(1.0));
    app.recompute_pivot_by_id(copy, "刷新", false);
    app.do_undo(false);
    assert_eq!((app.wb.sheets.len(), app.wb.pivots.len()), (2, 1));
    app.do_undo(true);
    assert_eq!((app.wb.sheets.len(), app.wb.pivots.len()), (3, 2));
    assert_eq!((app.wb.pivots[1].id, app.wb.pivots[1].target_sheet), (copy, 2));
    app.recompute_pivot_by_id(copy, "刷新", false);
    assert_eq!(app.wb.sheet(2).value(rect.2, rect.3), Value::Number(78.0));
}

/// 两张报表共用一个“地区”切片器，第二张放在第 10 列。
fn connected_reports() -> Box<SheetApp> {
    let mut app = app_with_data(12);
    add_report(&mut app, 12, &[1], &[2]);
    add_report(&mut app, 12, &[3], &[2]);
    app.wb.sheets.push(Sheet::new("Report2"));
    let mut second = app.wb.pivots.pop().unwrap();
    second.name = "P2".into();
    second.target_sheet = 2;
    let id = second.id;
    app.wb.pivots.push(second);
    for model in &mut app.wb.pivots {
        model.options.slicers.push(PivotSlicerSpec { cache_name: "Slicer_Region".into(), ..slicer(0) });
    }
    app.recompute_pivot_by_id(id, "init", false);
    let first = app.wb.pivots[0].id;
    app.recompute_pivot_by_id(first, "init", false);
    app
}

fn total_of(app: &SheetApp, index: usize) -> Value {
    let model = &app.wb.pivots[index];
    app.wb.sheet(model.target_sheet).value(model.rect.2, model.rect.3)
}

#[test]
fn reports_sharing_a_slicer_are_filtered_and_cleared_together() {
    let _env = TestEnv::new("pivot-connected-slicer");
    let mut app = connected_reports();
    assert_eq!((total_of(&app, 0), total_of(&app, 1)), (Value::Number(78.0), Value::Number(78.0)));
    click_slicer(&mut app, 0, &["East"]);
    assert_eq!((total_of(&app, 0), total_of(&app, 1)), (Value::Number(30.0), Value::Number(30.0)));
    app.clear_pivot_items(0, false);
    assert!(app.wb.pivots.iter().all(|p| p.options.slicer_filters.is_empty()));
    assert_eq!((total_of(&app, 0), total_of(&app, 1)), (Value::Number(78.0), Value::Number(78.0)));
}

#[test]
fn choosing_the_active_option_adds_no_undo_step() {
    let _env = TestEnv::new("pivot-empty-undo");
    let mut app = app_with_data(12);
    add_report(&mut app, 12, &[0, 1], &[2]);
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.wb.pivots[0].modified = false;
    let top = app.undo.top_undo_id();
    for action in ["PivotLayoutTabular", "PivotSubtotalsBottom", "PivotGrandBoth"] {
        app.run_pivot_command(action);
        assert_eq!(app.undo.top_undo_id(), top, "{action}");
    }
    app.clear_pivot_items(0, false);
    assert_eq!(app.undo.top_undo_id(), top, "there was no filter to clear");
    assert!(!app.wb.pivots[0].modified);
    app.run_pivot_command("PivotLayoutOutline");
    assert_ne!(app.undo.top_undo_id(), top);
    app.do_undo(false);
    assert_eq!(app.wb.pivots[0].options.report_layout, ReportLayout::Tabular);
    assert_matches_model(&app);
}

#[test]
fn a_whole_column_source_follows_new_rows() {
    let _env = TestEnv::new("pivot-whole-columns");
    let mut app = app_with_data(12);
    assert!(is_whole_column_text("Data!A:E") && is_whole_column_text("$A:$E") && !is_whole_column_text("Data!A1:E13"));
    let id = add_report(&mut app, 12, &[0], &[2]);
    app.wb.pivots[0].options.source_whole_columns = true;
    assert_eq!(pivot_model_source_text(&app.wb.pivots[0]), "A:E");
    app.wb.sheets[0].set(20, 0, text("South"));
    app.wb.sheets[0].set(20, 2, number(100.0));
    app.recompute_pivot_by_id(id, "刷新", false);
    assert_eq!(app.wb.pivots[0].spec.source.2, 20);
    assert_eq!(total(&app), 178.0);
}
