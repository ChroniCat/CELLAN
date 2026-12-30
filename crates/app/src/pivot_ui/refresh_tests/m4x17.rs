#![cfg(test)]

use super::*;

use sheetcore::pivot::Agg;

fn refresh(a: &mut SheetApp) {
    let id = a.wb.pivots[0].id;
    a.wb.pivots[0].ensure_ext_synced();
    assert!(
        a.recompute_pivot_by_id_checked(id, "prepare", false),
        "{}",
        a.status
    );
}
fn result(a: &SheetApp) -> Value {
    let p = &a.wb.pivots[0];
    a.wb.sheet(1).value(p.rect.2, p.rect.3)
}

fn group_rows(a: &mut SheetApp) {
    let first = a.wb.pivots[0].last_meta.header_rows;
    a.sel = (first, 0);
    a.sel_end = (first + 1, 0);
    assert!(a.run_pivot_command("PivotGroupSelection"));
}

#[test]
fn group_name_reserves_ungrouped_members_and_regroup_translates_buckets() {
    let env = TestEnv::new("m4x17-groups");
    for mode in ["collision", "hidden", "plain", "bucket"] {
        let mut a = report_app(false);
        let bucket = mode == "bucket";
        let n = if bucket { 4 } else { 3 };
        for r in 1..=n {
            let i = (r - 1) as usize;
            let item = if bucket {
                number([2., 5., 12., 25.][i])
            } else {
                text(
                    [
                        "A",
                        "B",
                        if mode == "plain" {
                            "Z"
                        } else {
                            "数据分组1"
                        },
                    ][i],
                )
            };
            a.wb.sheets[0].set(r, 0, item);
            a.wb.sheets[0].set(r, 1, number(if bucket { 1. } else { [1., 2., 100.][i] }));
        }
        let p = &mut a.wb.pivots[0];
        p.options.auto_expand_source = false;
        p.spec.source.2 = n;
        p.options.row_ext[0].sort = FieldSortMode::Source;
        if mode == "hidden" {
            p.options.row_ext[0].hidden_items = vec!["数据分组1".into()];
        }
        if bucket {
            let group = GroupBy::Bucket(10.);
            p.options.row_ext[0].hidden_items =
                vec![sheetcore::pivot::member_key(&Value::Number(25.), &group)];
            p.spec.rows[0].group = group;
        }
        refresh(&mut a);
        let before = a.wb.pivots[0].spec.clone();
        group_rows(&mut a);
        let verify = |w: &sheetcore::Workbook| {
            let p = &w.pivots[0];
            assert!(matches!(p.spec.rows[0].group, GroupBy::Manual(_)));
            let grid = sheetcore::pivot_engine::compute_table_with_styles(w.sheet(0), &w.styles, p);
            let amounts: Vec<_> = grid
                .grid
                .rows
                .iter()
                .filter_map(|r| r.last().cloned())
                .collect();
            assert!(amounts.contains(&Value::Number(3.)), "{mode}: {amounts:?}");
            assert_eq!(
                grid.meta.matched_row_count,
                if mode == "hidden" { 2 } else { 3 }
            );
            if mode == "hidden" {
                assert!(!amounts.contains(&Value::Number(100.)));
            } else if !bucket {
                assert!(amounts.contains(&Value::Number(100.)));
            }
        };
        verify(&a.wb);
        let file = env.path("groups.xlsx");
        sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
        verify(&sheetcore::xlsx::load(&file).unwrap());
        a.do_undo(false);
        assert_eq!(a.wb.pivots[0].spec, before);
    }
}

fn point(a: &mut SheetApp, target: (u32, u32), at: (u32, u32)) {
    a.sel = target;
    a.sel_end = target;
    a.begin_edit(Some("=".into()));
    assert!(a.can_mouse_pick_formula_ref(false));
    assert!(!a.insert_pick_reference(at.0, at.1).is_empty());
    assert!(a.commit_edit(None));
    sheetcore::formula::recalc_all_force(&mut a.wb);
}

#[test]
fn item_alias_cannot_steal_visible_or_filtered_getpivotdata() {
    let env = TestEnv::new("m4x17-alias");
    let mut a = report_app(false);
    a.wb.sheets[0].set(1, 0, text("East"));
    a.wb.sheets[0].set(2, 0, text("West"));
    a.wb.sheets[0].set(2, 1, number(200.));
    a.wb.pivots[0].spec.source.2 = 2;
    refresh(&mut a);
    point(&mut a, (10, 7), (2, 1));
    assert_eq!(a.wb.sheet(1).value(10, 7), Value::Number(200.));
    let target = a.pivot_inline_rename_target(1, 1, 0).unwrap();
    let depth = a.undo.depth();
    assert!(!a.commit_pivot_inline_rename(target.clone(), "west"));
    assert_eq!(depth, a.undo.depth());
    sheetcore::formula::recalc_all_force(&mut a.wb);
    point(&mut a, (11, 7), (2, 1));
    for r in [10, 11] {
        assert_eq!(a.wb.sheet(1).value(r, 7), Value::Number(200.));
    }
    let path = env.path("aliases.xlsx");
    sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
    let mut u = sheetcore::xlsx::load(&path).unwrap();
    sheetcore::formula::recalc_all_force(&mut u);
    for r in [10, 11] {
        assert_eq!(u.sheet(1).value(r, 7), Value::Number(200.));
    }
    a.wb.pivots[0].options.row_ext[0].hidden_items = vec!["West".into()];
    refresh(&mut a);
    assert!(!a.commit_pivot_inline_rename(target.clone(), "West"));
    assert!(a.commit_pivot_inline_rename(target, "Local"));
}

fn verify_points(a: &mut SheetApp, coords: &[(u32, u32)], file: &std::path::Path) {
    let verify = |wb: &sheetcore::Workbook| {
        for (i, &(r, c)) in coords.iter().enumerate() {
            assert_eq!(
                wb.sheet(1).value(10 + i as u32, 10),
                wb.sheet(1).value(r, c)
            );
        }
    };
    for (i, &at) in coords.iter().enumerate() {
        point(a, (10 + i as u32, 10), at);
    }
    verify(&a.wb);
    sheetcore::xlsx::save_atomic(file, &a.wb).unwrap();
    let mut u = sheetcore::xlsx::load(file).unwrap();
    sheetcore::formula::recalc_all_force(&mut u);
    verify(&u);
}

#[test]
fn point_to_calendar_and_general_twin_serial_returns_the_clicked_member() {
    let env = TestEnv::new("m4x17-pick-date");
    let mut a = report_app(false);
    let style = a.wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    a.wb.sheets[0].set(1, 0, number(45658.));
    a.wb.sheets[0].set_style(1, 0, style);
    a.wb.sheets[0].set(2, 0, number(45658.));
    a.wb.sheets[0].set(2, 1, number(100.));
    a.wb.pivots[0].spec.source.2 = 2;
    refresh(&mut a);
    verify_points(&mut a, &[(1, 1), (2, 1)], &env.path("equal-serial.xlsx"));
    a.wb.sheets[0].set(2, 1, number(9.));
    refresh(&mut a);
    sheetcore::formula::recalc_all_force(&mut a.wb);
    for r in [1, 2] {
        assert_eq!(a.wb.sheet(1).value(9 + r, 10), a.wb.sheet(1).value(r, 1));
    }
    for r in [1, 2] {
        assert!(a.build_getpivotdata_formula_at(r, 1).is_none());
    }
    verify_points(&mut a, &[(1, 1), (2, 1)], &env.path("dates.xlsx"));
    let results = [a.wb.sheet(1).value(10, 10), a.wb.sheet(1).value(11, 10)];
    assert!(results.contains(&Value::Number(100.)) && results.contains(&Value::Number(9.)));
    a.wb.sheets[0].set(2, 0, number(1000.));
    refresh(&mut a);
    assert!((1..=2).any(|r| {
        a.build_getpivotdata_formula_at(r, 1)
            .is_some_and(|s| s.contains("DATE("))
    }));
}

#[test]
fn point_to_custom_subtotals_on_both_axes_preserves_aggregation() {
    let env = TestEnv::new("m4x17-pick-agg");
    for row in [true, false] {
        let mut a = report_app(false);
        let sh = &mut a.wb.sheets[0];
        sh.set(0, 1, text("Item"));
        sh.set(0, 2, text("Amount"));
        for (r, item) in [(1, "A"), (2, "B")] {
            sh.set(r, 0, text("East"));
            sh.set(r, 1, text(item));
            sh.set(r, 2, number(0.));
        }
        let p = &mut a.wb.pivots[0];
        p.spec.values[0].col = 2;
        p.spec.source = (0, 0, 2, 2);
        p.spec.rows.push(AxisField::plain(1));
        if !row {
            p.spec.cols = std::mem::take(&mut p.spec.rows);
        }
        p.options.source_fields.clear();
        p.ensure_ext_synced();
        p.options.subtotal_pos = SubtotalPos::Bottom;
        let ext = if row {
            &mut p.options.row_ext[0]
        } else {
            &mut p.options.col_ext[0]
        };
        ext.set_subtotal_mode(SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg]));
        refresh(&mut a);
        let m = &a.wb.pivots[0].last_meta;
        let coords: Vec<_> = if row {
            m.row_subtotal_agg
                .iter()
                .enumerate()
                .filter(|(_, agg)| agg.is_some())
                .map(|(r, _)| (r as u32, m.row_label_cols))
                .collect()
        } else {
            m.col_subtotal_agg
                .iter()
                .enumerate()
                .filter(|(_, agg)| agg.is_some())
                .map(|(c, _)| (m.header_rows, c as u32))
                .collect()
        };
        assert_eq!(coords.len(), 2);
        for &(r, c) in &coords {
            assert!(a.build_getpivotdata_formula_at(r, c).is_none());
        }
        verify_points(&mut a, &coords, &env.path("equal.xlsx"));
        a.wb.sheets[0].set(1, 2, number(10.));
        a.wb.sheets[0].set(2, 2, number(30.));
        refresh(&mut a);
        sheetcore::formula::recalc_all_force(&mut a.wb);
        let values = [a.wb.sheet(1).value(10, 10), a.wb.sheet(1).value(11, 10)];
        assert!(
            values.contains(&Value::Number(40.)) && values.contains(&Value::Number(20.)),
            "{row}: {values:?}"
        );
        verify_points(&mut a, &coords, &env.path("changed.xlsx"));
    }
}

#[test]
fn axis_settings_require_a_visible_choice_and_valid_numeric_step() {
    use egui::{Event, Modifiers};
    let env = TestEnv::new("m4x17-axis");
    for mode in ["none", "partial", "cancel", "0", "abc", "10", "10x"] {
        let mut a = report_app(false);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let bucket = matches!(mode, "0" | "abc" | "10" | "10x");
        let sh = &mut a.wb.sheets[0];
        sh.set(0, 2, text("Shift"));
        for (r, name, shift, amt) in [
            (1, "North", "Day", 100.),
            (2, "South", "Day", 200.),
            (3, "East", "Night", 400.),
        ] {
            sh.set(
                r,
                0,
                if bucket {
                    number(8. * r as f64)
                } else {
                    text(name)
                },
            );
            sh.set(r, 1, number(amt));
            sh.set(r, 2, text(shift));
        }
        let p = &mut a.wb.pivots[0];
        p.spec.source = (0, 0, 3, 2);
        p.options.auto_expand_source = false;
        if bucket {
            p.spec.rows[0].group = GroupBy::Bucket(100.);
        } else {
            p.spec.filters = vec![FilterField {
                col: 2,
                keep: vec!["Day".into()],
            }];
        }
        refresh(&mut a);
        let old = a.wb.pivots[0].spec.clone();
        let before = a.undo.depth();
        a.sel = (
            (0..=a.wb.pivots[0].rect.2)
                .find(|&r| a.wb.display_cell(1, r, 0) == "North")
                .unwrap_or(1),
            0,
        );
        a.sel_end = a.sel;
        a.on_pivot_cell_clicked();
        a.pivot_open_field_settings_at_sel();
        let frame = |a: &mut SheetApp, events: Vec<Event>| {
            ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1690., 1050.),
                    )),
                    ..Default::default()
                },
                |ctx| a.draw_pivot_field_settings_popup(ctx),
            )
        };
        let click = |a: &mut SheetApp, zh: &str, en: &str| {
            for _ in 0..5 {
                let _ = frame(a, vec![]);
            }
            let out = frame(a, vec![]);
            let pos = out
                .shapes
                .iter()
                .find_map(|shape| {
                    let egui::Shape::Text(t) = &shape.shape else {
                        return None;
                    };
                    let center = t.galley.rect.translate(t.pos.to_vec2()).center();
                    ([zh, en].contains(&t.galley.text()) && shape.clip_rect.contains(center))
                        .then_some(center)
                })
                .unwrap_or_else(|| panic!("missing {zh} in {mode}"));
            let _ = frame(a, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = frame(
                    a,
                    vec![
                        Event::PointerMoved(pos),
                        Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        if bucket {
            click(&mut a, "100", "100");
            let modifiers = Modifiers {
                ctrl: true,
                command: true,
                ..Modifiers::NONE
            };
            let mut events: Vec<_> = [true, false]
                .into_iter()
                .map(|pressed| Event::Key {
                    key: egui::Key::A,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers,
                })
                .collect();
            events.push(Event::Text(mode.trim_end_matches('x').to_owned()));
            let _ = frame(&mut a, events);
            if mode == "10x" {
                let _ = frame(&mut a, vec![Event::Text("x".into())]);
            }
        } else if mode == "partial" {
            click(&mut a, "North", "North");
        } else {
            click(&mut a, "(全选)", "(Select All)");
        }
        if mode == "cancel" {
            click(&mut a, "取消", "Cancel");
        } else {
            click(&mut a, "应用", "Apply");
        }
        assert_eq!(
            a.pivot_ui.field_settings.is_some(),
            matches!(mode, "none" | "0" | "abc" | "10x"),
            "{mode}"
        );
        if matches!(mode, "partial" | "10") {
            assert_eq!(a.undo.depth().0, before.0 + 1);
            if bucket {
                assert_eq!(a.wb.pivots[0].spec.rows[0].group, GroupBy::Bucket(10.));
                assert_eq!(
                    a.wb.pivots[0]
                        .last_meta
                        .row_kinds
                        .iter()
                        .filter(|&&k| k == PivotRowKind::Detail)
                        .count(),
                    3
                );
            } else {
                assert_eq!(result(&a), Value::Number(200.));
            }
            let file = env.path("applied.xlsx");
            sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
            let u = sheetcore::xlsx::load(&file).unwrap();
            assert_eq!(u.sheet(1).value(u.pivots[0].rect.2, 1), result(&a));
            a.do_undo(false);
        } else {
            assert_eq!(a.undo.depth(), before);
        }
        assert_eq!(a.wb.pivots[0].spec, old);
        assert_eq!(result(&a), Value::Number(if bucket { 700. } else { 300. }));
    }
}

fn two_measures(a: &mut SheetApp) {
    let sh = &mut a.wb.sheets[0];
    sh.set(0, 2, text("Store"));
    sh.set(0, 3, text("Units"));
    for (r, region, store, amount, units) in [
        (1, "East", "Main", 100., -1.),
        (2, "East", "Other", 205., 2.),
        (3, "West", "Main", 320., 3.),
    ] {
        sh.set(r, 0, text(region));
        sh.set(r, 1, number(amount));
        sh.set(r, 2, text(store));
        sh.set(r, 3, number(units));
    }
    let p = &mut a.wb.pivots[0];
    p.spec.source = (0, 0, 3, 3);
    p.options.auto_expand_source = false;
    p.spec.rows.push(AxisField::plain(2));
    p.spec.values.push(ValueField {
        col: 3,
        agg: Agg::Sum,
        label: None,
        show_as: ShowAs::Normal,
        base: None,
    });
    p.ensure_ext_synced();
}

#[test]
fn values_first_compact_rows_show_parents_for_each_measure() {
    let env = TestEnv::new("m4x17-compact");
    let mut a = report_app(false);
    two_measures(&mut a);
    let p = &mut a.wb.pivots[0];
    p.options.report_layout = ReportLayout::Compact;
    p.options.values_axis = ValuesAxis::Row;
    p.options.values_pos = Some(0);
    refresh(&mut a);
    let verify = |wb: &sheetcore::Workbook| {
        let p = &wb.pivots[0];
        let labels: Vec<_> = (0..=p.rect.2).map(|r| wb.display_cell(1, r, 0)).collect();
        for (label, n) in [("Main", 4), ("East", 2), ("West", 2)] {
            assert_eq!(
                labels.iter().filter(|s| s.trim() == label).count(),
                n,
                "{labels:?}"
            );
        }
    };
    verify(&a.wb);
    let file = env.path("compact.xlsx");
    sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
    a.wb = sheetcore::xlsx::load(&file).unwrap();
    verify(&a.wb);
    refresh(&mut a);
    verify(&a.wb);
}

#[test]
fn overlays_follow_the_measure_on_rows_or_columns() {
    let _env = TestEnv::new("m4x17-overlays");
    fn scan(s: &egui::Shape, n: &mut [usize; 3]) {
        match s {
            egui::Shape::Vec(v) => {
                for s in v {
                    scan(s, n)
                }
            }
            egui::Shape::Circle(c) if (c.radius - 2.8).abs() < 0.01 => n[2] += 1,
            egui::Shape::Rect(r) => {
                if [44, 72, 96].contains(&r.fill.a()) {
                    n[0] += 1;
                }
                if (r.stroke.width - 1.2).abs() < 0.01 && r.stroke.color.a() == 165 {
                    n[1] += 1;
                }
            }
            _ => {}
        }
    }
    for (axis, layout) in [
        (ValuesAxis::Col, ReportLayout::Outline),
        (ValuesAxis::Row, ReportLayout::Outline),
        (ValuesAxis::Row, ReportLayout::Tabular),
    ] {
        let mut a = report_app(false);
        two_measures(&mut a);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let p = &mut a.wb.pivots[0];
        p.options.values_axis = axis;
        p.options.report_layout = layout;
        p.options.values_pos = Some(2);
        p.options.show_data_bars = false;
        p.options.highlight_outliers = false;
        refresh(&mut a);
        a.sel = (2, 0);
        a.sel_end = a.sel;
        let paint = |a: &mut SheetApp| {
            let mut n = [0; 3];
            for _ in 0..4 {
                let out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1220., 870.),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE)
                            .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
                    },
                );
                n = [0; 3];
                for s in &out.shapes {
                    scan(&s.shape, &mut n);
                }
            }
            n
        };
        let before = paint(&mut a);
        assert!(a.run_pivot_command("PivotToggleDataBars"));
        assert!(a.run_pivot_command("PivotToggleOutliers"));
        let stats = &a.wb.pivots[0].last_meta.value_col_stats;
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].max, 320.);
        assert_eq!(stats[1].min, -1.);
        let after = paint(&mut a);
        assert_eq!(
            after,
            [before[0] + 6, before[1] + 1, before[2] + 2],
            "{axis:?} {layout:?}"
        );
        a.do_undo(false);
        assert!(!a.wb.pivots[0].options.highlight_outliers);
    }
}

#[test]
fn drop_both_sides_of_virtual_values_changes_visual_order_on_either_axis() {
    let _env = TestEnv::new("m4x17-drag");
    let mut a = report_app(false);
    two_measures(&mut a);
    for row in [true, false] {
        for (col, side) in [(2, -9.), (2, 9.), (0, 9.)] {
            let mut p = a.wb.pivots[0].clone();
            p.spec.rows.truncate(1);
            if !row {
                p.spec.cols = std::mem::take(&mut p.spec.rows);
            }
            p.ensure_ext_synced();
            p.options.values_axis = if row {
                ValuesAxis::Row
            } else {
                ValuesAxis::Col
            };
            p.options.values_pos = None;
            let zone = if row { PivotZone::Row } else { PivotZone::Col };
            let source = if col == 0 {
                PivotDragSource::Zone(zone, 0)
            } else {
                PivotDragSource::FieldList(col)
            };
            let payload = PivotDragPayload {
                source,
                col,
                label: "Field".into(),
            };
            let mids = [20., 60.];
            let at = mids.partition_point(|&y| y < 60. + side);
            assert!(fields::drop_around_values(
                &mut p,
                &payload,
                zone,
                at,
                1,
                a.wb.sheet(0),
                &a.wb.styles
            ));
            assert_eq!(
                p.options.values_pos,
                Some(if col == 0 {
                    0
                } else if side < 0. {
                    2
                } else {
                    1
                })
            );
            let axis = if row { &p.spec.rows } else { &p.spec.cols };
            assert_eq!(axis.len(), if col == 0 { 1 } else { 2 });
            assert_eq!(axis.last().unwrap().col, col);
        }
    }
}

fn insert_chart(a: &mut SheetApp) {
    a.sheet_idx = 1;
    a.sel = (1, 0);
    a.sel_end = a.sel;
    assert!(a.run_pivot_command("PivotChart"));
}

fn visible_amount(w: &sheetcore::Workbook) -> f64 {
    let ch = &w.sheet(1).charts[0];
    ch.series
        .iter()
        .filter(|s| !s.hidden)
        .flat_map(|s| s.vals.iter().enumerate())
        .filter(|(i, v)| !ch.hidden_categories.contains(i) && v.is_finite())
        .map(|(_, v)| v)
        .sum()
}

#[test]
fn chart_category_and_series_state_follow_paths_after_sort_and_reopen() {
    let env = TestEnv::new("m4x17-chart-members");
    for cols in [true, false] {
        for next in ["A", "P", "Z"] {
            let mut a = report_app(false);
            let sh = &mut a.wb.sheets[0];
            sh.set(0, 2, text("City"));
            for (r, key, amt) in [(1, "M", 15.), (2, "N", 20.), (3, "N", 900.)] {
                sh.set(r, 0, text(if cols { "North" } else { key }));
                sh.set(r, 1, number(amt));
                sh.set(r, 2, text(key));
            }
            let p = &mut a.wb.pivots[0];
            p.options.auto_expand_source = false;
            p.spec.source = (0, 0, 3, 2);
            if cols {
                p.spec.cols.push(AxisField::plain(2));
            }
            p.options.report_layout = ReportLayout::Tabular;
            refresh(&mut a);
            insert_chart(&mut a);
            let ch = &mut a.wb.sheets[1].charts[0];
            if cols {
                ch.series[0].color = Some([201, 0, 12]);
                ch.series[0].secondary = true;
                ch.series[1].color = Some([0, 127, 39]);
            }
            let mut draft = crate::chart_ui::ChartFilterDraft::from_chart(ch);
            if cols {
                draft.series_checked[0] = false;
            } else {
                draft.hidden_categories.push(0);
            }
            assert!(a.apply_chart_filter_draft(0, &draft));
            assert_eq!(visible_amount(&a.wb), 920.);
            a.sheet_idx = 0;
            type_at(&mut a, (3, if cols { 2 } else { 0 }), next);
            let mut peer = a.wb.clone();
            a.refresh_pivots_modern(true);
            let verify = |w: &sheetcore::Workbook| {
                let ch = &w.sheet(1).charts[0];
                assert_eq!(
                    visible_amount(w),
                    920.,
                    "{next} {cols} {:?}",
                    ch.hidden_categories
                );
                if cols {
                    let m = ch.series.iter().find(|s| s.name == "M").unwrap();
                    assert!(m.hidden && m.secondary);
                    assert_eq!(m.color, Some([201, 0, 12]));
                    let added = ch.series.iter().find(|s| s.name == next).unwrap();
                    assert!(!added.hidden && !added.secondary);
                    assert_eq!(
                        ch.series.iter().find(|s| s.name == "N").unwrap().color,
                        Some([0, 127, 39])
                    );
                } else {
                    assert_eq!(ch.hidden_categories, vec![usize::from(next == "A")]);
                }
            };
            verify(&a.wb);
            let (_, edit) = a.undo.peek_pivot_undo(false).unwrap();
            let patch =
                sheetcore::pivot_sync::PivotSyncPatch::from_undo_edit("refresh", edit, &a.wb, true);
            assert!(patch.wire_valid());
            let mut patch: sheetcore::pivot_sync::PivotSyncPatch =
                serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap();
            patch.apply_to_workbook(&mut peer).unwrap();
            verify(&peer);
            if !cols && next == "A" {
                assert_eq!(patch.linked_charts[0].hidden_categories, Some(vec![1]));
                patch.linked_charts[0].hidden_categories = Some(vec![3]);
                assert!(!patch.wire_valid());
            }
            let file = env.path("linked.xlsx");
            sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
            verify(&sheetcore::xlsx::load(&file).unwrap());
            a.do_undo(false);
            assert_eq!(visible_amount(&a.wb), 920.);
            if !cols {
                assert_eq!(a.wb.sheet(1).charts[0].hidden_categories, vec![0]);
            }
            a.do_undo(true);
            verify(&a.wb);
        }
    }
}

#[test]
fn mixed_collapse_charts_each_branch_once_in_all_subtotal_modes() {
    let env = TestEnv::new("m4x17-chart-collapse");
    for layout in [ReportLayout::Tabular, ReportLayout::Compact] {
        for subtotal in [SubtotalPos::Top, SubtotalPos::Bottom, SubtotalPos::Off] {
            let mut a = report_app(false);
            let sh = &mut a.wb.sheets[0];
            sh.set(0, 2, text("Store"));
            for (i, (region, store, amount)) in [
                ("East", "Main", 10.),
                ("East", "Other", 11.),
                ("North", "Main", 20.),
                ("North", "Other", 21.),
                ("West", "Main", 30.),
                ("West", "Other", 34.),
            ]
            .into_iter()
            .enumerate()
            {
                let r = i as u32 + 1;
                sh.set(r, 0, text(region));
                sh.set(r, 1, number(amount));
                sh.set(r, 2, text(store));
            }
            let p = &mut a.wb.pivots[0];
            p.spec.source = (0, 0, 6, 2);
            p.spec.rows.push(AxisField::plain(2));
            p.options.report_layout = layout;
            p.options.subtotal_pos = subtotal;
            let id = p.id;
            refresh(&mut a);
            insert_chart(&mut a);
            assert_eq!(visible_amount(&a.wb), 126.);
            for (i, group) in ["North", "West", "East"].into_iter().enumerate() {
                a.toggle_pivot_collapse(id, true, vec![group.into()]);
                assert_eq!(
                    visible_amount(&a.wb),
                    126.,
                    "{layout:?} {subtotal:?} {group}"
                );
                assert_eq!(a.wb.sheet(1).charts[0].series[0].vals.len(), 5 - i);
                if i == 0 {
                    let file = env.path("collapsed.xlsx");
                    sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
                    assert_eq!(visible_amount(&sheetcore::xlsx::load(&file).unwrap()), 126.);
                }
            }
            a.do_undo(false);
            assert_eq!(visible_amount(&a.wb), 126.);
            assert_eq!(a.wb.sheet(1).charts[0].series[0].vals.len(), 4);
        }
    }
}

fn settle(a: &mut SheetApp) {
    let start = std::time::Instant::now();
    while a.pivot_ui.bg_rx.is_some() {
        a.poll_pivot_model_bg();
        assert!(start.elapsed().as_secs() < 60, "{}", a.status);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[test]
fn chart_capacity_includes_last_amount_or_rejects_before_writing() {
    let _env = TestEnv::new("m4x17-chart-capacity");
    for (cols, limit) in [(true, 256), (false, 50_000)] {
        let mut a = report_app(false);
        let sh = &mut a.wb.sheets[0];
        if cols {
            sh.set(0, 2, text("City"));
        }
        for r in 1..=limit + 1 {
            let label = format!("R{r:05}");
            sh.set(r, 0, text(if cols { "North" } else { &label }));
            sh.set(r, 1, number(if r >= limit { 9_999_999. } else { r as f64 }));
            if cols {
                sh.set(r, 2, text(&label));
            }
        }
        let p = &mut a.wb.pivots[0];
        p.options.auto_expand_source = false;
        p.spec.source = (0, 0, limit, if cols { 2 } else { 1 });
        if cols {
            p.spec.cols.push(AxisField::plain(2));
        }
        let id = p.id;
        refresh(&mut a);
        settle(&mut a);
        insert_chart(&mut a);
        let chart = &a.wb.sheet(1).charts[0];
        assert_eq!(
            chart.series.iter().map(|s| s.vals.len()).sum::<usize>(),
            limit as usize
        );
        assert_eq!(chart.series.last().unwrap().vals.last(), Some(&9_999_999.));
        let amount = visible_amount(&a.wb);
        if cols {
            a.wb.pivots[0].spec.source.2 = 255;
            refresh(&mut a);
            settle(&mut a);
            assert_eq!(a.wb.sheet(1).charts[0].series.len(), 255);
            a.wb.pivots[0].spec.source.2 = limit;
            refresh(&mut a);
            settle(&mut a);
        }
        let before = a.undo.depth();
        a.capture_pivot_undo_before();
        a.wb.pivots[0].spec.source.2 = limit + 1;
        let _ = a.recompute_pivot_by_id_checked(id, "overflow", true);
        settle(&mut a);
        assert!(a.status.contains("50,000"), "{}", a.status);
        assert_eq!(a.undo.depth(), before);
        assert_eq!(visible_amount(&a.wb), amount);
        assert_eq!(a.wb.pivots[0].spec.source.2, limit);
        a.wb.sheets[1].charts.clear();
        a.clear_canvas_focus();
        a.wb.pivots[0].spec.source.2 = limit + 1;
        refresh(&mut a);
        settle(&mut a);
        insert_chart(&mut a);
        assert!(a.wb.sheet(1).charts.is_empty());
        assert!(a.status.contains("50,000"), "{}", a.status);
        a.status.clear();
        a.open_chart_create_wizard(None);
        assert!(a.chart_studio.wizard.is_none());
        assert!(a.status.contains("50,000"), "{}", a.status);
    }
}

#[test]
fn sidebar_drag_moves_dimension_across_values_and_undo_restores_order() {
    let _env = TestEnv::new("m4x17-sidebar");
    use egui::{Event, Pos2};
    fn find(shape: &egui::Shape, label: &str) -> Option<Pos2> {
        match shape {
            egui::Shape::Text(t) if t.galley.text().trim().starts_with(label) => {
                Some(t.galley.rect.translate(t.pos.to_vec2()).center())
            }
            egui::Shape::Vec(v) => v.iter().rev().find_map(|s| find(s, label)),
            _ => None,
        }
    }
    for row in [true, false] {
        for (field, offset, slot) in [("Region", 9., 0), ("Store", -9., 2), ("Store", 9., 1)] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut a = report_app(false);
            two_measures(&mut a);
            let p = &mut a.wb.pivots[0];
            p.spec.rows.truncate(1);
            if !row {
                p.spec.cols = std::mem::take(&mut p.spec.rows);
            }
            p.options.values_axis = if row {
                ValuesAxis::Row
            } else {
                ValuesAxis::Col
            };
            p.options.values_pos = None;
            let id = p.id;
            refresh(&mut a);
            let old = a.wb.pivots[0].spec.clone();
            a.sel = (1, 0);
            a.sel_end = a.sel;
            a.pivot_ui.active_pivot_id = Some(id);
            a.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::PivotFields);
            a.pivot_ui.sidebar_pinned = true;
            let frame = |app: &mut SheetApp, events: Vec<Event>| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            Pos2::ZERO,
                            egui::vec2(1800., 1300.),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ctx| app.draw_pivot_sidebar(ctx),
                )
            };
            let button = |pos, pressed| Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            for _ in 0..5 {
                let _ = frame(&mut a, vec![]);
            }
            let out = frame(&mut a, vec![]);
            let center = |name: &str| {
                out.shapes
                    .iter()
                    .rev()
                    .find_map(|s| find(&s.shape, name))
                    .unwrap_or_else(|| panic!("missing {name}"))
            };
            let from = center(field);
            let to = center("Σ ") + egui::vec2(0., offset);
            let before = a.undo.depth();
            for event in [
                Event::PointerMoved(from),
                button(from, true),
                Event::PointerMoved(from + egui::vec2(12., 0.)),
                Event::PointerMoved(to),
            ] {
                let _ = frame(&mut a, vec![event]);
            }
            assert!(a.pivot_ui.drag.is_some(), "{field}");
            let _ = frame(&mut a, vec![button(to, false)]);
            settle(&mut a);
            let p = &a.wb.pivots[0];
            assert_eq!(
                p.options.values_pos,
                Some(slot),
                "{row} {field} {offset}: {}",
                a.status
            );
            assert_eq!(a.undo.depth().0, before.0 + 1);
            a.do_undo(false);
            assert_eq!(a.wb.pivots[0].spec, old);
            assert!(a.wb.pivots[0].options.values_pos.is_none());
        }
    }
}

#[test]
fn stale_details_require_refresh_before_drilling_into_reordered_or_changed_amounts() {
    let env = TestEnv::new("m4x17-detail-reopen");
    for ext in ["xls", "xlsx"] {
        for (r, amount, expected) in [(1, "150", "East"), (2, "500", "West")] {
            let mut a = report_app(false);
            a.wb.sheets[0].set(1, 0, text("East"));
            a.wb.sheets[0].set(2, 0, text("West"));
            a.wb.sheets[0].set(2, 1, number(50.));
            let p = &mut a.wb.pivots[0];
            p.spec.source.2 = 2;
            p.options.auto_expand_source = false;
            p.options.refresh_on_load = false;
            p.options.row_ext[0].sort = FieldSortMode::ValueDesc(0);
            refresh(&mut a);
            a.sheet_idx = 0;
            type_at(&mut a, (r, 1), amount);
            let path = env.path(&format!("detail-{r}.{ext}"));
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            let mut reopened = report_app(false);
            reopened.wb = sheetcore::xlsx::load(&path).unwrap();
            let a = &mut reopened;
            assert_eq!(a.wb.sheet(1).value(1, 0), Value::text("East"));
            assert_eq!(a.wb.sheet(1).value(1, 1), Value::Number(100.));
            let before = a.undo.depth();
            assert!(a.try_drill_down_pivot_at(1, 1));
            assert_eq!(a.wb.sheets.len(), 2);
            assert_eq!(a.undo.depth(), before);
            assert!(
                a.status.contains("刷新") || a.status.contains("Refresh"),
                "{}",
                a.status
            );
            refresh(a);
            assert_eq!(a.wb.sheet(1).value(1, 0), Value::text(expected));
            assert!(a.try_drill_down_pivot_at(1, 1));
            assert_eq!(a.wb.sheets.len(), 3, "{}", a.status);
            let details = a.wb.sheet(a.sheet_idx);
            assert_eq!(details.value(1, 0), Value::text(expected));
            assert_eq!(details.value(1, 1), Value::Number(amount.parse().unwrap()));
        }
    }
}

#[test]
fn category_filter_distinguishes_equal_leaf_captions_across_regions() {
    let env = TestEnv::new("m4x17-chart-same-leaf");
    for layout in [ReportLayout::Tabular, ReportLayout::Compact] {
        let mut a = report_app(false);
        let sh = &mut a.wb.sheets[0];
        sh.set(0, 2, text("Store"));
        for (row, region, store, amount) in [
            (1, "East", "Main", 15.),
            (2, "West", "Main", 20.),
            (3, "West", "Main", 900.),
        ] {
            sh.set(row, 0, text(region));
            sh.set(row, 1, number(amount));
            sh.set(row, 2, text(store));
        }
        let p = &mut a.wb.pivots[0];
        p.spec.source = (0, 0, 3, 2);
        p.spec.rows.push(AxisField::plain(2));
        p.options.report_layout = layout;
        refresh(&mut a);
        insert_chart(&mut a);
        let mut draft = crate::chart_ui::ChartFilterDraft::from_chart(&a.wb.sheet(1).charts[0]);
        draft.hidden_categories.push(0);
        assert!(a.apply_chart_filter_draft(0, &draft));
        assert_eq!(visible_amount(&a.wb), 920.);
        a.sheet_idx = 0;
        type_at(&mut a, (3, 0), "Alpha");
        a.refresh_pivots_modern(true);
        assert_eq!(visible_amount(&a.wb), 920.);
        assert_eq!(a.wb.sheet(1).charts[0].hidden_categories, vec![1]);
        let path = env.path("same.xlsx");
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        assert_eq!(visible_amount(&sheetcore::xlsx::load(&path).unwrap()), 920.);
        a.do_undo(false);
        assert_eq!(a.wb.sheet(1).charts[0].hidden_categories, vec![0]);
    }
}
