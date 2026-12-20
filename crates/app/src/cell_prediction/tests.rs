use crate::{SheetApp, test_env::TestEnv};
use eframe::egui::{self, Event, Key, Modifiers, Pos2, Rect, Vec2};
use sheetcore::{Cell, Value};

const TARGET: (u32, u32) = (8, 0);
const PORTS: [&str; 2] = ["Conakry", "Conakry-Guinea"];

fn put(app: &mut SheetApp, row: u32, text: &str) {
    app.wb.sheet_mut(0).set(
        row,
        0,
        Cell {
            value: Value::Text(text.into()),
            formula: None,
        },
    );
}

fn setup(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    for (row, text) in [(0, PORTS[1]), (1, PORTS[0]), (2, PORTS[0])] {
        put(&mut app, row, text);
    }
    app.sel = TARGET;
    app.sel_end = TARGET;
    for _ in 0..3 {
        frame(&mut app, ctx, vec![]);
    }
    app
}

fn frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<Event>) -> egui::FullOutput {
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
        events,
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
}

fn key(key: Key, pressed: bool) -> Event {
    Event::Key {
        key,
        pressed,
        physical_key: None,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn tap(app: &mut SheetApp, ctx: &egui::Context, k: Key) {
    frame(app, ctx, vec![key(k, true)]);
    frame(app, ctx, vec![key(k, false)]);
}

fn type_c(app: &mut SheetApp, ctx: &egui::Context) {
    frame(app, ctx, vec![key(Key::C, true), Event::Text("c".into())]);
    assert_eq!(app.editing.as_ref().unwrap().buf, "c");
}

#[test]
fn predictive_first_character_keyboard_selection_and_verbatim_commit() {
    let _env = TestEnv::new("prediction-keyboard");
    for (nav, submit, expected, next) in [
        (None, Key::Enter, "c", (9, 0)),
        (Some(Key::ArrowUp), Key::Enter, PORTS[1], (9, 0)),
        (Some(Key::ArrowDown), Key::Tab, PORTS[0], (8, 1)),
    ] {
        let ctx = egui::Context::default();
        let mut app = setup(&ctx);
        type_c(&mut app, &ctx);
        let editor = app.editing.as_ref().unwrap();
        assert_eq!(editor.prediction.items, PORTS);
        assert_eq!(editor.prediction.selected, None);
        if let Some(nav) = nav {
            tap(&mut app, &ctx, nav);
            assert_eq!(app.editing.as_ref().unwrap().buf, "c");
            assert_eq!(app.sel, TARGET);
        }
        assert!(app.wb.sheet(0).input_state(TARGET.0, TARGET.1).is_empty());
        assert!(!app.undo.can_undo());
        tap(&mut app, &ctx, submit);
        assert!(app.editing.is_none());
        assert_eq!(app.sel, next);
        assert_eq!(
            app.wb.sheet(0).value(TARGET.0, TARGET.1).as_str(),
            Some(expected)
        );
    }
}

#[test]
fn predictive_changed_source_or_new_text_cannot_accept_an_old_selection() {
    let _env = TestEnv::new("prediction-stale");
    for change_source in [true, false] {
        let ctx = egui::Context::default();
        let mut app = setup(&ctx);
        type_c(&mut app, &ctx);
        tap(&mut app, &ctx, Key::ArrowUp);
        let editor = app.editing.as_ref().unwrap();
        assert_eq!(
            editor.prediction.items[editor.prediction.selected.unwrap()],
            PORTS[1]
        );
        let expected = if change_source {
            put(&mut app, 0, "Cotonou");
            tap(&mut app, &ctx, Key::Enter);
            "c"
        } else {
            frame(
                &mut app,
                &ctx,
                vec![Event::Text("ot".into()), key(Key::Enter, true)],
            );
            "cot"
        };
        assert!(app.editing.is_none());
        assert_eq!(
            app.wb.sheet(0).value(TARGET.0, TARGET.1).as_str(),
            Some(expected)
        );
    }
}

#[test]
fn predictive_second_row_click_targets_the_editor_cell() {
    let _env = TestEnv::new("prediction-click");
    let ctx = egui::Context::default();
    let mut app = setup(&ctx);
    type_c(&mut app, &ctx);
    let out = frame(&mut app, &ctx, vec![]);
    let area = ctx
        .memory(|m| m.area_rect(egui::Id::new("cell_prediction_popup")))
        .unwrap();
    let position = out
        .shapes
        .iter()
        .find_map(|s| {
            let egui::Shape::Text(text) = &s.shape else {
                return None;
            };
            let middle = text.pos + text.galley.size() * 0.5;
            (text.galley.text() == PORTS[1] && area.contains(middle)).then_some(middle)
        })
        .expect("second port must actually be painted inside the suggestion list");
    frame(&mut app, &ctx, vec![Event::PointerMoved(position)]);
    for pressed in [true, false] {
        frame(
            &mut app,
            &ctx,
            vec![Event::PointerButton {
                pos: position,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: Modifiers::NONE,
            }],
        );
    }
    assert!(app.editing.is_none());
    assert_eq!(app.sel, TARGET, "the grid must not consume the same click");
    assert_eq!(
        app.wb.sheet(0).value(TARGET.0, TARGET.1).as_str(),
        Some(PORTS[1])
    );
}

#[test]
fn predictive_escape_ime_preferences_and_f2() {
    let _env = TestEnv::new("prediction-escape-ime");
    let ctx = egui::Context::default();
    let mut app = setup(&ctx);
    type_c(&mut app, &ctx);
    tap(&mut app, &ctx, Key::Escape);
    let draft = app.editing.as_ref().unwrap();
    assert_eq!(draft.buf, "c");
    assert!(draft.prediction.items.is_empty());
    tap(&mut app, &ctx, Key::Escape);
    assert!(app.editing.is_none());
    assert!(!app.undo.can_undo());

    app.app.prefs.autocomplete = false;
    type_c(&mut app, &ctx);
    assert!(app.editing.as_ref().unwrap().prediction.items.is_empty());
    tap(&mut app, &ctx, Key::Enter);
    assert_eq!(
        app.wb.sheet(0).value(TARGET.0, TARGET.1).as_str(),
        Some("c")
    );
    app.app.prefs.autocomplete = true;
    app.sel = TARGET;
    app.sel_end = TARGET;
    tap(&mut app, &ctx, Key::F2);
    assert_eq!(app.editing.as_ref().unwrap().buf, "c");
    assert!(app.editing.as_ref().unwrap().prediction.items.is_empty());
    tap(&mut app, &ctx, Key::Escape);

    put(&mut app, 3, "宁波港");
    put(&mut app, 4, "宁德港");
    frame(
        &mut app,
        &ctx,
        vec![
            Event::Ime(egui::ImeEvent::Enabled),
            Event::Ime(egui::ImeEvent::Preedit("c".into())),
        ],
    );
    assert!(app.editing.as_ref().unwrap().prediction.items.is_empty());
    tap(&mut app, &ctx, Key::ArrowDown);
    assert_eq!(app.sel, TARGET);
    assert!(app.editing.as_ref().unwrap().ime_composing);
    frame(
        &mut app,
        &ctx,
        vec![
            Event::Ime(egui::ImeEvent::Preedit(String::new())),
            Event::Ime(egui::ImeEvent::Commit("宁".into())),
            Event::Ime(egui::ImeEvent::Disabled),
            key(Key::Enter, true),
        ],
    );
    frame(&mut app, &ctx, vec![key(Key::Enter, false)]);
    let editor = app
        .editing
        .as_ref()
        .expect("IME confirmation must not submit the cell");
    assert_eq!(editor.buf, "宁");
    assert_eq!(editor.prediction.items, ["宁德港", "宁波港"]);
    assert_eq!(
        app.wb.sheet(0).value(TARGET.0, TARGET.1).as_str(),
        Some("c")
    );
}

#[test]
fn predictive_rejected_pick_keeps_draft_and_history_clean() {
    let _env = TestEnv::new("prediction-rejected");
    let ctx = egui::Context::default();
    let mut app = setup(&ctx);
    app.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(TARGET.0, TARGET.1, TARGET.0, TARGET.1)],
        kind: sheetcore::dv::DvKind::Whole,
        op: sheetcore::dv::DvOp::Between,
        f1: "1".into(),
        f2: "10".into(),
        show_error: true,
        error_style: sheetcore::dv::DvStyle::Stop,
        ..Default::default()
    });
    type_c(&mut app, &ctx);
    tap(&mut app, &ctx, Key::ArrowDown);
    tap(&mut app, &ctx, Key::Enter);
    let draft = app
        .editing
        .as_ref()
        .expect("data validation keeps the edit recoverable");
    assert_eq!(draft.buf, PORTS[0]);
    assert!(draft.dv_error.is_some());
    assert!(draft.prediction.items.is_empty());
    assert_eq!(app.sel, TARGET);
    assert!(app.wb.sheet(0).input_state(TARGET.0, TARGET.1).is_empty());
    assert!(!app.undo.can_undo());
}
