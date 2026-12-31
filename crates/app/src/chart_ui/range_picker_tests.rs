use super::*;
use crate::test_env::TestEnv;
use egui::{Event, Modifiers, PointerButton};

fn frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<Event>) -> egui::FullOutput {
    ctx.run(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 1600.0))),
            events,
            ..Default::default()
        },
        |ctx| {
            ui_kit::reset_dialog_blocking(ctx);
            app.chrome.dialog_modal = false;
            app.update_field_pick(ctx);
            if app.dialogs.picking_dialog_range() {
                return;
            }
            if app.chart_studio.wizard.is_some() {
                app.draw_chart_create_wizard(ctx);
            } else {
                app.draw_chart_studio_sidebar(ctx);
            }
        },
    )
}

fn button(app: &mut SheetApp, ctx: &egui::Context, label: &str, index: usize) -> Pos2 {
    for _ in 0..3 {
        frame(app, ctx, vec![]);
    }
    let out = frame(app, ctx, vec![]);
    let mut labels = Vec::new();
    for clipped in out.shapes {
        tests::collect_text_rects(&[clipped.shape], &mut labels);
    }
    labels
        .iter()
        .filter(|(text, _)| text == label)
        .nth(index)
        .unwrap_or_else(|| panic!("Missing button {label} #{index}: {labels:?}"))
        .1
        .center()
}

fn click(app: &mut SheetApp, ctx: &egui::Context, pos: Pos2) -> Option<PickField> {
    frame(app, ctx, vec![Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        frame(
            app,
            ctx,
            vec![Event::PointerButton {
                pos,
                pressed,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            }],
        );
    }
    ui_kit::finish_pick_frame(ctx)
}

fn end_pick(app: &mut SheetApp, ctx: &egui::Context, key: egui::Key) {
    assert!(app.dialogs.picking_dialog_range());
    for _ in 0..3 {
        frame(app, ctx, vec![]);
    }
    for pressed in [true, false] {
        frame(
            app,
            ctx,
            vec![Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
    }
    assert!(!app.dialogs.picking_dialog_range(), "{}", app.status);
    assert!(ui_kit::finish_pick_frame(ctx).is_none());
}

fn reply(app: &mut SheetApp, ctx: &egui::Context, field: PickField, value: Option<(String, SheetEditTarget)>) {
    ui_kit::return_pick(ctx, field, value);
    frame(app, ctx, vec![]);
    assert!(ui_kit::finish_pick_frame(ctx).is_none());
}

#[test]
fn chart_wizard_pick_updates_preview_without_inserting_or_losing_options() {
    let _env = TestEnv::new("chart-wizard-pick");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    tests::seed_sales_sheet(&mut app);
    app.sel = (0, 0);
    app.sel_end = (4, 2);
    app.open_chart_create_wizard(Some(ChartKind::Line));
    let wizard = app.chart_studio.wizard.as_mut().unwrap();
    wizard.title = "Quarterly".into();
    wizard.source_text = "A1:C3".into();
    let field = PickField::ChartWizard;
    let pos = button(&mut app, &ctx, pick("拾取", "Pick"), 0);
    assert_eq!(click(&mut app, &ctx, pos), Some(field));
    app.start_field_pick(&ctx, field);
    end_pick(&mut app, &ctx, egui::Key::Escape);
    assert_eq!(app.chart_studio.wizard.as_ref().unwrap().source_text, "A1:C3");
    assert!(app.chart_pick_valid(field, (0, 0, 0, 0), None).is_err());
    assert!(app.chart_pick_valid(field, (0, 0, 1_048_575, 2), None).is_err());
    assert_eq!(click(&mut app, &ctx, pos), Some(field));
    app.start_field_pick(&ctx, field);
    app.sel_end = (3, 1);
    end_pick(&mut app, &ctx, egui::Key::Enter);
    let wizard = app.chart_studio.wizard.as_ref().unwrap();
    assert_eq!(wizard.source_rect, (0, 0, 3, 1));
    assert_eq!(wizard.preview_chart.title, "Quarterly");
    assert!(wizard.preview_chart.source_range.ends_with("!$A$1:$B$4"));
    assert!(app.wb.sheet(0).charts.is_empty());
    assert_eq!(app.undo.depth(), (0, 0));
}

#[test]
fn chart_source_pick_restores_draft_and_requires_apply_after_switching_sheets() {
    let _env = TestEnv::new("chart-studio-pick");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    tests::seed_sales_sheet(&mut app);
    app.sel = (0, 0);
    app.sel_end = (4, 2);
    app.open_chart_create_wizard(Some(ChartKind::Column));
    let chart = app.chart_studio.wizard.take().unwrap().preview_chart;
    let ci = app.insert_chart_in_memory(chart).unwrap();
    let original = app.wb.sheet(0).charts[ci].source_range.clone();
    app.chart_studio.active_tab = ChartStudioTab::Data;
    app.chart_studio.selected_series = 1;
    let mut other = sheetcore::Sheet::new("Q1 O'Brien");
    for r in 0..4 {
        for c in 0..2 {
            other.set(r, c, app.wb.sheet(0).get(r, c).unwrap().into_owned());
        }
    }
    let index = app.wb.sheets.len();
    app.wb.sheets.push(other);
    let field = PickField::ChartSource;
    let pos = button(&mut app, &ctx, pick("拾取", "Pick"), 0);
    let history = app.undo.depth();
    app.chart_studio.source_edit_buf = "A1:B3".into();
    app.chart_studio.source_edit_dirty = true;
    assert_eq!(click(&mut app, &ctx, pos - Vec2::new(46.0, 0.0)), None);
    assert_eq!(click(&mut app, &ctx, pos), Some(field));
    app.start_field_pick(&ctx, field);
    assert!(app.interaction.selected_chart().is_none());
    assert!(app.switch_sheet_view(index));
    end_pick(&mut app, &ctx, egui::Key::Escape);
    assert_eq!(app.sheet_idx, 0);
    assert_eq!(app.chart_studio.source_edit_buf, "A1:B3");
    assert_eq!(app.chart_studio.selected_series, 1);
    assert_eq!(app.chrome.ribbon_tab, 101);
    assert_eq!(app.undo.depth(), history);

    let pos = button(&mut app, &ctx, pick("拾取", "Pick"), 0);
    let picked = click(&mut app, &ctx, pos);
    assert_eq!(
        app.undo.depth(),
        history,
        "Focusing the picker applied the source draft"
    );
    assert_eq!(
        picked,
        Some(field),
        "pos={pos:?} layer={:?} draft={:?} dirty={}",
        ctx.layer_id_at(pos),
        app.chart_studio.source_edit_buf,
        app.chart_studio.source_edit_dirty
    );
    app.start_field_pick(&ctx, field);
    assert!(app.switch_sheet_view(index));
    app.sel = (3, 1);
    app.sel_end = (0, 0);
    end_pick(&mut app, &ctx, egui::Key::Enter);
    assert_eq!(app.sheet_idx, 0);
    let apply = button(&mut app, &ctx, pick("应用", "Apply"), 0);
    assert_eq!(app.chart_studio.source_edit_buf, "'Q1 O''Brien'!$A$1:$B$4");
    assert!(!app.chart_studio.source_edit_dirty);
    assert_eq!(app.wb.sheet(0).charts[ci].source_range, original);
    assert_eq!(app.undo.depth(), history);
    assert_eq!(click(&mut app, &ctx, apply), None);
    assert_eq!(app.wb.sheet(0).charts[ci].source_range, "'Q1 O''Brien'!$A$1:$B$4");
    assert_eq!(app.undo.depth().0, history.0 + 1);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).charts[ci].source_range, original);
}

#[test]
fn chart_source_pick_keeps_imported_series_order_and_gaps_for_same_bounds() {
    let _env = TestEnv::new("chart-pick-imported-series");
    for cross_sheet in [false, true] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        tests::seed_sales_sheet(&mut app);
        app.wb.sheet_mut(0).name = "Q1 O'Brien".into();
        for r in 0..=4 {
            let value = app.wb.sheet(0).get(r, 1).unwrap().into_owned();
            app.wb.sheet_mut(0).set(r, 3, value);
        }
        let source = SheetEditTarget::current(&app, (0, 0));
        let rect = (0, 0, 4, 3);
        let field = PickField::ChartSource;
        let absolute = field
            .format_rect(rect, &app.wb.sheet(0).name, !cross_sheet)
            .unwrap();
        let sheet = app.wb.sheet(0);
        let mut chart = build_smart_chart(
            sheet,
            &sheet.name,
            rect,
            "Imported",
            ChartKind::Column,
            false,
            Some(&app.wb.styles),
            app.wb.date_system,
        );
        // Imported charts can have independent series, here D then B without C.
        chart.source_range.clear();
        chart.series.swap(0, 2);
        chart.series.remove(1);
        if cross_sheet {
            let dashboard = app.wb.sheets.len();
            app.wb.sheets.push(sheetcore::Sheet::new("Dashboard"));
            assert!(app.switch_sheet_view(dashboard));
            assert!(!same_chart_source("A1:D5", &absolute, &app.wb.sheets, dashboard));
        }
        let ci = app.insert_chart_in_memory(chart).unwrap();
        app.chart_studio.active_tab = ChartStudioTab::Data;
        let pos = button(&mut app, &ctx, pick("拾取", "Pick"), 0);
        let inferred = if cross_sheet {
            "'Q1 O''Brien'!A1:D5"
        } else {
            "A1:D5"
        };
        assert_eq!(app.chart_studio.source_edit_buf, inferred);
        assert_eq!(click(&mut app, &ctx, pos), Some(field));
        let state = app.pause_chart_pick().unwrap();
        assert!(app.resume_chart_pick(state));
        reply(&mut app, &ctx, field, Some((absolute.clone(), source)));
        assert_eq!(app.chart_studio.source_edit_buf, absolute);
        let apply = button(&mut app, &ctx, pick("应用", "Apply"), 0);
        assert_eq!(click(&mut app, &ctx, apply), None);
        let saved = &app.wb.sheet(app.sheet_idx).charts[ci];
        assert!(saved.source_range.is_empty());
        assert_eq!(saved.series.len(), 2);
        assert!(saved.series[0].val_ref.ends_with("!$D$2:$D$5"));
        assert!(saved.series[1].val_ref.ends_with("!$B$2:$B$5"));
    }
}

#[test]
fn chart_series_picks_edit_only_the_selected_series_and_reject_a_replaced_chart() {
    let _env = TestEnv::new("chart-series-pick");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    tests::seed_sales_sheet(&mut app);
    app.sel = (0, 0);
    app.sel_end = (4, 2);
    app.open_chart_create_wizard(Some(ChartKind::Column));
    let mut chart = app.chart_studio.wizard.take().unwrap().preview_chart;
    chart.kind = ChartKind::Bubble;
    let ci = app.insert_chart_in_memory(chart).unwrap();
    app.chart_studio.active_tab = ChartStudioTab::Data;
    app.chart_studio.selected_series = 1;
    let original = app.wb.sheet(0).charts[ci].series.clone();
    let source = SheetEditTarget::current(&app, (0, 0));
    for (i, field) in [
        PickField::ChartName,
        PickField::ChartCategory,
        PickField::ChartValues,
        PickField::ChartBubble,
    ]
    .into_iter()
    .enumerate()
    {
        let pos = button(&mut app, &ctx, pick("拾取", "Pick"), i + 1);
        assert_eq!(click(&mut app, &ctx, pos), Some(field));
        let state = app.pause_chart_pick().unwrap();
        assert!(app.resume_chart_pick(state));
        let rect = if i == 0 { (0, 1, 0, 1) } else { (1, 1, 3, 1) };
        let text = field.format_rect(rect, &app.wb.sheet(0).name, true).unwrap();
        let before = app.undo.depth().0;
        reply(&mut app, &ctx, field, Some((text.clone(), source.clone())));
        let series = &app.wb.sheet(0).charts[ci].series;
        assert_eq!(series[0], original[0]);
        let target = &series[1];
        assert_eq!(
            [
                &target.name_ref,
                &target.cat_ref,
                &target.val_ref,
                &target.size_ref
            ][i],
            &text
        );
        assert_eq!(app.undo.depth().0, before + 1);
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).charts[ci].series, original);
    }
    let state = app.pause_chart_pick().unwrap();
    app.wb.sheet_mut(0).charts[ci].uid = sheetcore::charts::ChartUid::next();
    assert!(!app.resume_chart_pick(state));
    assert!(app.interaction.selected_chart().is_none());
}

#[test]
fn chart_studio_full_frame_cross_sheet_pick_returns_to_selected_series() {
    let env = TestEnv::new("chart-studio-pick-full-frame");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.doc.collab.auto_share = false;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.app.prefs.local_history = false;
    app.app.prefs.name_onboarded = true;
    tests::seed_sales_sheet(&mut app);
    let mut other = sheetcore::Sheet::new("Q1 Data");
    for r in 1..=4 {
        other.set(r, 1, app.wb.sheet(0).get(r, 1).unwrap().into_owned());
    }
    let index = app.wb.sheets.len();
    app.wb.sheets.push(other);
    app.sel = (0, 0);
    app.sel_end = (4, 2);
    app.open_chart_create_wizard(Some(ChartKind::Column));
    let chart = app.chart_studio.wizard.take().unwrap().preview_chart;
    let ci = app.insert_chart_in_memory(chart).unwrap();
    app.chart_studio.active_tab = ChartStudioTab::Data;
    app.chart_studio.selected_series = 1;
    let untouched = app.wb.sheet(0).charts[ci].series[0].val_ref.clone();
    let depth = app.undo.depth().0;

    let update = |app: &mut SheetApp, events| {
        let mut frame = eframe::Frame::_new_kittest();
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1900.0, 1600.0))),
                events,
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, &mut frame),
        )
    };
    let pointer = |app: &mut SheetApp, pos: Pos2, pressed: Option<bool>| {
        let mut events = vec![Event::PointerMoved(pos)];
        if let Some(pressed) = pressed {
            events.push(Event::PointerButton {
                pos,
                pressed,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            });
        }
        update(app, events);
    };
    let click_label = |app: &mut SheetApp, label: &str, nth: usize| {
        for _ in 0..4 {
            update(app, vec![]);
        }
        let mut labels = vec![];
        for shape in update(app, vec![]).shapes {
            tests::collect_text_rects(&[shape.shape], &mut labels);
        }
        let pos = labels
            .iter()
            .filter(|(t, _)| t == label)
            .nth(nth)
            .unwrap_or_else(|| panic!("Missing {label} #{nth}"))
            .1
            .center();
        for pressed in [None, Some(true), Some(false)] {
            pointer(app, pos, pressed);
        }
    };
    // Source, name, category, then the selected series' values.
    click_label(&mut app, pick("拾取", "Pick"), 3);
    assert!(app.dialogs.picking_dialog_range());
    click_label(&mut app, "Q1 Data", 0);
    for _ in 0..3 {
        update(&mut app, vec![]);
    }
    assert_eq!(app.sheet_idx, index);
    let hit = app.interaction.last_grid_hit.as_ref().unwrap();
    let source = app.wb.sheet(index);
    let cell = |r| {
        hit.rect.min
            + hit.header
            + Vec2::new(
                source.cols.pos(1) + 0.5 * source.cols.size(1),
                source.rows.pos(r) + 0.5 * source.rows.size(r),
            )
    };
    let (start, end) = (cell(4), cell(1));
    pointer(&mut app, start, Some(true));
    pointer(&mut app, end, None);
    pointer(&mut app, end, Some(false));
    assert_eq!(app.sel_rect(), (1, 1, 4, 1));
    for pressed in [true, false] {
        update(
            &mut app,
            vec![Event::Key {
                key: egui::Key::Enter,
                physical_key: Some(egui::Key::Enter),
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
    }
    for _ in 0..3 {
        update(&mut app, vec![]);
    }
    assert!(!app.dialogs.picking_dialog_range(), "{}", app.status);
    assert_eq!(app.sheet_idx, 0);
    assert_eq!(app.interaction.selected_chart(), Some(ci));
    assert!(app.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::ChartStudio));
    assert_eq!(app.chart_studio.selected_series, 1);
    let chart = &app.wb.sheet(0).charts[ci];
    assert_eq!(chart.series[0].val_ref, untouched);
    assert_eq!(chart.series[1].val_ref, "'Q1 Data'!$B$2:$B$5");
    assert_eq!(app.undo.depth().0, depth + 1);
}
