use super::*;

// Pause delivery after the actual background worker has finished probing the remote file.
// The UI can then edit or switch tabs before its next normal monitor tick.
fn queue_discovered_room(guest: &mut SheetApp, ctx: &egui::Context) {
    guest.tick_session_monitor(ctx);
    let monitor = guest.app.session_monitor.as_mut().unwrap();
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
        guest.doc.collab.auto_share = true;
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
    guest.doc.collab.auto_share = true;
    let original_uid = guest.doc_uid;
    guest.open_in_new_tab(PathBuf::new());
    guest.wb = sheetcore::xlsx::load(&first).unwrap();
    guest.doc.collab.auto_share = true;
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
        guest.workspace.show_start = false;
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
        guest.dialogs.collab_chart_app.join_addr = info.host.clone();
        guest.join_shared();
        assert_ne!(source_uid, guest.doc_uid);
        assert!(guest.net.is_some());
        // Before Welcome, even an ordinary A1 edit or table creation must not mutate locally.
        guest.begin_edit(Some("77".into()));
        assert!(guest.editing.is_none());
        assert!(!guest.write_preflight(&[(0, 0)], "粘贴"));
        guest.sel = (0, 0);
        guest.sel_end = (1, 1);
        guest.make_table();
        assert!(guest.wb.sheet(0).tables.is_empty());
        guest.sel = (0, 0);
        guest.sel_end = (0, 0);
        review_183_poll_until(
            &mut [&mut host, &mut guest],
            8000,
            "join using source credential",
            |p| p[1].doc.collab.joined_doc,
        );
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
        assert!(guest.wb.path.is_none());
        assert!(guest.doc.collab.room_password.is_empty());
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
    guest.workspace.show_start = false;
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
    guest.doc.collab.room_password = "room".into();
    guest.join_lock(&session_lock::read(&path).unwrap());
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

/// 辅助：将测试中已写出的 `.lock`（以及可选 `.elect`）的 `beat` 改写为过去 `skew_secs` 秒，
/// 模拟跨机系统时钟偏差（对端时钟比本机快 >20s，导致本机视角 `!is_fresh`）。
fn rewrite_lock_beat_skew(path: &std::path::Path, skew_secs: u64, also_elect: bool) {
    let skewed_beat = session_lock::now_secs().saturating_sub(skew_secs);
    let lp = session_lock::lock_path(path);
    let raw = std::fs::read_to_string(&lp).expect("lock file should exist");
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        if line.starts_with("beat=") {
            out.push_str(&format!("beat={skewed_beat}\n"));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    std::fs::write(&lp, out).unwrap();
    if also_elect {
        let ep = session_lock::elect_path(path);
        if let Ok(eraw) = std::fs::read_to_string(&ep) {
            let mut eout = String::with_capacity(eraw.len());
            for line in eraw.lines() {
                if line.starts_with("beat=") {
                    eout.push_str(&format!("beat={skewed_beat}\n"));
                } else {
                    eout.push_str(line);
                    eout.push('\n');
                }
            }
            std::fs::write(&ep, eout).unwrap();
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&ep) {
                let old_mtime = std::time::SystemTime::now()
                    .checked_sub(Duration::from_secs(skew_secs))
                    .unwrap_or(std::time::UNIX_EPOCH);
                let _ = f.set_modified(old_mtime);
            }
        }
    }
}

fn poll_apps_with_monitor_until(
    apps: &mut [&mut SheetApp],
    ctx: &egui::Context,
    timeout_ms: u64,
    what: &str,
    pred: impl Fn(&[&mut SheetApp]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        for a in apps.iter_mut() {
            a.poll_net();
            a.tick_session_monitor(ctx);
        }
        if pred(apps) {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let diag: Vec<String> = apps
        .iter()
        .map(|a| {
            format!(
                "{}(hosting={}, joined={}, peers={}, room={:?}, status={})",
                a.app.my_name,
                a.net.as_ref().is_some_and(|n| n.hosting),
                a.doc.collab.joined_doc,
                a.doc.collab.peers_list.len(),
                a.net.as_ref().map(|n| n.connected_room_id()),
                a.status
            )
        })
        .collect();
    panic!("timeout waiting for {what}: {}", diag.join(" | "));
}

#[test]
fn three_users_simultaneous_open_and_mid_election_converge_to_single_room() {
    let env = crate::test_env::TestEnv::new("three-users-simultaneous-open");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("smb-team");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let path = shared_dir.join("monthly.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(42.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();

    // 同时开表抢占选主资格。每人到齐后才一起开始，三人均完成汇聚后才一起离开。
    // 若有线程提前失败，独立通道会断开，其他参与者不会卡在不可取消的屏障上。
    let results: Vec<_> = std::thread::scope(|scope| {
        let mut rendezvous = Vec::new();
        let mut handles = Vec::new();
        for name in ["张三", "李四", "王五"] {
            let (arrived, ready) = mpsc::channel();
            let (resume, released) = mpsc::channel();
            rendezvous.push((ready, resume));
            let p = path.clone();
            handles.push(env.spawn_scoped(scope, move || {
                let meet = || {
                    arrived.send(()).expect("coordinator still running");
                    released.recv().expect("all participants reached checkpoint");
                };
                let mut u = app();
                u.app.my_name = name.into();
                u.wb = sheetcore::xlsx::load(&p).unwrap();
                u.doc.collab.auto_share = true;
                let tctx = egui::Context::default();
                meet();
                u.try_auto_join();
                let deadline = Instant::now() + Duration::from_secs(10);
                while Instant::now() < deadline {
                    u.poll_net();
                    u.tick_session_monitor(&tctx);
                    let ready = match u.net.as_ref() {
                        Some(n) if n.hosting => u.doc.collab.peers_list.len() == 3,
                        Some(_) => u.doc.collab.joined_doc && u.doc.collab.peers_list.len() == 3,
                        None => false,
                    };
                    if ready {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                let summary = (
                    u.app.my_name.clone(),
                    u.net.as_ref().is_some_and(|n| n.hosting),
                    u.doc.collab.joined_doc,
                    u.doc.collab.peers_list.len(),
                    u.net.as_ref().map(|n| {
                        if n.hosting {
                            n.session_id.clone()
                        } else {
                            n.connected_room_id()
                        }
                    }),
                    u.status.clone(),
                );
                // 等 3 人全部完成汇聚后再统一离开，避免宿主提前退出导致对端断线
                meet();
                u.leave_session();
                summary
            }));
        }
        for phase in ["open", "leave"] {
            for (ready, _) in &rendezvous {
                ready.recv_timeout(Duration::from_secs(20)).expect(phase);
            }
            for (_, resume) in &rendezvous {
                resume.send(()).unwrap();
            }
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let hosts = results.iter().filter(|r| r.1).count();
    let guests_ready = results.iter().filter(|r| !r.1 && r.2).count();
    assert_eq!(hosts, 1, "并发三人打开必须仅产生 1 个宿主：{results:?}");
    assert_eq!(guests_ready, 2, "并发三人打开必须有 2 名访客完成同步：{results:?}");
    assert!(
        results.iter().all(|r| r.3 == 3),
        "三人必须全部看到 3 人在线：{results:?}"
    );
    let host_room = results.iter().find(|r| r.1).and_then(|r| r.4.clone()).unwrap();
    assert!(
        results.iter().all(|r| r.4.as_deref() == Some(host_room.as_str())),
        "三人必须处于同一个 session_id 房间：{results:?}"
    );
    let ctx = egui::Context::default();

    // 2. 模拟 UNC 选主窗口期：宿主 A 刚抢下 `.elect` 但尚未落盘 `.lock` 时，B 与 C 打开文件；
    //    B 与 C 不得抢走 `.elect` 或自建宿主，待 A 写出 `.lock` 后三人汇聚到同一个房间。
    let unc_sim_path = shared_dir.join("unc_race.xlsx");
    sheetcore::xlsx::save_atomic(&unc_sim_path, &book(88.0)).unwrap();
    let winner_sess = session_lock::new_session_id();
    assert!(session_lock::claim_election_for(&unc_sim_path, &winner_sess));
    assert!(session_lock::read(&unc_sim_path).is_none());

    let mut guest_b = app();
    guest_b.app.my_name = "乙".into();
    guest_b.wb = sheetcore::xlsx::load(&unc_sim_path).unwrap();
    guest_b.doc.collab.auto_share = true;
    guest_b.try_auto_join();
    assert!(guest_b.net.is_none(), "选主进行中且无 .lock 时乙不得抢建第二个宿主");

    let mut guest_c = app();
    guest_c.app.my_name = "丙".into();
    guest_c.wb = sheetcore::xlsx::load(&unc_sim_path).unwrap();
    guest_c.doc.collab.auto_share = true;
    guest_c.tick_session_monitor(&ctx);

    // 宿主 A 完成监听并写出 `.lock`
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let addr = format!("127.0.0.1:{port}");
    let secret = session_lock::new_room_secret().unwrap();
    let started_ms = session_lock::now_ms();
    let mut host_net = net::host_on_with_session(
        listener,
        1,
        "甲".into(),
        "unc_race.xlsx".into(),
        secret.clone(),
        winner_sess.clone(),
        started_ms,
    )
    .unwrap();
    host_net.lock_secret = secret.clone();
    let mut host_a = app();
    host_a.app.my_name = "甲".into();
    host_a.wb = sheetcore::xlsx::load(&unc_sim_path).unwrap();
    let mut p = Peer::new(1);
    p.seed_workbook(&host_a.wb);
    host_net.seed_snapshot(
        &p,
        &host_a.wb,
        sheetcore::sync::Cursor {
            sheet: 0,
            site: 1,
            name: "甲".into(),
            color: 1,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host_a.doc.collab.peer = Some(p);
    host_a.doc.collab.peers_list = vec![(1, "甲".into(), 1)];
    host_a.net = Some(host_net);
    session_lock::write_session_full(
        &unc_sim_path,
        &addr,
        std::slice::from_ref(&addr),
        "甲",
        &winner_sess,
        started_ms,
        &secret,
        Some(1),
    )
    .unwrap();

    poll_apps_with_monitor_until(
        &mut [&mut host_a, &mut guest_b, &mut guest_c],
        &ctx,
        10_000,
        "mid-election guests join winner once .lock appears",
        |ps| {
            ps[0].net.as_ref().is_some_and(|n| n.hosting)
                && ps[1].doc.collab.joined_doc
                && ps[2].doc.collab.joined_doc
                && ps.iter().all(|a| a.doc.collab.peers_list.len() == 3)
        },
    );
    guest_c.leave_session();
    guest_b.leave_session();
    host_a.leave_session();
}

#[test]
fn clock_skew_stale_lock_and_elect_still_joins_live_host_and_converges_split_brain() {
    let env = crate::test_env::TestEnv::new("clock-skew-splitbrain-convergence");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("smb-skew");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let path = shared_dir.join("budget.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(500.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let ctx = egui::Context::default();

    // 1. 甲与乙组成 2 人房间
    let mut host_a = app();
    host_a.app.my_name = "甲".into();
    host_a.wb = sheetcore::xlsx::load(&path).unwrap();
    host_a.doc.collab.auto_share = true;
    host_a.try_auto_join();
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));

    let mut guest_b = app();
    guest_b.app.my_name = "乙".into();
    guest_b.wb = sheetcore::xlsx::load(&path).unwrap();
    guest_b.doc.collab.auto_share = true;
    guest_b.try_auto_join();
    poll_apps_with_monitor_until(
        &mut [&mut host_a, &mut guest_b],
        &ctx,
        8_000,
        "A and B form 2-peer room",
        // PeerJoined 会立即唤醒心跳。等这次写入结束再改时间，避免覆盖模拟的时钟偏差。
        |ps| ps[1].doc.collab.joined_doc
            && ps[0].doc.collab.peers_list.len() == 2
            && ps[1].doc.collab.peers_list.len() == 2
            && ps[0].doc.collab.host_heartbeat.as_ref().is_some_and(|hb| hb.beats() > 0)
            && session_lock::read(&path).is_some_and(|card| card.peer_count == Some(2)),
    );
    let lock_a_sess = host_a.net.as_ref().unwrap().session_id.clone();

    // 2. 模拟第 3/4 个用户机器时钟比甲快 60 秒（`.lock` 和 `.elect` 的 beat 在其视角均 `!is_fresh`）：
    //    - 丙走 `try_auto_join()`（模拟映射盘打开）
    //    - 丁走 `SessionMonitor`（模拟 UNC 异步发现）
    //    两者必须先做 TCP 探活，发现 `Reachable` 后直接加入甲的房间，绝不抢 `.elect` 或单开「共享中 · 1人」！
    rewrite_lock_beat_skew(&path, 60, true);
    assert!(
        !session_lock::is_fresh(&session_lock::read(&path).unwrap()),
        "前置条件：.lock 在本机视角应呈过期态以模拟 +60s 时钟偏差"
    );

    let mut guest_c = app();
    guest_c.app.my_name = "丙".into();
    guest_c.wb = sheetcore::xlsx::load(&path).unwrap();
    guest_c.doc.collab.auto_share = true;
    guest_c.try_auto_join();
    assert!(
        guest_c.net.as_ref().is_some_and(|n| !n.hosting),
        "即便 .lock/.elect 看似过期 60s，只要宿主 TCP 可达，丙必须加入而非另起宿主"
    );

    // 再次回拨 60s 测试 UNC/SessionMonitor 路径
    rewrite_lock_beat_skew(&path, 60, true);
    let mut guest_d = app();
    guest_d.app.my_name = "丁".into();
    guest_d.wb = sheetcore::xlsx::load(&path).unwrap();
    guest_d.doc.collab.auto_share = true;
    // 不调 try_auto_join，完全走 SessionMonitor 后台探测
    poll_apps_with_monitor_until(
        &mut [&mut host_a, &mut guest_b, &mut guest_c, &mut guest_d],
        &ctx,
        10_000,
        "C (try_auto_join) and D (SessionMonitor) join skewed-clock live host",
        |ps| {
            ps[0].net.as_ref().is_some_and(|n| n.hosting)
                && ps[1].doc.collab.joined_doc
                && ps[2].doc.collab.joined_doc
                && ps[3].doc.collab.joined_doc
                && ps.iter().all(|a| a.doc.collab.peers_list.len() == 4)
        },
    );
    assert_eq!(guest_c.net.as_ref().unwrap().connected_room_id(), lock_a_sess);
    assert_eq!(guest_d.net.as_ref().unwrap().connected_room_id(), lock_a_sess);
    guest_d.leave_session();
    guest_c.leave_session();

    // 等甲房间回到 2 人并把 `peers=2` 刷入 `.lock`
    poll_apps_with_monitor_until(
        &mut [&mut host_a, &mut guest_b],
        &ctx,
        6_000,
        "A room returns to 2 peers",
        |ps| ps[0].doc.collab.peers_list.len() == 2
            && ps[1].doc.collab.peers_list.len() == 2
            && session_lock::read(&path).is_some_and(|card| card.peer_count == Some(2)),
    );
    host_a.doc.collab.lock_beat = None;
    host_a.beat_lock();
    let lock_a = session_lock::read(&path).unwrap();
    assert_eq!(lock_a.peer_count, Some(2));

    // 3. 人工注入「跨机 -60s / +60s 时钟偏差 + 双宿主脑裂」：
    //    冲突宿主戊只有 1 人，但 started_ms 比甲早 60 秒（旧逻辑下戊会误胜 2 人房间），
    //    且把磁盘上甲的 `.lock` beat 设为 -60s（旧逻辑下戊会因 `!is_fresh` 永久无视甲形成死锁）。
    //    验证：心跳裁决下 2 人房间甲胜出，干净的冲突宿主戊自动降级并无感并入甲的房间 -> 全员 3 人合一！
    let l_rogue = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let rogue_sess = session_lock::new_session_id();
    let rogue_started_earlier = lock_a.started_ms.saturating_sub(60_000).max(1);
    let rogue_net = net::host_on_with_session(
        l_rogue,
        70,
        "戊".into(),
        "budget.xlsx".into(),
        "rogue-secret".into(),
        rogue_sess.clone(),
        rogue_started_earlier,
    )
    .unwrap();
    let mut rogue_e = app();
    rogue_e.app.my_name = "戊".into();
    rogue_e.wb = sheetcore::xlsx::load(&path).unwrap();
    rogue_e.doc.collab.auto_share = true;
    rogue_e.doc.collab.peers_list = vec![(70, "戊".into(), 0)];
    rogue_e.net = Some(rogue_net);
    // 模拟甲的 .lock 在戊看来已过期 60 秒（+60s 时钟偏差）
    rewrite_lock_beat_skew(&path, 60, false);

    rogue_e.doc.collab.lock_beat = None;
    rogue_e.beat_lock();
    assert!(
        rogue_e.net.as_ref().is_some_and(|n| !n.hosting),
        "即便戊时钟早 60s 且甲的 .lock beat 落后 60s，1 人冲突宿主戊必须向 2 人可达宿主甲降级并自动加入"
    );
    poll_apps_with_monitor_until(
        &mut [&mut host_a, &mut guest_b, &mut rogue_e],
        &ctx,
        10_000,
        "demoted clean rogue host E converges into A+B room (3 peers)",
        |ps| {
            ps[0].net.as_ref().is_some_and(|n| n.hosting)
                && ps[1].doc.collab.joined_doc
                && ps[2].doc.collab.joined_doc
                && ps.iter().all(|a| a.doc.collab.peers_list.len() == 3)
        },
    );
    assert_eq!(rogue_e.net.as_ref().unwrap().connected_room_id(), lock_a_sess);

    // 4. 后台 HostHeartbeat 线程同样能在跨机时钟偏差下收敛（无须手动调 sync beat_lock）
    let l_bg = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let bg_port = l_bg.local_addr().unwrap().port();
    let bg_sess = session_lock::new_session_id();
    let bg_net = net::host_on_with_session(
        l_bg,
        71,
        "己".into(),
        "budget.xlsx".into(),
        "bg-secret".into(),
        bg_sess.clone(),
        lock_a.started_ms.saturating_add(10_000),
    )
    .unwrap();
    let bg_counter = bg_net.host_peer_counter();
    let bg_alive = bg_net.alive_flag();
    let mut rogue_f = app();
    rogue_f.app.my_name = "己".into();
    rogue_f.wb = sheetcore::xlsx::load(&path).unwrap();
    rogue_f.doc.collab.auto_share = true;
    rogue_f.doc.collab.peers_list = vec![(71, "己".into(), 1)];
    rogue_f.net = Some(bg_net);
    // 先把甲的 .lock beat 回拨 60 秒，验证独立后台心跳线程也会探活并降级
    host_a.doc.collab.lock_beat = None;
    host_a.beat_lock();
    rewrite_lock_beat_skew(&path, 60, false);
    rogue_f.doc.collab.host_heartbeat = Some(HostHeartbeat::start_with_interval(
        path.clone(),
        bg_port,
        "己".into(),
        bg_sess,
        lock_a.started_ms.saturating_add(10_000),
        "bg-secret".into(),
        bg_counter,
        Some(bg_alive),
        Some(ctx.clone()),
        true,
        Duration::from_millis(80),
    ));
    poll_apps_with_monitor_until(
        &mut [&mut host_a, &mut guest_b, &mut rogue_e, &mut rogue_f],
        &ctx,
        10_000,
        "HostHeartbeat thread demotes rogue F under clock skew and rejoins A",
        |ps| {
            ps[0].net.as_ref().is_some_and(|n| n.hosting)
                && ps[3].net.as_ref().is_some_and(|n| !n.hosting)
                && ps[3].doc.collab.joined_doc
                && ps.iter().all(|a| a.doc.collab.peers_list.len() == 4)
        },
    );

    rogue_f.leave_session();
    rogue_e.leave_session();
    guest_b.leave_session();
    host_a.leave_session();
}

struct HeartbeatPauseState {
    pause_requested: bool,
    paused: bool,
}

struct HeartbeatPauseGate {
    state: std::sync::Mutex<HeartbeatPauseState>,
    cvar: std::sync::Condvar,
}

struct HeartbeatPauseGuard<'a>(&'a HeartbeatPauseGate);

impl Drop for HeartbeatPauseGuard<'_> {
    fn drop(&mut self) {
        let mut g = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        g.pause_requested = false;
        self.0.cvar.notify_all();
    }
}

impl HeartbeatPauseGate {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(HeartbeatPauseState {
                pause_requested: false,
                paused: false,
            }),
            cvar: std::sync::Condvar::new(),
        }
    }

    fn checkpoint(&self) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if g.pause_requested {
            g.paused = true;
            self.cvar.notify_all();
            while g.pause_requested {
                g = self.cvar.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            g.paused = false;
            self.cvar.notify_all();
        }
    }

    fn pause(&self, hb: &HostHeartbeat) -> HeartbeatPauseGuard<'_> {
        {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.pause_requested = true;
        }
        let guard = HeartbeatPauseGuard(self);
        hb.trigger_now();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !g.paused {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "timed out waiting for parked HostHeartbeat thread to pause at checkpoint"
            );
            let (g2, _) = self
                .cvar
                .wait_timeout(g, left)
                .unwrap_or_else(|e| e.into_inner());
            g = g2;
        }
        guard
    }
}

#[test]
fn parked_host_tab_keeps_heartbeat_fresh_allows_third_user_and_cleans_up_without_resurrection() {
    let env = crate::test_env::TestEnv::new("parked-host-heartbeat");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("smb-parked");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let shared_path = shared_dir.join("team.xlsx");
    let other_path = shared_dir.join("other.xlsx");
    sheetcore::xlsx::save_atomic(&shared_path, &book(321.0)).unwrap();
    sheetcore::xlsx::save_atomic(&other_path, &book(999.0)).unwrap();
    session_lock::set_dir_marked_shared(&shared_path, true).unwrap();
    let ctx = egui::Context::default();

    // 1. 宿主甲打开 team.xlsx 建房，替换一个 80ms 周期的真实 HostHeartbeat 便于快速无抖动验证后台续期
    let mut host_a = app();
    host_a.workspace.has_open_workbook = true;
    host_a.app.my_name = "甲".into();
    host_a.wb = sheetcore::xlsx::load(&shared_path).unwrap();
    host_a.doc.collab.auto_share = true;
    host_a.try_auto_join();
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));
    let host_sess = host_a.net.as_ref().unwrap().session_id.clone();
    let hb_gate = std::sync::Arc::new(HeartbeatPauseGate::new());
    {
        host_a.stop_host_heartbeat();
        let net = host_a.net.as_ref().unwrap();
        let inner_counter = net.host_peer_counter();
        let gate_cb = std::sync::Arc::clone(&hb_gate);
        let gated_counter: Option<std::sync::Arc<dyn Fn() -> u32 + Send + Sync>> =
            Some(std::sync::Arc::new(move || {
                gate_cb.checkpoint();
                inner_counter.as_ref().map(|f| f()).unwrap_or(1)
            }));
        let fast_hb = HostHeartbeat::start_with_interval(
            shared_path.clone(),
            net.port,
            host_a.app.my_name.clone(),
            net.session_id.clone(),
            net.started_ms,
            net.lock_secret.clone(),
            gated_counter,
            Some(net.alive_flag()),
            Some(ctx.clone()),
            false,
            Duration::from_millis(80),
        );
        host_a.doc.collab.host_heartbeat = Some(fast_hb);
    }

    // 2. 宿主切到第二个空白/其他标签页，使 team.xlsx 成为 TabSlot::Parked
    host_a.open_in_new_tab(PathBuf::new());
    host_a.wb = sheetcore::xlsx::load(&other_path).unwrap();
    assert_eq!(host_a.workspace.active_tab, 1);
    assert!(matches!(host_a.workspace.tabs[0], TabSlot::Parked(_)));

    // 3. 先暂停后台心跳续期，确定性地把磁盘上 team.xlsx 的 `.lock` / `.elect` beat 改老 60 秒并确认
    //    `.lock` 已呈过期态，再恢复续期；在不切回 Tab 0、也不调 Tab 0 UI 的情况下，
    //    独立后台心跳线程必须自动续期 `.lock` 使其恢复新鲜！
    let beats_before = {
        let parked_hb = match &host_a.workspace.tabs[0] {
            TabSlot::Parked(doc) => doc.state.collab.host_heartbeat.as_ref().unwrap(),
            TabSlot::Active => unreachable!(),
        };
        let pause_guard = hb_gate.pause(parked_hb);
        let beats_before = parked_hb.beats();
        rewrite_lock_beat_skew(&shared_path, 60, true);
        session_lock::invalidate_read_cache(&shared_path);
        let stale = session_lock::read(&shared_path)
            .expect("stale .lock card must exist before resuming heartbeat");
        assert_eq!(stale.session, host_sess);
        assert!(
            !session_lock::is_fresh(&stale),
            "前置条件：恢复心跳续期前 .lock 必须已确认呈过期态"
        );
        assert_eq!(
            parked_hb.beats(),
            beats_before,
            "暂停续期期间后台心跳计数不应推进"
        );
        drop(pause_guard);
        beats_before
    };

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let cur_beats = match &host_a.workspace.tabs[0] {
            TabSlot::Parked(doc) => doc.state.collab.host_heartbeat.as_ref().unwrap().beats(),
            TabSlot::Active => unreachable!(),
        };
        if cur_beats > beats_before
            && session_lock::read(&shared_path)
                .is_some_and(|i| i.session == host_sess && session_lock::is_fresh(&i))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let refreshed = session_lock::read(&shared_path).expect("parked host .lock must stay present");
    assert_eq!(refreshed.session, host_sess);
    assert!(
        session_lock::is_fresh(&refreshed),
        "后台挂起宿主标签页的心跳线程必须持续续期 .lock"
    );

    // 4. 在宿主标签仍处于 Parked 状态时，乙和丙先后加入 team.xlsx；
    //    验证：两者都能顺利入房同步，且 RoomRoster 实时人数（3人）自动写入 `.lock`！
    let mut guest_b = app();
    guest_b.app.my_name = "乙".into();
    guest_b.wb = sheetcore::xlsx::load(&shared_path).unwrap();
    guest_b.doc.collab.auto_share = true;
    guest_b.try_auto_join();

    let mut guest_c = app();
    guest_c.app.my_name = "丙".into();
    guest_c.wb = sheetcore::xlsx::load(&shared_path).unwrap();
    guest_c.doc.collab.auto_share = true;
    guest_c.try_auto_join();

    poll_apps_with_monitor_until(
        &mut [&mut guest_b, &mut guest_c],
        &ctx,
        8_000,
        "B and C join parked host A",
        |ps| {
            ps[0].doc.collab.joined_doc
                && ps[1].doc.collab.joined_doc
                && ps[0].doc.collab.peers_list.len() == 3
                && ps[1].doc.collab.peers_list.len() == 3
        },
    );
    let peer_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < peer_deadline {
        if session_lock::read(&shared_path).and_then(|i| i.peer_count) == Some(3) {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        session_lock::read(&shared_path).and_then(|i| i.peer_count),
        Some(3),
        "即使宿主标签处于 Parked，后台心跳也必须写入 RoomRoster 的真实 3 人数"
    );

    // 5. 关闭处于 Parked 状态的宿主标签页：必须先同步停止心跳线程再删 `.lock`/`.elect`，绝不“复活”死卡！
    guest_c.leave_session();
    guest_b.leave_session();
    host_a.force_close_tab(0);
    assert!(
        !session_lock::lock_path(&shared_path).exists(),
        "关闭后台宿主标签后应立即删除 .lock"
    );
    assert!(
        !session_lock::elect_path(&shared_path).exists(),
        "关闭后台宿主标签后应立即删除 .elect"
    );
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        !session_lock::lock_path(&shared_path).exists(),
        "关闭后台宿主标签 250ms 后绝不能复活僵尸 .lock"
    );
    assert!(
        !session_lock::elect_path(&shared_path).exists(),
        "关闭后台宿主标签 250ms 后绝不能复活僵尸 .elect"
    );

    // 6. Drop SheetApp 时同样必须清理后台 Parked 宿主标签页的心跳和 `.lock`/`.elect`
    {
        let mut host_drop = app();
        host_drop.workspace.has_open_workbook = true;
        host_drop.app.my_name = "甲2".into();
        host_drop.wb = sheetcore::xlsx::load(&shared_path).unwrap();
        host_drop.doc.collab.auto_share = true;
        host_drop.try_auto_join();
        assert!(session_lock::lock_path(&shared_path).exists());
        host_drop.open_in_new_tab(PathBuf::new());
        assert!(matches!(host_drop.workspace.tabs[0], TabSlot::Parked(_)));
        // host_drop 在此处离开作用域触发 Drop
    }
    assert!(
        !session_lock::lock_path(&shared_path).exists(),
        "SheetApp Drop 时必须清理后台 Parked 宿主标签的 .lock"
    );
    assert!(
        !session_lock::elect_path(&shared_path).exists(),
        "SheetApp Drop 时必须清理后台 Parked 宿主标签的 .elect"
    );
}

#[test]
fn v195_lock_format_and_windows_case_insensitive_title_and_same_port_failover_work() {
    let env = crate::test_env::TestEnv::new("v195-compat-and-case-and-failover");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("smb-compat");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let upper_path = shared_dir.join("Report.XLSX");
    let lower_path = shared_dir.join("report.xlsx");
    sheetcore::xlsx::save_atomic(&upper_path, &book(777.0)).unwrap();
    session_lock::set_dir_marked_shared(&upper_path, true).unwrap();
    let ctx = egui::Context::default();

    // 1. 构造严格 v1.95 格式的占用卡（无 `peers=` 字段）+ 宿主文件名大小写不同（Report.XLSX vs report.xlsx）
    //    并把 beat 回拨 60 秒模拟跨机时钟偏差，验证新版客户端兼容 v1.95 卡片且不会因大小写误拒！
    let listener1 = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener1.local_addr().unwrap().port();
    let addr = format!("127.0.0.1:{port}");
    let secret1 = session_lock::new_room_secret().unwrap();
    let sess1 = "v195_host_session_1".to_string();
    let started1 = session_lock::now_ms().saturating_sub(5_000);
    let host1 = net::host_on_with_session(
        listener1,
        1,
        "旧版宿主".into(),
        "Report.XLSX".into(),
        secret1.clone(),
        sess1.clone(),
        started1,
    )
    .unwrap();
    let wb1 = book(777.0);
    let mut p1 = Peer::new(1);
    p1.seed_workbook(&wb1);
    host1.seed_snapshot(
        &p1,
        &wb1,
        sheetcore::sync::Cursor {
            sheet: 0,
            site: 1,
            name: "旧版宿主".into(),
            color: 1,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    let v195_card = format!(
        "version=2\nfile=Report.XLSX\nhost={addr}\nhosts={addr}\nuser=旧版宿主\nmachine=OLD-PC\npid=4321\nbeat={}\nsession={sess1}\nstarted_ms={started1}\nsecret={secret1}\n",
        session_lock::now_secs().saturating_sub(60),
    );
    session_lock::ensure_sidecar_dir(&upper_path).unwrap();
    std::fs::write(session_lock::lock_path(&upper_path), v195_card).unwrap();
    let parsed_v195 = session_lock::read(&upper_path).expect("v1.95 card must parse");
    assert_eq!(parsed_v195.peer_count, None);

    // 验证与 v1.95 卡片的 tiebreak 对称退化到 (started_ms, session)
    assert!(
        !session_lock::wins_tiebreak_with_peers(
            started1.saturating_add(1_000),
            "newer_sess",
            Some(3),
            &parsed_v195
        ),
        "对端为无 peers= 的 v1.95 卡片时，必须退化到确定性 (started_ms, session) 保持双向一致"
    );

    // 在 Windows 上用小写 `report.xlsx` 打开同一文件，应无感加入 `Report.XLSX` 宿主
    let guest_open_path = if cfg!(windows) {
        lower_path.clone()
    } else {
        upper_path.clone()
    };
    let mut guest = app();
    guest.app.my_name = "新版访客".into();
    guest.wb = sheetcore::xlsx::load(&guest_open_path).unwrap();
    guest.wb.path = Some(guest_open_path.clone());
    guest.doc.collab.auto_share = true;
    guest.try_auto_join();
    poll_apps_with_monitor_until(
        &mut [&mut guest],
        &ctx,
        8_000,
        "guest joins v1.95 host with different filename casing and skewed beat",
        |ps| ps[0].doc.collab.joined_doc && ps[0].wb.sheet(0).value(0, 0) == Value::Number(777.0),
    );
    assert_eq!(guest.net.as_ref().unwrap().connected_room_id(), sess1);

    // 2. 宿主在完全相同的 IP:port 上重启为全新 session_id 与全新随机 secret：
    //    验证访客在 room_lost 下通过 SessionMonitor 识别到 session 变化并自动转连新会话，不再永久卡在「协作已断开」。
    host1.shutdown();
    drop(host1);
    review_183_poll_until(
        &mut [&mut guest],
        6_000,
        "guest detects disconnect (room_lost)",
        |ps| ps[0].doc.collab.room_lost,
    );

    let listener2 = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let secret2 = session_lock::new_room_secret().unwrap();
    let sess2 = "restarted_host_session_2".to_string();
    let host2 = net::host_on_with_session(
        listener2,
        2,
        "重启宿主".into(),
        "Report.XLSX".into(),
        secret2.clone(),
        sess2.clone(),
        session_lock::now_ms(),
    )
    .unwrap();
    let wb2 = book(888.0);
    let mut p2 = Peer::new(2);
    p2.seed_workbook(&wb2);
    host2.seed_snapshot(
        &p2,
        &wb2,
        sheetcore::sync::Cursor {
            sheet: 0,
            site: 2,
            name: "重启宿主".into(),
            color: 2,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    session_lock::write_session_full(
        &upper_path,
        &addr,
        std::slice::from_ref(&addr),
        "重启宿主",
        &sess2,
        session_lock::now_ms(),
        &secret2,
        Some(1),
    )
    .unwrap();
    // 回拨新卡 beat 60 秒，验证即便存在时钟偏差也能通过同端口重启故障转移
    rewrite_lock_beat_skew(&upper_path, 60, false);

    poll_apps_with_monitor_until(
        &mut [&mut guest],
        &ctx,
        10_000,
        "guest fails over to restarted host on same IP:port with new session and secret",
        |ps| {
            !ps[0].doc.collab.room_lost
                && ps[0].doc.collab.joined_doc
                && ps[0].net.as_ref().map(|n| n.connected_room_id()).as_deref() == Some(sess2.as_str())
                && ps[0].wb.sheet(0).value(0, 0) == Value::Number(888.0)
        },
    );

    guest.leave_session();
    host2.shutdown();
}

#[test]
fn parked_losing_host_demotes_safely_preserving_dirty_edits_or_rejoining_clean_on_activate() {
    let env = crate::test_env::TestEnv::new("parked-losing-host-demote");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("smb-parked-demote");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let path = shared_dir.join("shared.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(100.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let ctx = egui::Context::default();

    // 主宿主甲先建房（更早 started_ms）
    let mut host_a = app();
    host_a.app.my_name = "甲".into();
    host_a.wb = sheetcore::xlsx::load(&path).unwrap();
    host_a.doc.collab.auto_share = true;
    host_a.try_auto_join();
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));
    let lock_a = session_lock::read(&path).unwrap();

    for dirty in [true, false] {
        let l_rogue = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let rogue_port = l_rogue.local_addr().unwrap().port();
        let rogue_sess = session_lock::new_session_id();
        let rogue_started = lock_a.started_ms.saturating_add(10_000);
        let rogue_net = net::host_on_with_session(
            l_rogue,
            88,
            "后台冲突宿主".into(),
            "shared.xlsx".into(),
            "rogue-pw".into(),
            rogue_sess.clone(),
            rogue_started,
        )
        .unwrap();
        let counter = rogue_net.host_peer_counter();
        let alive = rogue_net.alive_flag();

        let mut rogue = app();
        rogue.workspace.has_open_workbook = true;
        rogue.app.my_name = "后台冲突宿主".into();
        rogue.wb = sheetcore::xlsx::load(&path).unwrap();
        if dirty {
            put(&mut rogue.wb, 987.0);
            rogue.wb.dirty = true;
        }
        rogue.doc.collab.auto_share = true;
        rogue.net = Some(rogue_net);
        rogue.doc.collab.host_heartbeat = Some(HostHeartbeat::start_with_interval(
            path.clone(),
            rogue_port,
            "后台冲突宿主".into(),
            rogue_sess,
            rogue_started,
            "rogue-pw".into(),
            counter,
            Some(alive),
            Some(ctx.clone()),
            true,
            Duration::from_millis(60),
        ));
        // 切走标签页，使冲突宿主成为 TabSlot::Parked
        rogue.open_in_new_tab(PathBuf::new());
        assert_eq!(rogue.workspace.active_tab, 1);
        assert!(matches!(rogue.workspace.tabs[0], TabSlot::Parked(_)));

        // 在 Tab 1 保持活动期间，tick_session_monitor 必须检测到后台宿主落败并立即安全降级
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            rogue.tick_session_monitor(&ctx);
            if matches!(&rogue.workspace.tabs[0], TabSlot::Parked(d) if d.core.net.is_none()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            matches!(&rogue.workspace.tabs[0], TabSlot::Parked(d) if d.core.net.is_none() && d.state.collab.host_heartbeat.is_none()),
            "后台 Parked 冲突宿主落败后必须立即停止监听与心跳"
        );
        // 切回 Tab 0 验收数据完整性与自动并入行为
        rogue.switch_tab(0);
        if dirty {
            assert!(rogue.net.is_none(), "有未保存修改时切回不得静默覆盖");
            assert!(!rogue.doc.collab.auto_share);
            assert_eq!(rogue.wb.sheet(0).value(0, 0), Value::Number(987.0));
            assert!(rogue.doc.load.notice.is_some(), "应展示双宿主冲突保留本地修改提示");
        } else {
            poll_apps_with_monitor_until(
                &mut [&mut host_a, &mut rogue],
                &ctx,
                8_000,
                "clean demoted parked host rejoins winner on tab switch back",
                |ps| {
                    ps[1].net.as_ref().is_some_and(|n| !n.hosting)
                        && ps[1].doc.collab.joined_doc
                        && ps[1].net.as_ref().unwrap().connected_room_id() == lock_a.session
                },
            );
            rogue.leave_session();
        }
    }

    host_a.leave_session();
}

#[test]
fn firewalled_live_host_with_clock_skew_is_never_stolen_and_writes_fw_hint() {
    let env = crate::test_env::TestEnv::new("firewalled-live-host-clock-skew");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("smb-fw-skew");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let path = shared_dir.join("finance.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(2026.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let ctx = egui::Context::default();

    // 构造一个被防火墙/网段隔离拦截的活跃宿主卡片：使用 session_lock 测试内置的确定性超时桩地址
    // `10.255.255.1:7878`（绝不触达本机真实网络栈或受宿主机路由/ECONNREFUSED 差异影响），
    // `.lock` 和 `.elect` 的文本 beat 比本机慢 60 秒（模拟客户端时钟快 60s -> !is_fresh），
    // 但文件 mtime 是新鲜的（刚刚写入文件系统）。
    let fw_sess = "live_fw_host_sess";
    let skewed_beat = session_lock::now_secs().saturating_sub(60);
    let started_ms = session_lock::now_ms().saturating_sub(60_000);
    let lock_body = format!(
        "version=2\nfile=finance.xlsx\nhost=10.255.255.1:7878\nhosts=10.255.255.1:7878\nuser=防火墙宿主\nmachine=FW-HOST\npid=9999\nbeat={skewed_beat}\nsession={fw_sess}\nstarted_ms={started_ms}\nsecret=fwsecret123\npeers=2\n"
    );
    let elect_body = format!(
        "machine=FW-HOST\npid=9999\nbeat={skewed_beat}\nsession={fw_sess}\n"
    );
    session_lock::ensure_sidecar_dir(&path).unwrap();
    std::fs::write(session_lock::lock_path(&path), lock_body).unwrap();
    std::fs::write(session_lock::elect_path(&path), elect_body).unwrap();
    let initial_lock = session_lock::read(&path).unwrap();
    assert!(
        !session_lock::is_fresh(&initial_lock),
        "前置条件：客户端视角 .lock 文本 beat 落后 60s 呈 !is_fresh"
    );

    // 1. try_auto_join 遇到「防火墙超时 + 时钟偏差但文件时钟新鲜」的异主锁，绝不得落入 start_host_auto 抢占宿主
    let mut client_a = app();
    client_a.app.my_name = "防墙测试员A".into();
    client_a.wb = sheetcore::xlsx::load(&path).unwrap();
    client_a.doc.collab.auto_share = true;
    client_a.try_auto_join();
    assert!(
        client_a.net.is_none(),
        "防火墙受阻且文件时钟新鲜时 try_auto_join 不得另起第二个宿主"
    );
    assert_eq!(session_lock::read(&path).unwrap().session, fw_sess);
    assert!(
        std::fs::read_to_string(session_lock::elect_path(&path))
            .unwrap()
            .contains(fw_sess),
        "try_auto_join 不得抢占 .elect"
    );

    // 2. 直接调用 start_host_auto 也不得借 `!is_fresh` 绕过 UnreachableButFresh 保护抢走 .elect
    let mut client_a2 = app();
    client_a2.app.my_name = "防墙测试员A2".into();
    client_a2.wb = sheetcore::xlsx::load(&path).unwrap();
    client_a2.doc.collab.auto_share = true;
    client_a2.start_host_auto(&path);
    assert!(
        client_a2.net.is_none(),
        "start_host_auto 不得抢占防火墙受阻的存活宿主"
    );
    assert_eq!(session_lock::read(&path).unwrap().session, fw_sess);
    assert!(
        std::fs::read_to_string(session_lock::elect_path(&path))
            .unwrap()
            .contains(fw_sess),
        "start_host_auto 不得抢占 .elect"
    );

    // 3. SessionMonitor 路径：不得派发 AutoHost 抢占 .elect，而是识别为 UnreachableButFresh 并写入 .fw 提示
    session_lock::clear_join_blocked_hint(&path);
    let mut client_b = app();
    client_b.app.my_name = "防墙测试员B".into();
    client_b.wb = sheetcore::xlsx::load(&path).unwrap();
    client_b.doc.collab.auto_share = true;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        client_b.tick_session_monitor(&ctx);
        if client_b.status.contains("防火墙")
            && session_lock::read_join_blocked_hint(&path).as_deref() == Some("防墙测试员B")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(
        client_b.net.is_none(),
        "SessionMonitor 面对时钟偏差 + 防火墙受阻宿主绝不得开启第二个宿主"
    );
    assert!(
        client_b.status.contains("防火墙"),
        "SessionMonitor 应发出防火墙受阻状态提示，实际：{}",
        client_b.status
    );
    assert_eq!(
        session_lock::read_join_blocked_hint(&path).as_deref(),
        Some("防墙测试员B"),
        "SessionMonitor 必须写入 .fw 防火墙受阻提示"
    );
    assert_eq!(session_lock::read(&path).unwrap().session, fw_sess);
    assert!(
        std::fs::read_to_string(session_lock::elect_path(&path))
            .unwrap()
            .contains(fw_sess),
        "SessionMonitor 不得抢占 .elect"
    );

    // 4. check_save_host 同样应识别为活跃异主，阻止直接覆盖原文件
    assert!(
        SheetApp::check_save_host(&path, None).is_some(),
        "check_save_host 必须阻止覆盖存在时钟偏差的防火墙受阻宿主原文件"
    );
}

fn collab_ux_fix_connect_pair(
    env: &crate::test_env::TestEnv,
    wb: sheetcore::Workbook,
    invite_blank_guest: bool,
) -> (Box<SheetApp>, Box<SheetApp>) {
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let mut host = app();
    host.workspace.show_start = false;
    host.app.my_name = "主持人".into();
    host.wb = wb.clone();
    host.start_host();
    let (Some(addr), secret) = host.active_share_addr_and_secret() else {
        panic!("host should start listening");
    };
    assert!(!addr.is_empty(), "host should start listening");

    let mut guest = app();
    guest.workspace.show_start = false;
    guest.app.my_name = "访客".into();
    if !invite_blank_guest {
        guest.wb = wb;
    }
    guest.dialogs.collab_chart_app.join_addr = addr;
    guest.doc.collab.room_password = secret;
    guest.join_shared();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest joins host session",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    (host, guest)
}

#[test]
fn collab_ux_fix_2a_live_cf_sync_format_painter_and_undo() {
    use sheetcore::cf::{CfKind, CfOp, Dxf};
    let env = crate::test_env::TestEnv::new("collab-ux-fix-2a-cf");
    let mut wb = book(120.0);
    wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(80.0), formula: None });

    // Unit-check ConditionalPastePatch::uses_cf() & label() for CF-only patch
    {
        let mut after = wb.clone();
        after.sheet_mut(0).cf.dxfs.push(Dxf { bold: true, ..Default::default() });
        after.sheet_mut(0).cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 0, 0, 0)],
            rules: vec![sheetcore::cf::CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::CellIs { op: CfOp::Greater, a: "10".into(), b: String::new(), dxf: 0 },
            }],
            ..Default::default()
        });
        let patch = sheetcore::cell_shift_patch::ConditionalPastePatch::between(
            &wb, &after, 0, false, false,
        )
        .expect("CF-only diff must produce ConditionalPastePatch");
        assert!(patch.uses_cf());
        assert_eq!(patch.label(), "条件格式");
    }

    let (mut host, mut guest) = collab_ux_fix_connect_pair(&env, wb, false);

    // 1. Host adds a CF rule with Dxf -> syncs live to guest via ConditionalPastePatch
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    let red_dxf = Dxf {
        bold: true,
        fill: Some([255, 199, 206]),
        color: Some([156, 0, 6]),
        ..Default::default()
    };
    host.add_cf_with_dxf(
        red_dxf.clone(),
        CfKind::CellIs {
            op: CfOp::Greater,
            a: "100".into(),
            b: String::new(),
            dxf: 0,
        },
    );
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host CF rule syncs to guest",
        |p| p[1].wb.sheet(0).cf.blocks.len() == 1,
    );
    assert_eq!(guest.wb.sheet(0).cf, host.wb.sheet(0).cf);
    assert!(guest.wb.sheet(0).cf.dxfs.contains(&red_dxf));
    assert!(
        host.host_receipt_covers_workbook(),
        "CF synced via ConditionalPastePatch must keep host_receipt_covers_workbook true"
    );

    // 2. Guest adds a CF rule with Dxf -> syncs live to host
    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    let green_dxf = Dxf {
        fill: Some([198, 239, 206]),
        color: Some([0, 97, 0]),
        ..Default::default()
    };
    guest.add_cf_with_dxf(
        green_dxf.clone(),
        CfKind::Top {
            top: true,
            percent: false,
            n: 1,
            dxf: 0,
        },
    );
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest CF rule syncs to host",
        |p| p[0].wb.sheet(0).cf.blocks.len() == 2 && p[1].wb.sheet(0).cf.blocks.len() == 2,
    );
    assert_eq!(host.wb.sheet(0).cf, guest.wb.sheet(0).cf);
    assert!(host.wb.sheet(0).cf.dxfs.contains(&green_dxf));

    // 2b. Delegated host save receipt clears guest cf_dirty and prunes synced_cf
    let shared_path = env.path("cf-delegated.xlsx");
    guest.wb.path = Some(shared_path.clone());
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, shared_path));
    assert!(guest.wb.sheet(0).cf_dirty);
    assert!(!guest.doc.collab.synced_cf.is_empty());
    assert!(
        guest.host_receipt_covers_workbook(),
        "delegated guest CF edits via ConditionalPastePatch must keep host_receipt_covers_workbook true"
    );
    let clock = guest.doc.collab.peer.as_ref().map(|p| p.clock).unwrap_or(0);
    let wm = host
        .net
        .as_ref()
        .and_then(|n| n.current_watermark_cursor())
        .map(|(w, _)| w);
    doc_io::save::receive_host_save_with_watermark(&mut *guest, clock, wm);
    assert!(
        !guest.wb.sheet(0).cf_dirty,
        "delegated host save receipt must clear synced cf_dirty"
    );
    assert!(
        guest.doc.collab.synced_cf.is_empty(),
        "delegated host save receipt must prune synced_cf"
    );

    // 3. Guest Format Painter copies A1 CF onto C1 -> syncs live to host
    let ctx = egui::Context::default();
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.ribbon_action("FormatPainter", &ctx);
    assert!(guest.clipboard.format_painter.is_some());
    guest.sel = (0, 2);
    guest.sel_end = (0, 2);
    guest.apply_format_painter();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest format painter CF syncs to host",
        |p| p[0].wb.sheet(0).cf.blocks.len() == 3 && p[1].wb.sheet(0).cf.blocks.len() == 3,
    );
    assert_eq!(host.wb.sheet(0).cf, guest.wb.sheet(0).cf);
    assert_eq!(host.wb.sheet(0).cf.blocks[2].ranges, vec![(0, 2, 0, 2)]);

    // 4. Guest undoes the Format Painter CF -> syncs undo live to host
    assert!(guest.apply_undo(false), "guest CF undo should succeed");
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest CF undo syncs to host",
        |p| p[0].wb.sheet(0).cf.blocks.len() == 2 && p[1].wb.sheet(0).cf.blocks.len() == 2,
    );
    assert_eq!(host.wb.sheet(0).cf, guest.wb.sheet(0).cf);

    // 5. Disconnected guest cannot silently edit CF locally
    guest.doc.collab.room_lost = true;
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.add_cf_with_dxf(
        red_dxf,
        CfKind::CellIs {
            op: CfOp::Less,
            a: "50".into(),
            b: String::new(),
            dxf: 0,
        },
    );
    assert_eq!(guest.wb.sheet(0).cf.blocks.len(), 2);
    assert_eq!(guest.app.status_level, crate::app_state::StatusLevel::Warn);

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_ux_fix_2b_2c_chart_host_warn_and_invite_guest_missing_chart_notice() {
    let env = crate::test_env::TestEnv::new("collab-ux-fix-2bc-chart");
    let mut wb = book(10.0);
    wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(20.0), formula: None });
    let ch = sheetcore::chart_write::chart_from_selection(
        wb.sheet(0),
        &wb.sheet(0).name,
        (0, 0, 1, 0),
        "营收图",
        sheetcore::charts::ChartKind::Column,
    );
    wb.sheet_mut(0).charts.push(ch.clone());

    // Gen 5: Invite-code guest receives full regular charts via CellShiftOverlay (no collab_skipped_charts notice).
    let (mut host, mut guest) = collab_ux_fix_connect_pair(&env, wb, true);
    assert_eq!(guest.wb.sheet(0).charts.len(), 1);
    assert_eq!(guest.wb.sheet(0).charts[0].title, "营收图");
    assert_ne!(
        guest.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_skipped_charts"),
        "Gen 5 invite guest must receive regular charts without skipped-chart notice"
    );

    // Gen 5: Host inserts a chart during active collab -> syncs via RoomTx to both host and guest
    // (no local-only warning banner or structural-undo disclaimer).
    host.doc.load.notice = None;
    let idx = host.insert_chart_in_memory(ch).expect("host can insert chart");
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host chart insert syncs via Gen 5 RoomTx",
        |p| p[0].wb.sheet(0).charts.len() == 2 && p[1].wb.sheet(0).charts.len() == 2,
    );
    assert_ne!(
        host.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_chart_local_only"),
        "Gen 5 chart insert must not surface local-only warning when all peers support Gen 5"
    );
    host.delete_chart_at(idx);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host chart delete syncs via Gen 5 RoomTx",
        |p| p[0].wb.sheet(0).charts.len() == 1 && p[1].wb.sheet(0).charts.len() == 1,
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_ux_fix_3_outline_visibility_hyperlinks_and_unsynced_guards() {
    let env = crate::test_env::TestEnv::new("collab-ux-fix-3-guards");
    let mut wb = book(1.0);
    {
        let sh = wb.sheet_mut(0);
        // Nested outline groups (rows 1..=3 level 1, rows 1..=2 level 2) exercise deduplication in toggle_detail
        sh.row_levels.insert(1, 2);
        sh.row_levels.insert(2, 2);
        sh.row_levels.insert(3, 1);
        sh.hyperlinks.insert(
            (0, 0),
            sheetcore::hyperlinks::Hyperlink {
                external: true,
                target: "https://example.com".into(),
                ..Default::default()
            },
        );
        sh.textboxes.push(sheetcore::textbox::TextBox {
            text: "备注框".into(),
            ..Default::default()
        });
    }
    let (mut host, mut guest) = collab_ux_fix_connect_pair(&env, wb, false);
    let ctx = egui::Context::default();
    let shared_path = env.path("outline-delegated.xlsx");
    guest.wb.path = Some(shared_path.clone());
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, shared_path));
    guest.wb.sheet_mut(0).hyperlinks_dirty = false;
    guest.wb.sheet_mut(0).textboxes_dirty = false;
    guest.wb.dirty = false;
    assert!(guest.host_receipt_covers_workbook());

    // 1. Guest can collapse & expand outline visibility and it syncs live via HiddenRows
    guest.set_outline_level(true, 1);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest outline collapse syncs to host",
        |p| p[0].wb.sheet(0).hidden_rows_user.contains(&1) && p[0].wb.sheet(0).hidden_rows_user.contains(&2),
    );
    guest.sel = (1, 0);
    guest.sel_end = (2, 0);
    structural_ops::toggle_detail(&mut *guest, false);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest toggle_detail expand syncs to host",
        |p| !p[0].wb.sheet(0).hidden_rows_user.contains(&1) && !p[0].wb.sheet(0).hidden_rows_user.contains(&2),
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "toggle_detail must mark layout synced so guest host_receipt_covers_workbook stays true"
    );

    // 2. Gen 6 Batch 1: group_rows and PageBreakInsert now live-sync symmetrically for guest & host!
    guest.sel = (5, 0);
    guest.sel_end = (6, 0);
    structural_ops::group_rows(&mut *guest);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest group_rows syncs live to host",
        |p| {
            p[0].wb.sheet(0).row_levels.get(&5) == Some(&1)
                && p[0].wb.sheet(0).row_levels.get(&6) == Some(&1)
                && p[1].wb.sheet(0).row_levels.get(&5) == Some(&1)
        },
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "synced guest group_rows must keep host_receipt_covers_workbook true"
    );

    guest.sel = (4, 0);
    guest.sel_end = (4, 0);
    guest.ribbon_action("PageBreakInsert", &ctx);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest PageBreakInsert syncs live to host",
        |p| {
            p[0].wb.sheet(0).page.row_breaks.contains(&4)
                && p[1].wb.sheet(0).page.row_breaks.contains(&4)
        },
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "synced guest PageBreakInsert must keep host_receipt_covers_workbook true"
    );

    // 3. Guest can clear_hyperlinks_in_sel and it syncs live to host
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.clear_hyperlinks_in_sel();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest clear_hyperlinks syncs to host",
        |p| !p[0].wb.sheet(0).hyperlinks.contains_key(&(0, 0)),
    );
    assert!(!guest.wb.sheet(0).hyperlinks.contains_key(&(0, 0)));

    // Gen 5: TextBoxes/Shapes sync via snapshot overlay & RoomTx with full host+guest equality.
    assert_eq!(guest.wb.sheet(0).textboxes.len(), 1);
    assert_eq!(guest.wb.sheet(0).textboxes[0].text, "备注框");
    guest.tb_open_edit(0);
    assert!(guest.dialogs.collab_chart_app.tb_dlg.is_some());
    guest.dialogs.collab_chart_app.tb_dlg = None;
    let tb_rects = vec![(0usize, (0.0, 0.0, 100.0, 60.0))];
    let tbs_snap = guest.wb.sheet(0).textboxes.clone();
    assert!(guest.tb_drag_begin(egui::pos2(50.0, 30.0), &tb_rects, &tbs_snap).is_some());
    let mut edited_tb = guest.wb.sheet(0).textboxes[0].clone();
    edited_tb.text = "协同修订备注".into();
    guest.tb_commit(0, edited_tb);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest tb_commit syncs live to host",
        |p| {
            p[0].wb.sheet(0).textboxes.len() == 1
                && p[0].wb.sheet(0).textboxes[0].text == "协同修订备注"
                && p[1].wb.sheet(0).textboxes[0].text == "协同修订备注"
        },
    );
    host.tb_delete(0);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host tb_delete syncs live to guest",
        |p| p[0].wb.sheet(0).textboxes.is_empty() && p[1].wb.sheet(0).textboxes.is_empty(),
    );

    // 4. Host group_rows and PageBreakInsert also live-sync to guest without stale unsynced warnings.
    host.sel = (7, 0);
    host.sel_end = (8, 0);
    structural_ops::group_rows(&mut *host);
    assert!(!host.status.contains("暂不同步"), "{}", host.status);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host group_rows syncs live to guest",
        |p| p[1].wb.sheet(0).row_levels.get(&7) == Some(&1),
    );

    host.sel = (9, 0);
    host.sel_end = (9, 0);
    host.ribbon_action("PageBreakInsert", &ctx);
    assert!(!host.status.contains("暂不同步"), "{}", host.status);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host PageBreakInsert syncs live to guest",
        |p| p[1].wb.sheet(0).page.row_breaks.contains(&9),
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_ux_fix_3_host_sheet_visibility_sync_and_guest_tab_switch() {
    let env = crate::test_env::TestEnv::new("collab-ux-fix-3-sheet-vis");
    let mut wb = book(1.0);
    wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    assert_eq!(wb.sheets.len(), 2);

    // Helper checks: both host and guest allowed during collab (room_lost=false, supported=true),
    // while room_lost or legacy protocol generation blocks visibility edits.
    assert!(structural_ops::sheet_visibility_unavailable_reason(&wb, false, true, false).is_none());
    assert!(structural_ops::sheet_visibility_unavailable_reason(&wb, true, true, false).is_some());
    assert!(structural_ops::sheet_visibility_unavailable_reason(&wb, false, false, false).is_some());
    let enabled_rows = ctx_menu_ops::build_tab_ctx_menu_rows_with_visibility(&wb, true, true);
    let legacy_rows = ctx_menu_ops::build_tab_ctx_menu_rows_with_visibility(&wb, false, false);
    assert!(
        enabled_rows.iter().any(|r| r.act == Some(ctx_menu_ops::CtxAct::HideSheet) && r.enabled),
        "collab host and guest should both have HideSheet enabled"
    );
    assert!(
        legacy_rows.iter().any(|r| r.act == Some(ctx_menu_ops::CtxAct::HideSheet) && !r.enabled),
        "legacy/disconnected peers should have HideSheet disabled"
    );

    let (mut host, mut guest) = collab_ux_fix_connect_pair(&env, wb, false);
    assert_eq!(host.sheet_idx, 0);
    assert_eq!(guest.sheet_idx, 0);

    // Guest has equal full permission: guest can hide & unhide Sheet2 and both peers converge
    guest.switch_sheet_view(1);
    guest.hide_current_sheet();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest hide syncs to host and switches guest back to Sheet1",
        |p| p[0].wb.sheets[1].is_hidden() && p[1].wb.sheets[1].is_hidden() && p[1].sheet_idx == 0,
    );
    assert!(guest.unhide_sheet(1));
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest unhide syncs to host",
        |p| !p[0].wb.sheets[1].is_hidden() && !p[1].wb.sheets[1].is_hidden(),
    );

    // Guest is actively editing on Sheet1 when host hides Sheet1 -> edit must be cancelled and tab switched to Sheet2
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.begin_edit(Some("未提交草稿".into()));
    assert!(guest.editing.is_some());

    // Host hides Sheet1 -> coordinated RoomTx commits on both peers -> guest cancels edit, hides Sheet1, switches to Sheet2
    host.hide_current_sheet();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host sheet hide syncs to guest and switches both tabs",
        |p| {
            p[0].wb.sheets[0].is_hidden()
                && p[0].sheet_idx == 1
                && p[1].wb.sheets[0].is_hidden()
                && p[1].sheet_idx == 1
        },
    );
    assert!(
        guest.editing.is_none(),
        "hiding active sheet must cancel active cell edit"
    );
    guest.cancel_edit();
    assert_eq!(
        guest.sheet_idx, 1,
        "subsequent cancel_edit must not jump guest back to hidden sheet"
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_ux_fix_6a_6b_rejoin_lww_lost_and_style_merge_cas() {
    let env = crate::test_env::TestEnv::new("collab-ux-fix-6ab-rejoin");
    let wb = book(10.0);
    let (mut host, mut guest) = collab_ux_fix_connect_pair(&env, wb, false);
    let green = [0, 200, 0];
    let red = [200, 0, 0];

    // Disconnect guest cleanly (captures rejoin_style_baseline on Disconnected)
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest enters room_lost",
        |p| p[1].doc.collab.room_lost,
    );

    // Offline guest edits:
    // - A1 cell edit (will lose LWW to host's higher-ts updates)
    let guest_cell = Cell { value: Value::Text("guest-offline".into()), formula: None };
    let _ = guest.doc.collab.peer.as_mut().unwrap().local_set(0, 0, 0, &guest_cell);
    guest.wb.sheet_mut(0).set(0, 0, guest_cell);
    // - B1 style (will conflict with host's red fill -> CAS skip) & C1 style (no conflict -> replay)
    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    assert!(guest.apply_style_xy(move |st, _, _| st.fill = Some(green)));
    guest.sel = (0, 2);
    guest.sel_end = (0, 2);
    assert!(guest.apply_style_xy(move |st, _, _| st.fill = Some(green)));
    // - D1:E1 merge (will conflict with host's overlapping D1:D2 -> CAS skip) & F1:G1 merge (no conflict -> replay)
    guest.sel = (0, 3);
    guest.sel_end = (0, 4);
    guest.toggle_merge(true);
    guest.sel = (0, 5);
    guest.sel_end = (0, 6);
    guest.toggle_merge(true);

    // Concurrent host edits while guest is offline:
    // - Bump host clock twice on A1 so host wins LWW over guest_cell
    for text in ["host-step-1", "host-newer"] {
        host.sel = (0, 0);
        host.sel_end = (0, 0);
        host.begin_edit(Some(text.into()));
        assert!(host.commit_edit(None));
    }
    // - B1 red fill
    host.sel = (0, 1);
    host.sel_end = (0, 1);
    assert!(host.apply_style_xy(move |st, _, _| st.fill = Some(red)));
    // - D1:D2 overlapping merge
    host.sel = (0, 3);
    host.sel_end = (1, 3);
    host.toggle_merge(true);

    // Wait for guest automatic reconnect & replay
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        10000,
        "guest reconnects and replays non-conflicting offline edits",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && !p[1].doc.collab.room_lost
                && p[0].wb.styles.get(p[0].wb.sheet(0).style_of(0, 2)).fill == Some(green)
                && p[0].wb.sheet(0).merges.contains(&(0, 5, 0, 6))
        },
    );

    // Verify winners & CAS skips converged on BOTH peers
    for peer_app in [&host, &guest] {
        let sh = peer_app.wb.sheet(0);
        assert_eq!(sh.value(0, 0), Value::Text("host-newer".into()));
        assert_eq!(peer_app.wb.styles.get(sh.style_of(0, 1)).fill, Some(red));
        assert_eq!(peer_app.wb.styles.get(sh.style_of(0, 2)).fill, Some(green));
        assert!(sh.merges.contains(&(0, 3, 1, 3)));
        assert!(!sh.merges.contains(&(0, 3, 0, 4)));
        assert!(sh.merges.contains(&(0, 5, 0, 6)));
    }
    // Guest must have archived all 3 conflicts (A1 cell LWW-lost, B1 style CAS, D1:E1 merge CAS) and emitted Warn
    let drafts = &guest.doc.collab.cancelled_offline_drafts;
    assert!(
        drafts.iter().any(|d| d.row == 0 && d.col == 0 && d.reason.contains("已被他人更新")),
        "A1 LWW-lost cell edit must be archived: {drafts:?}"
    );
    assert!(
        drafts.iter().any(|d| d.row == 0 && d.col == 1 && d.style_changed),
        "B1 style CAS conflict must be archived: {drafts:?}"
    );
    assert!(
        drafts.iter().any(|d| d.merge_rect == Some((0, 3, 0, 4))),
        "D1:E1 merge CAS conflict must be archived: {drafts:?}"
    );
    assert_eq!(guest.app.status_level, crate::app_state::StatusLevel::Warn);
    assert!(
        guest.status.contains("跳过") && guest.status.contains("冲突草稿"),
        "status should report skipped conflicts: {}",
        guest.status
    );

    // Second disconnect: ONLY conflicting edits (replayed_count == 0, conflict_count > 0) must still emit Warn!
    guest.clear_cancelled_offline_drafts();
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest enters room_lost for all-conflict round",
        |p| p[1].doc.collab.room_lost,
    );
    let lost_again = Cell { value: Value::Text("guest-offline-2".into()), formula: None };
    let _ = guest.doc.collab.peer.as_mut().unwrap().local_set(0, 0, 0, &lost_again);
    guest.wb.sheet_mut(0).set(0, 0, lost_again);
    for text in ["host-round-2a", "host-round-2b"] {
        host.sel = (0, 0);
        host.sel_end = (0, 0);
        host.begin_edit(Some(text.into()));
        assert!(host.commit_edit(None));
    }
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        10000,
        "guest reconnects with zero replayed ops and 1 LWW conflict",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && !p[1].doc.collab.room_lost
                && p[1].wb.sheet(0).value(0, 0) == Value::Text("host-round-2b".into())
        },
    );
    assert_eq!(guest.app.status_level, crate::app_state::StatusLevel::Warn);
    assert!(
        guest.status.contains("1 处修改因他人更新而跳过") && !guest.status.contains("补发了"),
        "all-conflict status should not claim replayed edits: {}",
        guest.status
    );
    assert_eq!(guest.doc.collab.cancelled_offline_drafts.len(), 1);

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_ux_fix_6b_delta_sync_reconnect_replays_styles_merges_and_coalesces_noop() {
    let env = crate::test_env::TestEnv::new("collab-ux-fix-6b-delta-sync");
    let mut wb = book(10.0);
    // Pre-existing merge A5:B6 (4,0,5,1) for offline unmerge-then-smaller-merge (4,0,4,1) test
    wb.sheet_mut(0).merges.push((4, 0, 5, 1));
    let (mut host, mut guest) = collab_ux_fix_connect_pair(&env, wb, false);
    let green = [0, 200, 0];
    let red = [200, 0, 0];

    // Perform >= 1 live op BEFORE disconnect so guest advances resume_watermark >= 1 (triggers delta sync on reconnect!)
    host.sel = (2, 0);
    host.sel_end = (2, 0);
    host.begin_edit(Some("=1+2".into()));
    assert!(host.commit_edit(None));
    host.drain_collab_outbox_all();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "live formula op advances guest watermark before disconnect",
        |p| {
            p[1].wb.sheet(0).formula_of(2, 0) == Some("=1+2")
                && p[1].wb.sheet(0).value(2, 0) == Value::Number(3.0)
                && p[1].wb.sheet(0).merges.contains(&(4, 0, 5, 1))
                && p[0]
                    .net
                    .as_ref()
                    .and_then(|n| n.current_watermark_cursor())
                    .is_some_and(|(seq, _)| seq >= 1)
        },
    );

    // Disconnect guest cleanly
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest enters room_lost after delta watermark",
        |p| p[1].doc.collab.room_lost,
    );

    // Offline guest edits:
    // 1. Unconflicted style on B1 -> MUST replay & broadcast to host (not skipped by delta-retained local style!)
    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    assert!(guest.apply_style_xy(move |st, _, _| st.fill = Some(green)));
    // 2. Conflicted style on C1 -> host sets red -> MUST skip & archive
    guest.sel = (0, 2);
    guest.sel_end = (0, 2);
    assert!(guest.apply_style_xy(move |st, _, _| st.fill = Some(green)));
    // 2b. Net no-op style toggle on J1 (bold on then off offline) while host concurrently colors J1 -> MUST NOT archive conflict!
    guest.sel = (0, 9);
    guest.sel_end = (0, 9);
    assert!(guest.apply_style_xy(|st, _, _| st.bold = true));
    assert!(guest.apply_style_xy(|st, _, _| st.bold = false));
    // 3. Unconflicted merge F1:G1 -> MUST replay & broadcast to host
    guest.sel = (0, 5);
    guest.sel_end = (0, 6);
    guest.toggle_merge(true);
    // 3b. Unmerge larger A5:B6 (4,0,5,1) then merge lexicographically-smaller A5:B5 (4,0,4,1) -> unmerge must run first!
    guest.sel = (4, 0);
    guest.sel_end = (5, 1);
    guest.toggle_merge(false);
    guest.sel = (4, 0);
    guest.sel_end = (4, 1);
    guest.toggle_merge(true);
    // 4. Overlapping merge D1:E1 -> host merges D1:D2 -> MUST skip & archive without leaving overlapping merges
    guest.sel = (0, 3);
    guest.sel_end = (0, 4);
    guest.toggle_merge(true);
    // 5. Net no-op merge toggle on H1:I1 (merge then unmerge offline) -> host merges H1:I1 -> MUST NOT undo host's merge!
    guest.sel = (0, 7);
    guest.sel_end = (0, 8);
    guest.toggle_merge(true);
    guest.toggle_merge(false);
    // 6. Stale-value formula op matching host's already-evaluated "=1+2" at (2, 0) -> MUST NOT falsely archive as LWW conflict!
    let my_site = guest.doc.collab.peer.as_ref().unwrap().site;
    guest.doc.collab.rejoin_outbox = Some((
        guest.doc_uid,
        vec![sheetcore::sync::Op {
            sheet: 0,
            row: 2,
            col: 0,
            value: sheetcore::sync::ValueWire::Empty,
            formula: Some("=1+2".into()),
            ts: 2,
            site: my_site,
        }],
    ));

    // Concurrent host edits while guest is offline
    host.sel = (0, 2);
    host.sel_end = (0, 2);
    assert!(host.apply_style_xy(move |st, _, _| st.fill = Some(red)));
    host.sel = (0, 9);
    host.sel_end = (0, 9);
    assert!(host.apply_style_xy(move |st, _, _| st.fill = Some(red)));
    host.sel = (0, 3);
    host.sel_end = (1, 3);
    host.toggle_merge(true);
    host.sel = (0, 7);
    host.sel_end = (0, 8);
    host.toggle_merge(true);
    host.drain_collab_outbox_all();

    // Wait for guest delta -> full resync -> clean replay!
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        12000,
        "guest reconnects via full resync and converges styles & merges",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && !p[1].doc.collab.room_lost
                && p[0].wb.styles.get(p[0].wb.sheet(0).style_of(0, 1)).fill == Some(green)
                && p[0].wb.sheet(0).merges.contains(&(0, 5, 0, 6))
                && p[0].wb.sheet(0).merges.contains(&(4, 0, 4, 1))
                && !p[0].wb.sheet(0).merges.contains(&(4, 0, 5, 1))
                && p[1].wb.sheet(0).merges.contains(&(0, 7, 0, 8))
        },
    );

    for peer_app in [&host, &guest] {
        let sh = peer_app.wb.sheet(0);
        assert_eq!(peer_app.wb.styles.get(sh.style_of(0, 1)).fill, Some(green));
        assert_eq!(peer_app.wb.styles.get(sh.style_of(0, 2)).fill, Some(red));
        assert_eq!(peer_app.wb.styles.get(sh.style_of(0, 9)).fill, Some(red));
        assert!(sh.merges.contains(&(0, 5, 0, 6)), "unconflicted offline merge must converge");
        assert!(sh.merges.contains(&(4, 0, 4, 1)), "unmerge-then-smaller-merge must apply A5:B5");
        assert!(!sh.merges.contains(&(4, 0, 5, 1)), "unmerge-then-smaller-merge must remove A5:B6");
        assert!(sh.merges.contains(&(0, 3, 1, 3)), "host merge D1:D2 must survive");
        assert!(!sh.merges.contains(&(0, 3, 0, 4)), "conflicting overlapping merge D1:E1 must be cleared");
        assert!(sh.merges.contains(&(0, 7, 0, 8)), "guest net no-op merge toggle must not undo host merge H1:I1");
    }
    let drafts = &guest.doc.collab.cancelled_offline_drafts;
    assert_eq!(
        drafts.len(),
        2,
        "only C1 style and D1:E1 merge should be archived (no false conflict on formula, no-op style/merge, or unmerge+shrink): {drafts:?}"
    );
    assert!(drafts.iter().any(|d| d.row == 0 && d.col == 2 && d.style_changed));
    assert!(drafts.iter().any(|d| d.merge_rect == Some((0, 3, 0, 4))));
    assert_eq!(guest.app.status_level, crate::app_state::StatusLevel::Warn);

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_ux_fix_6c_sheet_protection_dialog_structural_and_meta_enforcement() {
    use sheetcore::protection::{ProtPerms, SheetProtection};
    use sheetcore::sync::SheetMetaKind;
    let env = crate::test_env::TestEnv::new("collab-ux-fix-6c-prot");
    let wb = book(99.0);
    let (mut host, mut guest) = collab_ux_fix_connect_pair(&env, wb, false);

    // 1. Gen 6 Batch 1: Guest can now open Protect Sheet dialog symmetrically (host still arbitrates).
    guest.open_protect_sheet_dialog();
    assert!(guest.dialogs.security.protect_dlg.is_some());
    guest.dialogs.security.protect_dlg = None;

    // 2. Host turns on Sheet Protection (denying InsertRows, FormatColumns, FormatRows, EditObjects, InsertHyperlinks)
    host.wb.sheet_mut(0).protection = Some(SheetProtection {
        algorithm: String::new(),
        hash: String::new(),
        salt: String::new(),
        spin: 0,
        legacy: None,
        sheet: true,
        objects: true,
        scenarios: true,
        perms: ProtPerms::default(),
    });
    // Guest intentionally does NOT have local protection (simulates unsynced/stale guest state).
    let orig_col_w = host.wb.sheet(0).cols.size(0);
    let orig_row_h = host.wb.sheet(0).rows.size(0);

    // 3. Guest attempts structural InsertRows -> host CheckStructural rejects it
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        4000,
        "host rejects protected structural InsertRows",
        |p| p[1].status.contains("受保护"),
    );
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(99.0));
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(99.0));

    // 4. Guest broadcasts disallowed SheetMeta ops (ColWidths, HiddenCols, RowHeights, HiddenRows, Note, Hyperlink)
    //    -> host intercepts all of them, preserves authoritative host state, and broadcasts reverts back to guest!
    {
        let gsh = guest.wb.sheet_mut(0);
        gsh.cols.set_many(vec![(0, 222.0)]);
        gsh.hidden_cols.insert(1);
        gsh.rows.set_many(vec![(0, 88.0)]);
        gsh.hidden_rows_user.insert(2);
        gsh.notes.insert(
            sheetcore::CellRef::new(0, 0),
            sheetcore::notes::Note { r: 0, c: 0, author: "访客".into(), text: "未授权批注".into() },
        );
        gsh.hyperlinks.insert(
            (0, 0),
            sheetcore::hyperlinks::Hyperlink {
                external: true,
                target: "https://evil.example".into(),
                ..Default::default()
            },
        );
        gsh.filter = Some(sheetcore::sort_filter::Filter::new(0, 0, 2, 2));
    }
    let gnet = guest.net.as_ref().unwrap();
    assert!(gnet.broadcast_sheet_meta(0, SheetMetaKind::ColWidths(vec![(0, 222.0)])));
    assert!(gnet.broadcast_sheet_meta(0, SheetMetaKind::HiddenCols(vec![(1, true)])));
    assert!(gnet.broadcast_sheet_meta(0, SheetMetaKind::RowHeights(vec![(0, 88.0)])));
    assert!(gnet.broadcast_sheet_meta(0, SheetMetaKind::HiddenRows(vec![(2, true)])));
    assert!(gnet.broadcast_sheet_meta(
        0,
        SheetMetaKind::Note { row: 0, col: 0, text: Some("未授权批注".into()), author: "访客".into() }
    ));
    assert!(gnet.broadcast_sheet_meta(
        0,
        SheetMetaKind::Hyperlink {
            row: 0,
            col: 0,
            target: Some("https://evil.example".into()),
            tooltip: String::new(),
        }
    ));
    assert!(gnet.broadcast_sheet_meta(
        0,
        SheetMetaKind::AutoFilter { range: Some((0, 0, 2, 2)) }
    ));

    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host reverts all disallowed guest SheetMeta ops",
        |p| {
            let gsh = p[1].wb.sheet(0);
            (gsh.cols.size(0) - orig_col_w).abs() < 0.01
                && !gsh.hidden_cols.contains(&1)
                && (gsh.rows.size(0) - orig_row_h).abs() < 0.01
                && !gsh.hidden_rows_user.contains(&2)
                && !gsh.notes.contains_key(&sheetcore::CellRef::new(0, 0))
                && !gsh.hyperlinks.contains_key(&(0, 0))
                && gsh.filter.is_none()
        },
    );
    let hsh = host.wb.sheet(0);
    assert!((hsh.cols.size(0) - orig_col_w).abs() < 0.01);
    assert!(!hsh.hidden_cols.contains(&1));
    assert!((hsh.rows.size(0) - orig_row_h).abs() < 0.01);
    assert!(!hsh.hidden_rows_user.contains(&2));
    assert!(!hsh.notes.contains_key(&sheetcore::CellRef::new(0, 0)));
    assert!(!hsh.hyperlinks.contains_key(&(0, 0)));
    assert!(hsh.filter.is_none());
    assert_eq!(host.app.status_level, crate::app_state::StatusLevel::Warn);

    guest.leave_session();
    host.leave_session();
}

#[cfg(test)]
pub(crate) fn connect_shared_drive_delegated_pair(
    env: &crate::test_env::TestEnv,
    file_name: &str,
    wb: sheetcore::Workbook,
) -> (PathBuf, Box<SheetApp>, Box<SheetApp>) {
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path(file_name);
    sheetcore::xlsx::save_atomic(&path, &wb).expect("save baseline shared xlsx");

    let mut host = app();
    host.workspace.show_start = false;
    host.app.my_name = "主持人".into();
    host.wb = sheetcore::xlsx::load(&path).expect("host load baseline");
    host.start_host_auto(&path);
    let (Some(addr), secret) = host.active_share_addr_and_secret() else {
        panic!("host should start listening on shared drive workbook");
    };

    let mut guest = app();
    guest.workspace.show_start = false;
    guest.app.my_name = "协作者".into();
    guest.wb = sheetcore::xlsx::load(&path).expect("guest load baseline");
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, path.clone()));
    guest.dialogs.collab_chart_app.join_addr = addr;
    guest.doc.collab.room_password = secret;
    guest.join_shared();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest joins shared-drive host",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert!(guest.is_delegated_collab_client());
    assert!(guest.host_receipt_covers_workbook());
    (path, host, guest)
}

#[cfg(test)]
fn drive_guest_delegated_save(host: &mut SheetApp, guest: &mut SheetApp, stage: &str) {
    assert!(guest.wb.dirty, "{stage}: guest should be dirty before Ctrl+S");
    guest.save(false);
    assert!(
        guest.doc.collab.delegated_save_pending.is_some(),
        "{stage}: delegated save should be accepted, status={}",
        guest.status
    );
    let deadline = Instant::now() + Duration::from_secs(12);
    while host.wb.dirty
        || guest.wb.dirty
        || guest.doc.collab.delegated_save_pending.is_some()
        || !guest.doc.collab.outbox.is_empty()
    {
        guest.drain_collab_outbox_frame();
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        assert!(
            Instant::now() < deadline,
            "{stage}: delegated save timed out (host_dirty={} guest_dirty={} pending={} outbox={} status={})",
            host.wb.dirty,
            guest.wb.dirty,
            guest.doc.collab.delegated_save_pending.is_some(),
            guest.doc.collab.outbox.pending_ops(),
            guest.status
        );
        std::thread::yield_now();
    }
    assert_eq!(guest.status, "原文件已同步保存", "{stage}: unexpected status");
    assert!(guest.host_receipt_covers_workbook(), "{stage}: guest should remain covered after save");
}

#[test]
fn guest_comment_wildcard_requires_the_same_accepted_receipt_as_literal_replacement() {
    use crate::test_env::FixtureSheets;
    use sheetcore::CellRef;
    use sheetcore::search::SearchOpts;
    let env = crate::test_env::TestEnv::new("guest-comment-receipt");
    let mut seed = book(10.);
    let key = CellRef::new(0, 0);
    let sh = seed.fixture_sheet_mut(0);
    sh.notes.insert(key, sheetcore::notes::Note {
        r: 0, c: 0, author: "Reviewer".into(), text: "row-123".into(),
    });
    sh.notes_dirty = true;
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "comments.xlsx", seed);
    let opts = SearchOpts { use_wildcards: true, ..Default::default() };
    let n = guest.undo.depth().0;
    assert!(guest.replace_comment_text_at(0, 0, 0, "row", "item", false, true).unwrap());
    assert!(guest.host_receipt_covers_workbook(), "literal replacement");
    assert!(!guest.replace_comment_text_at_opts(0, 0, 0, "z??", "X", &opts).unwrap());
    assert_eq!(guest.undo.depth().0, n + 1);
    assert!(guest.replace_comment_text_at_opts(0, 0, 0, "1??", "456", &opts).unwrap());
    assert_eq!(guest.wb.sheet(0).notes[&key].text, "item-456");
    assert_eq!(guest.undo.depth().0, n + 2);
    assert!(guest.host_receipt_covers_workbook(), "wildcard replacement");
    drive_guest_delegated_save(&mut host, &mut guest, "accepted comment");
    assert_eq!(host.wb.sheet(0).notes[&key].text, "item-456");
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).notes[&key].text, "item-456");

    // A successful broadcast must not cover an earlier unsent edit.
    guest.wb.fixture_sheet_mut(0).set(2, 2, Cell { value: Value::Number(888.), formula: None });
    guest.wb.dirty = true;
    guest.doc_gen = guest.doc_gen.wrapping_add(1);
    assert!(!guest.host_receipt_covers_workbook());
    assert!(guest.replace_comment_text_at_opts(0, 0, 0, "4??", "789", &opts).unwrap());
    assert!(!guest.host_receipt_covers_workbook());
    assert_eq!(guest.wb.sheet(0).value(2, 2), Value::Number(888.));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn guest_delegated_save_everyday_edits_undo_redo_and_xlsx_roundtrip() {
    use sheetcore::dv::{DataValidation, DvKind};

    let env = crate::test_env::TestEnv::new("guest-delegated-save-everyday");
    let mut wb = book(10.0);
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 1, Cell { value: Value::Number(20.0), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("alpha".into()), formula: None });
        sh.set(2, 0, Cell { value: Value::Text("alpha".into()), formula: None });
        sh.set(3, 0, Cell { value: Value::Number(5.0), formula: None });
        sh.set(4, 0, Cell { value: Value::Number(7.0), formula: None });
        sh.set(0, 5, Cell { value: Value::Text("待选".into()), formula: None });
        sh.dv.push(DataValidation {
            ranges: vec![(0, 5, 0, 5)],
            kind: DvKind::List,
            f1: r#""已确认,待复核,驳回""#.into(),
            ..Default::default()
        });
        let wrap_sid = wb.styles.intern(sheetcore::style::CellStyle {
            wrap: true,
            ..Default::default()
        });
        let sh = wb.sheet_mut(0);
        sh.set(
            8,
            0,
            Cell {
                value: Value::Text("这是一段足够长会自动换行的财务备注内容用于验证自动换行行高同步与委托保存".into()),
                formula: None,
            },
        );
        sh.set_style(8, 0, wrap_sid);
    }
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "everyday-shared.xlsx", wb);
    let ctx = egui::Context::default();

    // 1) Ctrl+Enter batch fill (commit_edit_fill_selection)
    guest.sel = (0, 2);
    guest.sel_end = (2, 2);
    guest.begin_edit(Some("123".into()));
    assert!(guest.commit_edit_fill_selection());
    assert!(guest.host_receipt_covers_workbook(), "Ctrl+Enter batch fill must stay covered");

    // 2) Copy + Paste + Clear Values + Clear Formats + Clear All
    guest.sel = (0, 0);
    guest.sel_end = (0, 2);
    guest.clip_copy(false, &ctx);
    guest.sel = (6, 0);
    guest.sel_end = (6, 0);
    guest.clip_paste(false, None);
    assert!(guest.host_receipt_covers_workbook(), "Paste must stay covered");

    guest.sel = (6, 2);
    guest.sel_end = (6, 2);
    guest.clear_values();
    assert!(guest.host_receipt_covers_workbook(), "Clear Values must stay covered");

    guest.sel = (6, 1);
    guest.sel_end = (6, 1);
    guest.clear_formats();
    assert!(guest.host_receipt_covers_workbook(), "Clear Formats must stay covered");

    guest.sel = (6, 0);
    guest.sel_end = (6, 0);
    guest.clear_all();
    assert!(guest.host_receipt_covers_workbook(), "Clear All must stay covered");

    // 3) Fill Down + Fill Right
    guest.sel = (0, 0);
    guest.sel_end = (1, 0);
    guest.fill_cmd(true);
    assert!(guest.host_receipt_covers_workbook(), "Fill Down must stay covered");

    guest.sel = (3, 0);
    guest.sel_end = (3, 2);
    guest.fill_cmd(false);
    assert!(guest.host_receipt_covers_workbook(), "Fill Right must stay covered");

    // 4) Ctrl+H Replace All
    guest.find.find = "alpha".into();
    guest.find.replace = "beta".into();
    guest.replace_all();
    assert!(guest.host_receipt_covers_workbook(), "Replace All must stay covered");

    // 5) Data Validation dropdown pick
    assert!(guest.dv_pick_apply(0, 5, "已确认"));
    assert!(guest.host_receipt_covers_workbook(), "DV dropdown pick must stay covered");

    // 6) AutoSum (Alt+=), Insert Date (Ctrl+;), Merge Identical, Clear Formulas Keep Values
    guest.sel = (3, 0);
    guest.sel_end = (4, 0);
    guest.auto_func_wps("SUM");
    assert!(guest.host_receipt_covers_workbook(), "AutoSum must stay covered");

    guest.sel = (5, 0);
    guest.sel_end = (5, 0);
    guest.clear_formulas_keep_values();
    assert!(guest.host_receipt_covers_workbook(), "Clear formulas keep values must stay covered");

    guest.sel = (0, 6);
    guest.sel_end = (0, 6);
    guest.insert_current_datetime(false);
    assert!(guest.host_receipt_covers_workbook(), "Insert Date must stay covered");

    guest.sel = (10, 0);
    guest.sel_end = (11, 0);
    guest.begin_edit(Some("同组".into()));
    assert!(guest.commit_edit_fill_selection());
    guest.merge_same_cells();
    assert!(guest.host_receipt_covers_workbook(), "Merge Same Cells must stay covered");

    // 7) Comment add (commit_meta_tx with PreBroadcastMeta) + Hyperlink insert + delete/clear
    {
        let note = sheetcore::notes::Note {
            r: 0,
            c: 0,
            author: "协作者".into(),
            text: "已核对".into(),
        };
        guest.wb.sheet_mut(0).notes.insert(sheetcore::CellRef::new(0, 0), note.clone());
        guest.wb.sheet_mut(0).notes_dirty = true;
        let _scope = crate::collab_session::scoped_delegated_pre_broadcast_meta();
        let sent = guest.send_ordered_sheet_meta(
            0,
            sheetcore::sync::SheetMetaKind::Note {
                row: 0,
                col: 0,
                author: note.author.clone(),
                text: Some(note.text.clone()),
            },
        );
        assert!(sent);
        guest.commit_meta_tx(
            "编辑批注",
            (0, 0, 0),
            sheetcore::undo::MetaEdit {
                sheet: 0,
                notes: vec![((0, 0), None, Some(note))],
                ..Default::default()
            },
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
    }
    assert!(guest.host_receipt_covers_workbook(), "Note add must stay covered");

    // Insert Hyperlink (chained txn_end + commit_meta_tx + recalc_and_broadcast under PostCommitSync)
    {
        let link = sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "https://cellan.local/spec".into(),
            tooltip: "文档".into(),
            ..Default::default()
        };
        let txn = guest.txn_begin(&[(0, 4)]);
        {
            let sh = guest.wb.sheet_mut(0);
            sh.set(0, 4, Cell { value: Value::Text("规范链接".into()), formula: None });
            sh.hyperlinks.insert((0, 4), link.clone());
            sh.hyperlinks_dirty = true;
        }
        let _scope = crate::collab_session::scoped_delegated_post_commit_sync();
        guest.txn_end("插入超链接文本", txn);
        guest.commit_meta_tx(
            "插入超链接",
            (0, 0, 4),
            sheetcore::undo::MetaEdit {
                sheet: 0,
                hyperlinks: vec![((0, 4), None, Some(link.clone()))],
                ..Default::default()
            },
            sheetcore::tx::RecalcScope::None,
            false,
            vec![(
                0,
                sheetcore::sync::SheetMetaKind::Hyperlink {
                    row: 0,
                    col: 4,
                    target: Some(link.target.clone()),
                    tooltip: link.tooltip.clone(),
                },
            )],
        );
        guest.recalc_and_broadcast(&[(0, 0, 4)]);
    }
    assert!(guest.host_receipt_covers_workbook(), "Hyperlink insert must stay covered");

    // 8) Auto-Wrap row height (syncs RowHeights to Host)
    guest.sel = (8, 0);
    guest.sel_end = (8, 0);
    guest.autofit_sel_rows_for_wrap();
    assert!(guest.host_receipt_covers_workbook(), "Auto-wrap row height must stay covered");

    // 9) Non-edit doc_gen bump (theme/error-check/F9 recalc helper) preserves coverage
    crate::collab_session::bump_doc_gen_preserving_shared(
        guest.doc_uid,
        &mut guest.doc_gen,
        &guest.wb,
        &mut guest.doc.collab,
    );
    assert!(guest.host_receipt_covers_workbook(), "Non-edit doc_gen bump must preserve coverage");

    // 10) Ctrl+Z Undo & Ctrl+Y Redo (cell, merge, note, hyperlink, row height)
    guest.do_undo(false);
    assert!(guest.host_receipt_covers_workbook(), "Undo wrap row height must stay covered");
    guest.do_undo(true);
    assert!(guest.host_receipt_covers_workbook(), "Redo wrap row height must stay covered");

    guest.sel = (12, 0);
    guest.sel_end = (12, 0);
    guest.begin_edit(Some("999".into()));
    assert!(guest.commit_edit(None));
    guest.do_undo(false);
    assert!(guest.host_receipt_covers_workbook(), "Undo cell edit must stay covered");
    guest.do_undo(true);
    assert!(guest.host_receipt_covers_workbook(), "Redo cell edit must stay covered");

    // Wait for Host to receive all live updates, then verify delegated Ctrl+S saves & reloads cleanly.
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host receives all everyday guest edits",
        |p| {
            let hsh = p[0].wb.sheet(0);
            hsh.value(0, 5) == Value::Text("已确认".into())
                && hsh.value(2, 0) == Value::Text("beta".into())
                && hsh.value(5, 0) == Value::Number(12.0)
                && hsh.value(12, 0) == Value::Number(999.0)
                && hsh.notes.get(&sheetcore::CellRef::new(0, 0)).is_some_and(|n| n.text == "已核对")
                && hsh.hyperlinks.get(&(0, 4)).is_some_and(|h| h.target == "https://cellan.local/spec")
                && hsh.merges.contains(&(10, 0, 11, 0))
        },
    );
    drive_guest_delegated_save(&mut host, &mut guest, "everyday-edits-save");

    // Delete note + clear hyperlink + undo note delete + second delegated save
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.delete_comments_in_selection("删除批注");
    assert!(guest.host_receipt_covers_workbook(), "Delete comment must stay covered");
    guest.do_undo(false);
    assert!(guest.host_receipt_covers_workbook(), "Undo delete comment must stay covered");
    guest.sel = (0, 4);
    guest.sel_end = (0, 4);
    guest.clear_hyperlinks_in_sel();
    assert!(guest.host_receipt_covers_workbook(), "Clear hyperlink must stay covered");
    guest.do_undo(false);
    assert!(guest.host_receipt_covers_workbook(), "Undo clear hyperlink must stay covered");
    drive_guest_delegated_save(&mut host, &mut guest, "post-undo-meta-save");

    let reloaded = sheetcore::xlsx::load(&path).expect("reload saved shared xlsx");
    let rsh = reloaded.sheet(0);
    assert_eq!(rsh.value(0, 5), Value::Text("已确认".into()));
    assert_eq!(rsh.value(2, 0), Value::Text("beta".into()));
    assert_eq!(rsh.value(5, 0), Value::Number(12.0));
    assert_eq!(rsh.value(12, 0), Value::Number(999.0));
    assert_eq!(
        rsh.notes.get(&sheetcore::CellRef::new(0, 0)).map(|n| n.text.as_str()),
        Some("已核对")
    );
    assert_eq!(
        rsh.hyperlinks.get(&(0, 4)).map(|h| h.target.as_str()),
        Some("https://cellan.local/spec")
    );
    assert!(rsh.merges.contains(&(10, 0, 11, 0)));

    guest.leave_session();
    host.leave_session();
}

#[test]
fn guest_delegated_save_large_multiframe_outbox_drain_and_immediate_ctrl_s() {
    let env = crate::test_env::TestEnv::new("guest-delegated-save-multiframe");
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "multiframe-shared.xlsx", book(1.0));

    let total_rows = (crate::collab_outbox::COLLAB_OUTBOX_FRAME_BUDGET + 800) as u32;
    assert!(total_rows as usize > crate::collab_outbox::COLLAB_OUTBOX_FRAME_BUDGET);

    // Phase 1: > 8,192-cell edit spills across frames in CollabOutbox; immediate Ctrl+S drains and succeeds.
    guest.sel = (0, 0);
    guest.sel_end = (total_rows - 1, 0);
    guest.begin_edit(Some("42".into()));
    assert!(guest.commit_edit_fill_selection());
    assert!(
        !guest.doc.collab.outbox.is_empty(),
        "9,000-cell edit must spill beyond single-frame outbox budget"
    );
    assert_ne!(
        guest.doc.collab.shared_cell_generation,
        Some((guest.doc_uid, guest.doc_gen)),
        "M10 invariant: shared_cell_generation must NOT be certified while outbox still holds chunks"
    );
    assert!(
        guest.only_shared_or_pending_outbox_edits(),
        "pending outbox delegated coverage must be staged"
    );

    // Immediate Ctrl+S while chunks remain in outbox must auto-drain, promote coverage, and save via Host.
    drive_guest_delegated_save(&mut host, &mut guest, "immediate-ctrl-s-after-multiframe-edit");
    assert_eq!(host.wb.sheet(0).value(total_rows - 1, 0), Value::Number(42.0));
    let reloaded = sheetcore::xlsx::load(&path).expect("reload multiframe xlsx");
    assert_eq!(reloaded.sheet(0).value(0, 0), Value::Number(42.0));
    assert_eq!(reloaded.sheet(0).value(total_rows - 1, 0), Value::Number(42.0));

    // Phase 2: Second > 8,192-cell edit drained frame-by-frame with a non-edit doc_gen bump mid-drain.
    guest.sel = (0, 1);
    guest.sel_end = (total_rows - 1, 1);
    guest.begin_edit(Some("77".into()));
    assert!(guest.commit_edit_fill_selection());
    assert!(!guest.doc.collab.outbox.is_empty());
    crate::collab_session::bump_doc_gen_preserving_shared(
        guest.doc_uid,
        &mut guest.doc_gen,
        &guest.wb,
        &mut guest.doc.collab,
    );
    assert!(
        guest.only_shared_or_pending_outbox_edits(),
        "non-edit doc_gen bump must keep staged outbox coverage aligned"
    );
    let mut frames = 0;
    while !guest.doc.collab.outbox.is_empty() && frames < 16 {
        guest.drain_collab_outbox_frame();
        frames += 1;
    }
    assert!(guest.doc.collab.outbox.is_empty());
    assert!(
        guest.host_receipt_covers_workbook(),
        "draining outbox to empty must promote staged delegated coverage"
    );
    drive_guest_delegated_save(&mut host, &mut guest, "frame-by-frame-drain-save");
    let reloaded2 = sheetcore::xlsx::load(&path).expect("reload second multiframe xlsx");
    assert_eq!(reloaded2.sheet(0).value(total_rows - 1, 1), Value::Number(77.0));

    guest.leave_session();
    host.leave_session();
}

#[test]
fn guest_delegated_save_m10_negative_guards_unsynced_local_and_stale_receipts() {
    let env = crate::test_env::TestEnv::new("guest-delegated-save-m10-guards");
    let (_path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "m10-guards-shared.xlsx", book(10.0));

    // 1) Genuinely unsynced local edit (not broadcast) must invalidate receipt coverage.
    guest.wb.sheet_mut(0).set(2, 2, Cell { value: Value::Number(888.0), formula: None });
    guest.wb.dirty = true;
    guest.doc_gen = guest.doc_gen.wrapping_add(1);
    assert!(!guest.host_receipt_covers_workbook());

    // 2) Subsequent non-edit doc_gen bump MUST NOT falsely certify the unsynced edit.
    crate::collab_session::bump_doc_gen_preserving_shared(
        guest.doc_uid,
        &mut guest.doc_gen,
        &guest.wb,
        &mut guest.doc.collab,
    );
    assert!(
        !guest.host_receipt_covers_workbook(),
        "non-edit doc_gen bump must never certify a previously unsynced edit"
    );

    // 3) Subsequent synced edit MUST NOT wash away the earlier unsynced edit.
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.begin_edit(Some("55".into()));
    assert!(guest.commit_edit(None));
    assert!(
        !guest.host_receipt_covers_workbook(),
        "subsequent synced edit must never certify an earlier unsynced edit"
    );
    guest.save(false);
    assert!(guest.doc.collab.delegated_save_pending.is_none());
    assert!(
        guest.status.contains("主持人无法确认的本地改动"),
        "Ctrl+S must refuse delegated save when unsynced local edits exist, got: {}",
        guest.status
    );

    // 4) Stale Host Saved receipt (acked_op_ts < required_batch_ack) MUST NOT clear dirty.
    let (_path2, mut host2, mut guest2) =
        connect_shared_drive_delegated_pair(&env, "m10-stale-ack.xlsx", book(20.0));
    guest2.sel = (0, 0);
    guest2.sel_end = (0, 0);
    guest2.begin_edit(Some("321".into()));
    assert!(guest2.commit_edit(None));
    assert!(guest2.wb.dirty);
    assert!(guest2.host_receipt_covers_workbook());
    let peer_clock = guest2.doc.collab.peer.as_ref().unwrap().clock;
    assert!(peer_clock > 0);
    // Simulate a stale Host Saved receipt with acked_op_ts below the guest's batch clock.
    crate::doc_io::save::receive_host_save_with_receipts(
        &mut *guest2,
        peer_clock - 1,
        peer_clock,
        None,
        None,
        None,
    );
    assert!(
        guest2.wb.dirty,
        "stale Host Saved receipt (acked_op_ts < required_batch_ack) must never clear guest dirty"
    );

    // 5) Disconnected Guest with spilled outbox chunks MUST NOT promote coverage on drain.
    let total_rows = (crate::collab_outbox::COLLAB_OUTBOX_FRAME_BUDGET + 500) as u32;
    guest2.sel = (0, 1);
    guest2.sel_end = (total_rows - 1, 1);
    guest2.begin_edit(Some("99".into()));
    assert!(guest2.commit_edit_fill_selection());
    assert!(!guest2.doc.collab.outbox.is_empty());
    guest2.doc.collab.room_lost = true;
    guest2.drain_collab_outbox_frame();
    assert!(
        !guest2.host_receipt_covers_workbook(),
        "disconnected guest must never promote pending outbox coverage"
    );

    guest.leave_session();
    host.leave_session();
    guest2.leave_session();
    host2.leave_session();
}

/// Opens the workbook the way WPS or Excel opens it for editing.
#[cfg(windows)]
fn office_writer(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::File::options()
        .read(true)
        .write(true)
        .share_mode(0x1 | 0x2 | 0x4)
        .open(path)
}

#[cfg(windows)]
fn wait_for_write_guard(path: &std::path::Path, held: bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while sheetcore::write_guard::is_held(path) != held {
        assert!(Instant::now() < deadline, "write guard on {} never became held={held}", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The host keeps WPS/Excel out of the shared original for as long as it hosts,
/// while its own saves and a guest's delegated save still reach the file.
#[cfg(windows)]
#[test]
fn host_write_guard_keeps_office_out_through_own_and_delegated_saves() {
    let env = crate::test_env::TestEnv::new("host-write-guard-saves");
    let (path, mut host, mut guest) = connect_shared_drive_delegated_pair(&env, "台账.xlsx", book(1.0));
    wait_for_write_guard(&path, true);
    let refused = office_writer(&path).expect_err("WPS/Excel must not get write access while hosted");
    assert_eq!(refused.raw_os_error(), Some(32), "{refused:?}");
    assert!(sheetcore::xlsx::load(&path).is_ok(), "colleagues must still read it to join");

    host.sel = (0, 0);
    host.sel_end = host.sel;
    host.begin_edit(Some("2".into()));
    assert!(host.commit_edit(None), "{}", host.status);
    host.save(false);
    wait_for_background_saves(&mut host);
    assert!(!host.wb.dirty, "{}", host.status);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(2.0));
    assert!(sheetcore::write_guard::is_held(&path), "the replaced file must be guarded again");
    assert!(office_writer(&path).is_err());

    review_183_poll_until(&mut [&mut host, &mut guest], 8000, "guest sees host edit", |p| {
        p[1].wb.sheet(0).value(0, 0) == Value::Number(2.0)
    });
    guest.sel = (0, 0);
    guest.sel_end = guest.sel;
    guest.begin_edit(Some("3".into()));
    assert!(guest.commit_edit(None), "{}", guest.status);
    drive_guest_delegated_save(&mut host, &mut guest, "delegated save over the guard");
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(3.0));
    assert!(sheetcore::write_guard::is_held(&path));
    assert!(office_writer(&path).is_err());

    guest.leave_session();
    host.leave_session();
    assert!(!sheetcore::write_guard::is_held(&path));
    office_writer(&path).expect("WPS/Excel may edit again once nobody hosts the file");
}

/// Every hosting round owns exactly one handle and gives it back when it ends.
#[cfg(windows)]
#[test]
fn host_write_guard_is_released_after_each_hosting_round() {
    let env = crate::test_env::TestEnv::new("host-write-guard-rounds");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("rounds.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();
    for round in 0..3 {
        let mut host = app();
        host.wb = sheetcore::xlsx::load(&path).unwrap();
        host.start_host();
        assert!(host.net.as_ref().is_some_and(|n| n.hosting), "round {round}: {}", host.status);
        wait_for_write_guard(&path, true);
        assert!(office_writer(&path).is_err(), "round {round}");
        host.leave_session();
        assert!(!sheetcore::write_guard::is_held(&path), "round {round}");
        office_writer(&path).unwrap_or_else(|e| panic!("round {round}: handle leaked: {e}"));
    }
}

/// A colleague opened the file in WPS/Excel first: the host is told who, and takes
/// the file over as soon as they close it.
#[cfg(windows)]
#[test]
fn host_reports_office_editor_and_takes_over_after_it_closes() {
    use std::os::windows::fs::OpenOptionsExt;
    let env = crate::test_env::TestEnv::new("host-write-guard-office-first");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("月报.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();
    let office = std::fs::File::options().read(true).write(true).share_mode(0x1).open(&path).unwrap();
    let owner = env.path("~$月报.xlsx");
    let mut lock_file = vec![0x20u8; 165];
    lock_file[0] = 0;
    let name: Vec<u16> = "张三".encode_utf16().collect();
    lock_file[55..57].copy_from_slice(&(name.len() as u16).to_le_bytes());
    for (i, unit) in name.iter().enumerate() {
        lock_file[57 + 2 * i..59 + 2 * i].copy_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(&owner, lock_file).unwrap();

    let ctx = egui::Context::default();
    let mut host = app();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.start_host();
    assert!(host.net.as_ref().is_some_and(|n| n.hosting), "{}", host.status);
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.doc.collab.office_editor.is_none() {
        assert!(Instant::now() < deadline, "the host was never told about the WPS/Excel editor");
        host.poll_host_heartbeats(&ctx);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(host.doc.collab.office_editor.as_deref(), Some("张三"));
    assert!(!sheetcore::write_guard::is_held(&path));
    assert!(crate::frame_pipeline::office_editor_message("张三").contains("张三"));

    drop(office);
    std::fs::remove_file(&owner).unwrap();
    host.doc.collab.host_heartbeat.as_ref().unwrap().trigger_now();
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.doc.collab.office_editor.is_some() || !sheetcore::write_guard::is_held(&path) {
        assert!(Instant::now() < deadline, "the host never took the file over");
        host.poll_host_heartbeats(&ctx);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(office_writer(&path).is_err());
    host.leave_session();
    assert!(host.doc.collab.office_editor.is_none());
    office_writer(&path).unwrap();
}

#[test]
fn wrap_text_collab_single_undo_and_host_receipt_coverage() {
    let env = crate::test_env::TestEnv::new("wrap-text-collab-single-undo");
    let mut wb = book(10.0);
    {
        let sh = wb.sheet_mut(0);
        sh.set(
            2,
            0,
            Cell {
                value: Value::Text("协作端点击自动换行应一步撤销并同步行高至宿主端".into()),
                formula: None,
            },
        );
    }
    let (_path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "wrap-collab.xlsx", wb);
    let ctx = egui::Context::default();
    let before_h = guest.wb.sheet(0).rows.size(2);

    // 1) Guest clicks Ribbon WrapText ON -> grows row 2 in 1 Undo step and stays covered.
    guest.sel = (2, 0);
    guest.sel_end = (2, 0);
    guest.ribbon_action("WrapText", &ctx);
    let grown_h = guest.wb.sheet(0).rows.size(2);
    assert!(grown_h > before_h + 15.0, "guest WrapText ON must expand row 2, got {grown_h}");
    assert_eq!(guest.undo.depth(), (1, 0), "guest WrapText ON must be 1 single Undo step");
    assert!(
        guest.host_receipt_covers_workbook(),
        "guest WrapText ON with attached row heights must stay receipt-covered"
    );

    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host receives wrap style and grown row height",
        |p| {
            let hsh = p[0].wb.sheet(0);
            p[0].wb.styles.get(hsh.style_of(2, 0)).wrap && (hsh.rows.size(2) - grown_h).abs() < 0.5
        },
    );

    // 2) Guest single Ctrl+Z reverts BOTH wrap style AND row height on both Guest and Host.
    assert!(guest.apply_undo(false));
    assert!(!guest.wb.styles.get(guest.wb.sheet(0).style_of(2, 0)).wrap);
    assert!(
        (guest.wb.sheet(0).rows.size(2) - before_h).abs() < 0.01,
        "undo must restore row 2 to {before_h}, got {}",
        guest.wb.sheet(0).rows.size(2)
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "guest single Undo of WrapText must stay receipt-covered"
    );

    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host receives undone wrap style and restored row height",
        |p| {
            let hsh = p[0].wb.sheet(0);
            !p[0].wb.styles.get(hsh.style_of(2, 0)).wrap
                && (hsh.rows.size(2) - before_h).abs() < 0.5
        },
    );

    // 3) Guest Redo re-applies both wrap style and row height, then delegated save succeeds.
    assert!(guest.apply_undo(true));
    assert!((guest.wb.sheet(0).rows.size(2) - grown_h).abs() < 0.01);
    assert!(
        guest.host_receipt_covers_workbook(),
        "guest Redo of WrapText must stay receipt-covered"
    );
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host receives redone wrap row height",
        |p| (p[0].wb.sheet(0).rows.size(2) - grown_h).abs() < 0.5,
    );
    drive_guest_delegated_save(&mut host, &mut guest, "wrap-collab-save");
}

#[test]
fn shared_ooxml_clean_guest_advances_digest_on_host_save_and_saves_after_promotion() {
    let env = crate::test_env::TestEnv::new("ooxml-clean-guest-advances-digest");
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "clean-guest.xlsx", book(10.0));
    let d0 = host.wb.package_digest_for_current_path().unwrap();
    assert_eq!(guest.wb.package_digest_for_current_path(), Some(d0));
    assert!(!guest.wb.dirty);

    // Host makes a host-local view change (zoom_scale is per-user and not broadcast) and saves
    // D0 -> D1 while guest remains completely clean (`!guest.wb.dirty`).
    host.wb.sheets[0].zoom_scale = 125;
    host.wb.sheets[0].view_dirty = true;
    host.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.tasks.saving.is_some()
        || guest.wb.package_digest_for_current_path() == Some(d0)
    {
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        assert!(
            Instant::now() < deadline,
            "clean guest must advance expected OOXML digest after host save (host_d={:?}, guest_d={:?}, pending={:?})",
            host.wb.package_digest_for_current_path(),
            guest.wb.package_digest_for_current_path(),
            guest.doc.collab.pending_ooxml,
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let d1 = host.wb.package_digest_for_current_path().unwrap();
    assert_ne!(d0, d1);
    assert_eq!(guest.wb.package_digest_for_current_path(), Some(d1));
    assert!(guest.doc.collab.pending_ooxml.is_none());

    // Host closes cleanly -> Guest promotes to Host -> edits and saves onto D1 without conflict!
    host.leave_session();
    let deadline = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.room_lost {
        guest.poll_net();
        assert!(Instant::now() < deadline, "guest should observe host closing");
        std::thread::sleep(Duration::from_millis(5));
    }
    guest.promote_to_host();
    assert!(guest.net.as_ref().is_some_and(|n| n.hosting));

    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("42".into()));
    assert!(guest.commit_edit(None));
    guest.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while guest.tasks.saving.is_some() || guest.wb.dirty {
        guest.poll_save();
        assert!(
            Instant::now() < deadline,
            "promoted clean guest save timed out, status={}",
            guest.status
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(10.0));
    assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(42.0));
    guest.leave_session();
}

#[test]
fn shared_ooxml_late_joining_guest_rebases_to_host_disk_digest_and_saves_after_failover() {
    let env = crate::test_env::TestEnv::new("ooxml-late-join-rebase");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("late-join.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(10.0)).unwrap();

    // Guest reads D0 from the shared drive BEFORE Host saves D0 -> D1 (slow SMB open race).
    let mut host = app();
    host.workspace.show_start = false;
    host.app.my_name = "主持人".into();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.start_host_auto(&path);
    let (Some(addr), secret) = host.active_share_addr_and_secret() else {
        panic!("host should listen");
    };

    let mut guest = app();
    guest.workspace.show_start = false;
    guest.app.my_name = "晚到访客".into();
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    let d0 = guest.wb.package_digest_for_current_path().unwrap();

    // Host edits A1=55 and saves D0 -> D1 while guest is still opening D0.
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("55".into()));
    assert!(host.commit_edit(None));
    host.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.tasks.saving.is_some() || host.wb.dirty {
        host.poll_save();
        assert!(Instant::now() < deadline, "host save D0->D1 timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    let d1 = host.wb.package_digest_for_current_path().unwrap();
    assert_ne!(d0, d1);

    // Late guest now joins Host (carrying D0 in memory while disk & Host are at D1).
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, path.clone()));
    guest.dialogs.collab_chart_app.join_addr = addr;
    guest.doc.collab.room_password = secret;
    guest.join_shared();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "late guest receives snapshot with host ooxml_source D1",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(55.0));
    assert_eq!(
        guest.wb.package_digest_for_current_path(),
        Some(d1),
        "late guest must rebase expected OOXML disk digest from D0 to D1 via overlay.ooxml_source"
    );
    assert!(!guest.wb.dirty, "clean late guest joining clean host at D1 must remain clean");

    // Host closes -> Late guest promotes -> edits B1=88 and saves D1 -> D2 cleanly!
    host.leave_session();
    let deadline = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.room_lost {
        guest.poll_net();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    guest.promote_to_host();
    assert!(guest.net.as_ref().is_some_and(|n| n.hosting));

    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("88".into()));
    assert!(guest.commit_edit(None));
    guest.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while guest.tasks.saving.is_some() || guest.wb.dirty {
        guest.poll_save();
        assert!(
            Instant::now() < deadline,
            "promoted late guest save D1->D2 timed out, status={}",
            guest.status
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(55.0));
    assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(88.0));
    guest.leave_session();
}

#[test]
fn shared_ooxml_pending_revision_survives_host_close_and_guest_promotion_without_data_loss() {
    let env = crate::test_env::TestEnv::new("ooxml-pending-promote-no-loss");
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "pending-promote.xlsx", book(10.0));
    let d0 = guest.wb.package_digest_for_current_path().unwrap();

    // Host edits A1=17 and propagates to Guest.
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("17".into()));
    assert!(host.commit_edit(None));
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest receives A1=17",
        |p| p[1].wb.sheet(0).value(0, 0) == Value::Number(17.0),
    );

    // Host saves D0 -> D1 while Guest makes a newer concurrent edit B1=23 BEFORE receiving receipt.
    host.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.tasks.saving.is_some() || host.wb.dirty {
        host.poll_save();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let d1 = host.wb.package_digest_for_current_path().unwrap();
    assert_ne!(d0, d1);

    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("23".into()));
    assert!(guest.commit_edit(None));
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest parks D0->D1 in pending_ooxml while staying dirty with B1=23",
        |p| p[1].doc.collab.pending_ooxml.is_some() && p[0].wb.sheet(0).value(0, 1) == Value::Number(23.0),
    );
    assert!(guest.wb.dirty);
    assert_eq!(guest.wb.package_digest_for_current_path(), Some(d0));

    // Host leaves BEFORE a second save! Guest promotes with pending_ooxml and saves D1 -> D2.
    host.leave_session();
    let deadline = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.room_lost {
        guest.poll_net();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    guest.promote_to_host();
    assert!(guest.net.as_ref().is_some_and(|n| n.hosting));
    assert!(guest.doc.collab.pending_ooxml.is_none());
    assert_eq!(
        guest.wb.package_digest_for_current_path(),
        Some(d1),
        "finish_guest_promotion must rebase pending_ooxml onto D1"
    );

    guest.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while guest.tasks.saving.is_some() || guest.wb.dirty {
        guest.poll_save();
        assert!(
            Instant::now() < deadline,
            "promoted guest with pending_ooxml save failed, status={}",
            guest.status
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(17.0));
    assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(23.0));
    guest.leave_session();
}

#[test]
fn shared_encrypted_xlsx_host_save_and_guest_promotion_save_roundtrip() {
    let env = crate::test_env::TestEnv::new("ooxml-encrypted-shared-promote");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("vault.xlsx");
    let pw = "vault-secret-123";
    let mut initial = book(100.0);
    initial.encryption = Some(sheetcore::crypto::EncryptionSettings::new(pw));
    sheetcore::xlsx::save_atomic(&path, &initial).unwrap();

    let mut host = app();
    host.workspace.show_start = false;
    host.app.my_name = "加密主持人".into();
    host.wb = sheetcore::xlsx::load_with_password(&path, pw).unwrap();
    host.start_host_auto(&path);
    let (Some(addr), _) = host.active_share_addr_and_secret() else {
        panic!("encrypted host should listen");
    };
    let auto_secret = host.workbook_open_password_secret();
    assert!(!auto_secret.is_empty());

    let mut guest = app();
    guest.workspace.show_start = false;
    guest.app.my_name = "加密协作者".into();
    guest.wb = sheetcore::xlsx::load_with_password(&path, pw).unwrap();
    let d0 = guest.wb.package_digest_for_current_path().unwrap();
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, path.clone()));
    guest.dialogs.collab_chart_app.join_addr = addr;
    guest.doc.collab.room_password = auto_secret;
    guest.join_shared();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "encrypted guest joins host",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );

    // Host edits A1=777 and saves encrypted D0 -> D1.
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("777".into()));
    assert!(host.commit_edit(None));
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "encrypted guest sees A1=777",
        |p| p[1].wb.sheet(0).value(0, 0) == Value::Number(777.0),
    );
    host.save(false);
    let deadline = Instant::now() + Duration::from_secs(12);
    while host.tasks.saving.is_some() || host.wb.dirty || guest.wb.dirty {
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        assert!(Instant::now() < deadline, "encrypted host save receipt timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    let d1 = host.wb.package_digest_for_current_path().unwrap();
    assert_ne!(d0, d1);
    assert_eq!(
        guest.wb.package_digest_for_current_path(),
        Some(d1),
        "encrypted guest must accept shared OOXML revision D0->D1"
    );

    // Host leaves -> Guest promotes -> Guest edits B1=888 and saves encrypted D1 -> D2!
    host.leave_session();
    let deadline = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.room_lost {
        guest.poll_net();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    guest.promote_to_host();
    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("888".into()));
    assert!(guest.commit_edit(None));
    guest.save(false);
    let deadline = Instant::now() + Duration::from_secs(12);
    while guest.tasks.saving.is_some() || guest.wb.dirty {
        guest.poll_save();
        assert!(
            Instant::now() < deadline,
            "promoted encrypted guest save failed, status={}",
            guest.status
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(sheetcore::crypto::is_encrypted(&path));
    let reopened = sheetcore::xlsx::load_with_password(&path, pw).unwrap();
    assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(777.0));
    assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(888.0));
    guest.leave_session();
}

#[test]
fn shared_host_autosave_defers_pending_writes_and_detached_guest_never_overwrites() {
    let env = crate::test_env::TestEnv::new("autosave-pending-writes-and-detached-guest");
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "autosave-guards.xlsx", book(10.0));
    let d0 = host.wb.package_digest_for_current_path().unwrap();

    // Part A: Host makes local edit (so host is dirty & autosave due), while guest sends a new
    // edit that arrives in host's network queue (`has_pending_host_writes() == true`).
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("20".into()));
    assert!(host.commit_edit(None));
    assert!(host.net.as_ref().unwrap().set_room_autosave(true));
    host.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));

    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("30".into()));
    assert!(guest.commit_edit(None));
    guest.drain_collab_outbox_frame();

    let deadline = Instant::now() + Duration::from_secs(6);
    while !host.net.as_ref().is_some_and(|n| n.has_pending_host_writes()) {
        guest.drain_collab_outbox_frame();
        assert!(Instant::now() < deadline, "host never observed pending guest write");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Host autosave MUST defer while `has_pending_host_writes()` is true instead of saving with `cursor == None`!
    host.tick_autosave(None);
    assert!(
        host.tasks.saving.is_none(),
        "host autosave must defer while has_pending_host_writes() is true"
    );

    // Once host polls pending writes, autosave dispatches with a valid cursor and advances guest's digest.
    host.poll_net();
    assert!(!host.net.as_ref().unwrap().has_pending_host_writes());
    host.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
    host.tick_autosave(None);
    assert!(host.tasks.saving.is_some());
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.tasks.saving.is_some()
        || host.wb.dirty
        || guest.wb.dirty
        || guest.wb.package_digest_for_current_path() == Some(d0)
    {
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        assert!(Instant::now() < deadline, "deferred host autosave did not deliver OOXML revision");
        std::thread::sleep(Duration::from_millis(5));
    }
    let d1 = host.wb.package_digest_for_current_path().unwrap();
    assert_eq!(guest.wb.package_digest_for_current_path(), Some(d1));

    // Part B: Detached shared-file guest (`net == None`, `autosave_after_detach == None`,
    // `shared_client_source == Some((uid, path))`) MUST NOT autosave onto the shared original!
    let before_bytes = std::fs::read(&path).unwrap();
    if let Some(n) = guest.net.take() {
        n.shutdown();
    }
    guest.tasks.autosave_after_detach = None;
    guest.app.autosave = true;
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.begin_edit(Some("999".into()));
    assert!(guest.commit_edit(None));
    guest.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
    guest.tick_autosave(None);
    assert!(
        guest.tasks.saving.is_none(),
        "detached shared-file guest must never autosave onto the shared original"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before_bytes);

    host.leave_session();
}

#[test]
fn shared_pivot_refresh_defers_for_discovery_and_dirty_or_fw_join_shows_notice() {
    let env = crate::test_env::TestEnv::new("pivot-defer-and-collab-notices");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("shared-notices.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(100.0)).unwrap();

    // Part A: `refresh_pivots_on_open` stays deferred while `awaiting_initial_discovery` is true.
    let mut deferred = app();
    deferred.wb = sheetcore::xlsx::load(&path).unwrap();
    deferred.tasks.refresh_pivots_on_open = vec![1];
    deferred.doc.collab.awaiting_initial_discovery = true;
    deferred.tick_pivot_auto_refresh();
    assert_eq!(
        deferred.tasks.refresh_pivots_on_open,
        vec![1],
        "refresh_pivots_on_open must wait until initial collab discovery finishes"
    );
    assert!(!deferred.wb.dirty);

    // Part B: Dirty local workbook discovering a live host preserves local edits AND shows
    // persistent `collab_join_blocked_dirty` warning banner.
    let mut host = app();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.start_host();
    let ctx = egui::Context::default();

    let mut dirty_guest = app();
    dirty_guest.wb = sheetcore::xlsx::load(&path).unwrap();
    dirty_guest.doc.collab.auto_share = true;
    queue_discovered_room(&mut dirty_guest, &ctx);
    dirty_guest.sel = (1, 0);
    dirty_guest.sel_end = (1, 0);
    dirty_guest.begin_edit(Some("54321".into()));
    assert!(dirty_guest.commit_edit(None));
    dirty_guest.tick_session_monitor(&ctx);
    assert!(dirty_guest.net.is_none());
    assert_eq!(dirty_guest.wb.sheet(0).value(1, 0), Value::Number(54321.0));
    assert_eq!(
        dirty_guest.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_join_blocked_dirty"),
        "dirty workbook blocked from auto-join must display persistent collab_join_blocked_dirty notice"
    );

    // Part C: FirewalledHost preflight outcome shows persistent `collab_fw_blocked` warning banner.
    let mut fw_guest = app();
    fw_guest.wb = sheetcore::xlsx::load(&path).unwrap();
    fw_guest.doc.collab.auto_share = true;
    let fake_info = session_lock::LockInfo {
        legacy_path: false,
        file: "shared-notices.xlsx".into(),
        host: "10.0.0.99:7878".into(),
        hosts: vec!["10.0.0.99:7878".into()],
        user: "财务同事".into(),
        machine: "PC-FIN".into(),
        pid: 1234,
        beat: session_lock::now_secs(),
        session: "sess-fw-test".into(),
        started_ms: session_lock::now_ms(),
        secret: String::new(),
        peer_count: Some(1),
        protocol_gen: Some(sheetcore::sync::PROTOCOL_GEN_CURRENT),
        min_protocol_gen: Some(sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED),
    };
    fw_guest.apply_host_start_outcome(
        fw_guest.doc_uid,
        fw_guest.workspace.wb_epoch,
        fw_guest.wb.path.clone(),
        crate::doc_session::HostStartKind::AutoJoin,
        true,
        crate::doc_session::HostStartPreflightOutcome::FirewalledHost {
            info: fake_info,
            write_hint_sent: true,
            mark_auto_join_tried: true,
        },
        None,
    );
    assert_eq!(
        fw_guest.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_fw_blocked"),
        "firewalled host discovery must display persistent collab_fw_blocked notice"
    );
    host.leave_session();
}

#[test]
fn host_heartbeat_reports_persistent_lock_publish_failure_and_clears_on_recovery() {
    let env = crate::test_env::TestEnv::new("heartbeat-lock-publish-err");
    let path = env.path("hb-fail/ledger.xlsx");
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir).unwrap();
    sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();

    // Place a regular file at `.~CELLAN` so `ensure_sidecar_dir` / `publish_session_card` fails!
    let blocker = dir.join(".~CELLAN");
    std::fs::write(&blocker, b"block-sidecar-dir").unwrap();

    let mut hb = HostHeartbeat::start_with_interval(
        path.clone(),
        7878,
        "主持人".into(),
        "sess-hb-err".into(),
        session_lock::now_ms(),
        "sec".into(),
        None,
        None,
        None,
        true,
        Duration::from_millis(40),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_err = false;
    while Instant::now() < deadline {
        if let Some(Some(msg)) = hb.take_status().lock_publish_error_update {
            assert!(!msg.is_empty());
            saw_err = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(saw_err, "HostHeartbeat must report persistent publish_session_card failure");

    // Remove the blocker file -> heartbeat must recover, publish `.lock`, and clear the error!
    std::fs::remove_file(&blocker).unwrap();
    hb.trigger_now();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_clear = false;
    while Instant::now() < deadline {
        if let Some(None) = hb.take_status().lock_publish_error_update {
            saw_clear = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(saw_clear, "HostHeartbeat must clear lock_publish_error_update upon recovery");
    assert!(
        session_lock::read(&path).is_some_and(|info| info.session == "sess-hb-err"),
        "recovered heartbeat must publish .lock card"
    );
    hb.stop();
}

#[test]
fn shared_ooxml_snapshot_and_saved_clear_stale_base_hash_rx() {
    let env = crate::test_env::TestEnv::new("c1-clear-stale-base-hash-rx");
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "c1-base-hash.xlsx", book(10.0));
    let d0 = host.wb.shared_disk_digest_for_current_path().unwrap();
    let d0_hex = hex::encode(d0);

    // Part A: Clean `Saved` receipt advances `wb_base_hash` from D0 -> D1 and clears stale `base_hash_rx`.
    let (tx_a, rx_a) = mpsc::channel();
    tx_a.send((path.clone(), d0_hex.clone())).unwrap();
    guest.tasks.base_hash_rx = Some(rx_a);

    host.wb.sheets[0].zoom_scale = 125;
    host.wb.sheets[0].view_dirty = true;
    host.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.tasks.saving.is_some()
        || guest.wb.shared_disk_digest_for_current_path() == Some(d0)
    {
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        assert!(Instant::now() < deadline, "clean Saved D0->D1 timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    let d1 = host.wb.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(d0, d1);
    assert!(
        guest.tasks.base_hash_rx.is_none(),
        "clean Saved receipt must clear stale open-time base_hash_rx"
    );
    assert_eq!(guest.doc.collab.wb_base_hash, hex::encode(d1));

    // Part B: Late-joining `SnapshotDone` rebases `wb_base_hash` from D1 -> D2 and clears stale `base_hash_rx`.
    let mut late_guest = app();
    late_guest.workspace.show_start = false;
    late_guest.app.my_name = "晚到访客".into();
    late_guest.wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(late_guest.wb.shared_disk_digest_for_current_path(), Some(d1));

    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("77".into()));
    assert!(host.commit_edit(None));
    host.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.tasks.saving.is_some() || host.wb.dirty {
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        assert!(Instant::now() < deadline, "host save D1->D2 timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    let d2 = host.wb.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(d1, d2);

    let (tx_b, rx_b) = mpsc::channel();
    tx_b.send((path.clone(), hex::encode(d1))).unwrap();
    late_guest.tasks.base_hash_rx = Some(rx_b);
    let (Some(addr), secret) = host.active_share_addr_and_secret() else {
        panic!("host should listen");
    };
    late_guest.doc.collab.shared_client_source = Some((late_guest.doc_uid, path.clone()));
    late_guest.dialogs.collab_chart_app.join_addr = addr;
    late_guest.doc.collab.room_password = secret;
    late_guest.join_shared();
    review_183_poll_until(
        &mut [&mut host, &mut late_guest],
        8000,
        "late guest completes SnapshotDone",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert!(
        late_guest.tasks.base_hash_rx.is_none(),
        "SnapshotDone digest rebase must clear stale open-time base_hash_rx"
    );
    assert_eq!(late_guest.wb.shared_disk_digest_for_current_path(), Some(d2));
    assert_eq!(late_guest.doc.collab.wb_base_hash, hex::encode(d2));

    late_guest.leave_session();
    guest.leave_session();
    host.leave_session();
}

#[test]
fn shared_ooxml_pending_revision_rebases_when_detached_and_before_seed_snapshot() {
    let env = crate::test_env::TestEnv::new("h3-pending-ooxml-detached-and-preseed");
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "h3-detached.xlsx", book(10.0));
    let d0 = guest.wb.shared_disk_digest_for_current_path().unwrap();

    // Load a third peer from D0 BEFORE host saves D1 so we can verify that the new host's
    // initial `seed_snapshot`/`sync_app_overlay_state` already advertises D1 (not stale D0).
    let mut peer_c = app();
    peer_c.workspace.show_start = false;
    peer_c.app.my_name = "晚连成员".into();
    peer_c.wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(peer_c.wb.shared_disk_digest_for_current_path(), Some(d0));

    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("17".into()));
    assert!(host.commit_edit(None));
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest receives A1=17",
        |p| p[1].wb.sheet(0).value(0, 0) == Value::Number(17.0),
    );

    host.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.tasks.saving.is_some() || host.wb.dirty {
        host.poll_save();
        assert!(Instant::now() < deadline, "host save D0->D1 timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    let d1 = host.wb.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(d0, d1);

    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("23".into()));
    assert!(guest.commit_edit(None));
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest parks D0->D1 in pending_ooxml while staying dirty",
        |p| {
            p[1].doc.collab.pending_ooxml.is_some()
                && p[0].wb.sheet(0).value(0, 1) == Value::Number(23.0)
        },
    );
    assert_eq!(guest.wb.shared_disk_digest_for_current_path(), Some(d0));

    // Host leaves, then simulate a failed failover join retry / detach (`net == None && !room_lost`)
    // where `pending_ooxml` and `shared_client_source` are still held.
    host.leave_session();
    let deadline = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.room_lost {
        guest.poll_net();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    if let Some(n) = guest.net.take() {
        n.shutdown();
    }
    guest.doc.collab.room_lost = false;
    let (stale_tx, stale_rx) = mpsc::channel();
    stale_tx.send((path.clone(), hex::encode(d0))).unwrap();
    guest.tasks.base_hash_rx = Some(stale_rx);

    assert!(guest.net.is_none() && !guest.doc.collab.room_lost);
    assert!(guest.is_shared_client_source() && guest.doc.collab.pending_ooxml.is_some());

    // Starting host directly MUST rebase `pending_ooxml` BEFORE `seed_snapshot` even when
    // `net.is_none() && !room_lost`.
    guest.start_host();
    assert!(guest.net.as_ref().is_some_and(|n| n.hosting));
    assert!(guest.doc.collab.pending_ooxml.is_none());
    assert!(guest.tasks.base_hash_rx.is_none());
    assert_eq!(guest.wb.shared_disk_digest_for_current_path(), Some(d1));
    assert_eq!(guest.doc.collab.wb_base_hash, hex::encode(d1));

    // A peer joining immediately after `start_host()` must receive `ooxml_source == Some(d1)`
    // from the seeded snapshot/overlay (proving rebase ran BEFORE `host_auto_avoiding_ports`).
    let (Some(new_addr), new_secret) = guest.active_share_addr_and_secret() else {
        panic!("new host should listen");
    };
    peer_c.doc.collab.shared_client_source = Some((peer_c.doc_uid, path.clone()));
    peer_c.dialogs.collab_chart_app.join_addr = new_addr;
    peer_c.doc.collab.room_password = new_secret;
    peer_c.join_shared();
    review_183_poll_until(
        &mut [&mut guest, &mut peer_c],
        8000,
        "peer_c joins rebased host and receives D1 digest",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert_eq!(
        peer_c.wb.shared_disk_digest_for_current_path(),
        Some(d1),
        "seeded snapshot overlay must already carry rebased D1 before listening"
    );

    // New host saves cleanly D1 -> D2 without false disk conflict.
    guest.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while guest.tasks.saving.is_some() || guest.wb.dirty {
        guest.poll_net();
        guest.poll_save();
        peer_c.poll_net();
        assert!(
            Instant::now() < deadline,
            "detached promoted host save D1->D2 failed, status={}",
            guest.status
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(17.0));
    assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(23.0));

    peer_c.leave_session();
    guest.leave_session();
}

#[test]
fn shared_guest_reconnect_without_lock_card_preserves_shared_client_source() {
    let env = crate::test_env::TestEnv::new("h4-reconnect-preserves-shared-source");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("h4-shared.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(100.0)).unwrap();

    let mut host = app();
    host.workspace.show_start = false;
    host.app.my_name = "主持人".into();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.doc.collab.room_password = "room-pw".into();
    host.start_host();
    let lock_info = session_lock::read(&path).unwrap();

    let mut guest = app();
    guest.workspace.show_start = false;
    guest.app.my_name = "协作者".into();
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.doc.collab.room_password = "room-pw".into();
    guest.join_lock(&lock_info);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest joins shared host",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    let orig_uid = guest.doc_uid;
    assert!(guest.is_shared_client_source());
    assert!(guest.is_delegated_collab_client());

    // Simulate transient SMB lock absence (`matching_lock == None`) while guest is `room_lost`.
    host.stop_host_heartbeat();
    let _ = std::fs::remove_file(session_lock::lock_path(&path));
    session_lock::invalidate_read_cache(&path);
    assert!(session_lock::read(&path).is_none());
    guest.doc.collab.room_lost = true;

    // Guest manually reconnects to the same host address in-place.
    guest.dialogs.collab_chart_app.join_addr = lock_info.host.clone();
    guest.doc.collab.room_password = "room-pw".into();
    guest.join_shared();
    assert_eq!(guest.doc_uid, orig_uid, "reconnecting_guest must stay on the same tab");
    assert!(
        guest.is_shared_client_source(),
        "reconnecting_guest with matching_lock == None must NEVER clear shared_client_source"
    );

    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest completes in-place reconnect",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert!(guest.is_shared_client_source());
    assert!(guest.is_delegated_collab_client());
    assert!(guest.shared_source_requires_host());
    assert!(!guest.guest_can_save_local_copy());

    guest.leave_session();
    host.leave_session();
}

#[test]
fn election_busy_preserves_awaiting_initial_discovery_and_defers_pivot_refresh() {
    let env = crate::test_env::TestEnv::new("h8-election-busy-keeps-discovery");
    let path = env.path("h8-busy.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(10.0)).unwrap();

    let mut guest = app();
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.doc.collab.auto_share = true;
    guest.doc.collab.awaiting_initial_discovery = true;
    guest.tasks.refresh_pivots_on_open = vec![1];

    guest.apply_host_start_outcome(
        guest.doc_uid,
        guest.workspace.wb_epoch,
        guest.wb.path.clone(),
        crate::doc_session::HostStartKind::AutoJoin,
        true,
        crate::doc_session::HostStartPreflightOutcome::ElectionBusy {
            mark_auto_join_tried: true,
        },
        None,
    );
    assert!(
        guest.doc.collab.awaiting_initial_discovery,
        "ElectionBusy must NOT clear awaiting_initial_discovery before SessionMonitor resolves winner"
    );

    // Pivot open refresh must remain deferred while awaiting_initial_discovery is still true.
    guest.tick_pivot_auto_refresh();
    assert_eq!(guest.tasks.refresh_pivots_on_open, vec![1]);
    assert!(!guest.wb.dirty);

    // Non-ElectionBusy completion settles awaiting_initial_discovery.
    guest.apply_host_start_outcome(
        guest.doc_uid,
        guest.workspace.wb_epoch,
        guest.wb.path.clone(),
        crate::doc_session::HostStartKind::AutoJoin,
        true,
        crate::doc_session::HostStartPreflightOutcome::NoAction,
        None,
    );
    assert!(!guest.doc.collab.awaiting_initial_discovery);
}

#[test]
fn collab_join_denied_shows_persistent_notice_stops_auto_share_and_clears_on_join() {
    let env = crate::test_env::TestEnv::new("h9-join-denied-notice");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("h9-denied.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(50.0)).unwrap();

    let mut host = app();
    host.workspace.show_start = false;
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.doc.collab.room_password = "correct-pw".into();
    host.start_host();
    let info = session_lock::read(&path).unwrap();

    // Part A: Wrong password triggers NetEvent::Denied -> persistent `collab_join_denied` notice & stops `auto_share`.
    let mut guest = app();
    guest.workspace.show_start = false;
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.doc.collab.auto_share = true;
    guest.doc.collab.room_password = "wrong-pw".into();
    guest.join_lock(&info);
    assert!(guest.net.is_some());
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest receives NetEvent::Denied for wrong password",
        |p| p[1].net.is_none(),
    );
    assert!(guest.doc.collab.auto_share, "a denial must not change the user's setting");
    assert!(
        guest.doc.collab.join_backoff.as_ref().is_some_and(|b| b.blocked),
        "deterministic NetEvent::Denied must stop retrying the same card"
    );
    let notice = guest
        .doc
        .load
        .notice
        .as_ref()
        .expect("NetEvent::Denied on file-backed workbook must set persistent NoticeBanner");
    assert_eq!(notice.tag, Some("collab_join_denied"));
    assert_eq!(notice.level, NoticeLevel::Warn);
    assert_eq!(notice.target_doc_uid, Some(guest.doc_uid));
    assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::ReconnectCollab));
    assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::SaveAs));

    // Part B: Successful join clears `collab_join_denied`.
    guest.doc.collab.room_password = "correct-pw".into();
    guest.join_lock(&info);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest joins with correct password",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert!(
        guest.doc.load.notice.as_ref().and_then(|n| n.tag) != Some("collab_join_denied"),
        "successful join must clear collab_join_denied notice"
    );
    assert!(
        !guest.doc.load.notice_queue.iter().any(|n| n.tag == Some("collab_join_denied")),
        "successful join must also clear queued collab_join_denied notice"
    );
    guest.leave_session();

    // Part C: `join_lock` Err(e) on file-backed workbook also shows persistent `collab_join_denied` notice.
    let mut bad_guest = app();
    bad_guest.wb = sheetcore::xlsx::load(&path).unwrap();
    let mut bad_info = info.clone();
    bad_info.host = "127.0.0.1:notaport".into();
    bad_info.hosts = vec!["127.0.0.1:notaport".into()];
    bad_guest.join_lock(&bad_info);
    assert!(bad_guest.net.is_none());
    assert_eq!(
        bad_guest.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_join_denied"),
        "join_lock Err(e) on file-backed workbook must show persistent collab_join_denied notice"
    );

    host.leave_session();
}

#[test]
fn host_heartbeat_lease_lost_demotes_active_and_parked_host_preserving_edits() {
    let env = crate::test_env::TestEnv::new("h10-lease-lost-demotes");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let ctx = egui::Context::default();

    // Part A: Active host demotes on sustained heartbeat lease failure while preserving unsaved edits.
    let active_dir = env.path("active-lease");
    std::fs::create_dir_all(&active_dir).unwrap();
    let active_path = active_dir.join("ledger.xlsx");
    sheetcore::xlsx::save_atomic(&active_path, &book(1.0)).unwrap();

    let mut host = app();
    host.workspace.show_start = false;
    host.wb = sheetcore::xlsx::load(&active_path).unwrap();
    host.doc.collab.auto_share = true;
    host.start_host();
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("777".into()));
    assert!(host.commit_edit(None));
    assert!(host.wb.dirty);

    let (port, sess, started_ms, lock_secret, peer_counter, net_alive) = {
        let n = host.net.as_ref().unwrap();
        (
            n.port,
            n.session_id.clone(),
            n.started_ms,
            n.lock_secret.clone(),
            n.host_peer_counter(),
            Some(n.alive_flag()),
        )
    };
    host.stop_host_heartbeat();
    session_lock::flush_io_queue_bounded();
    let _ = std::fs::remove_dir_all(active_dir.join(".~CELLAN"));
    std::fs::write(active_dir.join(".~CELLAN"), b"block-sidecar").unwrap();
    host.doc.collab.host_heartbeat = Some(HostHeartbeat::start_with_interval(
        active_path.clone(),
        port,
        "主持人".into(),
        sess,
        started_ms,
        lock_secret,
        peer_counter,
        net_alive,
        Some(ctx.clone()),
        true,
        Duration::from_millis(40),
    ));

    let deadline = Instant::now() + Duration::from_secs(5);
    while host.net.is_some() {
        host.poll_host_heartbeats(&ctx);
        assert!(Instant::now() < deadline, "active host did not demote on lease_lost");
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(host.doc.collab.host_heartbeat.is_none());
    assert!(host.doc.collab.auto_share && host.doc.collab.host_resume.is_some());
    assert!(host.wb.dirty);
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(777.0));
    let notice = host.doc.load.notice.as_ref().expect("collab_lease_lost notice expected");
    assert_eq!(notice.tag, Some("collab_lease_lost"));
    assert_eq!(notice.level, NoticeLevel::Warn);
    assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::ReconnectCollab));
    assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::SaveAs));

    // Part B: Parked host demotes on lease_lost and pushes notice via `push_notice` (preserving higher-priority Error).
    let parked_dir = env.path("parked-lease");
    std::fs::create_dir_all(&parked_dir).unwrap();
    let parked_path = parked_dir.join("ledger.xlsx");
    sheetcore::xlsx::save_atomic(&parked_path, &book(2.0)).unwrap();

    let mut multi = app();
    multi.workspace.show_start = false;
    multi.wb = sheetcore::xlsx::load(&parked_path).unwrap();
    multi.doc.collab.auto_share = true;
    multi.start_host();
    multi.sel = (0, 0);
    multi.sel_end = (0, 0);
    multi.begin_edit(Some("888".into()));
    assert!(multi.commit_edit(None));
    let parked_uid = multi.doc_uid;
    multi.open_in_new_tab(PathBuf::new());

    if let TabSlot::Parked(doc) = &mut multi.workspace.tabs[0] {
        assert_eq!(doc.core.doc_uid, parked_uid);
        // Pre-seed a higher-priority Error notice to confirm M3 (`push_notice` does not clobber Error).
        doc.state.load.push_notice(NoticeBanner {
            level: NoticeLevel::Error,
            title: "保存失败".into(),
            detail: "高优错误必须保留".into(),
            actions: Vec::new(),
            tag: Some("save_failed"),
            target_doc_uid: Some(parked_uid),
        });
        let (p_port, p_sess, p_started, p_secret, p_peers, p_alive) = {
            let n = doc.core.net.as_ref().unwrap();
            (
                n.port,
                n.session_id.clone(),
                n.started_ms,
                n.lock_secret.clone(),
                n.host_peer_counter(),
                Some(n.alive_flag()),
            )
        };
        if let Some(mut old) = doc.state.collab.host_heartbeat.take() {
            old.stop();
        }
        session_lock::flush_io_queue_bounded();
        let _ = std::fs::remove_dir_all(parked_dir.join(".~CELLAN"));
        std::fs::write(parked_dir.join(".~CELLAN"), b"block-sidecar").unwrap();
        doc.state.collab.host_heartbeat = Some(HostHeartbeat::start_with_interval(
            parked_path.clone(),
            p_port,
            "主持人".into(),
            p_sess,
            p_started,
            p_secret,
            p_peers,
            p_alive,
            Some(ctx.clone()),
            true,
            Duration::from_millis(40),
        ));
    } else {
        panic!("tab 0 should be parked");
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        multi.poll_host_heartbeats(&ctx);
        if let TabSlot::Parked(doc) = &multi.workspace.tabs[0]
            && doc.core.net.is_none()
        {
            break;
        }
        assert!(Instant::now() < deadline, "parked host did not demote on lease_lost");
        std::thread::sleep(Duration::from_millis(15));
    }
    if let TabSlot::Parked(doc) = &multi.workspace.tabs[0] {
        assert!(doc.state.collab.host_heartbeat.is_none());
        assert!(doc.state.collab.auto_share && doc.state.collab.host_resume.is_some());
        assert!(doc.core.wb.dirty);
        assert_eq!(doc.core.wb.sheet(0).value(0, 0), Value::Number(888.0));
        assert_eq!(
            doc.state.load.notice.as_ref().and_then(|n| n.tag),
            Some("save_failed"),
            "push_notice must keep higher-priority Error banner at top"
        );
        assert!(
            doc.state.load.notice_queue.iter().any(|n| n.tag == Some("collab_lease_lost")),
            "collab_lease_lost must be queued behind higher-priority Error banner"
        );
    } else {
        panic!("tab 0 should remain parked");
    }
}

#[test]
fn beat_lock_does_not_clobber_foreign_unreachable_but_fresh_and_demotes() {
    let env = crate::test_env::TestEnv::new("h11-beat-lock-unreachable-fresh");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("beat-fw/ledger.xlsx");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    sheetcore::xlsx::save_atomic(&path, &book(10.0)).unwrap();

    let mut host = app();
    host.workspace.show_start = false;
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.doc.collab.auto_share = true;
    host.start_host();
    host.stop_host_heartbeat();
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("333".into()));
    assert!(host.commit_edit(None));

    // Write a foreign UnreachableButFresh `.lock` + matching `.elect` using the deterministic timeout stub.
    let fw_sess = "foreign_fw_host_h11";
    let beat = session_lock::now_secs();
    let started_ms = session_lock::now_ms();
    session_lock::ensure_sidecar_dir(&path).unwrap();
    std::fs::write(
        session_lock::lock_path(&path),
        format!(
            "version=2\nfile=ledger.xlsx\nhost=10.255.255.1:7878\nhosts=10.255.255.1:7878\nuser=对端宿主\nmachine=FW-PEER\npid=8888\nbeat={beat}\nsession={fw_sess}\nstarted_ms={started_ms}\npeers=2\n"
        ),
    )
    .unwrap();
    std::fs::write(
        session_lock::elect_path(&path),
        format!("machine=FW-PEER\npid=8888\nbeat={beat}\nsession={fw_sess}\n"),
    )
    .unwrap();
    session_lock::invalidate_read_cache(&path);

    host.doc.collab.lock_beat = None;
    host.beat_lock();

    assert_eq!(
        session_lock::read(&path).unwrap().session,
        fw_sess,
        "beat_lock must NEVER overwrite a foreign UnreachableButFresh .lock card"
    );
    assert!(host.net.is_none(), "beat_lock must demote when foreign UnreachableButFresh owns .elect");
    assert!(host.doc.collab.host_resume.is_some(), "resuming must verify the file first");
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(333.0));
    assert_eq!(
        host.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_lease_lost")
    );
}

#[test]
fn save_requested_queues_manual_save_while_saving_and_rejects_while_opening() {
    let env = crate::test_env::TestEnv::new("m1-save-requested-queue-and-reject");
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "m1-save-req.xlsx", book(10.0));
    let guest_site = guest.net.as_ref().unwrap().site;
    host.app.autosave = false;

    // Part A: While `tasks.saving.is_some()` and `wb.dirty == true`, `SaveRequested` queues Save #2.
    let (_save_tx, save_rx) = mpsc::channel();
    host.tasks.saving = Some(document_tasks::PendingSave {
        target: path.clone(),
        rx: save_rx,
        quiet: false,
        used_dirty_graph: false,
        host: None,
        original: None,
        adopted_encryption: None,
    });
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("55".into()));
    assert!(host.commit_edit(None));
    assert!(host.wb.dirty && !host.tasks.manual_save_queued);

    host.net
        .as_ref()
        .unwrap()
        .inject_event_for_test(net::NetEvent::SaveRequested {
            site: guest_site,
            name: "协作者".into(),
        });
    host.poll_net();
    assert!(
        host.tasks.manual_save_queued,
        "SaveRequested while saving with newer dirty edits must set manual_save_queued"
    );

    // Part B: While `tasks.saving.is_some()` on a signed workbook, `SaveRequested` rejects instead of queuing silently.
    host.tasks.manual_save_queued = false;
    host.wb.document_signature_source = Some([0xAB; 32]);
    host.net
        .as_ref()
        .unwrap()
        .inject_event_for_test(net::NetEvent::SaveRequested {
            site: guest_site,
            name: "协作者".into(),
        });
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest receives resign rejection for signed workbook SaveRequested while saving",
        |p| p[1].status.contains("已签名工作簿"),
    );
    assert!(!host.tasks.manual_save_queued);
    host.wb.document_signature_source = None;
    host.tasks.saving = None;

    // Part C: While `tasks.open_rx.is_some()`, `SaveRequested` explicitly rejects.
    let (_open_tx, open_rx) = mpsc::channel();
    host.tasks.open_rx = Some(open_rx);
    host.net
        .as_ref()
        .unwrap()
        .inject_event_for_test(net::NetEvent::SaveRequested {
            site: guest_site,
            name: "协作者".into(),
        });
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest receives loading rejection when host open_rx is active",
        |p| p[1].status.contains("主持人正在加载工作簿"),
    );
    host.tasks.open_rx = None;

    guest.leave_session();
    host.leave_session();
}

fn takeover_wait(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !done() {
        assert!(Instant::now() < deadline, "timeout: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn takeover_pivot_file(path: &std::path::Path) {
    use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
    let mut author = app();
    for (row, key) in ["0", "1", "2", "3"].into_iter().enumerate() {
        for (col, text) in [key, "10"].into_iter().enumerate() {
            author.sel = (row as u32, col as u32);
            author.sel_end = author.sel;
            author.begin_edit(Some(text.into()));
            assert!(author.commit_edit(None));
        }
    }
    sheetcore::xlsx::save_atomic(path, &author.wb).unwrap();
    let wb = sheetcore::xlsx::load(path).unwrap();
    let spec = PivotSpec2 {
        source: (0, 0, 3, 1), rows: vec![AxisField::plain(0)], cols: Vec::new(),
        values: vec![ValueField { col: 1, agg: sheetcore::pivot::Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
        filters: Vec::new(), layout: PivotLayout::default(),
    };
    let mut m = sheetcore::pivot_engine::PivotTableModel::new(
        "PT1".into(), wb.sheets[0].name.clone(), Some(wb.sheets[0].identity), 0, (6, 0), spec);
    let t = sheetcore::pivot_engine::compute_table(&wb.sheets[0], &m);
    m.rect = (6, 0, 10, 1);
    m.last_meta = t.meta;
    sheetcore::pivot_xml::attach_model_wb(path, &wb, &m).unwrap();
}

fn takeover_pivot_ref(path: &std::path::Path) -> String {
    let part = sheetcore::fixups::parts(path).into_iter()
        .find(|p| p.contains("pivotCacheDefinition") && p.ends_with(".xml")).unwrap();
    let xml = String::from_utf8(sheetcore::fixups::read_part_file(path, &part).unwrap()).unwrap();
    xml.split("<worksheetSource").nth(1).unwrap().split("/>").next().unwrap().to_string()
}

/// 主持人插行保存后离开，访客接任并连续保存两次。`mode` 决定访客持有哪一版文件和回执。
fn assert_takeover_keeps_pivot_source(mode: &str) {
    let env = crate::test_env::TestEnv::new(&format!("takeover-pivot-{mode}"));
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("pivot.xlsx");
    takeover_pivot_file(&path);
    let mk = |who: &str| {
        let mut a = app();
        a.workspace.show_start = false;
        a.app.my_name = who.into();
        a
    };
    let mut host = mk("H");
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.start_host_auto(&path);
    let (Some(addr), secret) = host.active_share_addr_and_secret() else { panic!("listen") };
    let mut guest = mk("G");
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, path.clone()));
    guest.dialogs.collab_chart_app.join_addr = addr;
    guest.doc.collab.room_password = secret;
    if mode != "loaded_d1" { guest.wb = sheetcore::xlsx::load(&path).unwrap(); }
    if mode == "pending" || mode == "covered" {
        guest.join_shared();
        review_183_poll_until(&mut [&mut host, &mut guest], 8000, "join", |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot);
    }
    host.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    takeover_wait("host row applied", || { host.poll_net(); host.wb.sheet(0).value(4, 0) == Value::Number(3.0) });
    if mode == "pending" || mode == "covered" {
        review_183_poll_until(&mut [&mut host, &mut guest], 6000, "row", |p| p[1].wb.sheet(0).value(4, 0) == Value::Number(3.0));
    }
    host.save(false);
    takeover_wait("host save", || { host.poll_save(); host.tasks.saving.is_none() && !host.wb.dirty });
    takeover_wait("host settled", || { host.poll_net(); host.poll_save(); host.tasks.saving.is_none() && !host.wb.dirty });
    let on_disk = takeover_pivot_ref(&path);
    if mode == "loaded_d1" { guest.wb = sheetcore::xlsx::load(&path).unwrap(); }
    if mode == "pending" {
        guest.sel = (20, 5); guest.sel_end = (20, 5);
        guest.begin_edit(Some("23".into()));
        assert!(guest.commit_edit(None));
        review_183_poll_until(&mut [&mut host, &mut guest], 8000, "pending", |p| p[1].doc.collab.pending_ooxml.is_some());
    } else if mode == "covered" {
        review_183_poll_until(&mut [&mut host, &mut guest], 8000, "covered", |p| {
            !p[1].wb.dirty && p[1].wb.package_digest_for_current_path() == p[0].wb.package_digest_for_current_path()
        });
    } else {
        guest.join_shared();
        review_183_poll_until(&mut [&mut host, &mut guest], 8000, "join", |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot);
    }
    host.leave_session();
    takeover_wait("room lost", || { guest.poll_net(); guest.doc.collab.room_lost });
    guest.promote_to_host();
    for row in [21, 22] {
        guest.sel = (row, 5);
        guest.sel_end = (row, 5);
        guest.begin_edit(Some("24".into()));
        assert!(guest.commit_edit(None));
        guest.save(false);
        takeover_wait("guest save", || { guest.poll_save(); guest.tasks.saving.is_none() && !guest.wb.dirty });
        assert_eq!(takeover_pivot_ref(&path), on_disk, "{mode} row {row}");
    }
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.pivots[0].spec.source, (1, 0, 4, 1), "{mode}");
    assert_eq!(saved.sheet(0).value(22, 5), Value::Number(24.0), "{mode}");
    guest.leave_session();
}

#[test]
fn shared_pivot_source_survives_takeover_after_host_row_insert_and_save() {
    for mode in ["covered", "pending", "late_d0", "loaded_d1"] {
        assert_takeover_keeps_pivot_source(mode);
    }
}

#[test]
fn dismissed_blocked_host_notices_return_only_for_another_host() {
    let env = crate::test_env::TestEnv::new("blocked-notice-dismiss");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("notice.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(100.0)).unwrap();
    let mut host = app();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.start_host();
    let ctx = egui::Context::default();
    let mut guest = app();
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.doc.collab.auto_share = true;
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.begin_edit(Some("54321".into()));
    assert!(guest.commit_edit(None));
    let tag = |g: &SheetApp| g.doc.load.notice.as_ref().and_then(|n| n.tag);
    takeover_wait("first notice", || {
        guest.tick_session_monitor(&ctx);
        tag(&guest) == Some("collab_join_blocked_dirty")
    });

    // 后台轮询约 2 秒一轮，等待跨过至少两轮。
    guest.doc.load.dismiss_notice();
    guest.dialogs.collab_chart_app.join_addr = "typing".into();
    guest.status = "已保存副本".into();
    let quiet = Instant::now() + Duration::from_secs(5);
    while Instant::now() < quiet {
        guest.tick_session_monitor(&ctx);
        assert!(tag(&guest).is_none(), "dismissed notice came back");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(guest.dialogs.collab_chart_app.join_addr, "typing");
    assert_eq!(guest.status, "已保存副本");

    // 换了主持会话需要重新提示。
    let mut info = session_lock::read(&path).unwrap();
    info.session = "another-session".into();
    guest.join_lock(&info);
    assert_eq!(tag(&guest), Some("collab_join_blocked_dirty"));
    guest.doc.load.dismiss_notice();
    guest.join_lock(&info);
    assert!(tag(&guest).is_none());
    // 成功加入或另存时会清除该标签，之后同一主持人再次阻塞仍要提示。
    guest.clear_notice_tag("collab_join_blocked_dirty");
    guest.join_lock(&info);
    assert_eq!(tag(&guest), Some("collab_join_blocked_dirty"));
    host.leave_session();
}

#[test]
fn run_file_election_preflight_gates_expected_dead_on_graceful_close() {
    let env = crate::test_env::TestEnv::new("m4-preflight-graceful-dead");
    let path = env.path("m4-preflight/ledger.xlsx");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();

    let live_sess = "sess_live_a_m4";
    let beat = session_lock::now_secs();
    let started_ms = session_lock::now_ms();
    session_lock::ensure_sidecar_dir(&path).unwrap();
    // Part A: Only fresh `.elect` exists (simulating transient empty `.lock` read on SMB).
    // With `host_closed_gracefully == false`, `expected_dead` MUST NOT be passed to reclaim `.elect`!
    std::fs::write(
        session_lock::elect_path(&path),
        format!("machine=HOST-A\npid=4321\nbeat={beat}\nsession={live_sess}\n"),
    )
    .unwrap();
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let mut probe_cache = session_lock::ProbeCache::new();
    let outcome = SheetApp::run_file_election_preflight_for_test(
        &path,
        None,
        Some(live_sess),
        false,
        false,
        &mut probe_cache,
        &cancelled,
    );
    assert!(
        matches!(outcome, crate::doc_session::HostStartPreflightOutcome::ElectionBusy { .. }),
        "non-graceful takeover must not steal fresh .elect via expected_dead"
    );
    assert!(
        std::fs::read_to_string(session_lock::elect_path(&path))
            .unwrap()
            .contains(live_sess),
        "live host .elect must remain intact"
    );

    // Part B: With foreign UnreachableButFresh `.lock` + `.elect` and `host_closed_gracefully == false`,
    // preflight must return `FirewalledHost` (not `ReadyToHost` or `ElectionBusy`).
    std::fs::write(
        session_lock::lock_path(&path),
        format!(
            "version=2\nfile=ledger.xlsx\nhost=10.255.255.1:7878\nhosts=10.255.255.1:7878\nuser=原宿主\nmachine=HOST-A\npid=4321\nbeat={beat}\nsession={live_sess}\nstarted_ms={started_ms}\npeers=1\n"
        ),
    )
    .unwrap();
    session_lock::invalidate_read_cache(&path);
    let mut probe_cache = session_lock::ProbeCache::new();
    let outcome = SheetApp::run_file_election_preflight_for_test(
        &path,
        None,
        Some(live_sess),
        false,
        false,
        &mut probe_cache,
        &cancelled,
    );
    assert!(
        matches!(
            outcome,
            crate::doc_session::HostStartPreflightOutcome::FirewalledHost { ref info, .. }
                if info.session == live_sess
        ),
        "non-graceful takeover over UnreachableButFresh must return FirewalledHost"
    );
    assert!(
        std::fs::read_to_string(session_lock::elect_path(&path))
            .unwrap()
            .contains(live_sess)
    );

    // Part C: With `host_closed_gracefully == true`, graceful takeover reclaims `.elect` and returns `ReadyToHost`.
    let mut probe_cache = session_lock::ProbeCache::new();
    let outcome = SheetApp::run_file_election_preflight_for_test(
        &path,
        None,
        Some(live_sess),
        true,
        false,
        &mut probe_cache,
        &cancelled,
    );
    match outcome {
        crate::doc_session::HostStartPreflightOutcome::ReadyToHost { election, .. } => {
            if let Some(g) = election {
                g.release_now();
            }
        }
        other => panic!("graceful takeover should return ReadyToHost, got {:?}", std::mem::discriminant(&other)),
    }
}

#[test]
fn announced_notice_subjects_are_tracked_per_tag() {
    let mut load = crate::doc_session::DocLoadState::default();
    assert!(load.announce_once("collab_fw_blocked", "a".into()));
    assert!(!load.announce_once("collab_fw_blocked", "a".into()));
    assert!(load.announce_once("collab_join_blocked_dirty", "a".into()));
    assert!(load.announce_once("collab_fw_blocked", "b".into()));
    load.clear_notice_tag("collab_fw_blocked");
    assert!(load.announce_once("collab_fw_blocked", "b".into()));
    assert!(!load.announce_once("collab_join_blocked_dirty", "a".into()));
}

#[test]
fn temporary_join_denial_rejoins_current_host_with_backoff() {
    let env = crate::test_env::TestEnv::new("temporary-join-denial");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("restarted-room.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(50.0)).unwrap();
    let mut host = app();
    host.workspace.show_start = false;
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.doc.collab.room_password = "pw".into();
    host.start_host();
    session_lock::flush_io_queue_bounded();

    // 访客读到的还是主持人重启共享之前的占用卡。
    let mut stale = session_lock::read(&path).unwrap();
    stale.session = "previous-room-session".into();
    let mut guest = app();
    guest.workspace.show_start = false;
    guest.workspace.has_open_workbook = true;
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.doc.collab.auto_share = true;
    guest.doc.collab.room_password = "pw".into();
    guest.join_lock(&stale);
    review_183_poll_until(&mut [&mut host, &mut guest], 8000, "stale card denied", |p| {
        p[1].net.is_none()
    });
    assert!(guest.doc.collab.auto_share, "临时拒绝不得关闭自动加入");
    assert!(guest.status.contains("正在自动重新加入"), "{}", guest.status);
    assert!(guest.doc.load.notice.is_none());
    let backoff = guest.doc.collab.join_backoff.as_ref().unwrap();
    assert_eq!((backoff.card.0.as_str(), backoff.failures), ("previous-room-session", 1));
    assert!(backoff.next_try > Instant::now(), "同一张占用卡必须退避，不能反复敲打");

    let ctx = egui::Context::default();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !guest.doc.collab.joined_doc || guest.doc.collab.in_snapshot {
        assert!(Instant::now() < deadline, "访客没有自动连回，status={}", guest.status);
        host.poll_net();
        guest.tick_session_monitor(&ctx);
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(guest.doc.collab.join_backoff.is_none());
    guest.leave_session();
    host.leave_session();

    for reason in ["口令不正确", "口令不正确或客户端不支持加密协作", net::UNCONFIRMED_TAKEOVER] {
        assert!(!net::join_denial_may_clear(reason), "{reason}");
    }
}

#[test]
fn graceful_takeover_withdraws_residual_card_and_keeps_hosting() {
    use std::os::windows::fs::OpenOptionsExt;
    let env = crate::test_env::TestEnv::new("graceful-residual-card");
    let path = env.path("residual/ledger.xlsx");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();
    let old = "sess_old_host_residual";
    let beat = session_lock::now_secs();
    let started = session_lock::now_ms() - 60_000;
    session_lock::ensure_sidecar_dir(&path).unwrap();
    std::fs::write(
        session_lock::elect_path(&path),
        format!("machine=HOST-A\npid=4321\nbeat={beat}\nsession={old}\n"),
    )
    .unwrap();
    std::fs::write(
        session_lock::lock_path(&path),
        format!(
            "version=2\nfile=ledger.xlsx\nhost=no-such-host.invalid:7878\nhosts=no-such-host.invalid:7878\nuser=原主持人\nmachine=HOST-A\npid=4321\nbeat={beat}\nsession={old}\nstarted_ms={started}\npeers=2\n"
        ),
    )
    .unwrap();
    session_lock::invalidate_read_cache(&path);
    let card = session_lock::read(&path).unwrap();
    assert!(
        session_lock::probe_host_for_file(&path, &card)
            == session_lock::HostLiveness::UnreachableButFresh
    );
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let takeover = || {
        SheetApp::run_file_election_preflight_for_test(
            &path, None, Some(old), true, false, &mut session_lock::ProbeCache::new(), &cancelled,
        )
    };

    // 残留卡暂时删不掉：不接任，稍后重试，也不留下自己的选主记录。
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(session_lock::lock_path(&path))
        .unwrap();
    assert!(matches!(
        takeover(),
        crate::doc_session::HostStartPreflightOutcome::ElectionBusy { .. }
    ));
    drop(held);

    let crate::doc_session::HostStartPreflightOutcome::ReadyToHost {
        session_id, started_ms, mut election, ..
    } = takeover()
    else {
        panic!("前任已退场，残留卡可以撤除时必须能接任");
    };
    assert!(session_lock::read(&path).is_none(), "接任前必须撤掉残留卡");
    election.as_mut().unwrap().disarm();
    let mut hb = HostHeartbeat::start_with_interval(
        path.clone(), 7879, "接任者".into(), session_id.clone(), started_ms, "s".into(),
        None, None, None, true, Duration::from_millis(200),
    );
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        let lost = hb.take_status().lease_lost;
        assert!(lost.is_none(), "接任者误退位：{lost:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(session_lock::read(&path).map(|c| c.session), Some(session_id));
    hb.stop();
}

#[test]
fn lease_lost_host_with_guests_never_writes_original_before_takeover() {
    let env = crate::test_env::TestEnv::new("lease-lost-no-overwrite");
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "lease-lost.xlsx", book(10.0));
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("17".into()));
    assert!(host.commit_edit(None));
    review_183_poll_until(&mut [&mut host, &mut guest], 6000, "A1=17", |p| {
        p[1].wb.sheet(0).value(0, 0) == Value::Number(17.0)
    });
    host.app.autosave = true;
    let before = std::fs::read(&path).unwrap();
    host.demote_lost_lease_host("共享盘中断");
    assert!(host.shared_source_requires_host());
    host.save(false);
    assert!(host.tasks.saving.is_none(), "{}", host.status);
    let end = Instant::now() + Duration::from_millis(3500);
    while Instant::now() < end {
        crate::doc_io::save::tick_autosave(&mut *host, None);
        host.poll_save();
        guest.poll_net();
        assert!(host.tasks.saving.is_none(), "失去主持资格后不得自动保存原文件");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(host.wb.dirty);

    // 同事接任后保存不会撞上外部修改。
    assert!(guest.doc.collab.room_lost);
    guest.promote_to_host();
    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("23".into()));
    assert!(guest.commit_edit(None));
    guest.save(false);
    takeover_wait("promoted guest saves", || {
        guest.poll_save();
        guest.tasks.saving.is_none() && !guest.wb.dirty
    });
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(0).value(0, 0), Value::Number(17.0));
    assert_eq!(saved.sheet(0).value(0, 1), Value::Number(23.0));
    guest.leave_session();
}

#[test]
fn lease_lost_host_saves_again_after_rehosting_or_when_alone() {
    let env = crate::test_env::TestEnv::new("lease-lost-rehost");
    let edit = |p: &mut SheetApp, v: &str| {
        p.sel = (0, 0);
        p.sel_end = (0, 0);
        p.begin_edit(Some(v.into()));
        assert!(p.commit_edit(None));
    };
    let save = |p: &mut SheetApp| {
        p.save(false);
        takeover_wait("host saves", || {
            p.poll_save();
            p.tasks.saving.is_none() && !p.wb.dirty
        });
    };
    // 没有人接任：原主持人重新开启共享后恢复保存。
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "rehost.xlsx", book(10.0));
    guest.leave_session();
    host.demote_lost_lease_host("共享盘中断");
    host.tasks.autosave_after_detach = Some(false);
    edit(&mut host, "31");
    host.start_host();
    assert!(host.net.as_ref().is_some_and(|n| n.hosting), "{}", host.status);
    save(&mut host);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(31.0));
    host.leave_session();

    // 房间里本来就没有别人：不会有人接任，仍可直接保存。
    let path = env.path("alone.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(10.0)).unwrap();
    let mut alone = app();
    alone.workspace.show_start = false;
    alone.wb = sheetcore::xlsx::load(&path).unwrap();
    alone.start_host_auto(&path);
    assert!(alone.net.as_ref().is_some_and(|n| n.hosting));
    alone.demote_lost_lease_host("共享盘中断");
    assert!(!alone.shared_source_requires_host());
    edit(&mut alone, "41");
    save(&mut alone);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(41.0));
}

#[test]
fn parked_lease_lost_host_with_guests_blocks_original_save() {
    let env = crate::test_env::TestEnv::new("parked-lease-lost");
    let (_path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "parked.xlsx", book(10.0));
    host.workspace.has_open_workbook = true;
    let uid = host.doc_uid;
    host.open_in_new_tab(PathBuf::new());
    let doc = host
        .workspace
        .tabs
        .iter_mut()
        .find_map(|t| match t {
            crate::TabSlot::Parked(d) if d.core.doc_uid == uid => Some(d),
            _ => None,
        })
        .expect("host tab is parked");
    SheetApp::demote_parked_lost_lease_host(doc, "共享盘中断");
    assert!(crate::collab_session::doc_shared_source_requires_host(
        doc.core.doc_uid,
        doc.core.wb.path.as_ref(),
        doc.core.net.as_ref(),
        &doc.core.tasks,
        &doc.state.collab,
    ));
    guest.leave_session();
}

fn shared_guest(path: &std::path::Path) -> Box<SheetApp> {
    let mut guest = app();
    guest.workspace.show_start = false;
    guest.workspace.has_open_workbook = true;
    guest.wb = sheetcore::xlsx::load(path).unwrap();
    guest.doc.collab.auto_share = true;
    guest
}

/// Drives the background discovery of `guest` until `done`, polling `host` alongside.
#[cfg(test)]
fn monitor_until(
    host: Option<&mut SheetApp>,
    guest: &mut SheetApp,
    what: &str,
    done: impl Fn(&SheetApp) -> bool,
) {
    let ctx = egui::Context::default();
    let mut host = host;
    let end = Instant::now() + Duration::from_secs(20);
    while !done(guest) {
        assert!(Instant::now() < end, "{what}: status={}", guest.status);
        if let Some(h) = host.as_deref_mut() {
            h.poll_net();
        }
        guest.tick_session_monitor(&ctx);
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn password_room(env: &crate::test_env::TestEnv, name: &str) -> (PathBuf, Box<SheetApp>, session_lock::LockInfo) {
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_AUTO_SHARE", "1");
    let path = env.path(name);
    sheetcore::xlsx::save_atomic(&path, &book(50.0)).unwrap();
    let mut host = shared_guest(&path);
    host.doc.collab.room_password = "right".into();
    host.start_host();
    session_lock::flush_io_queue_bounded();
    let info = session_lock::read(&path).unwrap();
    (path, host, info)
}

fn deny_without_password(host: &mut Box<SheetApp>, guest: &mut Box<SheetApp>, info: &session_lock::LockInfo) {
    guest.join_lock(info);
    review_183_poll_until(&mut [host, guest], 8000, "password denied", |p| p[1].net.is_none());
}

#[test]
fn typed_room_password_works_first_time_and_keeps_failover() {
    let env = crate::test_env::TestEnv::new("n1-first-password");
    let (path, mut host, info) = password_room(&env, "n1.xlsx");
    let mut guest = shared_guest(&path);
    deny_without_password(&mut host, &mut guest, &info);
    assert!(guest.doc.collab.auto_share, "a denial must not change the user's setting");
    assert!(guest.doc.collab.join_backoff.as_ref().unwrap().blocked);

    guest.dialogs.collab_chart_app.join_addr = info.host.clone();
    guest.dialogs.collab_chart_app.join_password = "right".into();
    guest.join_shared();
    review_183_poll_until(&mut [&mut host, &mut guest], 8000, "first attempt", |p| {
        p[1].net.is_none() || (p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot)
    });
    assert!(guest.doc.collab.joined_doc, "the typed password must be used at once: {}", guest.status);
    assert!(guest.doc.collab.host_resume.is_none() && guest.doc.collab.join_backoff.is_none());

    host.leave_session();
    monitor_until(None, &mut guest, "guest takes over", |g| {
        g.net.as_ref().is_some_and(|n| n.hosting)
    });
    guest.leave_session();
}

#[test]
fn denied_guest_hosts_after_host_leaves_only_if_file_is_unchanged() {
    let env = crate::test_env::TestEnv::new("n10-denied-then-free");
    let (path, mut host, info) = password_room(&env, "n10.xlsx");
    let mut free = shared_guest(&path);
    let mut stale = shared_guest(&path);
    deny_without_password(&mut host, &mut free, &info);
    deny_without_password(&mut host, &mut stale, &info);
    assert!(free.shared_source_requires_host());
    host.leave_session();
    session_lock::flush_io_queue_bounded();

    monitor_until(None, &mut free, "denied guest reopens the room", |g| {
        g.net.as_ref().is_some_and(|n| n.hosting)
    });
    assert!(!free.shared_source_requires_host(), "hosting unlocks saving");
    assert!(free.doc.collab.host_resume.is_none());
    free.leave_session();
    session_lock::flush_io_queue_bounded();

    sheetcore::xlsx::save_atomic(&path, &book(99.0)).unwrap();
    monitor_until(None, &mut stale, "stale content is refused", |g| {
        g.doc.collab.host_resume.as_ref().is_some_and(|r| r.disk_changed)
    });
    assert!(stale.net.is_none());
    assert_eq!(stale.doc.load.notice.as_ref().and_then(|n| n.tag), Some("collab_lease_lost"));
    assert!(!session_lock::elect_path(&path).exists(), "the election must be released");
}

#[test]
fn stale_card_secret_denial_retries_with_the_new_card() {
    let env = crate::test_env::TestEnv::new("n5-stale-secret");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("n5.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(50.0)).unwrap();
    let mut host = shared_guest(&path);
    host.start_host_auto(&path);
    session_lock::flush_io_queue_bounded();
    let mut card = session_lock::read(&path).unwrap();
    assert!(!card.secret.is_empty());
    card.session = "before-restart".into();
    card.secret = "secret-before-restart".into();
    let mut guest = shared_guest(&path);
    deny_without_password(&mut host, &mut guest, &card);
    let backoff = guest.doc.collab.join_backoff.as_ref().unwrap();
    assert!(!backoff.blocked && backoff.failures == 1);
    monitor_until(Some(&mut host), &mut guest, "joins with the new card", |g| {
        g.doc.collab.joined_doc && !g.doc.collab.in_snapshot
    });
    guest.leave_session();
    host.leave_session();
}

#[test]
fn lease_lost_host_resumes_only_without_successor_and_with_unchanged_file() {
    let env = crate::test_env::TestEnv::new("n2-lease-resume");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_AUTO_SHARE", "1");
    let open = |name: &str| {
        let path = env.path(name);
        sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();
        let mut host = shared_guest(&path);
        host.start_host_auto(&path);
        assert!(host.net.as_ref().is_some_and(|n| n.hosting));
        host.demote_lost_lease_host("offline");
        session_lock::flush_io_queue_bounded();
        assert!(host.net.is_none() && host.doc.collab.auto_share);
        (path, host)
    };
    let (_, mut alone) = open("alone.xlsx");
    monitor_until(None, &mut alone, "resumes by itself", |h| {
        h.net.as_ref().is_some_and(|n| n.hosting)
    });
    assert!(alone.doc.load.notice.as_ref().is_none_or(|n| n.tag != Some("collab_lease_lost")));
    alone.leave_session();

    let (path, mut changed) = open("changed.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(2.0)).unwrap();
    monitor_until(None, &mut changed, "changed file is not hosted", |h| {
        h.doc.collab.host_resume.as_ref().is_some_and(|r| r.disk_changed)
    });
    assert!(changed.net.is_none());

    let (path, mut old) = open("taken.xlsx");
    let mut successor = shared_guest(&path);
    successor.start_host_auto(&path);
    session_lock::flush_io_queue_bounded();
    monitor_until(Some(&mut successor), &mut old, "follows the successor", |h| h.doc.collab.joined_doc);
    assert!(old.net.as_ref().is_some_and(|n| !n.hosting));
    old.leave_session();
    successor.leave_session();
}

#[test]
fn failed_auto_join_backs_off_and_does_not_reopen_a_dismissed_notice() {
    let env = crate::test_env::TestEnv::new("n11-join-error");
    let path = env.path("n11.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();
    session_lock::write_session(&path, "127.0.0.1:1", "host", "n11-room", 1).unwrap();
    let mut card = session_lock::read(&path).unwrap();
    card.host = "127.0.0.1:notaport".into();
    card.hosts = vec![card.host.clone()];
    let mut guest = shared_guest(&path);
    guest.join_lock(&card);
    assert_eq!(guest.doc.load.notice.as_ref().and_then(|n| n.tag), Some("collab_join_denied"));
    assert!(guest.doc.collab.join_backoff.as_ref().unwrap().next_try > Instant::now());
    guest.doc.load.dismiss_notice();
    guest.join_lock(&card);
    assert_eq!(guest.doc.collab.join_backoff.as_ref().unwrap().failures, 2);
    assert!(guest.doc.load.notice.is_none());
}

#[test]
fn discovery_wait_never_locks_saving_for_good() {
    let env = crate::test_env::TestEnv::new("n4-discovery-wait");
    let path = env.path("n4.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();
    let mut a = shared_guest(&path);
    a.app.autosave = false;
    a.sel = (0, 0);
    a.sel_end = (0, 0);
    a.begin_edit(Some("7".into()));
    assert!(a.commit_edit(None));

    // Ctrl+S during discovery is kept, not dropped.
    a.doc.collab.awaiting_initial_discovery = true;
    a.save(false);
    assert!(a.tasks.saving.is_none() && a.tasks.manual_save_queued, "{}", a.status);

    // Turning auto collaboration off ends the wait: nothing else would clear it.
    a.doc.collab.auto_share = false;
    a.tick_session_monitor(&egui::Context::default());
    assert!(!a.doc.collab.awaiting_initial_discovery);
    a.tasks.last_edit = Some(Instant::now() - Duration::from_secs(60));
    takeover_wait("queued save runs", || {
        crate::doc_io::save::tick_autosave(&mut *a, None);
        a.poll_save();
        a.tasks.saving.is_none() && !a.wb.dirty
    });
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(7.0));

    // An edited background tab is still discovered.
    a.doc.collab.auto_share = true;
    a.doc.collab.awaiting_initial_discovery = true;
    a.wb.sheets[0].set(0, 0, Cell { value: Value::Number(8.0), formula: None });
    let uid = a.doc_uid;
    a.open_in_new_tab(PathBuf::new());
    let doc = a.workspace.tabs.iter_mut().find_map(|t| match t {
        TabSlot::Parked(d) if d.core.doc_uid == uid => Some(d),
        _ => None,
    });
    let doc = doc.expect("parked tab");
    doc.core.wb.dirty = true;
    assert!(crate::collab_session::parked_tab_needs_failover_monitor(doc));
}

#[test]
fn pending_save_decides_path_change_without_resolving_paths() {
    let (_tx, rx) = mpsc::channel();
    let source = PathBuf::from(r"\\offline-server\share\Book.xlsx");
    let mut pending = document_tasks::PendingSave {
        target: PathBuf::from(r"\\offline-server\share\book.xlsx"),
        rx,
        quiet: false,
        used_dirty_graph: false,
        host: None,
        original: Some(source.clone()),
        adopted_encryption: None,
    };
    assert!(!pending.changes_path(Some(&source)));
    assert!(!pending.changes_path(Some(&pending.target.clone())));
    pending.original = None;
    assert!(pending.changes_path(Some(&source)));
    assert!(pending.changes_path(None));
    assert!(single_instance::same_path_text(&source, std::path::Path::new("//OFFLINE-server/share/book.XLSX")));
}

#[test]
fn hosted_save_as_through_an_alias_is_refused_by_the_worker() {
    let env = crate::test_env::TestEnv::new("n3-alias");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("dir/n3.xlsx");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();
    let mut host = shared_guest(&path);
    host.start_host_auto(&path);
    let before = std::fs::read(&path).unwrap();
    let alias = env.path("dir").join("..").join("dir").join("n3.xlsx");
    let target = sheetcore::xlsx::SaveTarget::for_workbook(&host.wb, &alias).unwrap();
    let info = crate::doc_io::save::save_host(&*host);
    let app = &mut *host;
    crate::doc_io::save::start_document_save_to(
        &mut app.wb, &mut app.tasks, None, true, &[], info, 0, None, Some(target), None,
    )
    .unwrap();
    takeover_wait("worker answers", || {
        host.poll_save();
        host.tasks.saving.is_none()
    });
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(host.wb.path.as_ref(), Some(&path));
    assert!(host.net.as_ref().is_some_and(|n| n.hosting));
    host.leave_session();
}

#[test]
fn m5p2d_441_plain_link_clear_undo_saves_in_order_without_waiting_for_an_echo() {
    use crate::test_env::FixtureSheets;
    let env = crate::test_env::TestEnv::new("clear-plain-link-and-save");
    let mut seed = book(91.);
    let link = sheetcore::hyperlinks::Hyperlink {
        target: "https://example.invalid/ledger".into(),
        external: true,
        tooltip: "回执".into(),
        ..Default::default()
    };
    let sh = seed.fixture_sheet_mut(0);
    sh.hyperlinks.insert((0, 0), link.clone());
    sh.hyperlinks_dirty = true;
    let (path, mut h, mut g) = connect_shared_drive_delegated_pair(&env, "receipt.xlsx", seed);
    g.sel = (0, 0);
    g.sel_end = g.sel;
    let depth = g.undo.depth();
    assert_eq!(g.wb.sheet(0).hyperlinks.get(&(0, 0)), Some(&link));
    g.clear_hyperlinks_in_sel();
    assert!(g.wb.sheet(0).hyperlinks.is_empty());
    assert_eq!(g.undo.depth(), (depth.0 + 1, 0));
    assert!(g.host_receipt_covers_workbook());
    g.do_undo(false);
    assert_eq!(g.wb.sheet(0).hyperlinks.get(&(0, 0)), Some(&link));
    assert!(g.host_receipt_covers_workbook());
    drive_guest_delegated_save(&mut h, &mut g, "immediate-undo");
    let saved = sheetcore::xlsx::load(&path).unwrap();
    for wb in [&saved, &h.wb, &g.wb] {
        assert_eq!(wb.sheet(0).hyperlinks.get(&(0, 0)), Some(&link));
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(91.));
    }
    g.do_undo(true);
    drive_guest_delegated_save(&mut h, &mut g, "redo-removal");
    assert!(sheetcore::xlsx::load(&path).unwrap().sheet(0).hyperlinks.is_empty());
    assert!(h.wb.sheet(0).hyperlinks.is_empty());
    g.leave_session();
    h.leave_session();
}

#[test]
fn m5p3d2_984_same_guest_draws_remote_lock_then_clears_after_host_release() {
    let env = crate::test_env::TestEnv::new("m5p3d2-984-lock-draw-release");
    let mut seed = Workbook::new_blank();
    for r in 0..4u32 {
        seed.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Text(format!("项目{}", r + 1).into()),
                formula: None,
            },
        );
        seed.sheets[0].set(
            r,
            1,
            Cell {
                value: Value::Number(f64::from(r) * 10.0),
                formula: None,
            },
        );
    }
    let (_path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "lock_draw_release.xlsx", seed);
    host.workspace.has_open_workbook = true;
    guest.workspace.has_open_workbook = true;

    let room_id = host.net.as_ref().unwrap().session_id.clone();
    let guest_site = guest.net.as_ref().unwrap().site;
    assert_eq!(guest.net.as_ref().unwrap().connected_room_id(), room_id);
    assert!(guest.doc.collab.joined_doc && !guest.doc.collab.room_lost);

    let host_ctx = egui::Context::default();
    let guest_ctx = egui::Context::default();
    crate::install_fonts(&host_ctx);
    crate::install_fonts(&guest_ctx);
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        ..Default::default()
    };
    let dump_grid = |app: &mut SheetApp, ctx: &egui::Context, path: &std::path::Path| -> String {
        let _ = std::fs::remove_file(path);
        env.sc("SC_DUMP", path.to_string_lossy().as_ref());
        app.probes.dump_once = true;
        app.probes.dump_accum.clear();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid(ui, ctx));
        });
        std::fs::read_to_string(path).expect("SC_DUMP output should be written")
    };

    // 1. 宿主占住 (1,1)：同一位访客在当前房间收到锁并绘制远端锁定标记
    host.sel = (1, 1);
    host.sel_end = (1, 1);
    host.begin_edit(None);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host lock on (1,1) reaches guest",
        |p| {
            p[0].doc.collab.my_lock == Some((0, 1, 1))
                && p[1].doc.collab.locks.is_locked_by_other(0, 1, 1, guest_site)
        },
    );
    assert_eq!(guest.net.as_ref().unwrap().connected_room_id(), room_id);
    assert_eq!(guest.net.as_ref().unwrap().site, guest_site);
    assert!(guest.doc.collab.joined_doc && !guest.doc.collab.room_lost);

    let host_locked = dump_grid(&mut host, &host_ctx, &env.path("host_locked.dump"));
    assert!(
        host_locked.contains("lock (1,1) mine=true"),
        "宿主绘制应包含自身租约标记：\n{host_locked}"
    );
    assert!(
        !host_locked.contains("locked (1,1)"),
        "宿主不应把自己的锁画成他人锁定：\n{host_locked}"
    );

    let guest_locked = dump_grid(&mut guest, &guest_ctx, &env.path("guest_locked.dump"));
    assert!(
        guest_locked.contains("pane readonly=false"),
        "访客锁定态未绘制主网格：\n{guest_locked}"
    );
    assert!(
        guest_locked.contains("locked (1,1) by=Some(\"主持人\")"),
        "访客绘制必须出现宿主持锁标记：\n{guest_locked}"
    );
    assert!(
        !guest_locked.contains("lock (1,1) mine=true"),
        "访客不应把宿主锁标记为己方持有：\n{guest_locked}"
    );

    // 2. 宿主放锁：保持同一位访客存活并在同一房间连接上接收 LockRelease 后重绘
    host.cancel_edit();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host lock release reaches the same live guest",
        |p| {
            p[0].doc.collab.my_lock.is_none()
                && !p[1].doc.collab.locks.is_locked_by_other(0, 1, 1, guest_site)
                && p[1].doc.collab.locks.holder(0, 1, 1).is_none()
        },
    );
    assert_eq!(
        guest.net.as_ref().unwrap().connected_room_id(),
        room_id,
        "放锁前后访客必须保持在同一房间连接上"
    );
    assert_eq!(guest.net.as_ref().unwrap().site, guest_site);
    assert!(guest.doc.collab.joined_doc && !guest.doc.collab.room_lost);

    let guest_unlocked = dump_grid(&mut guest, &guest_ctx, &env.path("guest_unlocked.dump"));
    assert!(
        guest_unlocked.contains("pane readonly=false"),
        "访客放锁后未绘制主网格：\n{guest_unlocked}"
    );
    assert!(
        !guest_unlocked.contains("locked (1,1)"),
        "宿主放锁后同一位访客仍绘制远端锁定标记：\n{guest_unlocked}"
    );
    assert!(
        !guest_unlocked.contains("lock (1,1) mine=true"),
        "放锁后访客尚未申请锁，不应出现己方锁标记：\n{guest_unlocked}"
    );

    // 3. 同一位访客在同一房间连接上立刻可以申请并接管 (1,1) 租约
    guest.sel = (1, 1);
    guest.sel_end = (1, 1);
    guest.begin_edit(None);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "same live guest acquires released (1,1) lock",
        |p| {
            p[1].doc.collab.my_lock == Some((0, 1, 1))
                && p[0].doc.collab.locks.holder(0, 1, 1).is_some()
        },
    );
    assert_eq!(guest.net.as_ref().unwrap().connected_room_id(), room_id);

    guest.cancel_edit();
    guest.leave_session();
    host.leave_session();
}
