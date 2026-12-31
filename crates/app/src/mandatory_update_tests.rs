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
fn update_prompt_does_not_save_a_cancelled_idle_candidate() {
    use egui::ImeEvent;
    use sheetcore::{Cell, Value};
    let env = TestEnv::new("update-candidate");
    env.sc("SC_AUTO_SHARE", "0");
    for commit in [false, true] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(55.0), formula: None });
        let input = |app: &mut SheetApp, events| {
            let _ = frame(app, &ctx, RawInput { events, ..Default::default() });
        };
        for _ in 0..3 {
            input(&mut app, vec![]);
        }
        input(&mut app, vec![Event::Ime(ImeEvent::Enabled), Event::Ime(ImeEvent::Preedit("shui".into()))]);
        assert!(app.editing.as_ref().unwrap().ime_composing);
        let mut events = vec![Event::Ime(ImeEvent::Preedit(String::new()))];
        if commit {
            events.push(Event::Ime(ImeEvent::Commit("税".into())));
        }
        events.push(Event::Ime(ImeEvent::Disabled));
        app.app.update_ui.installed_ready_version = Some("99.2".into());
        input(&mut app, events);
        assert_eq!(app.undo.depth(), (0, 0));
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(55.0));
        if commit {
            assert_eq!(app.editing.as_ref().unwrap().buf, "税");
            click(&mut *app, &ctx, tr("确认输入", "Confirm input"));
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("税"));
            assert_eq!(app.undo.depth(), (1, 0));
        }
        assert!(app.editing.is_none());
    }
}

#[test]
fn update_prompt_preserves_the_last_grid_text_or_ime_commit_before_saving() {
    use egui::ImeEvent;
    let env = TestEnv::new("update-last-grid-input");
    env.sc("SC_AUTO_SHARE", "0");
    for (ime, bold) in [(false, false), (true, false), (false, true)] {
        for together in [false, true] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let path = env.path(&format!("draft-{ime}-{bold}-{together}.xlsx"));
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.app.autosave = false;
            app.app.prefs.autorecover = false;
            app.app.prefs.backup_enabled = false;
            app.doc.collab.auto_share = false;
            app.wb.path = Some(path.clone());
            let input = |app: &mut SheetApp, events| {
                let _ = frame(app, &ctx, RawInput { events, ..Default::default() });
            };
            for _ in 0..3 {
                input(&mut app, vec![]);
            }
            input(&mut app, vec![Event::Text("12".into())]);
            input(&mut app, vec![]);
            let (last, draft, expected) = if bold {
                app.ribbon_action("Bold", &ctx);
                assert!(app.editing.as_ref().unwrap().typing_style.as_ref().unwrap().bold);
                (Event::Text("元".into()), "12元", sheetcore::Value::text("12元"))
            } else if ime {
                input(&mut app, vec![
                    Event::Ime(ImeEvent::Enabled),
                    Event::Ime(ImeEvent::Preedit("ren".into())),
                ]);
                assert_eq!(app.editing.as_ref().unwrap().buf, "12ren");
                (Event::Ime(ImeEvent::Commit("人".into())), "12人", sheetcore::Value::text("12人"))
            } else {
                assert_eq!(app.editing.as_ref().unwrap().buf, "12");
                (Event::Text("3".into()), "123", sheetcore::Value::Number(123.0))
            };
            assert!(ctx.memory(|m| m.focused().is_some()));
            let mut events = vec![last];
            if !together {
                input(&mut app, std::mem::take(&mut events));
            }
            // Only the UI transition is injected. No update check, download or restart.
            app.app.update_ui.installed_ready_version = Some("99.2".into());
            input(&mut app, events);
            assert!(app.app.update_ui.required());
            assert_eq!(app.editing.as_ref().unwrap().buf, draft, "ime={ime}, together={together}");
            input(&mut app, vec![Event::Text("9".into())]);
            assert_eq!(app.editing.as_ref().unwrap().buf, draft);
            assert_eq!(app.undo.depth(), (0, 0));
            assert!(app.wb.sheet(0).value(0, 0).is_empty());
            click(&mut *app, &ctx, tr("确认输入", "Confirm input"));
            assert!(app.editing.is_none() && app.wb.dirty);
            assert_eq!(app.undo.depth(), (1, 0));
            assert_eq!(app.wb.sheet(0).value(0, 0), expected);
            click(&mut *app, &ctx, tr("保存更改", "Save changes"));
            let deadline = Instant::now() + Duration::from_secs(12);
            while !app.can_manual_restart_after_update() {
                assert!(Instant::now() < deadline, "{}", app.status);
                input(&mut app, vec![]);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(app.app.update_ui.required() && !app.wb.dirty);
            let disk = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(disk.sheet(0).value(0, 0), expected);
            if bold {
                let runs = disk.sheet(0).rich.get(&(0, 0)).expect("rich text");
                assert!(runs.iter().any(|run| run.bold && run.text == "元"));
                assert!(runs.iter().any(|run| !run.bold && run.text == "12"));
            }
        }
    }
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
    assert!(ui.can_cancel_download());
    ui.installing = true;
    assert!(!ui.can_cancel_download(), "replacing the program file can no longer be stopped");
    ui.installing = false;
    ui.peer_transfer = Some((2, now));
    assert!(!ui.begin_peer_install(123, 1, "99.2"));
    assert!(!ui.begin_peer_install(321, 2, "99.2"));
    assert!(!ui.begin_peer_install(123, 2, "99.1"));
    assert!(ui.begin_peer_install(123, 2, "99.2"));
    assert!(!ui.begin_peer_install(123, 2, "99.2"));
    assert!(!ui.can_cancel_download());
    assert_eq!(ui.check_peer_timeout(now + Duration::from_secs(120)), None);
    assert!(ui.downloading && ui.required());
}

#[test]
fn m6_peer_transfer_absolute_deadline_stops_slow_drip_attack() {
    let env = TestEnv::new("mandatory-update-m6-deadline");
    let mut ui = UpdateUiState::default();
    let offer = peer(&env);
    assert!(ui.offer(offer, Some(77)));
    let t0 = Instant::now();
    ui.downloading = true;
    ui.peer_transfer = Some((5, t0));
    // Slow-drip peer sends 2% every 55s (< 60s idle timeout).
    for step in 1..=5u64 {
        let ts = t0 + Duration::from_secs(step * 55);
        assert!(ui.note_peer_progress(77, 5, step * 1024, 50 * 1024, ts));
        assert_eq!(
            ui.check_peer_timeout(ts),
            None,
            "step {step} ({}s) must still be within 300s absolute cap",
            step * 55
        );
    }
    // At t0 + 300s (only 25s after the last 55s progress event!), hard absolute deadline MUST fire.
    assert_eq!(
        ui.check_peer_timeout(t0 + PEER_TRANSFER_MAX_DURATION),
        Some(5)
    );
    assert!(!ui.downloading);
    assert!(ui.required());
    assert!(
        ui.error.as_deref().is_some_and(|e| e.contains("总耗时")),
        "expected total-duration timeout message, got {:?}",
        ui.error
    );
}

#[test]
fn h16_mandatory_update_renders_encrypt_dialog_for_password_protected_guest_copy() {
    let env = TestEnv::new("mandatory-update-h16-encrypt");
    let copy_path = env.path("guest-copy.xlsx");
    env.sc("SC_SAVE_AS", &copy_path.to_string_lossy());
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb.host_has_open_password = true;
    app.wb.sheets[0].set(
        0,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::Number(42.0),
            formula: None,
        },
    );
    app.wb.dirty = true;
    app.app.update_ui.installed_ready_version = Some("99.2".into());
    assert!(!app.can_manual_restart_after_update());

    // Clicking "另存为副本" on a password-protected collab guest triggers `EncryptDialog::guest_copy`.
    click(&mut *app, &ctx, tr("另存为副本", "Save a copy"));
    assert!(
        app.dialogs.security.enc_dlg.is_some(),
        "ask_guest_copy_password must open EncryptDialog"
    );

    // `run_mandatory_update` must render `EncryptDialog` so the guest can finish saving & restart!
    click(&mut *app, &ctx, tr("不加密", "Don't Encrypt"));
    assert!(app.dialogs.security.enc_dlg.is_none());
    let limit = Instant::now() + Duration::from_secs(12);
    while !app.can_manual_restart_after_update() && Instant::now() < limit {
        let _ = frame(&mut *app, &ctx, RawInput::default());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        app.can_manual_restart_after_update(),
        "guest must be able to complete copy save and restart: {}",
        app.status
    );
    assert!(copy_path.is_file());
    assert_eq!(
        sheetcore::xlsx::load(&copy_path).unwrap().sheet(0).value(0, 0),
        sheetcore::Value::Number(42.0)
    );
}

#[test]
fn m10_mandatory_update_exposes_save_without_missing_pictures_escape_for_disconnected_guest() {
    let env = TestEnv::new("mandatory-update-m10-media");
    let orig_path = env.path("orig.xlsx");
    let copy_path = env.path("rescued-copy.xlsx");
    let mut seed_wb = sheetcore::Workbook::new_blank();
    seed_wb.sheets[0].set(
        0,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::Number(88.0),
            formula: None,
        },
    );
    sheetcore::xlsx::save(&orig_path, &seed_wb).unwrap();
    env.sc("SC_SAVE_AS", &copy_path.to_string_lossy());

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb = sheetcore::xlsx::load(&orig_path).unwrap();
    // Simulate a disconnected guest with an unhydrated remote picture placeholder.
    app.wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (0, 0, 2, 2),
        part: "xl/media/missing_remote.png".into(),
        name: "Missing".into(),
        ..Default::default()
    });
    app.wb.sheets[0].set(
        0,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::Number(99.0),
            formula: None,
        },
    );
    app.wb.dirty = true;
    app.app.update_ui.installed_ready_version = Some("99.2".into());

    // Normal "另存为副本" is blocked by `media_block` (disconnected guest with missing remote picture).
    click(&mut *app, &ctx, tr("另存为副本", "Save a copy"));
    assert!(app.wb.dirty && !copy_path.exists());

    // Escape button "不含缺失图片另存" is visible and clickable right inside `update_dialog`.
    click(
        &mut *app,
        &ctx,
        tr("不含缺失图片另存", "Save without missing pictures"),
    );
    let limit = Instant::now() + Duration::from_secs(12);
    while !app.can_manual_restart_after_update() && Instant::now() < limit {
        let _ = frame(&mut *app, &ctx, RawInput::default());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        app.can_manual_restart_after_update(),
        "escape save without missing pictures must finish cleanly: {}",
        app.status
    );
    assert!(copy_path.is_file());
    assert!(app.wb.sheets[0].pictures.is_empty());
    assert_eq!(
        sheetcore::xlsx::load(&copy_path).unwrap().sheet(0).value(0, 0),
        sheetcore::Value::Number(99.0)
    );
}

#[test]
fn h18_mandatory_update_download_can_be_cancelled_and_never_traps_user() {
    let env = TestEnv::new("mandatory-update-h18-cancel-ui");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let doc_uid = app.doc_uid;
    assert!(app.app.update_ui.offer(peer(&env), Some(doc_uid)));

    app.app.update_ui.downloading = true;
    app.app.update_ui.peer_transfer = Some((1, Instant::now()));
    app.app.update_ui.progress = Some((1024, 60 * 1024 * 1024));

    // User can immediately click "取消下载" while downloading instead of waiting 60s.
    click(&mut *app, &ctx, tr("取消下载", "Cancel download"));
    assert!(!app.app.update_ui.downloading);
    assert!(app.app.update_ui.peer_transfer.is_none());
    assert!(app.app.update_ui.peer_transfer_started.is_none());
    assert!(app.app.update_ui.required());
    assert!(app.app.update_ui.error.is_some());

    // After cancelling, window close is no longer force-rejected with CancelClose for download lock.
    let mut close = RawInput::default();
    close
        .viewports
        .get_mut(&egui::ViewportId::ROOT)
        .unwrap()
        .events
        .push(egui::ViewportEvent::Close);
    let out = frame(&mut *app, &ctx, close);
    assert!(
        !out.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::CancelClose)
    );
}

#[test]
fn peer_progress_after_cancel_must_preserve_the_second_request() {
    // 只验证带原始 attempt 的后半程，不能替代上游归属的回归。
    let _env = TestEnv::new("progress-retry");
    let mut ui = UpdateUiState::default();
    let now = Instant::now();
    ui.peer_doc_uid = Some(42);
    ui.downloading = true;
    ui.peer_transfer = Some((7, now));
    assert!(ui.note_peer_progress(42, 7, 2, 8, now));
    assert_eq!(ui.cancel_download(false), (Some((7, Some(42))), false));
    ui.downloading = true;
    ui.error = None;
    ui.peer_transfer = Some((8, now));
    ui.progress = Some((0, 8));
    assert!(!ui.note_peer_progress(42, 7, 4, 8, now));
    assert!(!ui.receiving_from(42, 7));
    assert!(!ui.note_peer_progress(43, 8, 4, 8, now));
    assert!(ui.receiving_from(42, 8));
    assert_eq!(ui.progress, Some((0, 8)));
    assert!(ui.note_peer_progress(42, 8, 2, 8, now));
    assert_eq!(ui.progress, Some((2, 8)));
    assert!(ui.error.is_none());
}

#[test]
fn an_unread_commit_notice_must_not_lose_the_pending_result_on_cancel() {
    let _env = TestEnv::new("cancel-queued-notice");
    for stage in ["before", "received", "queued"] {
        let mut ui = UpdateUiState::default();
        let (tx, rx) = std::sync::mpsc::channel();
        ui.downloading = true;
        ui.rx = Some(rx);
        let worker = update::DownloadAttempt::new();
        ui.download_attempt = Some(worker.clone());
        if stage == "before" {
            assert_eq!(ui.cancel_download(false), (None, true));
            assert!(ui.rx.is_none());
            assert!(tx.send(UpdateWorkerMsg::Installing).is_err());
            continue;
        }
        // Queue the notice only after the real worker claim. No file or network I/O.
        assert!(worker.try_install());
        tx.send(UpdateWorkerMsg::Installing).unwrap();
        if stage == "received" {
            assert!(matches!(
                ui.rx.as_ref().unwrap().try_recv(),
                Ok(UpdateWorkerMsg::Installing)
            ));
            ui.installing = true;
        }
        assert_eq!(ui.cancel_download(false), (None, false), "{stage}");
        assert!(ui.downloading && ui.rx.is_some());
        tx.send(UpdateWorkerMsg::Failed("test terminal message".into()))
            .unwrap();
        let rx = ui.rx.as_ref().unwrap();
        if stage == "queued" {
            assert!(matches!(rx.try_recv(), Ok(UpdateWorkerMsg::Installing)));
        }
        assert!(matches!(rx.try_recv(), Ok(UpdateWorkerMsg::Failed(_))));
    }
}

#[test]
fn cancellation_and_install_admission_compete_for_the_same_attempt() {
    let env = TestEnv::new("update-stage-claim");
    let offer = peer(&env);
    for switch_source in [false, true] {
        for stage in ["queued", "checking", "ready", "admitted"] {
            let mut ui = UpdateUiState::default();
            let (tx, rx) = std::sync::mpsc::channel();
            ui.downloading = true;
            ui.rx = Some(rx);
            let worker = update::DownloadAttempt::new();
            ui.download_attempt = Some(worker.clone());
            let started = stage != "queued";
            if started {
                assert!(worker.pending());
            }
            if matches!(stage, "ready" | "admitted") {
                tx.send(UpdateWorkerMsg::Progress { received: 8, total: 8 }).unwrap();
            }
            let admitted = stage == "admitted";
            if admitted {
                assert!(worker.try_install());
            }
            // In the final case even the Installing notice is still pending.
            assert_eq!(ui.cancel_download(switch_source), (None, !admitted), "{stage}");
            assert_eq!(ui.rx.is_some(), admitted);
            assert_eq!(ui.downloading, admitted);
            assert!(!worker.try_install(), "claim must not repeat for {stage}");
            if admitted {
                assert!(ui.error.is_none());
                tx.send(UpdateWorkerMsg::Installing).unwrap();
                tx.send(UpdateWorkerMsg::Failed("test outcome".into())).unwrap();
                let rx = ui.rx.as_ref().unwrap();
                assert!(matches!(rx.try_recv(), Ok(UpdateWorkerMsg::Progress { .. })));
                assert!(matches!(rx.try_recv(), Ok(UpdateWorkerMsg::Installing)));
                assert!(matches!(rx.try_recv(), Ok(UpdateWorkerMsg::Failed(_))));
                assert!(rx.try_recv().is_err());
            } else {
                assert!(!worker.pending());
                if stage == "queued" {
                    // Cancellation before the worker even starts must be visible
                    // at the production entry before it looks at this test offer.
                    let result = update::download_for_attempt(&offer, &worker, |_, _| {
                        panic!("a cancelled request cannot emit download progress")
                    });
                    assert_eq!(result.unwrap_err(), "已取消更新下载");
                }
                assert!(tx.send(UpdateWorkerMsg::Installing).is_err());
                let next = update::DownloadAttempt::new();
                assert!(next.try_install());
                assert!(!worker.try_install());
            }
        }
    }
}

#[test]
fn independent_relay_real_frame_allows_later_only_on_unavailable_temporary_download() {
    let env = TestEnv::new("relay-frame");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let kp = update::cng::TestKeyPair::generate();
    env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);
    let manifest =
        |v| update::make_test_signed_release(&kp, v, b"MZ", "[CELLAN:windows-x86_64-v3] Test").0;
    let relay = update::AvailableUpdate {
        manifest: manifest("99.2"),
        source: update::UpdateSource::Lan {
            endpoint: std::net::SocketAddrV4::new([192, 168, 0, 7].into(), 48769),
        },
    };
    assert!(app.net.is_none());
    let (tx, rx) = std::sync::mpsc::channel();
    app.app.update_ui.rx = Some(rx);
    tx.send(UpdateWorkerMsg::CheckDone {
        manual: false,
        result: Ok(Some(relay.clone())),
    })
    .unwrap();
    let _ = frame(&mut *app, &ctx, RawInput::default());
    assert!(app.app.update_ui.required() && app.app.update_ui.dialog_open);
    assert!(app.app.update_ui.peer_doc_uid.is_none());
    assert!(!app.app.update_ui.downloading);
    app.app.update_ui.downloading = true;
    app.app.update_ui.download_attempt = Some(update::DownloadAttempt::new());
    click(&mut *app, &ctx, tr("取消下载", "Cancel download"));
    assert!(!app.app.update_ui.downloading && !app.app.update_ui.can_retry_later());
    assert!(app.app.update_ui.required());
    app.app.update_ui.fail_download("peer offline".into());
    click(&mut *app, &ctx, tr("稍后重试", "Try later"));
    assert!(!app.app.update_ui.required());
    let ui = &mut app.app.update_ui;
    assert!(ui.offer(
        update::AvailableUpdate {
            manifest: manifest("99.1"),
            source: update::UpdateSource::Http {
                base_url: "http://127.0.0.1:1".into()
            },
        },
        None
    ));
    assert!(ui.offer(relay, None));
    ui.downloading = true;
    ui.download_attempt = Some(update::DownloadAttempt::new());
    assert_eq!(ui.cancel_download(true), (None, true));
    assert!(!ui.can_retry_later());
    let pending = ui.available.as_ref().unwrap();
    assert_eq!(pending.manifest.version, "99.1");
    assert_eq!(pending.source, update::UpdateSource::PendingSource);
}
