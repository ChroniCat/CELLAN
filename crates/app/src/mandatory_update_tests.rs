#![cfg(test)]
use super::*;
use crate::{SheetApp, frame_pipeline::FramePipelineHost};
use crate::{UpdateWorkerMsg, test_env::TestEnv};
use egui::{Event, Key, Modifiers, RawInput, accesskit::Role};

fn peer(env: &TestEnv) -> update::AvailableUpdate {
    let key = update::cng::TestKeyPair::generate();
    env.sc("SC_UPDATE_PUBKEY", &key.pubkey_hex);
    let (manifest, _) = update::make_test_signed_release(&key, "99.2", b"MZ", "Test");
    update::AvailableUpdate {
        manifest,
        source: update::UpdateSource::CollabPeer {
            peer_site: 2,
            peer_name: "peer".into(),
        },
    }
}

fn frame(
    app: &mut impl FramePipelineHost,
    ctx: &egui::Context,
    input: RawInput,
) -> egui::FullOutput {
    ctx.run(
        RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(980., 720.),
            )),
            ..input
        },
        |ctx| crate::frame_pipeline::run_frame(app, ctx, None),
    )
}

fn click(app: &mut impl FramePipelineHost, ctx: &egui::Context, label: &str) {
    for _ in 0..3 {
        let _ = frame(app, ctx, RawInput::default());
    }
    let out = frame(app, ctx, RawInput::default());
    let tree = out.platform_output.accesskit_update.unwrap();
    let buttons = tree
        .nodes
        .iter()
        .map(|(_, n)| n)
        .filter(|n| n.role() == Role::Button);
    let button = buttons
        .clone()
        .find(|n| n.label() == Some(label))
        .unwrap_or_else(|| {
            panic!(
                "missing {label} among {:?}",
                buttons.filter_map(|n| n.label()).collect::<Vec<_>>()
            )
        });
    let b = button.bounds().unwrap();
    let pos = egui::pos2(((b.x0 + b.x1) / 2.) as f32, ((b.y0 + b.y1) / 2.) as f32);
    for pressed in [true, false] {
        let _ = frame(
            app,
            ctx,
            RawInput {
                events: vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
        );
    }
}

fn key(key: Key, modifiers: Modifiers) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

#[test]
fn locks_real_frame_before_input_and_requires_explicit_update_click() {
    let env = TestEnv::new("mandatory-update-frame");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let tabs = app.workspace.tabs.len();
    let file = env.path("drop.csv");
    std::fs::write(&file, "unwanted,input").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    app.app.update_ui.rx = Some(rx);
    tx.send(UpdateWorkerMsg::CheckDone {
        manual: false,
        result: Ok(Some(peer(&env))),
    })
    .unwrap();
    let _ = frame(
        &mut *app,
        &ctx,
        RawInput {
            events: vec![
                key(Key::Enter, Modifiers::NONE),
                key(Key::N, Modifiers::COMMAND),
            ],
            dropped_files: vec![egui::DroppedFile {
                path: Some(file),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    assert!(app.app.update_ui.required());
    app.app.update_ui.dialog_open = false;
    for ev in [
        key(Key::Escape, Modifiers::NONE),
        key(Key::N, Modifiers::COMMAND),
        Event::Text("bypass".into()),
    ] {
        let _ = frame(
            &mut *app,
            &ctx,
            RawInput {
                events: vec![ev],
                ..Default::default()
            },
        );
    }
    assert_eq!(app.workspace.tabs.len(), tabs);
    assert!(app.editing.is_none() && !app.wb.dirty);
    assert!(!app.app.update_ui.downloading && app.app.update_ui.error.is_none());
    // No session is connected. An explicit click must start the attempt and keep the failure locked.
    click(&mut *app, &ctx, tr("立即更新", "Update now"));
    assert!(app.app.update_ui.error.is_some());
    assert!(app.app.update_ui.required());
    click(&mut *app, &ctx, tr("重试更新", "Retry update"));
    assert!(app.app.update_ui.required() && !app.app.update_ui.downloading);

    app.app.update_ui.downloading = true;
    let mut close = RawInput::default();
    close
        .viewports
        .get_mut(&egui::ViewportId::ROOT)
        .unwrap()
        .events
        .push(egui::ViewportEvent::Close);
    let out = frame(&mut *app, &ctx, close);
    assert!(
        out.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::CancelClose)
    );
}

#[test]
fn protects_pending_input_and_saves_before_restart_without_unlocking() {
    let env = TestEnv::new("mandatory-update-save");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let path = env.path("draft.xlsx");
    app.wb.path = Some(path.clone());
    app.begin_edit(Some("123".into()));
    app.app.update_ui.installed_ready_version = Some("99.2".into());
    assert!(!app.can_manual_restart_after_update());
    click(&mut *app, &ctx, tr("确认输入", "Confirm input"));
    assert!(app.editing.is_none() && app.wb.dirty);
    assert!(!app.can_manual_restart_after_update());
    app.doc.collab.delegated_save_pending =
        Some((app.doc_uid, Instant::now() - Duration::from_secs(9)));
    let _ = frame(&mut *app, &ctx, RawInput::default());
    assert!(app.doc.collab.delegated_save_pending.is_none() && app.wb.dirty);
    click(&mut *app, &ctx, tr("保存更改", "Save changes"));
    let limit = Instant::now() + Duration::from_secs(12);
    while !app.can_manual_restart_after_update() && Instant::now() < limit {
        let _ = frame(&mut *app, &ctx, RawInput::default());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(app.can_manual_restart_after_update(), "{}", app.status);
    assert!(app.app.update_ui.required());
    assert!(path.is_file());
    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::Value::Number(123.));
}

#[test]
fn only_current_peer_attempt_can_start_install_and_timeout_allows_retry() {
    let env = TestEnv::new("mandatory-update-peer");
    let mut ui = UpdateUiState::default();
    let offer = peer(&env);
    let mut legacy = offer.clone();
    legacy.source = update::UpdateSource::LegacyNoticeOnly {
        exe_path: env.path("unsigned.exe"),
    };
    assert!(!ui.offer(legacy, None));
    let mut forged = offer.clone();
    forged.manifest.notes.push_str("tampered");
    assert!(!ui.offer(forged, None) && !ui.required());
    assert!(update::required_manifest().is_none());
    let mut old = offer.clone();
    old.manifest.version = update::VERSION.into();
    assert!(!ui.offer(old, None) && !ui.required());
    assert!(ui.offer(offer.clone(), Some(123)));
    assert!(!ui.begin_peer_install(123, 1, "99.2"));
    let now = Instant::now();
    ui.downloading = true;
    ui.peer_transfer = Some((1, now));
    assert!(!ui.offer(offer.clone(), Some(321)));
    assert_eq!(
        ui.check_peer_timeout(now + Duration::from_secs(60)),
        Some(1)
    );
    assert!(!ui.downloading && ui.required() && ui.error.is_some());
    ui.downloading = true;
    ui.peer_transfer = Some((2, now));
    assert!(!ui.begin_peer_install(123, 1, "99.2"));
    assert!(!ui.begin_peer_install(321, 2, "99.2"));
    assert!(!ui.begin_peer_install(123, 2, "99.1"));
    assert!(ui.begin_peer_install(123, 2, "99.2"));
    assert!(!ui.begin_peer_install(123, 2, "99.2"));
    assert_eq!(ui.check_peer_timeout(now + Duration::from_secs(120)), None);
    assert!(ui.downloading && ui.required());
}
