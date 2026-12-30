#![cfg(test)]

use super::*;

#[test]
fn hidden_member_survives_case_change_and_reopened_refresh() {
    let env = TestEnv::new("m417-case");
    for (first, last) in [("East", "East"), ("East", "east"), ("east", "East"), ("east", "east")] {
        let mut a = report_app(false);
        let sh = a.wb.sheet_mut(0);
        for (r, key, amount) in [(1, "East", 10.), (2, "West", 20.), (3, "East", 5.)] {
            sh.set(r, 0, text(key));
            sh.set(r, 1, number(amount));
        }
        let p = &mut a.wb.pivots[0];
        p.spec.source.2 = 3;
        p.options.auto_expand_source = false;
        p.ensure_ext_synced();
        p.options.row_ext[0].hidden_items = vec!["East".into()];
        let id = p.id;
        assert!(a.recompute_pivot_by_id_checked(id, "hide East", false));
        assert_eq!(total(&a), Value::Number(20.));
        assert!(a.switch_sheet_view(0));
        type_at(&mut a, (1, 0), first);
        type_at(&mut a, (3, 0), last);
        assert!(a.switch_sheet_view(1));
        for round in 0..2 {
            a.sel = (1, 0);
            a.sel_end = a.sel;
            assert!(a.run_pivot_command("PivotRefresh"));
            assert_eq!(total(&a), Value::Number(20.), "{first} {last} pass {round}");
            let file = env.path(&format!("case-{round}.xlsx"));
            sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
            a.wb = sheetcore::xlsx::load(&file).unwrap();
            a.sheet_idx = 1;
            assert_eq!(total(&a), Value::Number(20.));
            assert_eq!(a.wb.pivots[0].options.row_ext[0].hidden_items, [first]);
        }
    }
}

fn settle(a: &mut SheetApp) {
    let start = std::time::Instant::now();
    while a.pivot_ui.bg_rx.is_some() {
        a.poll_pivot_model_bg();
        assert!(start.elapsed().as_secs() < 20, "{}", a.status);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn grouped(n: u32) -> Box<SheetApp> {
    let mut a = report_app(true);
    let sh = a.wb.sheet_mut(0);
    for r in 1..=n {
        sh.set(r, 0, number(if r <= 2 { 45292. } else { 45500. }));
        sh.set(r, 1, number(match r { 1 => 10., 2 => 20., _ => 0. }));
    }
    let p = &mut a.wb.pivots[0];
    p.spec.source.2 = n;
    p.options.auto_expand_source = false;
    let id = p.id;
    a.recompute_pivot_by_id(id, "prepare", false);
    settle(&mut a);
    assert_eq!(a.wb.sheet(1).value(1, 1), Value::Number(30.));
    a
}

fn date_style(a: &mut SheetApp, at: (u32, u32)) {
    assert!(a.switch_sheet_view(0));
    a.sel = at;
    a.sel_end = a.sel;
    a.apply_style(|s| s.format = "yyyy-mm-dd".into());
}

fn assert_split(wb: &sheetcore::Workbook) {
    let sh = wb.sheet(1);
    let last = wb.pivots[0].rect.2;
    assert_eq!(sh.value(last, 1), Value::Number(30.));
    assert_eq!(sh.value(1, 1), Value::Number(20.));
    assert_eq!(sh.value(last - 1, 1), Value::Number(10.));
}

#[test]
fn format_alone_refreshes_grouping_and_undo_restores_the_member() {
    let env = TestEnv::new("m417-auto");
    let mut a = grouped(2);
    date_style(&mut a, (1, 0));
    a.tick_pivot_auto_refresh();
    assert_split(&a.wb);
    let path = env.path("split.xlsx");
    sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
    assert_split(&sheetcore::xlsx::load(&path).unwrap());
    a.do_undo(false);
    a.tick_pivot_auto_refresh();
    assert_eq!(a.wb.sheet(1).value(1, 1), Value::Number(30.));
}

#[test]
fn refreshing_a_report_on_the_source_sheet_leaves_a_stale_sibling_pending() {
    let _env = TestEnv::new("m417-sibling");
    let mut a = grouped(2);
    let mut second = PivotTableModel::new(
        "Other".into(), "Data".into(), Some(a.wb.sheet(0).identity),
        0, (0, 4), a.wb.pivots[0].spec.clone(),
    );
    second.options.auto_refresh = false;
    second.options.auto_expand_source = false;
    let id = second.id;
    a.wb.pivots.push(second);
    let stale = |a: &SheetApp, i: usize| a.pivot_source_changed(&a.wb.pivots[i], a.wb.sheet(0));
    assert!(a.recompute_pivot_by_id_checked(id, "initialize second report", false));
    assert!(!stale(&a, 0));
    date_style(&mut a, (1, 0));
    assert!(a.recompute_pivot_by_id_checked(id, "refresh second report", false));
    assert_eq!(a.wb.sheet(0).value(1, 5), Value::Number(20.));
    assert_eq!(a.wb.sheet(1).value(1, 1), Value::Number(30.));
    assert!(stale(&a, 0) && !stale(&a, 1));
    a.tick_pivot_auto_refresh();
    assert_split(&a.wb);
    assert!(!stale(&a, 0) && !stale(&a, 1));
}

#[test]
fn refresh_rejects_a_late_result_with_old_date_format() {
    let _env = TestEnv::new("m417-late");
    let mut a = grouped(9000);
    let (tx, old) = held_refresh(&mut a);
    date_style(&mut a, (1, 0));
    tx.send(old).unwrap();
    settle(&mut a);
    assert_split(&a.wb);
}

#[test]
fn timeline_reprofiles_after_a_format_only_edit() {
    let _env = TestEnv::new("m417-timeline");
    let mut a = report_app(false);
    a.wb.sheet_mut(0).set(1, 1, number(46023.));
    let profile = |a: &mut SheetApp| {
        let model = a.wb.pivots[0].clone();
        a.profiles_for_pivot(&model)[1].kind
    };
    assert_eq!(profile(&mut a), FieldKind::Numeric);
    date_style(&mut a, (1, 1));
    assert!(a.switch_sheet_view(1));
    a.sel = (1, 0);
    a.sel_end = a.sel;
    assert!(a.run_pivot_command("PivotTimeline"));
    assert_eq!(a.pivot_ui.slicer_picker_pivot_id, Some(a.wb.pivots[0].id));
    assert_eq!(profile(&mut a), FieldKind::Date);
    let ctx = egui::Context::default();
    let draw = |a: &mut SheetApp| ctx.run(egui::RawInput::default(), |ctx| {
        a.draw_pivot_slicer_picker(ctx);
    });
    let _ = draw(&mut a);
    let output = draw(&mut a);
    assert!(output.shapes.iter().any(|s| matches!(&s.shape,
        egui::Shape::Text(t) if t.galley.text().starts_with("Amount (")
    )), "the date column must be offered in the timeline dialog");
    a.pivot_ui.slicer_picker_pivot_id = None;
    a.do_undo(false);
    assert_eq!(profile(&mut a), FieldKind::Numeric);
}

#[test]
fn inherited_dates_and_epoch_invalidate_both_consumers_but_an_append_does_not() {
    let _env = TestEnv::new("m417-inherited");
    for row in [true, false] {
        let mut a = grouped(2);
        let profile = |a: &mut SheetApp| {
            let model = a.wb.pivots[0].clone();
            a.profiles_for_pivot(&model)[0].kind
        };
        let stale = |a: &SheetApp| a.pivot_source_changed(&a.wb.pivots[0], a.wb.sheet(0));
        assert_eq!(profile(&mut a), FieldKind::Numeric);
        let old = a.wb.styles.clone();
        let date = a.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        assert!(old.is_unchanged_in(&a.wb.styles));
        assert!(!stale(&a));
        if row {
            a.wb.sheet_mut(0).set_row_style(1, date);
            a.wb.sheet_mut(0).set_row_style(2, date);
        } else {
            a.wb.sheet_mut(0).set_col_style(0, date);
        }
        assert!(stale(&a));
        assert_eq!(profile(&mut a), FieldKind::Date);
        a.tick_pivot_auto_refresh();
        assert!(!stale(&a));
        a.wb.date_system = sheetcore::model::DateSystem::D1904;
        assert!(stale(&a));
        a.tick_pivot_auto_refresh();
        assert!(!stale(&a));
    }
}
