#![cfg(test)]
use crate::{SheetApp, test_env::TestEnv, theme};
use eframe::egui::{self, Pos2, Rect, Vec2};
struct Harness {
    ctx: egui::Context,
    app: Box<SheetApp>,
    frame: eframe::Frame,
}

impl Harness {
    fn new() -> Self {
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

    fn run(&mut self, time: f64, events: Vec<egui::Event>) -> egui::FullOutput {
        let Self { ctx, app, frame } = self;
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 760.0))),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| eframe::App::update(app.as_mut(), ctx, frame),
        )
    }
}

#[test]
fn m5p2c_1214_status_and_ribbon_keep_viewport_on_current_cell() {
    let env = TestEnv::new("ocr-cyc08");
    let _lang = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    for (mode, manual) in [
        ("view", false),
        ("view_ribbon", false),
        ("view_mixed", false),
        ("view_status", false),
        ("view_ribbon", true),
        ("view_mixed", true),
        ("view_status", true),
    ] {
        use crate::test_env::FixtureSheets as _;
        let mut h = Harness::new();
        let ctx = h.ctx.clone();
        ctx.enable_accesskit();
        h.app.workspace.has_open_workbook = true;
        h.app.app.autosave = false;
        h.app.app.prefs.autorecover = false;
        h.app.app.prefs.backup_enabled = false;
        h.app.doc.collab.auto_share = false;
        for (r, c, n) in [(1, 0, 121.), (499, 4, 4545.), (500, 4, 4555.)] {
            h.app.wb.fixture_sheet_mut(0).set(
                r,
                c,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(n),
                    formula: None,
                },
            );
        }
        if manual {
            if mode == "view_status" {
                h.app.wb.fixture_sheet_mut(0).page.col_breaks = vec![3];
            } else {
                h.app.wb.fixture_sheet_mut(0).page.row_breaks = vec![35];
            }
        }
        let mut t = 0.;
        let mut step = |h: &mut Harness, events| {
            t += 0.1;
            h.run(t, events)
        };
        let click = |step: &mut dyn FnMut(&mut Harness, Vec<egui::Event>) -> egui::FullOutput,
                     h: &mut Harness,
                     pos| {
            let _ = step(h, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = step(
                    h,
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
            let _ = step(h, vec![]);
        };
        for _ in 0..8 {
            let _ = step(&mut h, vec![]);
        }
        h.app.goto_ref_from_dialog("E500").unwrap();
        let _ = step(&mut h, vec![]);
        let out = step(&mut h, vec![]);
        let dst = if mode == "view" {
            "普通"
        } else {
            "分页预览"
        };
        let position = |out: &egui::FullOutput, dst: &str| {
            out.platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .filter(|(_, n)| n.label() == Some(dst))
                .filter_map(|(_, n)| n.bounds())
                .filter(|b| b.y0 > 690.)
                .map(|b| egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
                .next()
                .unwrap()
        };
        let pos = position(&out, dst);
        let prev = h.app.doc.view.scroll.y;
        if mode == "view_ribbon" {
            h.app.ribbon_action("PageBreakPreview", &ctx);
        } else {
            click(&mut step, &mut h, pos);
        }
        assert!(prev > 1000.0);
        if mode != "view" {
            let _ = step(&mut h, vec![]);
            assert_eq!(h.app.doc.view.view_mode, 2);
            assert!(h.app.doc.view.show_pages);
            if mode == "view_status" {
                let out = step(&mut h, vec![]);
                click(&mut step, &mut h, position(&out, "普通"));
            } else {
                h.app.ribbon_action("NormalView", &ctx);
            }
            let _ = step(&mut h, vec![]);
        }
        assert_eq!(h.app.doc.view.view_mode, 0);
        if manual {
            assert!(
                h.app.doc.view.show_pages,
                "{mode}: manual breaks are draggable"
            );
        } else {
            assert!(!h.app.doc.view.show_pages);
        }
        assert_eq!(h.app.sel, (499, 4));
        if mode == "view" {
            assert!(
                (prev - h.app.doc.view.scroll.y).abs() < 1.0,
                "clicked current view: scroll {prev} -> {}",
                h.app.doc.view.scroll.y
            );
        }
        let y = h.app.wb.sheet(0).rows.pos(499) - h.app.doc.view.scroll.y;
        assert!(
            y >= -0.1 && y < h.app.interaction.last_view.y,
            "{mode} y={y}"
        );
        assert_eq!(h.app.wb.display_cell(0, 499, 4), "4545");
    }
}
