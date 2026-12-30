#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_1239_narrow_columns_offer_each_filter_target() {
    let env = TestEnv::new("qvheadind-pivot");
    env.sc("SC_AUTO_SHARE", "0");
    let frame = |a: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1240., 830.),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
            },
        )
    };
    for (wide, grand, col) in [
        (false, false, 1),
        (false, false, 2),
        (true, false, 1),
        (true, false, 2),
        (false, true, 1),
        (false, true, 2),
    ] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut a = report_app(false);
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        assert!(a.net.is_none());
        let sh = a.wb.sheet_mut(0);
        sh.set(0, 0, text("Branch"));
        sh.set(0, 2, text("Region"));
        sh.set(0, 3, text("Month"));
        for r in 1..=if wide { 2 } else { 1 } {
            sh.set(r, 0, text("Main"));
            sh.set(r, 1, number(75. * r as f64));
            sh.set(r, 2, text("South"));
            sh.set(r, 3, text(if r == 1 { "Jan" } else { "Feb" }));
        }
        let p = &mut a.wb.pivots[0];
        let pid = p.id;
        p.options.auto_expand_source = false;
        p.spec.source = (0, 0, if wide { 2 } else { 1 }, 3);
        p.spec.cols = vec![AxisField::plain(2), AxisField::plain(3)];
        p.options.subtotal_pos = sheetcore::pivot_engine::SubtotalPos::Off;
        p.options.report_layout = ReportLayout::Tabular;
        p.options.row_grand_totals = grand;
        p.ensure_ext_synced();
        let done = a.recompute_pivot_by_id_checked(pid, "prepare", false);
        assert!(done);
        a.sel = (4, 0);
        a.sel_end = a.sel;
        for _ in 0..5 {
            let _ = frame(&mut a, &ctx, vec![]);
        }
        let h = a.interaction.last_grid_hit.as_ref().unwrap();
        let (cols, rows) = a.view_axes();
        let btn = (rows.size(0) * 0.72f32).clamp(9., 15.);
        let pt = h.content_rect.min + egui::vec2(cols.pos(col + 1) - btn * 0.68, rows.size(0) * 0.5);
        let hits: Vec<_> = a
            .pivot_ui
            .overlay_hit_rects
            .iter()
            .filter(|r| r.contains(pt))
            .copied()
            .collect();
        let meta = a.wb.pivots[0]
            .last_meta
            .filter_buttons
            .iter()
            .map(|f| (f.label.clone(), f.row, f.col))
            .collect::<Vec<_>>();
        let _ = frame(&mut a, &ctx, vec![egui::Event::PointerMoved(pt)]);
        for pressed in [true, false] {
            let _ = frame(
                &mut a,
                &ctx,
                vec![
                    egui::Event::PointerMoved(pt),
                    egui::Event::PointerButton {
                        pos: pt,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        let expected = if col == 1 { "Region" } else { "Month" };
        assert_eq!(a.wb.display_cell(1, 0, col), expected, "{meta:?}");
        assert!(!hits.is_empty());
        assert_eq!(
            a.pivot_ui.grid_filter.as_ref().unwrap().active_field().field_name,
            expected,
            "{meta:?}"
        );
    }
}

#[test]
fn m5p2d_sync_1472_forward_calc_reference_uses_dependency_graph() {
    use std::time::{Duration, Instant};
    fn fresh() -> (egui::Context, Box<SheetApp>) {
        let ctx = eframe::egui::Context::default();
        let mk = || {
            let mut p = crate::ui_prefs::UiPrefs::default();
            p.user_name = "synthetic".into();
            let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
            app.workspace.detached_canvas = false;
            app
        };

        ctx.set_fonts(crate::font_defs());
        let mut a = mk();
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        assert!(a.net.is_none() && !a.doc.audit.audit_state.tracking_active(&a.wb));
        a.wb.sheets.truncate(1);
        a.wb.sheet_mut(0).name = "Data".into();
        a.wb.sheets.push(Sheet::new("Report"));
        a.sheet_idx = 1;
        (ctx, a)
    }
    fn val(col: u32) -> ValueField {
        ValueField {
            col,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }
    }
    fn spec(last_row: u32, row_col: u32, val_col: u32) -> PivotSpec2 {
        PivotSpec2 {
            source: (0, 0, last_row, val_col),
            rows: vec![AxisField::plain(row_col)],
            cols: vec![],
            values: vec![val(val_col)],
            filters: vec![],
            layout: PivotLayout::default(),
        }
    }
    fn create(a: &mut SheetApp, n: &str, anchor: (u32, u32), spec: PivotSpec2) -> u64 {
        let mut p = PivotTableModel::new(
            n.into(),
            "Data".into(),
            Some(a.wb.sheet(0).identity),
            1,
            anchor,
            spec,
        );
        p.options.auto_refresh = false;
        p.options.auto_expand_source = false;
        p.ensure_ext_synced();
        let id = p.id;
        a.wb.pivots.push(p);
        id
    }
    fn refresh(a: &mut SheetApp, id: u64) {
        assert!(a.recompute_pivot_by_id_checked(id, "seed", false), "{}", a.status);
        settle(a);
    }
    fn settle(a: &mut SheetApp) {
        let until = Instant::now() + Duration::from_secs(25);
        while a.pivot_ui.bg_rx.is_some()
            || a.pivot_ui.bg_filter_pages_rx.is_some()
            || a.pivot_ui.bg_drill_rx.is_some()
            || a.has_pending_save()
        {
            a.poll_pivot_model_bg();
            a.poll_save();
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn source(a: &mut SheetApp, n: u32, different: bool) {
        let s = a.wb.sheet_mut(0);
        for (c, h) in ["Region", "Item", "Amount"].into_iter().enumerate() {
            s.set(0, c as u32, text(h));
        }
        for r in 1..=n {
            s.set(r, 0, text(if r % 2 == 1 { "East" } else { "West" }));
            s.set(r, 1, text(if !different || r % 2 == 1 { "Pen" } else { "Book" }));
            s.set(r, 2, number(if r % 2 == 1 { 100. } else { 200. }));
        }
    }
    fn button(o: &egui::FullOutput, n: &str) -> Option<egui::Pos2> {
        fn walk(s: &egui::Shape, n: &str) -> Option<egui::Pos2> {
            match s {
                egui::Shape::Text(t) if t.galley.text() == n => Some(t.pos + t.galley.size() * 0.5),
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, n)),
                _ => None,
            }
        }
        o.shapes.iter().find_map(|s| walk(&s.shape, n))
    }

    type Paint = fn(&mut SheetApp, &egui::Context);
    fn frame(a: &mut SheetApp, ctx: &egui::Context, paint: Paint, ev: Vec<egui::Event>) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1800., 1300.),
                )),
                events: ev,
                ..Default::default()
            },
            |ctx| paint(a, ctx),
        )
    }
    fn quiet(a: &mut SheetApp, ctx: &egui::Context, paint: Paint) -> egui::FullOutput {
        for _ in 0..5 {
            let _ = frame(a, ctx, paint, vec![]);
        }
        frame(a, ctx, paint, vec![])
    }
    fn mouse(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }
    }
    fn click(a: &mut SheetApp, ctx: &egui::Context, paint: Paint, pos: Pos2) {
        let _ = frame(a, ctx, paint, vec![egui::Event::PointerMoved(pos)]);
        let _ = frame(a, ctx, paint, vec![mouse(pos, true)]);
        let _ = frame(a, ctx, paint, vec![mouse(pos, false)]);
    }
    fn label(a: &mut SheetApp, ctx: &egui::Context, paint: Paint, name: &str, en: &str) -> bool {
        let o = quiet(a, ctx, paint);
        if let Some(pos) = button(&o, name).or_else(|| button(&o, en)) {
            click(a, ctx, paint, pos);
            true
        } else {
            let labels = o
                .shapes
                .iter()
                .filter_map(|e| {
                    if let egui::Shape::Text(t) = &e.shape {
                        Some(t.galley.text())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            println!("miss={name} labels={labels:?}");
            false
        }
    }
    let _env = TestEnv::new("qhpivotai_edit");
    for case in ["forward", "backward", "forward_brackets", "cycle"] {
        let (ctx, mut a) = fresh();
        source(&mut a, 2, false);
        let sh = a.wb.sheet_mut(0);
        sh.set(0, 1, text("2"));
        sh.set(1, 1, number(7.));
        sh.set(2, 1, number(3.));
        let id = create(&mut a, "Sales", (0, 0), spec(2, 0, 2));
        a.wb.pivots[0].options.calc_fields = vec![
            ("First".into(), "Amount+1".into()),
            ("Later".into(), "Amount+3".into()),
        ];
        refresh(&mut a, id);
        if case == "cycle" {
            a.wb.pivots[0].options.calc_fields[1].1 = "First+1".into();
        }
        let (pos, expr, insert) = match case {
            "forward_brackets" => (0, "=2*(Later)", ""),
            "backward" => (1, "=2*", "First"),
            _ => (0, "=2*", "Later"),
        };
        let original = a.wb.pivots[0].options.calc_fields.clone();
        a.open_pivot_calc_field_dialog(id);
        let p = SheetApp::draw_pivot_calc_field_dialog;
        let dlg = a.pivot_ui.calc_field_dialog.as_mut().unwrap();
        dlg.name = original[pos].0.clone();
        dlg.formula = expr.into();
        if !insert.is_empty() {
            assert!(label(&mut a, &ctx, p, insert, insert));
            assert!(label(&mut a, &ctx, p, "插入字段(I)", "Insert Field"));
        }
        let draft = a.pivot_ui.calc_field_dialog.as_ref().unwrap().formula.clone();
        assert_eq!(draft.trim(), format!("{expr}{insert}"));
        assert!(label(&mut a, &ctx, p, "修改(M)", "Modify"));
        if case == "cycle" {
            assert_eq!(a.wb.pivots[0].options.calc_fields, original);
            assert!(a.pivot_ui.calc_field_dialog.as_ref().unwrap().error_msg.is_some());
        } else {
            assert_eq!(
                a.wb.pivots[0].options.calc_fields[pos].1,
                draft.trim_start_matches('=')
            );
        }
    }
}

#[test]
fn m5p2d_sync_1474_calculated_defaults_skip_survivors() {
    let env = TestEnv::new("pivot_generated_names_sync");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = report_app(false);
    let id = a.wb.pivots[0].id;
    let field = crate::i18n::pick("字段", "Field");
    let item = crate::i18n::pick("公式", "Formula");
    let opts = &mut a.wb.pivots[0].options;
    opts.calc_fields = vec![(format!("{field}2"), "Amount+1".into())];
    opts.calc_items = vec![(format!("{item}2"), "North+1".into())];
    let before = opts.clone();
    a.open_pivot_calc_field_dialog(id);
    assert_eq!(
        a.pivot_ui.calc_field_dialog.as_ref().unwrap().name,
        format!("{field}3")
    );
    a.open_pivot_calc_item_dialog(id);
    assert_eq!(
        a.pivot_ui.calc_item_dialog.as_ref().unwrap().name,
        format!("{item}3")
    );
    assert_eq!(a.wb.pivots[0].options.calc_fields, before.calc_fields);
    assert_eq!(a.wb.pivots[0].options.calc_items, before.calc_items);
}

#[test]
fn m5p2d_sync_1582_field_hover_labels_bounded_sample() {
    let env = TestEnv::new("ocr-pfd09-tooltip");
    env.sc("SC_AUTO_SHARE", "0");
    for n in [4000, 4001, 5000] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut a = report_app(false);
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        let id = a.wb.pivots[0].id;
        {
            let sh = &mut a.wb.sheets[0];
            for i in 1..=n {
                sh.set(i, 0, text("North"));
                sh.set(i, 1, number(if i == n { 700000. } else { 10. }));
            }
        }
        let p = &mut a.wb.pivots[0];
        p.spec.source.2 = n;
        p.options.auto_expand_source = false;
        p.ensure_ext_synced();
        a.recompute_pivot_by_id(id, "setup", false);
        a.sel = (1, 1);
        a.sel_end = a.sel;
        a.on_pivot_cell_clicked();
        let mut pos = egui::Pos2::new(5., 5.);
        for i in 0..45 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1440., 960.))),
                    time: Some(i as f64 / 12.),
                    events: vec![egui::Event::PointerMoved(pos)],
                    ..Default::default()
                },
                |ctx| a.draw_pivot_sidebar(ctx),
            );
            let lab = out
                .shapes
                .iter()
                .filter_map(|s| {
                    if let egui::Shape::Text(t) = &s.shape {
                        Some((
                            t.galley.text().to_string(),
                            t.galley.rect.translate(t.pos.to_vec2()).center(),
                        ))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            if let Some((_, loc)) = lab.iter().find(|(s, _)| s == "Amount") {
                pos = *loc;
            }
            if i == 44 {
                let all = lab.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>().join(" ");
                assert!(all.contains("4000/4000"), "{all}");
                assert_eq!(all.contains("抽样") || all.contains("Sample"), n > 4000, "{all}");
                assert!(all.contains(&n.to_string()));
                assert_eq!(
                    a.wb.sheet(1).value(2, 1),
                    Value::Number(700000. + 10. * f64::from(n - 1))
                );
            }
        }
    }
}

#[test]
fn m5p2d_sync_1588_auto_refresh_retries_after_output_clears() {
    let env = TestEnv::new("ocr-unblock09");
    env.sc("SC_AUTO_SHARE", "0");
    for control in [false, true] {
        let mut a = report_app(true);
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        let id = a.wb.pivots[0].id;
        a.wb.sheets[0].set(2, 0, text("South"));
        a.wb.sheets[0].set(2, 1, number(900.));
        if !control {
            a.sel = (3, 1);
            a.sel_end = a.sel;
            a.begin_edit(Some("711".into()));
            let _ = a.commit_edit(None);
        }
        a.tick_pivot_auto_refresh();
        if !control {
            assert_eq!(a.wb.sheet(1).value(3, 1), Value::Number(711.));
            let pending = a.pivot_ui.last_auto_check_rev.get(&id).cloned();
            assert!(pending.is_some());
            for _ in 0..10 {
                a.tick_pivot_auto_refresh();
            }
            assert_eq!(a.pivot_ui.last_auto_check_rev.get(&id), pending.as_ref());
            a.sel = (3, 1);
            a.sel_end = a.sel;
            a.begin_edit(Some(String::new()));
            let _ = a.commit_edit(None);
        }
        for _ in 0..10 {
            a.tick_pivot_auto_refresh();
        }
        assert_eq!(a.wb.sheet(1).value(3, 1), Value::Number(1000.));
    }
}
