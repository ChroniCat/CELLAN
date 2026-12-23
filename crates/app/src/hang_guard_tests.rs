//! 界面线程不得被共享盘、大文件读取或管理员授权窗口长时间占住。

use super::*;
use crate::test_env::TestEnv;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app
}

/// 心跳线程卡在读取房间人数处，相当于卡在断线共享盘的系统调用里，直到 `release` 断开。
fn stuck_heartbeat(path: PathBuf, session: &str, release: Receiver<()>) -> HostHeartbeat {
    let (entered_tx, entered) = channel();
    let release = std::sync::Mutex::new(release);
    let hb = HostHeartbeat::start(
        path,
        7878,
        "测试".into(),
        session.into(),
        1,
        "secret".into(),
        Some(std::sync::Arc::new(move || {
            let _ = entered_tx.send(());
            let _ = release.lock().unwrap().recv();
            1
        })),
        None,
        None,
        true,
    );
    entered.recv_timeout(Duration::from_secs(10)).expect("心跳线程应已开始工作");
    hb
}

#[test]
fn stopping_heartbeats_stuck_on_a_dead_share_is_bounded_and_leaves_no_card() {
    let env = TestEnv::new("hang-heartbeat");
    let mut releases = Vec::new();
    let mut beats = Vec::new();
    for i in 0..3 {
        let path = env.path(&format!("book{i}.xlsx"));
        std::fs::write(&path, b"x").unwrap();
        let (tx, rx) = channel::<()>();
        beats.push(stuck_heartbeat(path, &format!("session-{i}"), rx));
        releases.push(tx);
    }
    let started = Instant::now();
    beats.iter_mut().for_each(HostHeartbeat::request_stop);
    beats.iter_mut().for_each(HostHeartbeat::stop);
    let elapsed = started.elapsed();
    assert!(elapsed >= HostHeartbeat::STOP_WAIT, "线程确实卡住时才有意义：{elapsed:?}");
    assert!(elapsed < HostHeartbeat::STOP_WAIT * 2, "多个标签的等待不能累加：{elapsed:?}");

    // 共享盘恢复后，迟到的线程必须退出且不留下占用卡。
    drop(releases);
    for hb in &beats {
        assert_eq!(
            hb.exited.recv_timeout(Duration::from_secs(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(!session_lock::lock_path(&hb.path).exists());
    }
}

#[test]
fn ui_lock_flush_waits_once_for_a_stalled_share_and_recovers() {
    let env = TestEnv::new("hang-lock-flush");
    session_lock::flush_io_queue();
    let (release, blocked) = channel::<()>();
    let (entered_tx, entered) = channel();
    session_lock::enqueue_withdraw_host_session_then(
        env.path("book.xlsx"),
        "session".into(),
        Box::new(move || {
            let _ = entered_tx.send(());
            let _ = blocked.recv();
        }),
    );
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    let started = Instant::now();
    assert!(!session_lock::flush_io_queue_bounded());
    let first = started.elapsed();
    assert!(first < Duration::from_secs(4), "{first:?}");
    let started = Instant::now();
    for _ in 0..5 {
        assert!(!session_lock::flush_io_queue_bounded());
    }
    assert!(started.elapsed() < Duration::from_millis(500), "同一次断线不能反复等待");
    drop(release);
    session_lock::flush_io_queue();
    assert!(session_lock::flush_io_queue_bounded(), "恢复后应重新正常等待");
}

#[test]
fn compare_file_loads_in_background_and_last_choice_wins() {
    let env = TestEnv::new("hang-compare");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let wb = Workbook::new_blank();
    let (old, new) = (env.path("old.xlsx"), env.path("new.xlsx"));
    sheetcore::xlsx::save(&old, &wb).unwrap();
    sheetcore::xlsx::save(&new, &wb).unwrap();
    let start = |app: &mut SheetApp, path: &std::path::Path| {
        small_dialogs::workspace_info::start_compare_load(
            &mut app.doc.compare,
            &mut app.status,
            path.to_owned(),
            app.dialogs.security.file_passwords.asker(
                app.doc_uid, crate::file_password::Reader::Compare, None,
            ),
            None,
        );
    };
    let poll = |app: &mut SheetApp| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.doc.compare.loading.is_some() {
            small_dialogs::workspace_info::poll_compare_load(
                &mut app.doc.compare,
                &mut app.caches,
                &mut app.status,
            );
            assert!(Instant::now() < deadline, "后台读取应当完成");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    start(&mut app, &old);
    assert!(app.doc.compare.compare.is_none(), "读取结果只能由轮询接收");
    start(&mut app, &new);
    poll(&mut app);
    let shown = app.doc.compare.compare.as_ref().unwrap().0.path.clone();
    assert_eq!(shown.as_deref(), Some(new.as_path()));

    // 打开失败时保留正在比较的文件，并说明原因。
    start(&mut app, &env.path("missing.xlsx"));
    poll(&mut app);
    assert!(app.doc.compare.compare.is_some());
    assert!(app.status.contains("打开失败") || app.status.contains("Open failed"), "{}", app.status);
}

#[test]
fn firewall_authorization_does_not_block_and_clears_only_its_document() {
    let _env = TestEnv::new("hang-firewall");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.doc.collab.fw_blocked_peer = Some("同事".into());
    let job = |doc_uid| {
        let (tx, result) = channel();
        (tx, crate::app_state::FirewallJob { doc_uid, path: None, port: 7878, result })
    };

    let (tx, pending) = job(app.doc_uid);
    app.app.firewall_job = Some(pending);
    app.poll_firewall_job();
    assert!(app.app.firewall_job.is_some(), "授权未完成时应立即返回并继续等待");
    app.open_firewall_port();
    assert!(app.status.contains("正在等待管理员授权"), "不应重复弹出授权窗口：{}", app.status);
    tx.send(Ok(false)).unwrap();
    app.poll_firewall_job();
    assert!(app.app.firewall_job.is_none());
    assert!(app.doc.collab.fw_blocked_peer.is_some(), "取消授权后提示应保留");

    let (tx, other_doc) = job(app.doc_uid.wrapping_add(1));
    app.app.firewall_job = Some(other_doc);
    tx.send(Ok(true)).unwrap();
    app.poll_firewall_job();
    assert!(app.doc.collab.fw_blocked_peer.is_some(), "不能撤下其他文档的提示");

    let (tx, own) = job(app.doc_uid);
    app.app.firewall_job = Some(own);
    tx.send(Ok(true)).unwrap();
    app.poll_firewall_job();
    assert!(app.doc.collab.fw_blocked_peer.is_none());
}
