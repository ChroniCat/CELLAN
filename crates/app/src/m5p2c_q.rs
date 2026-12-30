#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1125_drag_selected_foreground_image_keeps_background_shape_fixed() {
    fn ui_frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1024.0, 768.0),
            )),
            ..Default::default()
        };
        input.modifiers = events
            .iter()
            .find_map(|e| match e {
                egui::Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        input.events = events;
        let mut frame = eframe::Frame::_new_kittest();
        let _ = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
    }
    use egui::{Event as E, Pos2, vec2};
    fn base(ctx: &egui::Context) -> Box<SheetApp> {
        let mut a = SheetApp::new_with_context(ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a
    }
    fn ptr(pos: Pos2, pressed: bool) -> E {
        E::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }
    fn cell(a: &SheetApp, r: u32, c: u32) -> Pos2 {
        let h = a.interaction.last_grid_hit.as_ref().unwrap();
        h.rect.min + h.header + vec2(a.wb.sheets[0].cols.pos(c) + 12., a.wb.sheets[0].rows.pos(r) + 9.)
    }
    fn warm(a: &mut SheetApp, ctx: &egui::Context) {
        for _ in 0..3 {
            ui_frame(a, ctx, vec![]);
        }
    }
    fn rect() -> sheetcore::textbox::TextBox {
        sheetcore::textbox::TextBox {
            id: 1,
            kind: sheetcore::textbox::ShapeKind::Rect,
            fill: Some([55, 130, 180]),
            from: (2, 0, 4, 0),
            to: (6, 0, 12, 0),
            name: "矩形1".into(),
            text: "原文".into(),
            ..Default::default()
        }
    }
    fn pic() -> sheetcore::pic::Picture {
        let mut cur = std::io::Cursor::new(vec![]);
        image::RgbaImage::from_pixel(6, 5, image::Rgba([30u8, 140, 100, 255]))
            .write_to(&mut cur, image::ImageFormat::Png)
            .unwrap();
        let data = cur.into_inner();
        sheetcore::pic::Picture {
            rect: (5, 3, 11, 5),
            part: sheetcore::pic_write::memory_part(&data, "png"),
            data: Some(std::sync::Arc::new(data)),
            ext: "png".into(),
            name: "图".into(),
            ..Default::default()
        }
    }
    fn click(a: &mut SheetApp, c: &egui::Context, p: Pos2) {
        for down in [true, false] {
            ui_frame(a, c, vec![E::PointerMoved(p), ptr(p, down)]);
        }
    }
    let env = crate::test_env::TestEnv::new("qcdrag-shape");
    {
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        let path = env.path("behind.xlsx");
        let mut w = sheetcore::Workbook::new_blank();
        w.sheets[0].textboxes.push(rect());
        w.sheets[0].textboxes_dirty = true;
        {
            w.sheets[0].pictures.push(pic());
            w.sheets[0].pictures_dirty = true;
        }
        sheetcore::xlsx::save_atomic(&path, &w).unwrap();
        a.wb = sheetcore::xlsx::load(&path).unwrap();
        warm(&mut a, &ctx);
        let rect_pos = |w: &sheetcore::Workbook| {
            let sh = w.sheet(0);
            sh.textboxes[0].rect_px(&sh.cols, &sh.rows)
        };
        let before = rect_pos(&a.wb);
        let p = cell(&a, 7, 4);
        let q = p + vec2(20., 0.);
        let z = p + vec2(90., 0.);
        {
            click(&mut a, &ctx, p);
        }
        let picture_selected = a.interaction.selected_picture();
        assert_eq!(picture_selected, Some(0));
        let old = a.wb.sheet(0).pictures[0].rect;
        {
            ui_frame(&mut a, &ctx, vec![E::PointerMoved(p)]);
            ui_frame(&mut a, &ctx, vec![ptr(p, true)]);
            ui_frame(&mut a, &ctx, vec![E::PointerMoved(q)]);
            assert!(a.interaction.tb_drag.is_none() && a.interaction.pic_drag.is_some());
            ui_frame(&mut a, &ctx, vec![E::PointerMoved(z)]);
            ui_frame(&mut a, &ctx, vec![E::PointerMoved(z), ptr(z, false)]);
        }
        assert_eq!(rect_pos(&a.wb), before);
        assert_ne!(a.wb.sheet(0).pictures[0].rect, old);
        a.do_undo(false);
        assert_eq!(a.wb.sheet(0).pictures[0].rect, old);
        assert_eq!(rect_pos(&a.wb), before);
    }
}

#[test]
fn m5p2c_q_1537_manual_series_name_survives_refresh_and_reopen() {
    use crate::{SheetApp, i18n, test_env::TestEnv, theme};
    use eframe::egui::{self, Pos2, Rect, Vec2};
    struct Harness {
        ctx: egui::Context,
        app: Box<SheetApp>,
        frame: eframe::Frame,
    }

    impl Harness {
        fn new() -> Self {
            i18n::set_current_lang(i18n::AppLang::ZhCn);
            theme::set_current_theme(theme::AppTheme::Light);
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            Self {
                ctx,
                app,
                frame: eframe::Frame::_new_kittest(),
            }
        }
    }
    use sheetcore::{Cell, Value, charts::ChartKind};
    let env = TestEnv::new("ocr-studio09");
    env.sc("SC_AUTO_SHARE", "0");
    for (n, mode) in ["rename", "rename-free", "apply-name"].into_iter().enumerate() {
        let mut h = Harness::new();
        h.app.workspace.has_open_workbook = true;
        h.app.app.autosave = false;
        h.app.app.prefs.autorecover = false;
        h.app.app.prefs.backup_enabled = false;
        h.app.doc.collab.auto_share = false;
        let sh = h.app.wb.sheet_mut(0);
        for (c, a, b) in [(0, "Revenue", 300.), (3, "Refunds", 12.)] {
            sh.set(
                0,
                c,
                Cell {
                    value: Value::text("Month"),
                    formula: None,
                },
            );
            sh.set(
                0,
                c + 1,
                Cell {
                    value: Value::text(a),
                    formula: None,
                },
            );
            for r in 1..=2 {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: Value::text(if r == 1 { "Jan" } else { "Feb" }),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    c + 1,
                    Cell {
                        value: Value::Number(b * r as f64),
                        formula: None,
                    },
                );
            }
        }
        h.app.sel = (0, 0);
        h.app.sel_end = (2, 1);
        let mut t = 0.;
        let mut draw = |h: &mut Harness, v: Vec<egui::Event>| {
            t += 0.035;
            let modifiers = if let Some(egui::Event::Key { modifiers, .. }) = v.first() {
                *modifiers
            } else {
                egui::Modifiers::NONE
            };
            h.ctx.run(
                egui::RawInput {
                    time: Some(t),
                    modifiers,
                    events: v,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1620., 1000.))),
                    ..Default::default()
                },
                |c| eframe::App::update(h.app.as_mut(), c, &mut h.frame),
            )
        };
        for _ in 0..4 {
            let _ = draw(&mut h, vec![]);
        }
        h.app.open_chart_create_wizard(Some(ChartKind::Column));
        let w = h.app.chart_studio.wizard.take().unwrap();
        let mut c = w.preview_chart;
        let series = &mut c.series[0];
        series.name = "Revenue".to_string();
        assert!(!series.name_ref.is_empty());
        if mode == "rename-free" {
            series.name_ref.clear();
        }
        h.app.insert_chart_in_memory(c);
        h.app.chart_studio.active_tab = crate::chart_ui::ChartStudioTab::Data;
        let texts = |o: &egui::FullOutput| {
            o.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.pos.x > 1280. && t.pos.y > 140. => {
                        Some((t.galley.text().to_owned(), t.pos + t.galley.size() * 0.5))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let find = |o: &egui::FullOutput, label: &str| {
            texts(o)
                .into_iter()
                .filter(|(v, _)| v == label)
                .map(|(_, pos)| pos)
                .last()
        };
        let point = |pos, pressed| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        for _ in 0..10 {
            let _ = draw(&mut h, vec![]);
        }
        let o = draw(&mut h, vec![]);
        let pos = find(&o, "Revenue").expect("series name field");
        let _ = draw(&mut h, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = draw(&mut h, point(pos, pressed));
        }
        for pressed in [true, false] {
            let _ = draw(
                &mut h,
                vec![egui::Event::Key {
                    key: egui::Key::A,
                    physical_key: None,
                    modifiers: egui::Modifiers {
                        command: true,
                        ctrl: true,
                        ..Default::default()
                    },
                    repeat: false,
                    pressed,
                }],
            );
        }
        let _ = draw(&mut h, vec![egui::Event::Text("Net Sales".into())]);
        for pressed in [true, false] {
            let _ = draw(
                &mut h,
                vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    modifiers: egui::Modifiers::NONE,
                    repeat: false,
                    pressed,
                }],
            );
        }
        if mode == "apply-name" {
            let o = draw(&mut h, vec![]);
            let Some(pp) = find(&o, "按引用立即重读数据") else {
                panic!("missing refresh");
            };
            let _ = draw(&mut h, vec![egui::Event::PointerMoved(pp)]);
            for pressed in [true, false] {
                let _ = draw(&mut h, point(pp, pressed));
            }
        }
        for _ in 0..8 {
            let _ = draw(&mut h, vec![]);
        }
        let p = env.path(&format!("studio{n}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &h.app.wb).unwrap();
        let w = sheetcore::xlsx::load(&p).unwrap();
        for wb in [&h.app.wb, &w] {
            let s = &wb.sheet(0).charts[0].series[0];
            assert!(s.name_ref.is_empty(), "{mode} {:?}", s.name_ref);
            assert_eq!(s.name, "Net Sales");
            assert!(!s.val_ref.is_empty());
        }
        if mode == "rename" {
            h.app.do_undo(false);
            let series = &h.app.wb.sheet(0).charts[0].series[0];
            assert_eq!(series.name, "Revenue");
            assert!(!series.name_ref.is_empty());
            h.app.wb.sheet_mut(0).set(
                0,
                1,
                Cell {
                    value: Value::text("Updated"),
                    formula: None,
                },
            );
            assert!(h.app.refresh_chart_data_at(0));
            assert_eq!(h.app.wb.sheet(0).charts[0].series[0].name, "Updated");
        }
    }
}

#[test]
fn m5p2c_q_1543_trendline_switch_names_and_toggles_only_first_series() {
    use crate::{SheetApp, i18n, test_env::TestEnv, theme};
    use eframe::egui::{self, Pos2, Rect, Vec2};
    struct Harness {
        ctx: egui::Context,
        app: Box<SheetApp>,
        frame: eframe::Frame,
    }

    impl Harness {
        fn new() -> Self {
            i18n::set_current_lang(i18n::AppLang::ZhCn);
            theme::set_current_theme(theme::AppTheme::Light);
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            Self {
                ctx,
                app,
                frame: eframe::Frame::_new_kittest(),
            }
        }
    }
    use sheetcore::{Cell, Value, charts::ChartKind};
    let env = TestEnv::new("ocr-trend09");
    env.sc("SC_AUTO_SHARE", "0");
    for (n, mode) in ["second", "first", "both", "none"].into_iter().enumerate() {
        let mut h = Harness::new();
        h.app.workspace.has_open_workbook = true;
        h.app.app.autosave = false;
        h.app.app.prefs.autorecover = false;
        h.app.app.prefs.backup_enabled = false;
        h.app.doc.collab.auto_share = false;
        let sh = h.app.wb.sheet_mut(0);
        for (c, a, b) in [(0, "Revenue", 300.), (3, "Refunds", 12.)] {
            sh.set(
                0,
                c,
                Cell {
                    value: Value::text("Month"),
                    formula: None,
                },
            );
            sh.set(
                0,
                c + 1,
                Cell {
                    value: Value::text(a),
                    formula: None,
                },
            );
            for r in 1..=2 {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: Value::text(if r == 1 { "Jan" } else { "Feb" }),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    c + 1,
                    Cell {
                        value: Value::Number(b * r as f64),
                        formula: None,
                    },
                );
            }
        }
        h.app.sel = (0, 0);
        h.app.sel_end = (2, 1);
        let mut t = 0.;
        let mut draw = |h: &mut Harness, v: Vec<egui::Event>| {
            t += 0.035;
            let modifiers = if let Some(egui::Event::Key { modifiers, .. }) = v.first() {
                *modifiers
            } else {
                egui::Modifiers::NONE
            };
            h.ctx.run(
                egui::RawInput {
                    time: Some(t),
                    modifiers,
                    events: v,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1620., 1600.))),
                    ..Default::default()
                },
                |c| eframe::App::update(h.app.as_mut(), c, &mut h.frame),
            )
        };
        for _ in 0..4 {
            let _ = draw(&mut h, vec![]);
        }
        h.app.open_chart_create_wizard(Some(ChartKind::Column));
        let w = h.app.chart_studio.wizard.take().unwrap();
        let mut c = w.preview_chart;
        let series = &mut c.series[0];
        series.name = "Revenue".to_string();
        {
            let mut q = c.series[0].clone();
            q.name_ref.clear();
            q.name = "Refunds".into();
            q.val_ref = "'Sheet1'!$E$2:$E$3".into();
            q.vals = vec![12., 24.];
            c.series.push(q);
        }
        let tl = sheetcore::charts::Trendline {
            kind: sheetcore::charts::TrendlineKind::Linear,
            show_equation: true,
            show_r2: true,
            ..Default::default()
        };
        if mode == "first" || mode == "both" {
            c.series[0].trendlines.push(tl.clone());
        }
        if mode == "second" || mode == "both" {
            c.series[1].trendlines.push(tl);
        }
        h.app.insert_chart_in_memory(c);
        for _ in 0..5 {
            let _ = draw(&mut h, vec![]);
        }

        h.app
            .open_or_toggle_chart_popover(0, crate::chart_view::ChartSidePopoverKind::Elements, None);
        let locate = |o: &egui::FullOutput| {
            let text = o
                .shapes
                .iter()
                .rev()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if matches!(t.galley.text(), "首系列趋势线" | "回归趋势线") => {
                        Some(t)
                    }
                    _ => None,
                })
                .expect("trendline switch");
            let middle = text.pos + text.galley.size() * 0.5;
            let anchor = egui::pos2(text.pos.x - 14., middle.y);
            let fill = o
                .shapes
                .iter()
                .rev()
                .find_map(|s| match &s.shape {
                    egui::Shape::Rect(r) if r.rect.contains(anchor) && (r.rect.width() - 14.).abs() < 1. => {
                        Some(r.fill)
                    }
                    _ => None,
                })
                .expect("painted check box");
            let pal = theme::palette();
            (
                middle,
                fill == pal.accent || fill == pal.accent_hover,
                text.galley.text() == "首系列趋势线",
            )
        };
        let point = |pos, pressed| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        for _ in 0..10 {
            let _ = draw(&mut h, vec![]);
        }
        let o = draw(&mut h, vec![]);
        let (pos, checked, scoped) = locate(&o);
        let orig = matches!(mode, "first" | "both");
        let first = h.app.wb.sheet(0).charts[0].series[0].trendlines.clone();
        let second = h.app.wb.sheet(0).charts[0].series[1].trendlines.clone();
        let _ = draw(&mut h, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = draw(&mut h, point(pos, pressed));
        }
        for _ in 0..6 {
            let _ = draw(&mut h, vec![]);
        }
        let chart = &h.app.wb.sheet(0).charts[0];
        assert_eq!(checked, orig, "{mode} switch must track first series only");
        assert_eq!(chart.series[0].trendlines.is_empty(), checked);
        assert_eq!(chart.series[1].trendlines, second);
        assert!(scoped, "switch label should identify the target");
        let path = env.path(&format!("trend{n}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &h.app.wb).unwrap();

        let loaded = sheetcore::xlsx::load(&path).unwrap();
        let series = &loaded.sheet(0).charts[0].series;
        assert_eq!(series[1].trendlines.len(), second.len());
        assert_eq!(series[0].trendlines.is_empty(), checked);
        h.app.do_undo(false);
        let series = &h.app.wb.sheet(0).charts[0].series;
        assert_eq!(series[0].trendlines, first);
        assert_eq!(series[1].trendlines, second);
        for present in [!orig, orig] {
            h.app.toggle_selected_chart_trendline();
            let series = &h.app.wb.sheet(0).charts[0].series;
            assert_eq!(!series[0].trendlines.is_empty(), present);
            assert_eq!(series[1].trendlines, second);
        }
    }
}

#[test]
fn m5p2c_q_980_new_glyphs_do_not_reuse_live_uv_ranges() {
    let _env = crate::test_env::TestEnv::new("qcglyph-overflow");
    for dpi in [1., 2.] {
        let f = egui::epaint::Fonts::new(dpi, 2048, font_defs());
        let fid = egui::FontId::new(409. * 4. / 3. / dpi, family_named("default"));
        let text: String = (0x4e00..0x6700u32)
            .filter_map(char::from_u32)
            .step_by(3)
            .take(100)
            .collect();
        let g = f.layout_no_wrap(text.clone(), fid, egui::Color32::BLACK);
        let valid = g.rows[0]
            .glyphs
            .iter()
            .filter(|x| x.uv_rect.min != x.uv_rect.max)
            .collect::<Vec<_>>();
        let mut seen = std::collections::HashSet::new();
        let unique = valid
            .iter()
            .copied()
            .filter(|x| seen.insert((x.uv_rect.min, x.uv_rect.max)))
            .collect::<Vec<_>>();
        let mut overlaps = Vec::new();
        for (i, x) in unique.iter().enumerate() {
            for y in unique.iter().take(i) {
                let r = x.uv_rect;
                let s = y.uv_rect;
                if r.min[0] < s.max[0] && s.min[0] < r.max[0] && r.min[1] < s.max[1] && s.min[1] < r.max[1] {
                    overlaps.push((x.chr, r.min, r.max, y.chr, s.min, s.max));
                }
            }
        }
        assert!(unique.len() > 4);
        assert_eq!(valid.len(), text.chars().count());
        assert_eq!(f.font_atlas_fill_ratio(), 1.);
        f.begin_pass(dpi, 2048);
        assert!(f.font_atlas_fill_ratio() < 0.1);
        let retry = f.layout_no_wrap(
            text.chars().last().unwrap().to_string(),
            egui::FontId::new(409. * 4. / 3. / dpi, family_named("default")),
            egui::Color32::BLACK,
        );
        let retry_uv = retry.rows[0].glyphs[0].uv_rect;
        assert!(retry_uv.max[0] - retry_uv.min[0] > 8);

        let mut atlas = egui::epaint::TextureAtlas::new([1024, 1024]);
        for v in 1..=4 {
            let ((x, y), image) = atlas.allocate((1024, 300));
            assert_eq!(x, 0);
            for p in &mut image.pixels[y * 1024..(y + 300) * 1024] {
                *p = v as f32 / 4.;
            }
        }
        assert_eq!(
            atlas.image().pixels[400 * 1024],
            0.5,
            "second allocation was overwritten"
        );
        assert!(
            overlaps.is_empty(),
            "same-frame UV aliases: {:?}",
            overlaps.first()
        );
    }
}
