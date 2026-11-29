use super::*;

// Pause delivery after the actual background worker has finished probing the remote file.
// The UI can then edit or switch tabs before its next normal monitor tick.
fn queue_discovered_room(guest: &mut SheetApp, ctx: &egui::Context) {
    guest.tick_session_monitor(ctx);
    let monitor = guest.session_monitor.as_mut().unwrap();
    let (tx, rx) = mpsc::channel();
    let worker_events = std::mem::replace(&mut monitor.evt_rx, rx);
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let event = worker_events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("worker should discover the host");
        if matches!(&event.1, SessionMonitorEvent::JoinDiscovered(_)) {
            tx.send(event).unwrap();
            break;
        }
    }
}

#[test]
fn delayed_discovery_preserves_committed_and_in_progress_edits() {
    let env = crate::test_env::TestEnv::new("monitor-preserves-edits");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("budget.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(100.0)).unwrap();
    let mut host = app();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.start_host();
    let ctx = egui::Context::default();

    for commit in [false, true] {
        let mut guest = app();
        guest.wb = sheetcore::xlsx::load(&path).unwrap();
        guest.auto_share = true;
        queue_discovered_room(&mut guest, &ctx);
        guest.sel = (1, 0);
        guest.sel_end = guest.sel;
        guest.begin_edit(Some("6789".into()));
        if commit {
            assert!(guest.commit_edit(None));
        }
        guest.tick_session_monitor(&ctx);
        assert!(guest.net.is_none());
        if commit {
            assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(6789.0));
        } else {
            assert_eq!(guest.editing.as_ref().unwrap().buf, "6789");
        }
    }
    host.leave_session();
}

#[test]
fn delayed_discovery_does_not_attach_to_another_open_file_with_the_same_name() {
    let env = crate::test_env::TestEnv::new("monitor-same-name");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let first = env.path("team_a/report.xlsx");
    let second = env.path("team_b/report.xlsx");
    for (path, value) in [(&first, 111.0), (&second, 222.0)] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        sheetcore::xlsx::save_atomic(path, &book(value)).unwrap();
    }

    let mut guest = app();
    guest.wb = sheetcore::xlsx::load(&second).unwrap();
    guest.auto_share = true;
    let original_uid = guest.doc_uid;
    guest.open_in_new_tab(PathBuf::new());
    guest.wb = sheetcore::xlsx::load(&first).unwrap();
    guest.auto_share = true;
    let mut host = app();
    host.wb = sheetcore::xlsx::load(&first).unwrap();
    host.start_host();

    let ctx = egui::Context::default();
    queue_discovered_room(&mut guest, &ctx);
    guest.switch_tab(0);
    guest.tick_session_monitor(&ctx);
    assert_eq!(guest.doc_uid, original_uid);
    assert_eq!(guest.wb.path, Some(second));
    assert!(guest.net.is_none());
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(222.0));
    host.leave_session();
}

#[test]
fn dirty_local_tab_uses_its_own_file_credentials_without_exporting_open_passwords() {
    let env = crate::test_env::TestEnv::new("dirty-source-default-credentials");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    for (name, encrypted) in [("plain.xlsx", false), ("encrypted.xlsx", true)] {
        let path = env.path(name);
        sheetcore::xlsx::save_atomic(&path, &book(100.0)).unwrap();
        let mut guest = app();
        guest.show_start = false;
        guest.wb = sheetcore::xlsx::load(&path).unwrap();
        let mut host = app();
        host.wb = sheetcore::xlsx::load(&path).unwrap();
        if encrypted {
            let enc = sheetcore::crypto::EncryptionSettings::new("workbook-open-password");
            host.wb.source_encryption = Some(enc.clone());
            guest.wb.source_encryption = Some(enc);
        }
        host.start_host_auto(&path);
        let info = session_lock::read(&path).unwrap();
        let source_uid = guest.doc_uid;
        put(&mut guest.wb, 456.0);
        guest.join_addr = info.host.clone();
        guest.join_shared();
        assert_ne!(source_uid, guest.doc_uid);
        assert!(guest.net.is_some());
        // Before Welcome, even an ordinary A1 edit must not enter the editor.
        guest.begin_edit(Some("77".into()));
        assert!(guest.editing.is_none());
        assert!(!guest.write_preflight(&[(0, 0)], "粘贴"));
        assert!(guest.block_unsynced_guest_edit("创建表格"));
        review_183_poll_until(
            &mut [&mut host, &mut guest],
            8000,
            "join using source credential",
            |p| p[1].joined_doc,
        );
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
        assert!(guest.wb.path.is_none());
        assert!(guest.room_password.is_empty());
        let (_, forwarded) = guest.active_share_addr_and_secret();
        if encrypted {
            assert!(forwarded.is_empty());
        } else {
            assert!(info.has_secret());
            assert_eq!(forwarded, info.secret);
        }
        guest.leave_session();
        guest.switch_tab(guest.find_tab_by_uid(source_uid).unwrap());
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(456.0));
        host.leave_session();
    }
}

#[test]
fn missing_welcome_session_cannot_replace_an_existing_workbook() {
    let env = crate::test_env::TestEnv::new("welcome-missing-session");
    let path = env.path("budget.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(123.0)).unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let host = net::host_on_with_session(
        listener,
        1,
        "旧房主".into(),
        "budget.xlsx".into(),
        "room".into(),
        String::new(),
        1,
    )
    .unwrap();
    let mut guest = app();
    guest.show_start = false;
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    for row in [1, 2] {
        guest.sel = (row, 0);
        guest.sel_end = guest.sel;
        guest.begin_edit(Some(row.to_string()));
        assert!(guest.commit_edit(None));
    }
    assert!(guest.apply_undo(false));
    guest.save(false);
    wait_for_background_saves(&mut guest);
    assert!(!guest.wb.dirty);
    let undo = guest.undo.top_undo_id().unwrap();
    let redo = guest.undo.top_redo_id().unwrap();

    session_lock::write_session(
        &path,
        &addr,
        "房主",
        "known-session",
        session_lock::now_ms(),
    )
    .unwrap();
    guest.join_addr = addr;
    guest.room_password = "room".into();
    guest.join_shared();
    assert!(guest.net.is_some());
    assert!(!guest.apply_undo(false));
    assert!(!guest.apply_undo(true));
    assert_eq!(guest.undo.top_undo_id(), Some(undo));
    assert_eq!(guest.undo.top_redo_id(), Some(redo));
    review_183_poll_until(
        &mut [&mut guest],
        8000,
        "reject unidentified session",
        |p| p[0].net.is_none(),
    );
    assert!(guest.status.contains("会话标识"), "{}", guest.status);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(123.0));
    assert!(guest.apply_undo(false));
    assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Empty);
    assert!(guest.apply_undo(true));
    assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(1.0));
    host.shutdown();
}
