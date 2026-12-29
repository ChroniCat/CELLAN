use super::{BatchCloseKind, switch_tab_for_ref};
use crate::{SheetApp, test_env::TestEnv};
use eframe::egui::{self, Event, ImeEvent, PointerButton};
use sheetcore::{Cell, Value, Workbook};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn two_books(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.app.autosave = false;
    app.doc.collab.auto_share = false;
    app.open_in_new_tab(PathBuf::new());
    app.doc.collab.auto_share = false;
    app
}

fn click_tab_close(app: &mut SheetApp, ctx: &egui::Context, uid: u64, button: PointerButton) {
    let draw = |app: &mut SheetApp, events| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 680.0),
            )),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.draw_wps_title_bar(ctx));
    };
    draw(app, vec![]);
    let widget = if button == PointerButton::Middle {
        "wps_doctab"
    } else {
        "wps_doctabx"
    };
    let pos = ctx
        .read_response(egui::Id::new((widget, uid)))
        .unwrap()
        .rect
        .center();
    for pressed in [true, false] {
        draw(
            app,
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
}

#[test]
fn title_close_and_middle_click_commit_first_draft_before_save_prompt() {
    for button in [PointerButton::Primary, PointerButton::Middle] {
        let env = TestEnv::new("close-tab-first-edit");
        let path = env.path("source.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let ctx = egui::Context::default();
        let mut app = two_books(&ctx);
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        let uid = app.doc_uid;
        let sibling = app.tab_uid(0).unwrap();
        app.begin_edit(Some("52".into()));
        assert!(!app.wb.dirty && app.editing.is_some());
        click_tab_close(&mut app, &ctx, uid, button);
        assert_eq!(app.workspace.tabs.len(), 2);
        assert_eq!(app.workspace.tab_close_confirm, Some(uid));
        assert!(app.wb.dirty && app.editing.is_none() && !app.has_pending_save());
        assert_eq!(app.undo.depth().0, 1);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(52.0));
        assert_eq!(
            sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
            Value::Number(10.0)
        );

        let mut raw = egui::RawInput::default();
        raw.events.push(Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        });
        let _ = ctx.run(raw, |ctx| app.tab_close_confirm_dialog(ctx));
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.find_tab_by_uid(uid).is_some() {
            assert!(
                Instant::now() < deadline,
                "save did not close the tab: {}",
                app.status
            );
            app.poll_save();
            app.advance_save_and_exit(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.doc_uid, sibling);
        assert_eq!(
            sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
            Value::Number(52.0)
        );
    }
}

#[test]
fn invalid_draft_blocks_tab_and_batch_close_before_any_sibling_is_removed() {
    use sheetcore::dv::{DataValidation, DvKind, DvStyle};
    for style in [DvStyle::Stop, DvStyle::Warning] {
        let _env = TestEnv::new("close-tab-invalid-draft");
        let ctx = egui::Context::default();
        let mut app = two_books(&ctx);
        let uid = app.doc_uid;
        app.wb.sheets[0].dv.push(DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: DvKind::Whole,
            f1: "1".into(),
            f2: "10".into(),
            error_style: style,
            show_error: true,
            ..Default::default()
        });
        app.begin_edit(Some("99".into()));
        app.request_close_tabs_batch(BatchCloseKind::All);
        assert_eq!(app.workspace.tabs.len(), 2);
        assert!(app.workspace.batch_close_queue.is_empty());
        app.request_close_tab(1);
        assert_eq!(app.doc_uid, uid);
        assert_eq!(app.workspace.tabs.len(), 2);
        assert!(
            app.workspace.tab_close_confirm.is_none()
                && app.workspace.pending_tab_closes.is_empty()
        );
        assert!(!app.wb.dirty && !app.has_pending_save());
        assert_eq!(app.undo.depth().0, 0);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        if style == DvStyle::Warning {
            assert_eq!(app.editor.dv_alert.as_ref().unwrap().buf, "99");
            app.resolve_dv_alert(crate::DvAlertChoice::Secondary);
        }
        assert_eq!(app.editing.as_ref().unwrap().buf, "99");
        app.editing.as_mut().unwrap().buf = "8".into();
        app.request_close_tabs_batch(BatchCloseKind::All);
        assert_eq!(app.workspace.tab_close_confirm, Some(uid));
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(8.0));
        assert_eq!(app.undo.depth().0, 1);
    }
}

#[test]
fn closing_other_tabs_keeps_drafts_bound_to_their_edit_origin() {
    let _env = TestEnv::new("close-tab-edit-owner");
    let ctx = egui::Context::default();
    let mut app = two_books(&ctx);
    let owner = app.doc_uid;
    let other = app.tab_uid(0).unwrap();
    app.begin_edit(Some("52".into()));
    click_tab_close(&mut app, &ctx, other, PointerButton::Middle);
    assert_eq!(app.workspace.tabs.len(), 1);
    assert_eq!(app.doc_uid, owner);
    assert_eq!(app.editing.as_ref().unwrap().buf, "52");
    assert!(!app.wb.dirty && app.workspace.tab_close_confirm.is_none());
    app.cancel_edit();

    app.open_in_new_tab(PathBuf::new());
    app.switch_tab(0);
    // A trailing operator is a formula reference slot. A complete expression
    // would be committed by the tab switch before this close request.
    app.begin_edit(Some("=1+".into()));
    switch_tab_for_ref(&mut *app, 1);
    assert_ne!(app.doc_uid, owner);
    assert_eq!(app.editor.edit_doc_uid, Some(owner));
    app.request_close_tabs_batch(BatchCloseKind::Other(owner));
    assert_eq!(app.workspace.tabs.len(), 1);
    assert_eq!(app.doc_uid, owner);
    assert_eq!(app.editor.edit_doc_uid, Some(owner));
    assert_eq!(app.editing.as_ref().unwrap().buf, "=1+");
    assert!(!app.wb.dirty && app.workspace.tab_close_confirm.is_none());
    app.cancel_edit();

    app.open_in_new_tab(PathBuf::new());
    app.switch_tab(0);
    app.begin_edit(Some("=1+".into()));
    switch_tab_for_ref(&mut *app, 1);
    assert_eq!(app.editor.edit_doc_uid, Some(owner));
    app.editing.as_mut().unwrap().buf.push('2');
    app.request_close_tab(0);
    assert_eq!(app.doc_uid, owner);
    assert_eq!(app.workspace.tab_close_confirm, Some(owner));
    assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some("=1+2"));
    assert_eq!(app.undo.depth().0, 1);
}

#[test]
fn close_waits_for_ime_commit_then_accepts_the_finished_text() {
    let _env = TestEnv::new("close-tab-ime");
    for spot in [crate::EditSpot::Grid, crate::EditSpot::FormulaBar] {
        check_text_close(spot, true);
        check_text_close(spot, false);
    }
}

fn ctrl_w(pressed: bool) -> Event {
    Event::Key {
        key: egui::Key::W,
        physical_key: Some(egui::Key::W),
        pressed,
        repeat: false,
        modifiers: egui::Modifiers::CTRL | egui::Modifiers::COMMAND,
    }
}

fn edit_frame(ctx: &egui::Context, app: &mut SheetApp, events: Vec<Event>) {
    let _ = edit_frame_click(ctx, app, events);
}

fn edit_input(events: Vec<Event>) -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1440.0, 900.0),
        )),
        modifiers: events
            .iter()
            .find_map(|event| match event {
                Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default(),
        events,
        ..Default::default()
    }
}

fn edit_frame_click(
    ctx: &egui::Context,
    app: &mut SheetApp,
    events: Vec<Event>,
) -> Option<egui::Id> {
    let raw = edit_input(events);
    let mut frame = eframe::Frame::_new_kittest();
    let mut clicked = None;
    let _ = ctx.run(raw, |ctx| {
        clicked = clicked.or_else(|| ctx.interaction_snapshot(|s| s.clicked));
        eframe::App::update(app, ctx, &mut frame);
    });
    clicked
}

fn window_close_frame(ctx: &egui::Context, app: &mut SheetApp, events: Vec<Event>) {
    let mut raw = edit_input(events);
    raw.viewports
        .get_mut(&egui::ViewportId::ROOT)
        .unwrap()
        .events
        .push(egui::ViewportEvent::Close);
    let mut frame = eframe::Frame::_new_kittest();
    let output = ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame));
    let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
    assert!(commands.contains(&egui::ViewportCommand::CancelClose));
    assert!(!commands.contains(&egui::ViewportCommand::Close));
}

fn assert_window_draft(app: &SheetApp, uid: u64, expected: &str) {
    assert_eq!(app.doc_uid, uid);
    assert_eq!(app.workspace.tabs.len(), 2);
    assert!(!app.workspace.save_all_before_exit && !app.workspace.prompt_next_dirty_on_exit);
    assert!(
        app.workspace.tab_close_confirm.is_none() && app.workspace.pending_tab_closes.is_empty()
    );
    assert_eq!(app.editor.edit_doc_uid, Some(uid));
    assert_eq!(app.editing.as_ref().unwrap().buf, expected);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert!(!app.wb.dirty && !app.has_pending_save());
    assert_eq!(app.undo.depth().0, 0);
}

fn commit_ni() -> Vec<Event> {
    vec![
        Event::Ime(ImeEvent::Preedit(String::new())),
        Event::Ime(ImeEvent::Commit("你".into())),
        Event::Ime(ImeEvent::Disabled),
    ]
}

#[test]
fn window_close_waits_for_same_frame_text_and_ime() {
    let _env = TestEnv::new("window-close-input");
    for (spot, initial) in [
        (crate::EditSpot::Grid, ""),
        (crate::EditSpot::Grid, "12"),
        (crate::EditSpot::FormulaBar, "12"),
    ] {
        for ime in [false, true] {
            let ctx = egui::Context::default();
            let mut app = two_books(&ctx);
            let uid = app.doc_uid;
            edit_frame(&ctx, &mut app, vec![]);
            edit_frame(&ctx, &mut app, vec![]);
            if spot == crate::EditSpot::FormulaBar {
                app.begin_edit_at(None, spot);
                edit_frame(&ctx, &mut app, vec![]);
            }
            if !initial.is_empty() {
                edit_frame(&ctx, &mut app, vec![Event::Text(initial.into())]);
            }
            let expected = if ime {
                window_close_frame(
                    &ctx,
                    &mut app,
                    vec![
                        Event::Ime(ImeEvent::Enabled),
                        Event::Ime(ImeEvent::Preedit("ni".into())),
                    ],
                );
                assert_window_draft(&app, uid, &format!("{initial}ni"));
                assert!(app.editing.as_ref().unwrap().ime_composing);
                window_close_frame(&ctx, &mut app, vec![]);
                assert_window_draft(&app, uid, &format!("{initial}ni"));
                window_close_frame(&ctx, &mut app, commit_ni());
                assert_window_draft(&app, uid, &format!("{initial}你"));
                assert!(!app.editing.as_ref().unwrap().ime_composing);
                Value::text(format!("{initial}你"))
            } else {
                window_close_frame(&ctx, &mut app, vec![Event::Text("3".into())]);
                assert_window_draft(&app, uid, &format!("{initial}3"));
                Value::Number(if initial.is_empty() { 3.0 } else { 123.0 })
            };
            assert_eq!(app.editing.as_ref().unwrap().spot, spot);
            window_close_frame(&ctx, &mut app, vec![]);
            assert_eq!(app.workspace.tab_close_confirm, Some(uid));
            assert_eq!(app.wb.sheet(0).value(0, 0), expected);
            assert_eq!(app.undo.depth().0, 1);
        }
    }
}

#[test]
fn window_button_preserves_text_on_press_and_release() {
    let _env = TestEnv::new("window-close-button-input");
    for (spot, editor) in [
        (crate::EditSpot::Grid, "grid_edit"),
        (crate::EditSpot::FormulaBar, "fx_edit"),
    ] {
        for (ime, on_press) in [(false, true), (false, false), (true, true), (true, false)] {
            let ctx = egui::Context::default();
            let mut app = two_books(&ctx);
            let uid = app.doc_uid;
            edit_frame(&ctx, &mut app, vec![]);
            edit_frame(&ctx, &mut app, vec![]);
            if spot == crate::EditSpot::FormulaBar {
                app.begin_edit_at(None, spot);
                edit_frame(&ctx, &mut app, vec![]);
            }
            edit_frame(&ctx, &mut app, vec![Event::Text("12".into())]);
            let mut incoming = if ime {
                edit_frame(
                    &ctx,
                    &mut app,
                    vec![
                        Event::Ime(ImeEvent::Enabled),
                        Event::Ime(ImeEvent::Preedit("ni".into())),
                    ],
                );
                assert_window_draft(&app, uid, "12ni");
                commit_ni()
            } else {
                vec![Event::Text("3".into())]
            };
            let button = egui::Id::new(("winbtn", "close"));
            let pos = ctx.viewport(|v| v.prev_pass.widgets.get(button).unwrap().rect.center());
            for pressed in [true, false] {
                let mut events = vec![Event::PointerMoved(pos)];
                if on_press == pressed {
                    events.append(&mut incoming);
                }
                events.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
                let mut frame = eframe::Frame::_new_kittest();
                let output = ctx.run(edit_input(events), |ctx| {
                    eframe::App::update(&mut *app, ctx, &mut frame);
                });
                if pressed {
                    assert!(
                        ctx.read_response(button)
                            .unwrap()
                            .is_pointer_button_down_on()
                    );
                }
                let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
                assert_eq!(commands.contains(&egui::ViewportCommand::Close), !pressed);
                assert!(ctx.memory(|m| m.has_focus(egui::Id::new(editor))));
                if on_press || !pressed {
                    assert_window_draft(&app, uid, if ime { "12你" } else { "123" });
                }
            }
            // eframe delivers the requested root-window close on the following update.
            window_close_frame(&ctx, &mut app, vec![]);
            assert_eq!(app.workspace.tab_close_confirm, Some(uid));
            assert_eq!(
                app.wb.sheet(0).value(0, 0),
                if ime {
                    Value::text("12你")
                } else {
                    Value::Number(123.0)
                }
            );
            assert_eq!(app.undo.depth().0, 1);
        }
    }
}

#[test]
fn resuming_window_exit_keeps_composition_and_rejected_input() {
    use sheetcore::dv::{DataValidation, DvKind, DvStyle};
    for ime in [true, false] {
        let env = TestEnv::new("window-close-save-in-flight");
        let ctx = egui::Context::default();
        let mut app = two_books(&ctx);
        let uid = app.doc_uid;
        if !ime {
            app.wb.sheets[0].dv.push(DataValidation {
                ranges: vec![(0, 0, 0, 0)],
                kind: DvKind::Whole,
                f1: "1".into(),
                f2: "10".into(),
                error_style: DvStyle::Stop,
                show_error: true,
                ..Default::default()
            });
        }
        edit_frame(&ctx, &mut app, vec![]);
        edit_frame(&ctx, &mut app, vec![]);
        let path = env.path("before-close.xlsx");
        let receipt = sheetcore::xlsx::save_atomic_with_receipt(&path, &app.wb).unwrap();
        let done = crate::document_tests::delayed_save(&mut app, path.to_str().unwrap());
        window_close_frame(&ctx, &mut app, vec![]);
        assert!(app.workspace.save_all_before_exit && app.has_pending_save());
        if ime {
            edit_frame(&ctx, &mut app, vec![Event::Text("12".into())]);
            edit_frame(
                &ctx,
                &mut app,
                vec![
                    Event::Ime(ImeEvent::Enabled),
                    Event::Ime(ImeEvent::Preedit("ni".into())),
                ],
            );
        } else {
            edit_frame(&ctx, &mut app, vec![Event::Text("99".into())]);
        }
        assert!(app.workspace.save_all_before_exit && app.has_pending_save());
        done.send(Ok((receipt, None, Duration::ZERO))).unwrap();
        edit_frame(&ctx, &mut app, vec![]);
        let expected = if ime {
            assert_window_draft(&app, uid, "12ni");
            assert!(app.editing.as_ref().unwrap().ime_composing);
            edit_frame(&ctx, &mut app, commit_ni());
            assert_window_draft(&app, uid, "12你");
            Value::text("12你")
        } else {
            assert_window_draft(&app, uid, "99");
            assert!(app.editing.as_ref().unwrap().dv_error.is_some());
            window_close_frame(&ctx, &mut app, vec![]);
            assert_window_draft(&app, uid, "99");
            edit_frame(
                &ctx,
                &mut app,
                vec![Event::Key {
                    key: egui::Key::Backspace,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            assert_window_draft(&app, uid, "9");
            Value::Number(9.0)
        };
        window_close_frame(&ctx, &mut app, vec![]);
        assert_eq!(app.workspace.tab_close_confirm, Some(uid));
        assert_eq!(app.wb.sheet(0).value(0, 0), expected);
        assert_eq!(app.undo.depth().0, 1);
        assert_eq!(
            sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
            Value::Empty
        );
    }
}

fn check_text_close(spot: crate::EditSpot, use_ime: bool) {
    let ctx = egui::Context::default();
    let mut app = two_books(&ctx);
    let uid = app.doc_uid;
    let frame = |app: &mut SheetApp, events| edit_frame(&ctx, app, events);
    frame(&mut app, vec![]);
    frame(&mut app, vec![]);
    if !use_ime {
        app.begin_edit_at(None, spot);
        frame(&mut app, vec![]);
        frame(&mut app, vec![Event::Text("before after".into())]);
        assert_eq!(app.editing.as_ref().unwrap().buf, "before after");
        frame(&mut app, vec![ctrl_w(true)]);
        assert_eq!(app.workspace.tab_close_confirm, Some(uid));
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("before after"));
        assert_eq!(app.undo.depth().0, 1);
        return;
    }
    if spot == crate::EditSpot::FormulaBar {
        app.begin_edit_at(None, spot);
        frame(&mut app, vec![]);
    }
    frame(
        &mut app,
        vec![
            Event::Ime(ImeEvent::Enabled),
            Event::Ime(ImeEvent::Preedit("n".into())),
        ],
    );
    frame(&mut app, vec![Event::Ime(ImeEvent::Preedit("ni".into()))]);
    assert!(app.editing.as_ref().unwrap().spot == spot);
    assert!(app.editing.as_ref().unwrap().ime_composing);
    app.request_close_tabs_batch(BatchCloseKind::All);
    assert!(app.workspace.batch_close_queue.is_empty());
    assert_eq!(app.workspace.tabs.len(), 2);
    app.request_close_tab(1);
    frame(&mut app, vec![ctrl_w(true)]);
    frame(&mut app, vec![ctrl_w(false)]);
    assert_eq!(app.doc_uid, uid);
    assert!(app.editing.as_ref().unwrap().ime_composing);
    assert_eq!(app.editing.as_ref().unwrap().buf, "ni");
    assert!(!app.wb.dirty && app.workspace.tab_close_confirm.is_none());
    assert_eq!(app.undo.depth().0, 0);
    frame(
        &mut app,
        vec![
            Event::Ime(ImeEvent::Preedit(String::new())),
            Event::Ime(ImeEvent::Commit("你".into())),
            Event::Ime(ImeEvent::Disabled),
        ],
    );
    assert!(!app.editing.as_ref().unwrap().ime_composing);
    assert_eq!(app.editing.as_ref().unwrap().buf, "你");
    frame(&mut app, vec![ctrl_w(true)]);
    assert_eq!(app.workspace.tab_close_confirm, Some(uid));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("你"));
    assert_eq!(app.undo.depth().0, 1);
}

#[test]
fn ctrl_w_yields_to_text_and_new_ime_events_in_the_same_frame() {
    let _env = TestEnv::new("close-tab-input-frame");
    for ime in [false, true] {
        for initial in ["", "12"] {
            let ctx = egui::Context::default();
            let mut app = two_books(&ctx);
            let uid = app.doc_uid;
            edit_frame(&ctx, &mut app, vec![]);
            edit_frame(&ctx, &mut app, vec![]);
            if !initial.is_empty() {
                edit_frame(&ctx, &mut app, vec![Event::Text(initial.into())]);
                assert_eq!(app.editing.as_ref().unwrap().buf, initial);
            }
            let incoming = if ime {
                vec![
                    Event::Ime(ImeEvent::Enabled),
                    Event::Ime(ImeEvent::Preedit("ni".into())),
                    ctrl_w(true),
                ]
            } else {
                vec![Event::Text("3".into()), ctrl_w(true)]
            };
            edit_frame(&ctx, &mut app, incoming);
            assert_eq!(app.workspace.tabs.len(), 2);
            assert_eq!(app.doc_uid, uid);
            assert!(!app.wb.dirty && app.workspace.tab_close_confirm.is_none());
            assert_eq!(app.undo.depth().0, 0);
            assert_eq!(
                app.editing.as_ref().unwrap().buf,
                format!("{initial}{}", if ime { "ni" } else { "3" })
            );
            edit_frame(&ctx, &mut app, vec![ctrl_w(false)]);
            let expected = if ime {
                edit_frame(
                    &ctx,
                    &mut app,
                    vec![
                        Event::Ime(ImeEvent::Preedit(String::new())),
                        Event::Ime(ImeEvent::Commit("你".into())),
                        Event::Ime(ImeEvent::Disabled),
                        ctrl_w(true),
                    ],
                );
                assert_eq!(app.editing.as_ref().unwrap().buf, format!("{initial}你"));
                assert!(!app.wb.dirty && app.workspace.tab_close_confirm.is_none());
                edit_frame(&ctx, &mut app, vec![ctrl_w(false)]);
                Value::text(format!("{initial}你"))
            } else {
                Value::Number(if initial.is_empty() { 3.0 } else { 123.0 })
            };
            edit_frame(&ctx, &mut app, vec![ctrl_w(true)]);
            assert_eq!(app.workspace.tab_close_confirm, Some(uid));
            assert_eq!(app.wb.sheet(0).value(0, 0), expected);
            assert_eq!(app.undo.depth().0, 1);
        }
    }
}

#[test]
fn title_buttons_wait_for_text_delivered_on_release() {
    let _env = TestEnv::new("close-tab-release-text");
    check_title_close_input(false, false);
}

#[test]
fn title_buttons_accept_text_delivered_on_press() {
    let _env = TestEnv::new("close-tab-press-text");
    check_title_close_input(true, false);
}

#[test]
fn title_buttons_keep_ime_selection_during_click() {
    let _env = TestEnv::new("close-tab-click-ime");
    check_title_close_input(false, true);
    check_title_close_input(true, true);
}

#[test]
fn close_input_guard_leaves_context_menu_grid_and_tab_selection_alone() {
    let _env = TestEnv::new("close-tab-input-scope");
    for action in ["menu", "cell", "tab"] {
        let ctx = egui::Context::default();
        let mut app = two_books(&ctx);
        let uid = app.doc_uid;
        let other = app.tab_uid(0).unwrap();
        edit_frame(&ctx, &mut app, vec![]);
        edit_frame(&ctx, &mut app, vec![]);
        edit_frame(&ctx, &mut app, vec![Event::Text("12".into())]);
        let editor = egui::Id::new("grid_edit");
        let center = |id| ctx.viewport(|v| v.prev_pass.widgets.get(id).unwrap().rect.center());
        let (pos, button) = match action {
            "menu" => (center(editor), PointerButton::Secondary),
            "tab" => (
                center(egui::Id::new(("wps_doctab", other))),
                PointerButton::Primary,
            ),
            _ => {
                let sheet = app.wb.sheet(0);
                let pos = app.interaction.last_pane
                    + egui::vec2(
                        crate::HEAD_W + sheet.cols.pos(2) + sheet.cols.size(2) * 0.5,
                        crate::HEAD_H + sheet.rows.pos(2) + sheet.rows.size(2) * 0.5,
                    );
                (pos, PointerButton::Primary)
            }
        };
        for pressed in [true, false] {
            edit_frame(
                &ctx,
                &mut app,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert_eq!(app.workspace.tabs.len(), 2);
        assert!(app.workspace.tab_close_confirm.is_none());
        if action == "menu" {
            assert!(crate::ui_kit::text_edit_context_menu_open(&ctx, editor));
            assert_eq!(app.editing.as_ref().unwrap().buf, "12");
            assert!(!app.wb.dirty);
            continue;
        }
        assert!(app.editing.is_none());
        if action == "tab" {
            assert_eq!(app.doc_uid, other);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
            let original = app.find_tab_by_uid(uid).unwrap();
            app.switch_tab(original);
        } else {
            assert_eq!(app.sel, (2, 2));
        }
        assert_eq!(app.doc_uid, uid);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(12.0));
        assert_eq!(app.undo.depth().0, 1);
    }
}

fn check_title_close_input(on_press: bool, ime: bool) {
    for (widget, button) in [
        ("wps_doctabx", PointerButton::Primary),
        ("wps_doctab", PointerButton::Middle),
    ] {
        for (spot, editor) in [
            (crate::EditSpot::Grid, "grid_edit"),
            (crate::EditSpot::FormulaBar, "fx_edit"),
        ] {
            let ctx = egui::Context::default();
            let mut app = two_books(&ctx);
            let uid = app.doc_uid;
            edit_frame(&ctx, &mut app, vec![]);
            edit_frame(&ctx, &mut app, vec![]);
            if spot == crate::EditSpot::FormulaBar {
                app.begin_edit_at(None, spot);
                edit_frame(&ctx, &mut app, vec![]);
            }
            edit_frame(&ctx, &mut app, vec![Event::Text("12".into())]);
            let editor_id = egui::Id::new(editor);
            assert!(
                ctx.memory(|m| m.has_focus(editor_id)),
                "{widget} {editor} input"
            );
            assert_eq!(app.editing.as_ref().unwrap().buf, "12");
            if ime {
                edit_frame(
                    &ctx,
                    &mut app,
                    vec![
                        Event::Ime(ImeEvent::Enabled),
                        Event::Ime(ImeEvent::Preedit("ni".into())),
                    ],
                );
                assert!(app.editing.as_ref().unwrap().ime_composing);
                assert_eq!(app.editing.as_ref().unwrap().buf, "12ni");
            }
            let target = egui::Id::new((widget, uid));
            // After end_pass the last painted widgets live in prev_pass. On
            // entering edit mode the tab grew to fit its editing indicator.
            let pos = ctx.viewport(|v| v.prev_pass.widgets.get(target).unwrap().rect.center());
            let click = |pressed| Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let mut pending = if ime {
                vec![
                    Event::Ime(ImeEvent::Preedit(String::new())),
                    Event::Ime(ImeEvent::Commit("你".into())),
                    Event::Ime(ImeEvent::Disabled),
                ]
            } else {
                vec![Event::Text("3".into())]
            };
            let mut down = vec![Event::PointerMoved(pos)];
            if on_press {
                down.append(&mut pending);
            }
            down.push(click(true));
            edit_frame(&ctx, &mut app, down);
            assert!(
                ctx.read_response(target)
                    .unwrap()
                    .is_pointer_button_down_on(),
                "{widget} {editor} did not receive the press at {pos:?}"
            );
            assert!(
                ctx.memory(|m| m.has_focus(editor_id)),
                "{widget} {editor} press"
            );
            let expected = if ime { "12你" } else { "123" };
            if on_press {
                assert_eq!(
                    app.editing.as_ref().unwrap().buf,
                    expected,
                    "{widget} {editor} press"
                );
            }
            assert!(!app.wb.dirty && app.workspace.tab_close_confirm.is_none());
            assert_eq!(app.undo.depth().0, 0);
            pending.push(click(false));
            let clicked = edit_frame_click(&ctx, &mut app, pending);
            assert_eq!(clicked, Some(target), "{widget} {editor} release");
            if !on_press {
                assert!(
                    ctx.memory(|m| m.has_focus(editor_id)),
                    "{widget} {editor} release"
                );
                assert_eq!(
                    app.editing.as_ref().unwrap().buf,
                    expected,
                    "{widget} {editor}"
                );
                assert!(!app.wb.dirty && app.workspace.tab_close_confirm.is_none());
                assert_eq!(app.undo.depth().0, 0);
                edit_frame(&ctx, &mut app, vec![ctrl_w(true)]);
            }
            assert_eq!(app.workspace.tab_close_confirm, Some(uid));
            assert_eq!(
                app.wb.sheet(0).value(0, 0),
                if ime {
                    Value::text("12你")
                } else {
                    Value::Number(123.0)
                }
            );
            assert_eq!(app.undo.depth().0, 1);
        }
    }
}

fn o07_first_file(ctx: &egui::Context, path: &std::path::Path) -> (Box<SheetApp>, impl FnOnce() + use<>) {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a.app.prefs.backup_enabled = false;
    a.app.prefs.user_name = "对照".into();
    a.app.my_name = a.app.prefs.user_name.clone();
    a.app.prefs.name_onboarded = true;
    sheetcore::xlsx::save_atomic(path, &a.wb).unwrap();
    a.wb = sheetcore::xlsx::load(path).unwrap();
    for _ in 0..2 { edit_frame(ctx, &mut a, vec![]); }
    a.sel = (1, 0);
    a.sel_end = a.sel;
    a.begin_edit(Some("9".into()));
    assert!(a.commit_edit(None));
    a.sel = (0, 0);
    a.sel_end = a.sel;
    a.save(false);
    let (tx, rx) = std::sync::mpsc::channel();
    let slot = &mut a.tasks.saving.as_mut().expect("must start actual save").rx;
    let old = std::mem::replace(slot, rx).recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(old.is_ok());
    assert_eq!(sheetcore::xlsx::load(path).unwrap().sheet(0).value(1, 0), Value::Number(9.));
    (a, move || assert!(tx.send(old).is_ok()))
}

#[test]
fn o07_tab_wait_does_not_finish_each_character_of_one_later_edit() {
    let env = TestEnv::new("o07-tab-during-save");
    env.sc("SC_AUTO_SHARE", "0");
    for (case, events, expected) in [
        ("open", vec!["1","2"], Value::Number(12.)),
        ("single", vec!["12"], Value::Number(12.)),
        ("split", vec!["1","2"], Value::Number(12.)),
        ("receipt_on_second", vec!["1","2"], Value::Number(12.)),
        ("letters", vec!["A","B"], Value::text("AB")),
    ] {
        let ctx = egui::Context::default();
        let path = env.path(&format!("tab-{case}.xlsx"));
        let (mut a, release) = o07_first_file(&ctx, &path);
        let mut release=Some(release);
        let doc = a.doc_uid;
        let before = a.undo.depth();
        if case != "open" {
            a.ribbon_action("CloseTab", &ctx);
            assert!(a.workspace.pending_tab_closes.contains(&doc));
        }
        let mut wanted = String::new();
        for (index, part) in events.into_iter().enumerate() {
            wanted.push_str(part);
            let last_receipt = case=="receipt_on_second" && index==1;
            if last_receipt { release.take().unwrap()(); }
            edit_frame(&ctx, &mut a, vec![Event::Text(part.into())]);
            // 此分支允许同帧或下一帧完成；最终完整落盘仍须验证。
            if last_receipt { continue; }
            assert_eq!(a.doc_uid, doc);
            assert!(a.tasks.saving.is_some());
            assert_eq!(a.editing.as_ref().map(|e|e.buf.as_str()), Some(wanted.as_str()), "{case}");
            assert_eq!(a.undo.depth(), before, "{case}");
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Empty, "{case}");
        }
        if let Some(release) = release { release(); }
        let deadline = Instant::now()+Duration::from_secs(20);
        loop {
            edit_frame(&ctx, &mut a, vec![]);
            assert!(Instant::now()<deadline, "{case}: {}", a.status);
            if case=="open" && !a.has_pending_save() {
                assert_eq!(a.editing.as_ref().unwrap().buf,"12");
                assert!(a.commit_edit(None));
                assert_eq!(a.undo.depth().0, before.0+1);
                assert_eq!(a.wb.sheet(0).value(0, 0), expected);
                break;
            }
            if case!="open" && !a.has_pending_save() && a.workspace.pending_tab_closes.is_empty() {
                assert!(!a.workspace.has_open_workbook || a.doc_uid!=doc, "{case}: {}",a.status);
                break;
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        let disk = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(disk.sheet(0).value(1,0),Value::Number(9.));
        assert_eq!(disk.sheet(0).value(0,0),if case=="open" { Value::Empty } else { expected });
    }
}

#[test]
fn o07_save_all_queues_new_version_while_the_original_receipt_is_pending() {
    let env=TestEnv::new("o07-all-during-save");
    env.sc("SC_AUTO_SHARE","0");
    for (all,park) in [(false,false),(true,false),(true,true)] {
        let ctx=egui::Context::default();
        let path=env.path(&format!("all-{all}-{park}.xlsx"));
        let (mut a,release)=o07_first_file(&ctx,&path);
        let source=a.doc_uid;
        a.sel=(1,0);
        a.sel_end=a.sel;
        a.begin_edit(Some("22".into()));
        assert!(a.commit_edit(None));
        let depth=a.undo.depth();
        assert!(a.wb.dirty);
        if park { a.open_in_new_tab(PathBuf::new()); }
        let foreground=a.doc_uid;
        assert_eq!(park, foreground!=source);
        if all { a.save_all_open_tabs(); } else { a.save(false); }
        assert_eq!(a.doc_uid,foreground);
        assert!(!a.status.contains("工作簿均已保存") && !a.status.contains("already saved"), "{}",a.status);
        assert!(!super::can_manual_restart_after_update(&*a));
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(1,0),Value::Number(9.));
        release();
        let deadline=Instant::now()+Duration::from_secs(20);
        loop {
            edit_frame(&ctx,&mut a,vec![]);
            assert_eq!(a.doc_uid,foreground);
            let slot=a.find_tab_by_uid(source).unwrap();
            let (dirty,queued)=match &a.workspace.tabs[slot] {
                crate::TabSlot::Active=>(a.wb.dirty,a.tasks.manual_save_queued),
                crate::TabSlot::Parked(doc)=>(doc.core.wb.dirty,doc.core.tasks.manual_save_queued),
            };
            if !a.has_pending_save() && !queued {
                assert!(!dirty, "old receipt did not schedule second save: {}",a.status);
                break;
            }
            assert!(Instant::now()<deadline,"{}",a.status);
            std::thread::sleep(Duration::from_millis(3));
        }
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(1,0), Value::Number(22.));
        if park { a.switch_tab(a.find_tab_by_uid(source).unwrap()); }
        assert_eq!(a.undo.depth(),depth);
        assert_eq!(a.wb.sheet(0).value(1,0),Value::Number(22.));
    }
}
