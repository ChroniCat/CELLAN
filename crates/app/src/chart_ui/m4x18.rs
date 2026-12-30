#![cfg(test)]
use super::*;
use crate::test_env::TestEnv;
fn chart(kind: ChartKind) -> Chart {
    Chart {
        kind,
        anchor: (0, 0, 20, 8),
        series: vec![
            Series {
                name: "West Europe".into(),
                cats: vec!["Start".into(), "Change".into(), "净调整".into()],
                vals: vec![100., 20., 5.],
                ..Default::default()
            },
            Series {
                name: "North Africa".into(),
                vals: vec![8., 7., 9.],
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}
fn studio_frame(
    app: &mut SheetApp,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
) -> Vec<(String, Rect)> {
    let output = ctx.run(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400., 1600.))),
            events,
            ..Default::default()
        },
        |ctx| app.draw_chart_studio_sidebar(ctx),
    );
    let mut result = Vec::new();
    fn collect(shape: &egui::Shape, text: &mut Vec<(String, Rect)>) {
        match shape {
            egui::Shape::Text(t) => text.push((
                t.galley.text().into(),
                Rect::from_min_size(t.pos, t.galley.size()),
            )),
            egui::Shape::Vec(v) => {
                for q in v {
                    collect(q, text)
                }
            }
            _ => {}
        }
    }
    for shape in output.shapes {
        collect(&shape.shape, &mut result);
    }
    result
}
#[test]
fn m4x1518_custom_error_ranges_remain_read_only_while_percent_controls_work() {
    let env = TestEnv::new("custom-error");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    let mut ch = chart(ChartKind::Column);
    assert!(!studio_custom_error_bars(&ch, 0));
    ch.series[0].error_bars = Some(ErrorBar {
        kind: ErrorBarKind::Percent(10.),
        ..Default::default()
    });
    assert!(!studio_custom_error_bars(&ch, 0));
    ch.series[0].error_bars = None;
    ch.series[0].raw_custom_err_bars.push(r#"<c:errBars><c:errDir val="y"/><c:errBarType val="both"/><c:errValType val="cust"/><c:plus><c:numRef><c:f>Sheet1!$C$2:$C$4</c:f></c:numRef></c:plus><c:minus><c:numRef><c:f>Sheet1!$D$2:$D$4</c:f></c:numRef></c:minus></c:errBars>"#.into());
    assert!(studio_custom_error_bars(&ch, 0));
    let ci = app.insert_chart_in_memory(ch).unwrap();
    app.chart_studio.active_tab = ChartStudioTab::Analytics;
    for _ in 0..3 {
        studio_frame(&mut app, &ctx, vec![]);
    }
    let labels = studio_frame(&mut app, &ctx, vec![]);
    let pos = labels
        .iter()
        .find(|(t, _)| t.contains("自定义误差线") || t.contains("Custom error bars"))
        .unwrap_or_else(|| panic!("{labels:?}"))
        .1
        .center();
    let depth = app.undo.depth();
    for pressed in [true, false] {
        studio_frame(
            &mut app,
            &ctx,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
    assert_eq!(depth, app.undo.depth());
    assert!(studio_custom_error_bars(&app.wb.sheet(0).charts[ci], 0));
    assert!(app.mutate_chart_at(ci, "title", |c| {
        c.title = "new".into();
        true
    }));
    assert!(app.apply_undo(false));
    let path = env.path("error.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    let series = &reopened.sheet(0).charts[ci].series[0];
    let raw = series.raw_custom_err_bars.join("");
    assert!(
        raw.contains("$C$2:$C$4") && raw.contains("$D$2:$D$4") && series.error_bars.is_none(),
        "{raw}"
    );
}
#[test]
fn m4x1523_studio_summary_counts_valid_unique_hidden_categories() {
    let env = TestEnv::new("filter-summary");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    let mut ch = chart(ChartKind::Column);
    assert_eq!(studio_hidden_categories(&ch), 0);
    ch.hidden_categories = vec![1, 1, 19];
    assert_eq!(studio_hidden_categories(&ch), 1);
    ch.series[1].hidden = true;
    let ci = app.insert_chart_in_memory(ch).unwrap();
    app.chart_studio.active_tab = ChartStudioTab::Data;
    for _ in 0..3 {
        studio_frame(&mut app, &ctx, vec![]);
    }
    let labels = studio_frame(&mut app, &ctx, vec![]);
    assert!(
        labels.iter().any(|(t, _)| t.contains("1 hidden categories")
            || (t.contains("1") && t.contains("类别") && t.contains("隐藏"))),
        "{labels:?}"
    );
    let path = env.path("filters.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(studio_hidden_categories(&reopened.sheet(0).charts[ci]), 1);
    assert!(app.mutate_chart_at(ci, "clear", |ch| {
        ch.hidden_categories.clear();
        true
    }));
    assert_eq!(studio_hidden_categories(&app.wb.sheet(0).charts[ci]), 0);
}
#[test]
fn m4x1335_explicit_waterfall_change_and_undo_are_reversible() {
    let env = TestEnv::new("waterfall-toggle");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    let mut ch = chart(ChartKind::Waterfall);
    ch.series.truncate(1);
    let ci = app.insert_chart_in_memory(ch).unwrap();
    let depth = app.undo.depth();
    assert!(app.mutate_chart_at(ci, "toggle", |ch| toggle_waterfall_total(ch, 2, true)));
    assert_eq!(app.undo.depth().0, depth.0 + 1);
    assert_eq!(app.wb.sheet(0).charts[ci].analytics.waterfall_deltas, [2]);
    assert!(app.apply_undo(false));
    assert!(
        app.wb.sheet(0).charts[ci]
            .analytics
            .waterfall_deltas
            .is_empty()
    );
    assert!(app.apply_undo(true));
    let path = env.path("delta.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    let book = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(book.sheet(0).charts[ci].analytics.waterfall_deltas, [2]);
}
#[test]
fn m4x1522_last_letter_toggles_only_the_clicked_series_after_save() {
    let env = TestEnv::new("legend-tail");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    let mut ch = chart(ChartKind::Column);
    ch.style.font_scale_pct = 130;
    ch.legend = true;
    ch.legend_pos = "b".into();
    let ci = app.insert_chart_in_memory(ch).unwrap();
    let card = Rect::from_min_size(Pos2::ZERO, Vec2::new(600., 300.));
    let _ = ctx.run(Default::default(), |ctx| {
        let p = ctx.layer_painter(egui::LayerId::background());
        let ch = &app.wb.sheet(0).charts[ci];
        let shapes =
            chart_view::build_chart_shapes_for_surface(&p, card, ch, app.wb.date_system, false);
        let tail = shapes
            .iter()
            .find_map(|s| {
                if let egui::Shape::Text(t) = s
                    && t.galley.text() == "West Europe"
                {
                    Some(t.pos + Vec2::new(t.galley.size().x - 1., t.galley.size().y / 2.))
                } else {
                    None
                }
            })
            .unwrap();
        let out = chart_view::paint_chart_interactive_overlay(
            &p,
            card,
            ch,
            Some(tail),
            Some(tail),
            None,
            false,
            app.wb.date_system,
        );
        assert_eq!(out.toggled_legend_series, Some(0));
        app.apply_chart_interaction(ci, out);
    });
    let path = env.path("legend.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    let book = sheetcore::xlsx::load(&path).unwrap();
    let series = &book.sheet(0).charts[ci].series;
    assert!(series[0].hidden && !series[1].hidden);
    assert!(app.apply_undo(false));
    assert!(!app.wb.sheet(0).charts[ci].series[0].hidden);
}

#[test]
fn m4x1539_rejected_switch_keeps_history_and_valid_switch_is_undoable() {
    use sheetcore::{Cell, Value};
    let _env = TestEnv::new("chart-switch-history");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    let sh = app.wb.sheet_mut(0);
    for (i, name) in ["Date", "Jan", "Feb"].into_iter().enumerate() {
        sh.set(
            i as u32,
            0,
            Cell {
                value: Value::Text(name.into()),
                formula: None,
            },
        );
    }
    sh.set(
        0,
        1,
        Cell {
            value: Value::Text("Amount".into()),
            formula: None,
        },
    );
    for r in 1..=2 {
        for (c, v) in [(1, 300.), (4, 12.)] {
            sh.set(
                r,
                c,
                Cell {
                    value: Value::Number(r as f64 * v),
                    formula: None,
                },
            );
        }
    }
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    app.open_chart_create_wizard(Some(ChartKind::Column));
    let wiz = app.chart_studio.wizard.take().unwrap();
    let idx = app.insert_chart_in_memory(wiz.preview_chart).unwrap();
    let depth = app.undo.depth();
    app.switch_selected_chart_row_col();
    assert_eq!(app.undo.depth().0, depth.0 + 1);
    assert!(app.apply_undo(false));
    assert!(app.mutate_chart_at(idx, "change reference", |ch| {
        ch.series[0].val_ref = "E2:E3".into();
        ch.series[0].vals = vec![12., 24.];
        ch.hidden_categories = vec![0];
        true
    }));
    let before = app.wb.sheet(0).charts[idx].clone();
    let depth = app.undo.depth();
    app.switch_selected_chart_row_col();
    assert_eq!(app.undo.depth(), depth);
    assert_eq!(app.wb.sheet(0).charts[idx], before);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).charts[idx].series[0].vals, [300., 600.]);
}
#[test]
fn m4x1334_wizard_tail_survives_insert_undo_redo_and_xlsx() {
    use sheetcore::{Cell, Value};
    let env = TestEnv::new("wizard-bounds");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    let sh = app.wb.sheet_mut(0);
    sh.set(
        0,
        1,
        Cell {
            value: Value::Text("Amount".into()),
            formula: None,
        },
    );
    sh.set(
        1,
        1,
        Cell {
            value: Value::Number(1.),
            formula: None,
        },
    );
    sh.set(
        50_001,
        1,
        Cell {
            value: Value::Number(777.),
            formula: None,
        },
    );
    sh.set(
        3,
        256,
        Cell {
            value: Value::Number(888.),
            formula: None,
        },
    );
    for (r, c, tail) in [(50_001, 1, 777.), (3, 256, 888.)] {
        app.sel = (0, 0);
        app.sel_end = (r, c);
        app.open_chart_create_wizard(Some(ChartKind::Column));
        let wiz = app.chart_studio.wizard.take().unwrap();
        assert_eq!(
            wiz.preview_chart.series.last().unwrap().vals.last(),
            Some(&tail)
        );
        let idx = app.insert_chart_in_memory(wiz.preview_chart).unwrap();
        assert!(app.apply_undo(false));
        assert!(app.apply_undo(true));
        let path = env.path(&format!("tail{c}.xlsx"));
        sheetcore::xlsx::save(&path, &app.wb).unwrap();
        let saved = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(
            saved.sheet(0).charts[idx]
                .series
                .last()
                .unwrap()
                .vals
                .last(),
            Some(&tail)
        );
    }
}
