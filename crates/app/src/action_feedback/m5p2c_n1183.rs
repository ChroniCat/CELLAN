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
fn m5p2c_1183_formula_bar_and_grid_replace_selected_text_on_alt_enter() {
    let env = TestEnv::new("alt-enter-selection");
    let _lang = env.chinese_controls();
    let ctrl = egui::Modifiers {
        command: true,
        ctrl: true,
        ..Default::default()
    };
    let none = egui::Modifiers::NONE;
    let alt = egui::Modifiers::ALT;
    for grid in [false, true] {
        for mode in ["select", "tail"] {
            let mut h = Harness::new();
            h.app.workspace.has_open_workbook = true;
            h.app.app.autosave = false;
            h.app.app.prefs.autorecover = false;
            h.app.app.prefs.backup_enabled = false;
            h.app.doc.collab.auto_share = false;
            h.app.app.prefs.autocomplete = false;
            for j in 0..5 {
                let _ = h.run(1. + j as f64 * 0.1, vec![]);
            }
            let init = "测试账本";
            h.app.sel = (0, 0);
            h.app.sel_end = (1, 0);
            h.app.begin_edit_at(
                Some(init.into()),
                if grid {
                    crate::EditSpot::Grid
                } else {
                    crate::EditSpot::FormulaBar
                },
            );
            let mut time = 2.;
            let key = |key, modifiers| egui::Event::Key {
                key,
                pressed: true,
                physical_key: None,
                modifiers,
                repeat: false,
            };
            let mut step = |events, modifiers| {
                time += 0.05;
                let _ = h.ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280., 760.))),
                        time: Some(time),
                        modifiers,
                        events,
                        ..Default::default()
                    },
                    |ctx| eframe::App::update(h.app.as_mut(), ctx, &mut h.frame),
                );
                (
                    h.app
                        .editing
                        .as_ref()
                        .map(|e| (e.buf.clone(), e.caret, e.text_selection)),
                    h.app.wb.display_cell(0, 0, 0),
                    h.app.wb.display_cell(0, 1, 0),
                    h.app.sel,
                    h.app.status.clone(),
                )
            };
            let _ = step(vec![], none);
            let _ = step(vec![], none);

            let selected = mode == "select";
            if selected {
                let before = step(vec![key(egui::Key::A, ctrl)], ctrl);
                assert_eq!(before.0.unwrap().2, Some((0, 4)));
            }
            let _ = step(vec![key(egui::Key::Enter, alt)], alt);
            let after = step(vec![], none).0.unwrap();
            let expected = if selected { "\n" } else { "测试账本\n" };
            assert_eq!(after.0, expected, "{mode} grid={grid}");
            assert_eq!(after.1, expected.chars().count());
            assert!(after.2.is_none());
            let _ = step(vec![key(egui::Key::Enter, none)], none);
            let _ = step(vec![], none);
            let f = env.path(&format!("alt-enter-{grid}-{mode}.xlsx"));
            sheetcore::xlsx::save_atomic(&f, &h.app.wb).unwrap();
            let reopened = sheetcore::xlsx::load(&f).unwrap();
            assert_eq!(reopened.display_cell(0, 0, 0), expected);
        }
    }

    for selection in [(1, 3), (3, 1)] {
        use sheetcore::richtext::RichRun;
        let mut h = Harness::new();
        h.app.workspace.has_open_workbook = true;
        h.app.app.autosave = false;
        h.app.doc.collab.auto_share = false;
        for i in 0..5 {
            let _ = h.run(1.0 + i as f64 * 0.1, vec![]);
        }
        h.app
            .begin_edit_at(Some("甲本期乙".into()), crate::EditSpot::FormulaBar);
        let _ = h.run(2., vec![]);
        let _ = h.run(2.1, vec![]);
        let edit = h.app.editing.as_mut().unwrap();
        *edit.rich.borrow_mut() = Some(vec![
            RichRun {
                bold: true,
                ..RichRun::plain("甲")
            },
            RichRun::plain("本期"),
            RichRun {
                italic: true,
                ..RichRun::plain("乙")
            },
        ]);
        edit.selection_override = Some(selection);
        let _ = h.run(2.2, vec![]);
        let edit = h.app.editing.as_ref().unwrap();
        assert_eq!(edit.text_selection, Some((1, 3)), "{selection:?}");
        let _ = h.run(
            2.3,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                modifiers: egui::Modifiers::ALT,
                pressed: true,
                repeat: false,
            }],
        );
        let _ = h.run(2.4, vec![]);
        let edit = h.app.editing.as_ref().unwrap();
        assert_eq!(edit.buf, "甲\n乙");
        assert_eq!(edit.caret, 2);
        assert_eq!(edit.text_selection, None);
        {
            let runs = edit.rich.borrow();
            let runs = runs.as_ref().unwrap();
            assert_eq!(
                runs.iter().map(|r| r.text.as_str()).collect::<String>(),
                edit.buf
            );
            assert!(runs.first().unwrap().bold);
            assert!(runs.last().unwrap().italic);
        }
        let _ = h.run(
            2.5,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                modifiers: egui::Modifiers::NONE,
                pressed: true,
                repeat: false,
            }],
        );
        let _ = h.run(2.6, vec![]);
        assert!(h.app.editing.is_none());
        let file = env.path(&format!("inline-{}.xlsx", selection.0));
        sheetcore::xlsx::save_atomic(&file, &h.app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&file).unwrap();
        assert_eq!(
            reopened.sheet(0).value(0, 0),
            sheetcore::Value::text("甲\n乙")
        );
        let kept = &reopened.sheet(0).rich[&(0, 0)];
        assert!(kept.first().unwrap().bold && kept.last().unwrap().italic);
        if selection.0 == 3 {
            env.retain_xlsx("n1183-alt-enter", &file);
        }
        h.app.do_undo(false);
        assert_eq!(h.app.wb.sheet(0).value(0, 0), sheetcore::Value::Empty);
        h.app.do_undo(true);
        assert_eq!(
            h.app.wb.sheet(0).value(0, 0),
            sheetcore::Value::text("甲\n乙")
        );
    }
}
