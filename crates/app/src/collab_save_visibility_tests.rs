//! End-to-end and headless-UI regressions for collaboration save visibility & recovery (H1–H4, M1–M3).

use super::*;
use crate::collab_session::{
    CollabSaveStatus, compute_collab_save_status, doc_foreign_host_blocks_direct_save,
};
use crate::doc_session::{ForeignHostBlockReason, HostStartKind, PendingHostStart, TabSlot};
use crate::document_tasks::{is_foreign_host_save_error, parse_foreign_host_save_error};
use crate::members_ui::{MembersUiAction, MembersWindowCtx};
use crate::test_env::TestEnv;
use eframe::egui::{self, Pos2, Rect, Vec2};
use sheetcore::{Cell, Value, Workbook};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[cfg(test)]
mod member_join_tests;

fn book_with_num(v: f64) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(v),
            formula: None,
        },
    );
    wb
}

fn new_app() -> Box<SheetApp> {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app
}

fn wait_until(timeout_ms: u64, what: &str, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(pred(), "timeout waiting for {what}");
}

fn wait_for_saves(app: &mut SheetApp) {
    wait_until(10_000, "background save completion", || {
        app.poll_save();
        !app.has_pending_save()
    });
}

fn wait_for_open(app: &mut SheetApp) {
    wait_until(10_000, "background open completion", || {
        app.poll_open();
        app.tasks.open_rx.is_none() && !app.tasks.busy
    });
}

fn edit_cell_commit(app: &mut SheetApp, row: u32, col: u32, text: &str) {
    app.sel = (row, col);
    app.sel_end = (row, col);
    app.begin_edit(Some(text.to_string()));
    assert!(
        app.commit_edit(None),
        "commit_edit({row}, {col}, {text}) failed; status={}",
        app.status
    );
}

fn collect_shapes_text(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
    match shape {
        egui::Shape::Text(t) => {
            out.push((
                t.galley.text().to_string(),
                Rect::from_min_size(t.pos, t.galley.size()),
            ));
        }
        egui::Shape::Vec(v) => {
            for s in v {
                collect_shapes_text(s, out);
            }
        }
        _ => {}
    }
}

fn painted_texts(out: &egui::FullOutput) -> Vec<(String, Rect)> {
    let mut texts = Vec::new();
    for cs in &out.shapes {
        collect_shapes_text(&cs.shape, &mut texts);
    }
    texts
}

struct UiHarness {
    ctx: egui::Context,
    app: Box<SheetApp>,
    frame: eframe::Frame,
}

impl UiHarness {
    fn new() -> Self {
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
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

    fn click_pos(&mut self, base_time: f64, pos: Pos2) -> egui::FullOutput {
        let _ = self.run(base_time, vec![egui::Event::PointerMoved(pos)]);
        let _ = self.run(
            base_time + 0.05,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        self.run(
            base_time + 0.1,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        )
    }
}

fn monitor_cfg(doc_uid: u64, path: &std::path::Path, auto_share: bool) -> SessionMonitorConfig {
    SessionMonitorConfig {
        doc_uid,
        editor: Default::default(),
        path: Some(path.to_path_buf()),
        auto_share,
        auto_share_forced: false,
        connected: false,
        hosting: false,
        room_lost: false,
        my_session: None,
        cur_addr: String::new(),
        cur_room_id: String::new(),
        my_name: "Tester".into(),
        failover_nonce: 0,
        host_closed_gracefully: false,
        prev_host_session: None,
    }
}

fn key_press_event() -> Vec<egui::Event> {
    vec![egui::Event::Key {
        key: egui::Key::F24,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]
}

#[test]
fn h1_foreign_host_save_failure_pauses_autosave_preserves_root_banner_and_resumes_on_departure_or_save_as()
{
    let env = TestEnv::new("h1-foreign-host-autosave-pause");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("budget.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book_with_num(100.0)).unwrap();

    // Verify parsing helpers against the exact production error string format.
    let sample_err =
        "检测到 Echo（127.0.0.1:7878）正在主持此文件的实时协作，已阻止直接覆盖原文件；请先加入会话或使用「另存为」保存副本";
    assert!(is_foreign_host_save_error(sample_err));
    assert_eq!(
        parse_foreign_host_save_error(sample_err),
        Some(("Echo".into(), "127.0.0.1:7878".into()))
    );
    assert!(!is_foreign_host_save_error("目标磁盘空间不足"));

    // 1. Live foreign host on disk.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let host_addr = listener.local_addr().unwrap().to_string();
    session_lock::write_session(&path, &host_addr, "Echo", "sess-echo-h1", 1).unwrap();

    let mut app = new_app();
    app.app.autosave = true;
    app.doc.collab.auto_share = false;
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    edit_cell_commit(&mut app, 0, 0, "250");
    assert!(app.wb.dirty);

    // Pre-existing specific root-cause banner (`collab_fw_blocked`) must NOT be buried by quiet autosave err.
    app.set_notice(NoticeBanner {
        level: NoticeLevel::Warn,
        title: "无法连接协作主持人（可能被防火墙拦截）".into(),
        detail: format!("检测到 Echo（{host_addr}），请提醒对方点击「放行防火墙」"),
        actions: vec![("打开协作面板".into(), NoticeAction::ReconnectCollab)],
        tag: Some("collab_fw_blocked"),
        target_doc_uid: Some(app.doc_uid),
    });

    // Trigger quiet background autosave -> hits foreign_save_host fail-closed.
    app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(6));
    app.tick_autosave(None);
    assert!(app.has_pending_save(), "initial quiet autosave should dispatch");
    wait_for_saves(&mut app);
    assert!(listener.accept().is_ok(), "first save check should probe foreign host");

    // Verify H1 state: paused for foreign host, NO 12s retry timer, foreign_host_block recorded.
    assert!(app.wb.dirty);
    assert!(app.tasks.autosave_paused_for_foreign_host.is_some());
    assert!(app.tasks.foreign_host_autosave_paused_for(app.wb.path.as_ref()));
    assert!(
        app.tasks.autosave_retry_at.is_none(),
        "foreign-host save failure must NOT schedule a 12s autosave_retry_at storm"
    );
    let block = app
        .doc
        .collab
        .foreign_host_for_path(app.wb.path.as_ref())
        .expect("foreign_host_block should be populated");
    assert_eq!(block.user, "Echo");
    assert_eq!(block.host, host_addr);
    assert!(doc_foreign_host_blocks_direct_save(
        app.wb.path.as_ref(),
        app.net.as_ref(),
        &app.tasks,
        &app.doc.collab,
    ));

    // Existing `collab_fw_blocked` Warn banner must stay on top (NOT buried by generic `save_err`).
    assert_eq!(
        app.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_fw_blocked"),
        "quiet autosave save_err must NOT bury an existing collab_fw_blocked banner"
    );

    // Same invariant for `collab_join_blocked_dirty`.
    app.doc.load.notice = None;
    app.doc.load.notice_queue.clear();
    app.set_notice(NoticeBanner {
        level: NoticeLevel::Warn,
        title: "检测到 Echo 正在协作此文件，已保留本机未保存改动".into(),
        detail: "本地有未保存改动".into(),
        actions: vec![("打开协作面板".into(), NoticeAction::ReconnectCollab)],
        tag: Some("collab_join_blocked_dirty"),
        target_doc_uid: Some(app.doc_uid),
    });

    // Repeated `tick_autosave` calls issue ZERO background saves and ZERO TCP probes!
    for _ in 0..8 {
        app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(60));
        app.tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(60));
        app.tick_autosave(None);
        assert!(
            app.tasks.saving.is_none(),
            "paused foreign-host autosave must dispatch ZERO background saves"
        );
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "paused autosave must not re-probe foreign host"
    );
    assert_eq!(
        app.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_join_blocked_dirty")
    );

    // 2. Manual Ctrl+S STILL enforces `session_lock::foreign_save_host` fail-closed.
    app.save(false);
    assert!(app.has_pending_save(), "manual Ctrl+S must still run check_save_host");
    wait_for_saves(&mut app);
    assert!(listener.accept().is_ok(), "manual Ctrl+S should probe foreign host");
    assert!(app.wb.dirty, "manual Ctrl+S must fail closed while foreign host is alive");
    assert_eq!(
        sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
        Value::Number(100.0),
        "original file on disk must remain untouched"
    );
    let banner = app
        .doc
        .load
        .notice
        .as_ref()
        .expect("manual Ctrl+S should surface save_err banner");
    assert_eq!(banner.tag, Some("save_err"));
    assert!(
        banner
            .actions
            .iter()
            .any(|(_, a)| *a == NoticeAction::ReconnectCollab),
        "foreign-host save_err must offer ReconnectCollab: {:?}",
        banner.actions
    );
    assert!(
        banner.actions.iter().any(|(_, a)| *a == NoticeAction::SaveAs),
        "foreign-host save_err must offer SaveAs: {:?}",
        banner.actions
    );
    assert!(
        !banner
            .actions
            .iter()
            .any(|(_, a)| *a == NoticeAction::RetrySave),
        "foreign-host save_err must NOT offer RetrySave: {:?}",
        banner.actions
    );
    assert_eq!(app.dialogs.collab_chart_app.join_addr, host_addr);

    // 3. When foreign host departs and SessionMonitor observes `RemoteEditor(None)`, autosave resumes cleanly!
    drop(listener);
    session_lock::remove(&path);
    session_lock::invalidate_read_cache(&path);
    let ctx = egui::Context::default();
    app.tick_session_monitor(&ctx);
    // Inject the real `SessionMonitorEvent::RemoteEditor(None)` event observed when host departs.
    let monitor = app
        .app
        .session_monitor
        .as_mut()
        .expect("session monitor should be running");
    let (tx, rx) = mpsc::channel();
    monitor.evt_rx = rx;
    assert_eq!(monitor.last_cfg.doc_uid, app.doc_uid);
    assert_eq!(monitor.last_cfg.path.as_ref(), Some(&path));
    assert!(monitor.last_cfg.editor.matches(&app.doc.collab, &app.tasks));
    tx.send((
        monitor.last_cfg.clone(),
        SessionMonitorEvent::RemoteEditor(None),
    ))
    .unwrap();
    app.tick_session_monitor(&ctx);

    assert!(
        app.doc.collab.foreign_host_for_path(app.wb.path.as_ref()).is_none(),
        "host departure must clear foreign_host_block"
    );
    assert!(
        app.tasks.autosave_paused_for_foreign_host.is_none(),
        "host departure must clear autosave_paused_for_foreign_host"
    );
    assert_ne!(
        app.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("save_err"),
        "stale foreign-host save_err banner must clear on host departure"
    );

    app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(6));
    app.tick_autosave(None);
    assert!(app.has_pending_save(), "autosave must resume after foreign host departs");
    wait_for_saves(&mut app);
    assert!(!app.wb.dirty);
    assert_eq!(
        sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
        Value::Number(250.0)
    );

    // 4. Resumes immediately when user Saves As to a new path while foreign host is still active!
    let listener2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host_addr2 = listener2.local_addr().unwrap().to_string();
    session_lock::write_session(&path, &host_addr2, "Echo", "sess-echo-h1-2", 2).unwrap();
    edit_cell_commit(&mut app, 0, 0, "333");
    app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(6));
    app.tick_autosave(None);
    wait_for_saves(&mut app);
    assert!(app.tasks.autosave_paused_for_foreign_host.is_some());

    let copy_path = env.path("budget_copy.xlsx");
    env.sc("SC_SAVE_AS", copy_path.to_str().unwrap());
    app.save(true);
    wait_for_saves(&mut app);
    assert_eq!(app.wb.path.as_ref(), Some(&copy_path));
    assert!(!app.wb.dirty);
    assert!(app.tasks.autosave_paused_for_foreign_host.is_none());
    assert!(app.doc.collab.foreign_host_for_path(app.wb.path.as_ref()).is_none());
    assert_eq!(
        sheetcore::xlsx::load(&copy_path).unwrap().sheet(0).value(0, 0),
        Value::Number(333.0)
    );
    assert_eq!(
        sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
        Value::Number(250.0),
        "original file must stay untouched after Save As"
    );

    // Subsequent edit on new path autosaves cleanly.
    edit_cell_commit(&mut app, 0, 0, "444");
    app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(6));
    app.tick_autosave(None);
    wait_for_saves(&mut app);
    assert!(!app.wb.dirty);
    assert_eq!(
        sheetcore::xlsx::load(&copy_path).unwrap().sheet(0).value(0, 0),
        Value::Number(444.0)
    );
    drop(listener2);
}

#[test]
fn h2_open_recalc_and_recalced_wb_preserve_pending_host_start_while_doc_swap_cancels_and_releases_elect()
{
    let env = TestEnv::new("h2-open-recalc-pending-host");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("recalc_shared.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(2.0),
            formula: Some("=1+1".into()),
        },
    );
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    let ctx = egui::Context::default();

    // Part A: `OpenMsg::Recalced` bumping `wb_epoch += 1` on the SAME document preserves `PendingHostStart(AutoJoin)`.
    {
        let mut app = new_app();
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        let initial_epoch = app.workspace.wb_epoch;
        let (_ptx, prx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        app.doc.collab.pending_host_start = Some(PendingHostStart {
            doc_uid: app.doc_uid,
            wb_epoch: initial_epoch,
            path: app.wb.path.clone(),
            kind: HostStartKind::AutoJoin,
            allow_auto_join: true,
            cancelled: Arc::clone(&cancelled),
            rx: prx,
        });

        let mut recalced_wb = app.wb.clone();
        recalced_wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(2.0),
                formula: Some("=1+1".into()),
            },
        );
        let deps = sheetcore::formula::deps::Deps::build(&recalced_wb);
        let (otx, orx) = mpsc::channel();
        app.tasks.open_rx = Some(orx);
        app.tasks.checking_open_formulas = true;
        otx.send(OpenMsg::Recalced(Box::new(recalced_wb), Box::new(deps)))
            .unwrap();
        app.poll_open();

        assert_eq!(app.workspace.wb_epoch, initial_epoch + 1);
        assert!(
            !cancelled.load(std::sync::atomic::Ordering::Acquire),
            "OpenMsg::Recalced on same doc must NOT cancel in-flight PendingHostStart(AutoJoin)"
        );
        let pending = app
            .doc
            .collab
            .pending_host_start
            .as_ref()
            .expect("PendingHostStart must survive OpenMsg::Recalced");
        assert_eq!(
            pending.wb_epoch, app.workspace.wb_epoch,
            "PendingHostStart.wb_epoch must track same-doc Recalced epoch bump"
        );
        // Polling pending host start must NOT treat the synced epoch as stale!
        app.poll_pending_host_start(Some(&ctx));
        assert!(app.doc.collab.pending_host_start.is_some());
    }

    // Part B: `OpenMsg::RecalcedWb` bumping `wb_epoch += 1` on the SAME document also preserves `PendingHostStart(AutoJoin)`.
    {
        let mut app = new_app();
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        let initial_epoch = app.workspace.wb_epoch;
        let initial_gen = app.doc_gen;
        let (ptx, prx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        app.doc.collab.pending_host_start = Some(PendingHostStart {
            doc_uid: app.doc_uid,
            wb_epoch: initial_epoch,
            path: app.wb.path.clone(),
            kind: HostStartKind::AutoJoin,
            allow_auto_join: true,
            cancelled: Arc::clone(&cancelled),
            rx: prx,
        });

        let recalced_wb = app.wb.clone();
        let deps = sheetcore::formula::deps::Deps::build(&recalced_wb);
        let (otx, orx) = mpsc::channel();
        app.tasks.open_rx = Some(orx);
        app.tasks.busy = true;
        otx.send(OpenMsg::RecalcedWb(
            Box::new(recalced_wb),
            Box::new(deps),
            initial_epoch,
            initial_gen,
            true,
        ))
        .unwrap();
        app.poll_open();

        assert_eq!(app.workspace.wb_epoch, initial_epoch + 1);
        assert!(
            !cancelled.load(std::sync::atomic::Ordering::Acquire),
            "OpenMsg::RecalcedWb on same doc must NOT cancel in-flight PendingHostStart(AutoJoin)"
        );
        assert_eq!(
            app.doc.collab.pending_host_start.as_ref().map(|p| p.wb_epoch),
            Some(app.workspace.wb_epoch)
        );

        // Delivering ReadyToHost after RecalcedWb succeeds and binds host Net!
        let sess_id = session_lock::new_session_id();
        assert!(session_lock::claim_election_for(&path, &sess_id));
        let election = crate::doc_session::ElectedGuard::new(path.clone(), sess_id.clone());
        ptx.send(crate::doc_session::HostStartPreflightOutcome::ReadyToHost {
            session_id: sess_id,
            started_ms: session_lock::now_ms(),
            election: Some(election),
            is_remote_share: false,
            mark_auto_join_tried: true,
        })
        .unwrap();
        app.poll_pending_host_start(Some(&ctx));
        assert!(
            app.net.as_ref().is_some_and(|n| n.hosting),
            "PendingHostStart(AutoJoin) surviving RecalcedWb must bind Host Net cleanly"
        );
        app.leave_session();
        session_lock::flush_io_queue_bounded();
    }

    // Part C: Real document swap / external `wb_epoch` bump STILL cancels `PendingHostStart` and releases `.elect`!
    {
        let swap_path = env.path("swap_cancel.xlsx");
        sheetcore::xlsx::save_atomic(&swap_path, &book_with_num(7.0)).unwrap();
        let mut app = new_app();
        app.wb = sheetcore::xlsx::load(&swap_path).unwrap();
        let sess_id = session_lock::new_session_id();
        assert!(session_lock::claim_election_for(&swap_path, &sess_id));
        assert!(session_lock::elect_path(&swap_path).exists());
        let election =
            crate::doc_session::ElectedGuard::new(swap_path.clone(), sess_id.clone());
        let (ptx, prx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        app.doc.collab.pending_host_start = Some(PendingHostStart {
            doc_uid: app.doc_uid,
            wb_epoch: app.workspace.wb_epoch,
            path: Some(swap_path.clone()),
            kind: HostStartKind::AutoJoin,
            allow_auto_join: true,
            cancelled: Arc::clone(&cancelled),
            rx: prx,
        });
        ptx.send(crate::doc_session::HostStartPreflightOutcome::ReadyToHost {
            session_id: sess_id,
            started_ms: session_lock::now_ms(),
            election: Some(election),
            is_remote_share: false,
            mark_auto_join_tried: true,
        })
        .unwrap();

        // Simulate external wb_epoch change (real document replacement).
        app.workspace.wb_epoch = app.workspace.wb_epoch.wrapping_add(1);
        app.poll_pending_host_start(Some(&ctx));
        assert!(cancelled.load(std::sync::atomic::Ordering::Acquire));
        assert!(app.doc.collab.pending_host_start.is_none());
        assert!(app.net.is_none(), "stale external wb_epoch must NOT bind Net");
        wait_until(3_000, ".elect release on document swap", || {
            !session_lock::elect_path(&swap_path).exists()
        });
    }
}

#[test]
fn h3_offline_blocked_and_demotion_paths_record_foreign_host_and_inhibit_background_autosave() {
    let env = TestEnv::new("h3-all-four-paths");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let ctx = egui::Context::default();

    // Path 1: `collab_join_blocked_dirty` records `DirtyAutoJoinBlocked`, prefills `join_addr`, inhibits autosave.
    {
        let path = env.path("p1_dirty.xlsx");
        sheetcore::xlsx::save_atomic(&path, &book_with_num(10.0)).unwrap();
        let mut app = new_app();
        app.app.autosave = true;
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        edit_cell_commit(&mut app, 0, 0, "111");
        let info = session_lock::LockInfo {
            legacy_path: false,
            file: "p1_dirty.xlsx".into(),
            host: "192.168.10.2:7878".into(),
            hosts: vec!["192.168.10.2:7878".into()],
            user: "Echo".into(),
            machine: "ECHO-PC".into(),
            pid: 4242,
            beat: session_lock::now_secs(),
            session: "sess-p1".into(),
            started_ms: 1,
            secret: String::new(),
            peer_count: Some(1),
            protocol_gen: None,
            min_protocol_gen: None,
        };
        app.join_lock(&info);
        let block = app
            .doc
            .collab
            .foreign_host_for_path(Some(&path))
            .expect("path 1 must record foreign_host_block");
        assert_eq!(block.reason, ForeignHostBlockReason::DirtyAutoJoinBlocked);
        assert_eq!(block.host, "192.168.10.2:7878");
        assert_eq!(block.user, "Echo");
        assert_eq!(app.dialogs.collab_chart_app.join_addr, "192.168.10.2:7878");
        assert!(doc_foreign_host_blocks_direct_save(
            app.wb.path.as_ref(),
            app.net.as_ref(),
            &app.tasks,
            &app.doc.collab,
        ));
        app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
        app.tick_autosave(None);
        assert!(
            app.tasks.saving.is_none(),
            "dirty auto-join block must inhibit background autosave"
        );
    }

    // Path 2: `FirewalledHost` / `SessionMonitor::ProbeFailed` (both active AND parked tabs!)
    {
        let active_path = env.path("p2_fw_active.xlsx");
        let parked_path = env.path("p2_fw_parked.xlsx");
        sheetcore::xlsx::save_atomic(&active_path, &book_with_num(20.0)).unwrap();
        sheetcore::xlsx::save_atomic(&parked_path, &book_with_num(30.0)).unwrap();

        let mut app = new_app();
        app.app.autosave = true;
        app.wb = sheetcore::xlsx::load(&parked_path).unwrap();
        edit_cell_commit(&mut app, 0, 0, "301");
        let parked_uid = app.doc_uid;

        // Open a second tab so `p2_fw_parked.xlsx` becomes parked.
        app.open_in_new_tab(PathBuf::new());
        app.wb = sheetcore::xlsx::load(&active_path).unwrap();
        edit_cell_commit(&mut app, 0, 0, "201");
        let active_uid = app.doc_uid;
        app.doc.collab.remote_editor = Some("Echo".into());

        // Inject `ProbeFailed` for both active and parked tabs via session monitor channel.
        app.doc.collab.auto_share = true;
        if let Some(TabSlot::Parked(d)) = app
            .workspace
            .tabs
            .iter_mut()
            .find(|t| matches!(t, TabSlot::Parked(d) if d.core.doc_uid == parked_uid))
        {
            d.state.collab.auto_share = true;
            d.state.collab.awaiting_initial_discovery = true;
        }
        app.tick_session_monitor(&ctx);
        let monitor = app.app.session_monitor.as_mut().unwrap();
        let (tx, rx) = mpsc::channel();
        monitor.evt_rx = rx;
        let active = monitor.last_cfg.clone();
        let parked = monitor.last_parked.iter().find(|p| p.doc_uid == parked_uid).unwrap().clone();
        assert_eq!(active.doc_uid, active_uid);
        assert_eq!(active.path.as_deref(), Some(active_path.as_path()));
        assert_eq!(parked.path.as_deref(), Some(parked_path.as_path()));
        assert_eq!(active.editor.name.as_deref(), Some("Echo"));
        for (snapshot, user, host) in [
            (active, "Echo", "192.168.10.8:7878"),
            (parked, "Bravo", "192.168.10.9:7878"),
        ] {
            let ed = crate::collab_session::ObservedEditor {
                host: host.into(), user: user.into(), session: format!("room-{user}"),
            };
            tx.send((snapshot.clone(), SessionMonitorEvent::ProbeFailed(ed.clone()))).unwrap();
            // A single check can also report the name. Do not rely on a
            // second message to complete an already-installed protection.
            if snapshot.doc_uid == active_uid {
                tx.send((snapshot.clone(), SessionMonitorEvent::RemoteEditor(Some(ed)))).unwrap();
            }
            for stale in [
                SessionMonitorEvent::InitialDiscoveryDone,
                SessionMonitorEvent::AutoHost { prev_expired: None },
            ] {
                tx.send((snapshot.clone(), stale)).unwrap();
            }
        }
        app.tick_session_monitor(&ctx);

        let active_block = app
            .doc
            .collab
            .foreign_host_for_path(Some(&active_path))
            .expect("active ProbeFailed must record foreign_host_block");
        assert_eq!(active_block.reason, ForeignHostBlockReason::Firewalled);
        assert_eq!(active_block.host, "192.168.10.8:7878");
        assert_eq!(active_block.user, "Echo");
        assert_eq!(active_block.session, "room-Echo");
        assert!(app.doc.collab.pending_host_start.is_none());
        let fw_banner = app
            .doc
            .load
            .notice
            .as_ref()
            .expect("active ProbeFailed must surface collab_fw_blocked");
        assert_eq!(fw_banner.tag, Some("collab_fw_blocked"));
        assert!(
            fw_banner.detail.contains("放行防火墙"),
            "firewall notice must remind host to click 放行防火墙: {}",
            fw_banner.detail
        );

        let parked_doc = app
            .workspace
            .tabs
            .iter()
            .find_map(|t| match t {
                TabSlot::Parked(d) if d.core.doc_uid == parked_uid => Some(d),
                _ => None,
            })
            .expect("parked tab must exist");
        let parked_block = parked_doc
            .state
            .collab
            .foreign_host_for_path(Some(&parked_path))
            .expect("parked ProbeFailed must record foreign_host_block");
        assert_eq!(parked_block.reason, ForeignHostBlockReason::Firewalled);
        assert_eq!(parked_block.host, "192.168.10.9:7878");
        assert_eq!(parked_block.user, "Bravo");
        assert_eq!(parked_block.session, "room-Bravo");
        assert_eq!(parked_doc.state.collab.remote_editor.as_deref(), Some("Bravo"));
        assert!(!parked_doc.state.collab.awaiting_initial_discovery);
        assert!(parked_doc.state.collab.pending_host_start.is_none());

        // Neither active nor parked tab may dispatch background autosave!
        app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
        if let Some(TabSlot::Parked(d)) = app.workspace.tabs.iter_mut().find(
            |t| matches!(t, TabSlot::Parked(d) if d.core.doc_uid == parked_uid),
        ) {
            d.core.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
        }
        app.tick_autosave(None);
        assert!(app.tasks.saving.is_none());
        let parked_doc = app
            .workspace
            .tabs
            .iter()
            .find_map(|t| match t {
                TabSlot::Parked(d) if d.core.doc_uid == parked_uid => Some(d),
                _ => None,
            })
            .unwrap();
        assert!(parked_doc.core.tasks.saving.is_none());
    }

    // Path 3: `HostDemotion::Conflict` with dirty workbook (active AND parked!) via real conflict tiebreak.
    {
        let p_active = env.path("p3_conflict_active.xlsx");
        let p_parked = env.path("p3_conflict_parked.xlsx");
        sheetcore::xlsx::save_atomic(&p_active, &book_with_num(40.0)).unwrap();
        sheetcore::xlsx::save_atomic(&p_parked, &book_with_num(50.0)).unwrap();

        let win_listener_fg = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let win_addr_fg = win_listener_fg.local_addr().unwrap().to_string();
        let win_listener_pk = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let win_addr_pk = win_listener_pk.local_addr().unwrap().to_string();

        let mut app = new_app();
        app.app.autosave = true;
        app.wb = sheetcore::xlsx::load(&p_parked).unwrap();
        app.start_host();
        session_lock::flush_io_queue_bounded();
        edit_cell_commit(&mut app, 0, 0, "501");
        let parked_uid = app.doc_uid;

        app.open_in_new_tab(PathBuf::new());
        app.wb = sheetcore::xlsx::load(&p_active).unwrap();
        app.start_host();
        session_lock::flush_io_queue_bounded();
        edit_cell_commit(&mut app, 0, 0, "401");

        // Write a winning foreign host card (older started_ms=1, peer_count=2, live TCP) directly
        // to simulate split-brain card written by another machine, then trigger real `beat_lock()`.
        let beat = session_lock::now_secs();
        std::fs::write(
            session_lock::lock_path(&p_active),
            format!(
                "version=2\nfile=p3_conflict_active.xlsx\nhost={win_addr_fg}\nhosts={win_addr_fg}\nuser=WinnerHost\nmachine=WIN-PC\npid=7777\nbeat={beat}\nsession=sess-winner-fg\nstarted_ms=1\npeers=2\n"
            ),
        )
        .unwrap();
        session_lock::invalidate_read_cache(&p_active);
        app.doc.collab.lock_beat = None;
        app.beat_lock();

        assert!(app.net.is_none());
        assert_eq!(app.tasks.autosave_after_detach, Some(false));
        let fg_block = app
            .doc
            .collab
            .foreign_host_for_path(Some(&p_active))
            .expect("foreground Conflict must record foreign_host_block");
        assert_eq!(fg_block.reason, ForeignHostBlockReason::HostDemoted);
        assert_eq!(fg_block.user, "WinnerHost");
        assert_eq!(fg_block.host, win_addr_fg);
        let c_banner = app
            .doc
            .load
            .notice
            .as_ref()
            .expect("foreground Conflict with dirty wb must push collab_conflict banner");
        assert_eq!(c_banner.tag, Some("collab_conflict"));
        assert_eq!(c_banner.level, NoticeLevel::Warn);
        assert!(
            c_banner
                .actions
                .iter()
                .any(|(_, a)| *a == NoticeAction::ReconnectCollab)
                && c_banner
                    .actions
                    .iter()
                    .any(|(_, a)| *a == NoticeAction::SaveAs)
        );

        // Write a winning foreign host card for parked host and trigger fast heartbeat conflict demotion.
        std::fs::write(
            session_lock::lock_path(&p_parked),
            format!(
                "version=2\nfile=p3_conflict_parked.xlsx\nhost={win_addr_pk}\nhosts={win_addr_pk}\nuser=WinnerHost\nmachine=WIN-PC\npid=7778\nbeat={beat}\nsession=sess-winner-pk\nstarted_ms=1\npeers=2\n"
            ),
        )
        .unwrap();
        session_lock::invalidate_read_cache(&p_parked);
        if let Some(TabSlot::Parked(d)) = app
            .workspace
            .tabs
            .iter_mut()
            .find(|t| matches!(t, TabSlot::Parked(d) if d.core.doc_uid == parked_uid))
        {
            if let Some(mut old) = d.state.collab.host_heartbeat.take() {
                old.stop();
            }
            let n = d.core.net.as_ref().expect("parked tab should still host");
            d.state.collab.host_heartbeat = Some(HostHeartbeat::start_with_interval(
                p_parked.clone(),
                n.port,
                app.app.my_name.clone(),
                n.session_id.clone(),
                n.started_ms,
                n.lock_secret.clone(),
                n.host_peer_counter(),
                Some(n.alive_flag()),
                Some(ctx.clone()),
                false,
                Duration::from_millis(50),
            ));
        }
        wait_until(6_000, "parked host conflict demotion", || {
            app.poll_host_heartbeats(&ctx);
            app.workspace.tabs.iter().any(|t| {
                matches!(t, TabSlot::Parked(d) if d.core.doc_uid == parked_uid && d.core.net.is_none())
            })
        });
        let parked_doc = app
            .workspace
            .tabs
            .iter()
            .find_map(|t| match t {
                TabSlot::Parked(d) if d.core.doc_uid == parked_uid => Some(d),
                _ => None,
            })
            .unwrap();
        assert!(parked_doc.core.net.is_none());
        assert_eq!(parked_doc.core.tasks.autosave_after_detach, Some(false));
        let pk_block = parked_doc
            .state
            .collab
            .foreign_host_for_path(Some(&p_parked))
            .expect("parked Conflict must record foreign_host_block");
        assert_eq!(pk_block.reason, ForeignHostBlockReason::HostDemoted);
        assert_eq!(pk_block.host, win_addr_pk);

        // Verify background autosave is inhibited for both tabs.
        app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
        if let Some(TabSlot::Parked(d)) = app.workspace.tabs.iter_mut().find(
            |t| matches!(t, TabSlot::Parked(d) if d.core.doc_uid == parked_uid),
        ) {
            d.core.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
        }
        app.tick_autosave(None);
        assert!(app.tasks.saving.is_none());
        let parked_doc = app
            .workspace
            .tabs
            .iter()
            .find_map(|t| match t {
                TabSlot::Parked(d) if d.core.doc_uid == parked_uid => Some(d),
                _ => None,
            })
            .unwrap();
        assert!(parked_doc.core.tasks.saving.is_none());
        drop(win_listener_fg);
        drop(win_listener_pk);
    }

    // Path 4: `HostDemotion::LeaseLost` with live guest (active + parked) inhibits background autosave
    // AND `set_collab_join_denied_notice` records `JoinDenied`.
    {
        let path = env.path("p4_lease.xlsx");
        sheetcore::xlsx::save_atomic(&path, &book_with_num(60.0)).unwrap();
        let mut host = new_app();
        host.app.autosave = true;
        host.wb = sheetcore::xlsx::load(&path).unwrap();
        host.start_host();
        session_lock::flush_io_queue_bounded();
        let info = session_lock::read(&path).unwrap();

        let mut guest = new_app();
        guest.wb = sheetcore::xlsx::load(&path).unwrap();
        guest.join_lock(&info);
        wait_until(8_000, "p4 guest joins", || {
            host.poll_net();
            guest.poll_net();
            guest.doc.collab.joined_doc && host.doc.collab.peers_list.len() >= 2
        });

        edit_cell_commit(&mut host, 0, 0, "601");
        host.demote_lost_lease_host("共享盘中断");
        assert!(host.net.is_none());
        assert_eq!(host.tasks.autosave_after_detach, Some(false));
        host.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
        host.tick_autosave(None);
        assert!(
            host.tasks.saving.is_none(),
            "lease-lost host with guests must not background-autosave original"
        );
        guest.leave_session();

        // JoinDenied recording when offline with a file path
        let denied_path = env.path("p4_denied.xlsx");
        sheetcore::xlsx::save_atomic(&denied_path, &book_with_num(70.0)).unwrap();
        let mut denied = new_app();
        denied.app.autosave = true;
        denied.wb = sheetcore::xlsx::load(&denied_path).unwrap();
        edit_cell_commit(&mut denied, 0, 0, "701");
        denied.dialogs.collab_chart_app.join_addr = "192.168.10.33:7878".into();
        denied.doc.collab.remote_editor = Some("Echo".into());
        denied.set_collab_join_denied_notice("口令不正确");
        let block = denied
            .doc
            .collab
            .foreign_host_for_path(Some(&denied_path))
            .expect("JoinDenied must record foreign_host_block");
        assert_eq!(block.reason, ForeignHostBlockReason::JoinDenied);
        assert_eq!(block.host, "192.168.10.33:7878");
        denied.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
        denied.tick_autosave(None);
        assert!(denied.tasks.saving.is_none());
    }
}

#[test]
fn h4_repeated_notices_avoid_history_and_toast_spam_while_refused_commands_still_toast() {
    let _env = TestEnv::new("h4-notice-toast-dedup");
    let mut h = UiHarness::new();
    let _ = h.run(1.0, vec![]);

    let err_detail =
        "检测到 Echo（127.0.0.1:7878）正在主持此文件的实时协作，已阻止直接覆盖原文件；请先加入会话或使用「另存为」保存副本";
    let make_banner = |uid| NoticeBanner {
        level: NoticeLevel::Error,
        title: "保存失败".into(),
        detail: err_detail.into(),
        actions: vec![
            ("打开协作面板".into(), NoticeAction::ReconnectCollab),
            ("另存为".into(), NoticeAction::SaveAs),
        ],
        tag: Some("save_err"),
        target_doc_uid: Some(uid),
    };

    // 1. Repeated `set_notice_quiet` + `set_notice` + interleaved transient `"正在编辑 "` strings
    //    must NOT spam `status_history` (`消息 24`) and must NOT needlessly reallocate `status`.
    h.app.app.status_history.clear();
    let uid = h.app.doc_uid;
    h.app.set_notice_quiet(make_banner(uid));
    let ptr_after_first = h.app.status.as_ptr();
    assert!(h.app.status.contains("阻止直接覆盖"));
    assert_eq!(h.app.app.status_history.len(), 1);

    for i in 0..20 {
        h.app
            .app
            .record_status_history(crate::app_state::StatusLevel::Info, &format!("正在编辑 A{}", i + 1));
        h.app.set_notice_quiet(make_banner(uid));
        h.app.set_notice(make_banner(uid));
    }
    assert_eq!(
        h.app.status.as_ptr(),
        ptr_after_first,
        "identical set_notice text must not churn self.status allocation"
    );
    assert_eq!(
        h.app.app.status_history.len(),
        1,
        "repeated identical error + transient editing strings must coalesce to 1 history entry, got {:?}",
        h.app.app.status_history
    );

    // 2. While the persistent top `NoticeBanner` already displays this exact error, even with a
    //    user key press, ZERO redundant floating toast over the grid may be spawned!
    let _ = h.run(5.0, key_press_event());
    h.app.set_notice(make_banner(uid));
    let _ = h.run(5.1, vec![]);
    let out = h.run(5.6, vec![]);
    let texts = painted_texts(&out);
    // Count distinct painted occurrences of the error text: must appear ONCE (the persistent top banner),
    // NOT a second time as a floating toast over the grid, and NOT a 3rd time in the bottom status bar!
    let matching_ys: Vec<f32> = texts
        .iter()
        .filter(|(t, _)| t.contains("阻止直接覆盖"))
        .map(|(_, r)| r.top())
        .collect();
    assert_eq!(
        matching_ys.len(),
        1,
        "expected only 1 visible copy (persistent top NoticeBanner) without floating toast or 3rd status-bar copy, got y-positions: {matching_ys:?}"
    );
    assert!(
        matching_ys[0] < 260.0,
        "the sole visible copy should be in the top NoticeBanner area, got y={}",
        matching_ys[0]
    );

    // 3. Genuine user-triggered command refusal (without a matching top NoticeBanner) MUST still pop a floating toast!
    h.app.doc.load.dismiss_notice();
    let _ = h.run(10.0, vec![]);
    let ctx = h.ctx.clone();
    let _ = h.run(15.0, key_press_event());
    h.app.ribbon_action("RefreshPivot", &ctx);
    assert_eq!(h.app.status, "请先选中一个数据透视表");
    let _ = h.run(15.1, vec![]);
    let out_toast = h.run(15.6, vec![]);
    let toast_found = painted_texts(&out_toast)
        .into_iter()
        .any(|(t, r)| t.contains("请先选中一个数据透视表") && r.top() < 725.0);
    assert!(
        toast_found,
        "genuine user-refused command must still pop a floating toast over the grid"
    );
}

#[test]
fn m1_foreign_host_banner_members_recovery_card_and_e2e_rescue_copy_discard_and_clean_join() {
    let env = TestEnv::new("m1-recovery-flows");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
    crate::theme::set_current_theme(crate::theme::AppTheme::Light);

    // Part A: `members_ui` headless verification of Detected Live Host Recovery Card
    //         (clean join, dirty save-copy-and-join, 2-step discard confirmation, firewall host hint).
    {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let run_members = |open: &mut bool,
                           join_addr: &mut String,
                           reason: Option<ForeignHostBlockReason>,
                           dirty: bool,
                           events: Vec<egui::Event>|
         -> (egui::FullOutput, Vec<MembersUiAction>) {
            let mut join_password = String::new();
            let mut room_password = String::new();
            let mut auto_share = true;
            let mut actions = Vec::new();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 820.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    actions = crate::members_ui::show(
                        ctx,
                        &mut MembersWindowCtx {
                            source: crate::members_ui::MemberSource::default(),
                            open,
                            my_name: "Alice".into(),
                            join_addr,
                            join_password: &mut join_password,
                            room_password: &mut room_password,
                            auto_share: &mut auto_share,
                            has_file_path: true,
                            hosting: false,
                            connected: false,
                            show_home_join_card: false,
                            home_joining: false,
                            marked: false,
                            auto_net: false,
                            host_addr: None,
                            share_secret: String::new(),
                            current_doc_name: "预算.xlsx".into(),
                            remote_doc_name: String::new(),
                            join_err: String::new(),
                            protocol_notice: None,
                            peers: Vec::new(),
                            detected_host_addr: Some("10.0.0.8:7878".into()),
                            detected_host_user: Some("Echo".into()),
                            detected_host_reason: reason,
                            has_unsaved_local_edits: dirty,
                        },
                    );
                },
            );
            (out, actions)
        };
        let click_label = |open: &mut bool,
                           join_addr: &mut String,
                           reason: Option<ForeignHostBlockReason>,
                           dirty: bool,
                           label: &str|
         -> (egui::FullOutput, Vec<MembersUiAction>) {
            let mut last = run_members(open, join_addr, reason, dirty, vec![]);
            last = run_members(open, join_addr, reason, dirty, vec![]);
            let pos = painted_texts(&last.0)
                .into_iter()
                .find(|(t, _)| t.trim() == label)
                .map(|(_, r)| r.center())
                .unwrap_or_else(|| {
                    panic!(
                        "button label `{label}` not found in members_ui; texts={:?}",
                        painted_texts(&last.0)
                            .into_iter()
                            .map(|(t, _)| t)
                            .collect::<Vec<_>>()
                    )
                });
            let _ = run_members(open, join_addr, reason, dirty, vec![egui::Event::PointerMoved(pos)]);
            let _ = run_members(
                open,
                join_addr,
                reason,
                dirty,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            run_members(
                open,
                join_addr,
                reason,
                dirty,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            )
        };

        // A1. Clean workbook -> auto-prefills join_addr & clicking `立即加入协作` emits JoinDetectedHostClean
        let mut open = true;
        let mut join_addr = String::new();
        let (_, acts) = click_label(
            &mut open,
            &mut join_addr,
            Some(ForeignHostBlockReason::SaveIntercepted),
            false,
            "立即加入协作",
        );
        assert_eq!(join_addr, "10.0.0.8:7878");
        assert_eq!(
            acts,
            vec![MembersUiAction::JoinDetectedHostClean("10.0.0.8:7878".into())]
        );

        // A2. Firewalled host -> displays firewall port & 「放行防火墙」 hint
        let (out_fw, _) = run_members(
            &mut open,
            &mut join_addr,
            Some(ForeignHostBlockReason::Firewalled),
            false,
            vec![],
        );
        let fw_joined: String = painted_texts(&out_fw)
            .into_iter()
            .map(|(t, _)| t)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            fw_joined.contains("放行防火墙") && fw_joined.contains("7878"),
            "firewalled card must mention 放行防火墙 and port range:\n{fw_joined}"
        );

        // A3. Dirty workbook -> clicking `先另存本地副本并加入` emits SaveCopyAndJoinDetectedHost
        let (_, acts_save_copy) = click_label(
            &mut open,
            &mut join_addr,
            Some(ForeignHostBlockReason::DirtyAutoJoinBlocked),
            true,
            "先另存本地副本并加入",
        );
        assert_eq!(
            acts_save_copy,
            vec![MembersUiAction::SaveCopyAndJoinDetectedHost(
                "10.0.0.8:7878".into()
            )]
        );

        // A4. Dirty workbook -> 2-step discard confirmation: 1st click shows confirm prompt & emits NOTHING;
        //     clicking `取消` hides it; clicking again + `确认放弃并加入` emits DiscardLocalAndJoinDetectedHost!
        let (out_step1, acts_step1) = click_label(
            &mut open,
            &mut join_addr,
            Some(ForeignHostBlockReason::DirtyAutoJoinBlocked),
            true,
            "放弃本地改动并加入",
        );
        assert!(
            acts_step1.is_empty(),
            "first click on discard must NOT immediately discard; got {acts_step1:?}"
        );
        let (out_confirm, _) = run_members(
            &mut open,
            &mut join_addr,
            Some(ForeignHostBlockReason::DirtyAutoJoinBlocked),
            true,
            vec![],
        );
        let confirm_text: String = painted_texts(&out_confirm)
            .into_iter()
            .map(|(t, _)| t)
            .collect::<Vec<_>>()
            .join("\n");
        let _ = out_step1;
        assert!(
            confirm_text.contains("确认放弃本地未保存改动并加入")
                && confirm_text.contains("确认放弃并加入"),
            "inline confirmation prompt must appear:\n{confirm_text}"
        );

        // Cancel hides confirmation without emitting discard
        let (_, acts_cancel) = click_label(
            &mut open,
            &mut join_addr,
            Some(ForeignHostBlockReason::DirtyAutoJoinBlocked),
            true,
            "取消",
        );
        assert!(acts_cancel.is_empty());

        // Trigger again and confirm
        let (_, acts_rearm) = click_label(
            &mut open,
            &mut join_addr,
            Some(ForeignHostBlockReason::DirtyAutoJoinBlocked),
            true,
            "放弃本地改动并加入",
        );
        assert!(acts_rearm.is_empty());
        let (_, acts_confirm) = click_label(
            &mut open,
            &mut join_addr,
            Some(ForeignHostBlockReason::DirtyAutoJoinBlocked),
            true,
            "确认放弃并加入",
        );
        assert_eq!(
            acts_confirm,
            vec![MembersUiAction::DiscardLocalAndJoinDetectedHost(
                "10.0.0.8:7878".into()
            )]
        );
    }

    // Part B: End-to-end real TCP Host + Guest rescue-copy-then-join, discard-and-join, and clean-join!
    let shared_path = env.path("team_budget.xlsx");
    sheetcore::xlsx::save_atomic(&shared_path, &book_with_num(100.0)).unwrap();

    let mut host = new_app();
    host.app.my_name = "Echo".into();
    host.wb = sheetcore::xlsx::load(&shared_path).unwrap();
    host.start_host();
    session_lock::flush_io_queue_bounded();
    let lock = session_lock::read(&shared_path).expect("host lock card must exist");
    let host_addr = lock.host.clone();

    // B1. Rescue-Copy-Then-Join: saves local copy with 999, leaves original 100 intact,
    //     reloads original cleanly, and joins Echo's live session!
    {
        let mut guest = new_app();
        guest.app.my_name = "Bob".into();
        guest.wb = sheetcore::xlsx::load(&shared_path).unwrap();
        edit_cell_commit(&mut guest, 0, 0, "999");
        guest.join_lock(&lock);
        assert!(guest.wb.dirty);

        // Guard: trying to save rescue copy onto the original shared path MUST be rejected!
        let same_err = guest.save_copy_to_path_and_join_host(shared_path.clone(), host_addr.clone());
        assert!(same_err.is_err(), "rescue copy must refuse overwriting original path");

        let copy_path = env.path("team_budget_本地副本.xlsx");
        guest
            .save_copy_to_path_and_join_host(copy_path.clone(), host_addr.clone())
            .expect("rescue copy to distinct path should start");

        wait_until(12_000, "rescue-copy save + reload + live join", || {
            host.poll_net();
            guest.poll_save();
            guest.poll_open();
            guest.poll_net();
            guest.net.is_some() && guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot
        });

        assert_eq!(
            sheetcore::xlsx::load(&copy_path).unwrap().sheet(0).value(0, 0),
            Value::Number(999.0),
            "saved rescue copy must preserve guest's local edits"
        );
        assert_eq!(
            sheetcore::xlsx::load(&shared_path).unwrap().sheet(0).value(0, 0),
            Value::Number(100.0),
            "original shared file on disk must remain untouched"
        );
        assert_eq!(
            guest.wb.path.as_ref(),
            Some(&shared_path),
            "guest tab must have reloaded original path cleanly"
        );
        assert_eq!(
            guest.wb.sheet(0).value(0, 0),
            Value::Number(100.0),
            "joined guest must show host's live value"
        );
        assert!(guest.doc.collab.foreign_host_for_path(guest.wb.path.as_ref()).is_none());
        guest.leave_session();
    }

    // B2. Discard-And-Join: discards dirty 777 without unsaved modal, reloads original cleanly, and joins live host!
    {
        let mut guest = new_app();
        guest.app.my_name = "Carol".into();
        guest.wb = sheetcore::xlsx::load(&shared_path).unwrap();
        edit_cell_commit(&mut guest, 0, 0, "777");
        guest.join_lock(&lock);

        guest.discard_local_edits_and_join_host(host_addr.clone());
        wait_until(12_000, "discard-and-join reload + live join", || {
            host.poll_net();
            guest.poll_open();
            guest.poll_net();
            guest.net.is_some() && guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot
        });

        assert_eq!(guest.wb.path.as_ref(), Some(&shared_path));
        assert!(!guest.wb.dirty);
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
        assert!(guest.doc.collab.foreign_host_for_path(guest.wb.path.as_ref()).is_none());
        guest.leave_session();
    }

    // B3. Clean-Join: `join_detected_host_clean` joins live host directly in place!
    {
        let mut guest = new_app();
        guest.app.my_name = "Dave".into();
        guest.wb = sheetcore::xlsx::load(&shared_path).unwrap();
        guest.join_detected_host_clean(host_addr.clone());
        wait_until(10_000, "clean join_detected_host_clean", || {
            host.poll_net();
            guest.poll_net();
            guest.net.is_some() && guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot
        });
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
        guest.leave_session();
    }

    host.leave_session();
}

#[test]
fn m2_collab_save_status_and_headless_chrome_surface_foreign_host_pause_alert_and_clickable_pill() {
    let env = TestEnv::new("m2-chrome-visibility");
    let path = env.path("report.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book_with_num(55.0)).unwrap();

    let mut h = UiHarness::new();
    h.app.app.autosave = true;
    h.app.doc.collab.auto_share = false;
    h.app.wb = sheetcore::xlsx::load(&path).unwrap();

    // 1. LocalStandalone when clean & no foreign host.
    assert_eq!(
        compute_collab_save_status(
            h.app.doc_uid,
            h.app.doc_gen,
            &h.app.wb,
            h.app.net.as_ref(),
            &h.app.tasks,
            &h.app.doc.collab,
        ),
        CollabSaveStatus::LocalStandalone
    );

    // 2. Discovering state when awaiting_initial_discovery is set.
    h.app.doc.collab.auto_share = true;
    h.app.doc.collab.awaiting_initial_discovery = true;
    assert_eq!(
        compute_collab_save_status(
            h.app.doc_uid,
            h.app.doc_gen,
            &h.app.wb,
            h.app.net.as_ref(),
            &h.app.tasks,
            &h.app.doc.collab,
        ),
        CollabSaveStatus::Discovering
    );
    h.app.doc.collab.awaiting_initial_discovery = false;
    h.app.doc.collab.auto_share = false;

    // 3. BlockedByForeignHost with dirty local edits.
    edit_cell_commit(&mut h.app, 0, 0, "888");
    h.app.doc.collab.set_foreign_host_block(
        path.clone(),
        "10.0.0.42:7878".into(),
        "Echo".into(),
        "sess-m2".into(),
        ForeignHostBlockReason::DirtyAutoJoinBlocked,
    );
    assert_eq!(
        compute_collab_save_status(
            h.app.doc_uid,
            h.app.doc_gen,
            &h.app.wb,
            h.app.net.as_ref(),
            &h.app.tasks,
            &h.app.doc.collab,
        ),
        CollabSaveStatus::BlockedByForeignHost {
            user: "Echo".into(),
            host: "10.0.0.42:7878".into(),
            dirty: true,
            firewalled: false,
        }
    );

    // Render 2 headless frames and inspect all 3 visible chrome surfaces!
    let _ = h.run(1.0, vec![]);
    let out = h.run(1.1, vec![]);
    let texts = painted_texts(&out);
    let all_text: String = texts.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join("\n");

    // Surface 1 (Top-left AutoSave): paused/blocked label, NOT plain `自动保存`!
    assert!(
        texts.iter().any(|(t, r)| t.contains("已暂停（他人主持）") && r.top() < 80.0),
        "top-left AutoSave must show paused foreign-host label:\n{all_text}"
    );
    assert!(
        !texts.iter().any(|(t, r)| t.trim() == "自动保存" && r.top() < 80.0),
        "top-left AutoSave must NOT show plain `自动保存` when blocked by foreign host:\n{all_text}"
    );

    // Surface 2 (Top-right Share pill): ShareAlert showing host name `Echo 主持中`, NOT plain `共享`!
    assert!(
        texts.iter().any(|(t, r)| t.contains("Echo 主持中") && r.top() < 80.0),
        "top-right Share pill must show `Echo 主持中`:\n{all_text}"
    );
    assert!(
        !texts.iter().any(|(t, r)| t.trim() == "共享" && r.top() < 80.0),
        "top-right Share pill must NOT show plain `共享` when foreign host detected:\n{all_text}"
    );

    // Surface 3 (Bottom status bar): clickable offline-blocked pill `仅本地未保存 · Echo主持中`!
    let pill_rect = texts
        .iter()
        .find(|(t, r)| t.contains("仅本地未保存") && t.contains("Echo") && r.top() > 700.0)
        .map(|(_, r)| *r)
        .unwrap_or_else(|| {
            panic!("bottom status bar must render clickable offline-blocked pill:\n{all_text}")
        });

    assert!(!h.app.dialogs.collab_chart_app.members_open);
    let _ = h.click_pos(2.0, pill_rect.center());
    assert!(
        h.app.dialogs.collab_chart_app.members_open,
        "clicking bottom status bar offline-blocked pill must open collaboration panel"
    );

    // Also verify `DetachedSharedSource` status classification.
    h.app.doc.collab.clear_foreign_host_block();
    h.app.tasks.clear_foreign_host_autosave_pause();
    h.app.tasks.autosave_after_detach = Some(false);
    assert_eq!(
        compute_collab_save_status(
            h.app.doc_uid,
            h.app.doc_gen,
            &h.app.wb,
            h.app.net.as_ref(),
            &h.app.tasks,
            &h.app.doc.collab,
        ),
        CollabSaveStatus::DetachedSharedSource { dirty: true }
    );
}

#[test]
fn old_editor_delivery_cannot_release_another_session_or_a_later_save_pause() {
    let env = TestEnv::new("monitor-save-order");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("sample.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book_with_num(55.)).unwrap();
    let mut h = UiHarness::new();
    let app = h.app.as_mut();
    app.doc.collab.auto_share = false;
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    let block = |app: &mut SheetApp, session: &str| {
        app.doc.collab.remote_editor = Some("Echo".into());
        app.doc.collab.set_foreign_host_block(
            path.clone(), "127.0.0.1:7878".into(), "Echo".into(), session.into(),
            ForeignHostBlockReason::DirtyAutoJoinBlocked,
        );
    };
    block(app, "first");
    let (cmd_tx, _cmd_rx) = mpsc::channel();
    let (tx, evt_rx) = mpsc::channel();
    let mut cfg = monitor_cfg(app.doc_uid, &path, false);
    cfg.editor = crate::collab_session::EditorSnapshot::capture(&app.doc.collab, &app.tasks);
    app.app.session_monitor = Some(SessionMonitor {
        cmd_tx, evt_rx, last_cfg: cfg.clone(), last_parked: Vec::new(),
        cycles: std::sync::Arc::new((std::sync::Mutex::new(0), std::sync::Condvar::new())),
        worker: None,
    });

    // Same display name, file and address. Only the session has changed.
    edit_cell_commit(app, 0, 0, "56");
    block(app, "second");
    let first = session_lock::LockInfo {
        legacy_path: false,
        file: "sample.xlsx".into(),
        host: "127.0.0.1:7878".into(),
        hosts: vec![],
        user: "Echo".into(),
        machine: "PC".into(),
        pid: 42,
        beat: session_lock::now_secs(),
        session: "first".into(),
        started_ms: 1,
        secret: String::new(),
        peer_count: Some(1),
        protocol_gen: None,
        min_protocol_gen: None,
    };
    let old = crate::collab_session::ObservedEditor {
        user: "old response".into(), host: "127.0.0.1:7898".into(), session: "first".into(),
    };
    for event in [
        SessionMonitorEvent::RemoteEditor(None),
        SessionMonitorEvent::RemoteEditor(Some(old.clone())),
        SessionMonitorEvent::JoinDiscovered(first),
        SessionMonitorEvent::ProbeFailed(old),
        SessionMonitorEvent::InitialDiscoveryDone,
        SessionMonitorEvent::AutoHost { prev_expired: None },
    ] {
        tx.send((cfg.clone(), event)).unwrap();
    }
    app.tick_session_monitor(&h.ctx);
    assert_eq!(app.doc.collab.remote_editor.as_deref(), Some("Echo"));
    assert_eq!(app.doc.collab.foreign_host_for_path(Some(&path)).unwrap().session, "second");
    assert!(app.net.is_none());
    assert_eq!(
        app.doc.collab.observed_member_room(&path, "127.0.0.1:7878").as_deref(),
        Some("second"),
    );
    assert!(app.dialogs.collab_chart_app.join_addr.trim().is_empty());
    let second = app.app.session_monitor.as_ref().unwrap().last_cfg.clone();
    assert!(second.editor.matches(&app.doc.collab, &app.tasks));

    // The rejected write installed its own pause after this check began.
    app.tasks.autosave_paused_for_foreign_host = Some(Box::new(
        crate::document_tasks::ForeignHostSavePause {
            target: path.clone(), host: "127.0.0.1:7878".into(), user: "Echo".into(),
        }
    ));
    tx.send((second, SessionMonitorEvent::RemoteEditor(None))).unwrap();
    app.tick_session_monitor(&h.ctx);
    assert!(app.tasks.foreign_host_autosave_paused_for(Some(&path)));
    assert_eq!(app.doc.collab.foreign_host_for_path(Some(&path)).unwrap().session, "second");
    assert_eq!(app.doc.collab.remote_editor.as_deref(), Some("Echo"));

    // A real takeover must update title, save status and room together.
    let current = app.app.session_monitor.as_ref().unwrap().last_cfg.clone();
    let bravo = crate::collab_session::ObservedEditor {
        user: "Bravo".into(), host: "127.0.0.1:7899".into(), session: "third".into(),
    };
    tx.send((current.clone(), SessionMonitorEvent::RemoteEditor(Some(bravo)))).unwrap();
    tx.send((current, SessionMonitorEvent::RemoteEditor(None))).unwrap();
    app.tick_session_monitor(&h.ctx);
    app.update_window_title(&h.ctx);
    assert!(app.app.last_title.contains("Bravo"));
    assert!(!app.app.last_title.contains("Echo"));
    assert_eq!(
        compute_collab_save_status(
            app.doc_uid, app.doc_gen, &app.wb, app.net.as_ref(), &app.tasks, &app.doc.collab,
        ),
        CollabSaveStatus::BlockedByForeignHost {
            user: "Bravo".into(), host: "127.0.0.1:7899".into(), dirty: true, firewalled: false,
        }
    );
    assert_eq!(
        app.doc.collab.observed_member_room(&path, "127.0.0.1:7899").as_deref(),
        Some("third"),
    );
    assert!(app.doc.collab.observed_member_room(&path, "127.0.0.1:7878").is_none());
    assert_eq!(app.tasks.autosave_paused_for_foreign_host.as_ref().unwrap().user, "Echo");
    app.tick_session_monitor(&h.ctx);
    let current = app.app.session_monitor.as_ref().unwrap().last_cfg.clone();
    tx.send((current, SessionMonitorEvent::RemoteEditor(None))).unwrap();
    app.tick_session_monitor(&h.ctx);
    assert!(app.doc.collab.remote_editor.is_none());
    assert!(app.doc.collab.foreign_host_for_path(Some(&path)).is_none());
    assert!(!app.tasks.foreign_host_autosave_paused_for(Some(&path)));
    app.app.session_monitor.take().unwrap().stop();
}

#[test]
fn same_address_replacement_announces_once_per_room_and_retires_the_old_advice() {
    let env = TestEnv::new("monitor-notice-owner");
    let path = env.path("room.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book_with_num(61.)).unwrap();
    let mut app = new_app();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.doc.collab.auto_share = true;
    let ctx = egui::Context::default();
    let (cmd_tx, _cmd_rx) = mpsc::channel();
    let (tx, evt_rx) = mpsc::channel();
    let last_cfg = monitor_cfg(app.doc_uid, &path, true);
    app.app.session_monitor = Some(SessionMonitor {
        cmd_tx, evt_rx, last_cfg, last_parked: vec![],
        cycles: std::sync::Arc::new((std::sync::Mutex::new(0), std::sync::Condvar::new())),
        worker: None,
    });
    let observed = |name: &str, room: &str| crate::collab_session::ObservedEditor {
        user: name.into(), host: "127.0.0.1:7878".into(), session: room.into(),
    };
    for (name, room, visible) in [
        ("Echo", "a", true),
        ("Bravo", "b", true),
        ("Bravo", "b", false),
        ("Bravo", "c", true),
    ] {
        app.tick_session_monitor(&ctx);
        let cfg = app.app.session_monitor.as_ref().unwrap().last_cfg.clone();
        let ed = observed(name, room);
        tx.send((cfg.clone(), SessionMonitorEvent::ProbeFailed(ed.clone()))).unwrap();
        tx.send((cfg, SessionMonitorEvent::RemoteEditor(Some(ed)))).unwrap();
        app.tick_session_monitor(&ctx);
        assert_eq!(app.doc.collab.remote_editor.as_deref(), Some(name));
        let block = app.doc.collab.foreign_host_for_path(Some(&path)).unwrap();
        assert_eq!(block.reason, ForeignHostBlockReason::Firewalled);
        assert_eq!(block.session, room);
        assert!(app.doc.load.notice_queue.is_empty());
        if visible {
            let banner = app.doc.load.notice.as_ref().unwrap();
            assert_eq!(banner.tag, Some("collab_fw_blocked"));
            assert!(banner.title.contains(name) && banner.detail.contains(name));
            if room == "b" {
                app.doc.load.dismiss_notice();
            }
        } else {
            assert!(app.doc.load.notice.is_none());
        }
    }

    app.doc.collab.auto_share = false;
    app.tick_session_monitor(&ctx);
    let cfg = app.app.session_monitor.as_ref().unwrap().last_cfg.clone();
    tx.send((cfg, SessionMonitorEvent::RemoteEditor(Some(observed("Chloe", "d"))))).unwrap();
    app.tick_session_monitor(&ctx);
    assert!(app.doc.load.notice.is_none() && app.doc.load.notice_queue.is_empty());
    assert!(doc_foreign_host_blocks_direct_save(
        Some(&path), app.net.as_ref(), &app.tasks, &app.doc.collab,
    ));
    assert_eq!(
        compute_collab_save_status(
            app.doc_uid, app.doc_gen, &app.wb, app.net.as_ref(), &app.tasks, &app.doc.collab,
        ),
        CollabSaveStatus::BlockedByForeignHost {
            user: "Chloe".into(), host: "127.0.0.1:7878".into(), dirty: false, firewalled: false,
        }
    );
    app.tick_session_monitor(&ctx);
    let cfg = app.app.session_monitor.as_ref().unwrap().last_cfg.clone();
    tx.send((cfg, SessionMonitorEvent::RemoteEditor(None))).unwrap();
    app.tick_session_monitor(&ctx);
    assert!(!doc_foreign_host_blocks_direct_save(
        Some(&path), app.net.as_ref(), &app.tasks, &app.doc.collab,
    ));
    app.app.session_monitor.take().unwrap().stop();
}

#[test]
fn monitor_rechecks_local_completion_after_a_new_guard() {
    let env = TestEnv::new("monitor-rearm-idle");
    let path = env.path("local.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book_with_num(51.)).unwrap();
    let mut app = new_app();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.doc.collab.auto_share = true;
    app.doc.collab.awaiting_initial_discovery = true;
    let ctx = egui::Context::default();
    app.tick_session_monitor(&ctx);
    let mon = app.app.session_monitor.as_ref().unwrap();
    let first = mon.evt_rx.recv_timeout(Duration::from_secs(4)).unwrap();
    assert!(matches!(first.1, SessionMonitorEvent::InitialDiscoveryDone));
    assert!(first.0.editor.matches(&app.doc.collab, &app.tasks));
    app.doc.collab.set_foreign_host_block(
        path.clone(), "127.0.0.1:7878".into(), "Echo".into(), "first".into(),
        ForeignHostBlockReason::SaveIntercepted,
    );
    let (tx, rx) = mpsc::channel();
    let real = std::mem::replace(&mut app.app.session_monitor.as_mut().unwrap().evt_rx, rx);
    tx.send(first).unwrap();
    app.tick_session_monitor(&ctx);
    app.app.session_monitor.as_mut().unwrap().evt_rx = real;
    assert!(app.doc.collab.foreign_host_for_path(Some(&path)).is_some());
    assert!(app.doc.collab.awaiting_initial_discovery);
    wait_until(5_000, "new local discovery result", || {
        app.tick_session_monitor(&ctx);
        !app.doc.collab.awaiting_initial_discovery
    });
    assert!(app.doc.collab.foreign_host_for_path(Some(&path)).is_none());
    assert!(app.net.is_none());
    app.app.session_monitor.take().unwrap().stop();
}

#[test]
fn a_new_report_on_the_same_idle_document_is_checked_even_without_a_tab_switch() {
    let env = TestEnv::new("monitor-single-return");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("local.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book_with_num(55.)).unwrap();
    let mut h = UiHarness::new();
    let app = h.app.as_mut();
    app.doc.collab.auto_share = false;
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.tick_session_monitor(&h.ctx);
    assert!(app.app.session_monitor.as_ref().unwrap().last_cfg.editor.name.is_none());
    for user in ["Echo", "Bravo"] {
        app.doc.collab.remote_editor = Some(user.into());
        app.doc.collab.set_foreign_host_block(
            path.clone(), "127.0.0.1:7878".into(), user.into(), String::new(),
            ForeignHostBlockReason::SaveIntercepted,
        );
        let deadline = Instant::now() + Duration::from_secs(4);
        while app.doc.collab.remote_editor.is_some() {
            app.tick_session_monitor(&h.ctx);
            assert!(Instant::now() < deadline, "current idle check did not clear {user}");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.doc.collab.foreign_host_for_path(Some(&path)).is_none());
        assert!(app.net.is_none());
        app.tick_session_monitor(&h.ctx);
    }
    app.app.session_monitor.take().unwrap().stop();
}

#[test]
fn m3_real_tcp_host_autosave_populates_guest_last_host_saved_hhmm_and_transitions_status() {
    let env = TestEnv::new("m3-guest-host-saved-hhmm");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
    crate::theme::set_current_theme(crate::theme::AppTheme::Light);

    let path = env.path("team_m3.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book_with_num(10.0)).unwrap();

    let mut host = new_app();
    host.app.my_name = "HostM3".into();
    host.app.autosave = true;
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.start_host();
    session_lock::flush_io_queue_bounded();
    let lock = session_lock::read(&path).expect("host lock card must exist");

    let mut guest_h = UiHarness::new();
    guest_h.app.app.my_name = "GuestM3".into();
    guest_h.app.app.autosave = true;
    guest_h.app.wb = sheetcore::xlsx::load(&path).unwrap();
    guest_h.app.join_lock(&lock);

    // 0. While initial snapshot handshake is still in flight (`joined_doc == false`), status is `GuestSyncing`.
    assert_eq!(
        compute_collab_save_status(
            guest_h.app.doc_uid,
            guest_h.app.doc_gen,
            &guest_h.app.wb,
            guest_h.app.net.as_ref(),
            &guest_h.app.tasks,
            &guest_h.app.doc.collab,
        ),
        CollabSaveStatus::GuestSyncing,
        "connecting guest before Welcome/snapshot must be GuestSyncing"
    );

    wait_until(8_000, "M3 guest joins host", || {
        host.poll_net();
        guest_h.app.poll_net();
        guest_h.app.doc.collab.joined_doc && !guest_h.app.doc.collab.in_snapshot
    });
    assert!(guest_h.app.is_delegated_collab_client());
    assert!(guest_h.app.doc.collab.last_host_saved_hhmm.is_none());

    // 1. While a guest op is still queued in the outbox (before TCP flush), status is `GuestSyncing`.
    let outbox_sess = guest_h.app.net.as_ref().unwrap().outbox_session_id();
    let sample_op = guest_h
        .app
        .doc
        .collab
        .peer
        .as_mut()
        .unwrap()
        .local_set_shared(
            0,
            1,
            0,
            &Cell {
                value: Value::Number(9.0),
                formula: None,
            },
        );
    guest_h
        .app
        .doc
        .collab
        .outbox
        .enqueue_cells(guest_h.app.doc_uid, &outbox_sess, vec![sample_op]);
    assert_eq!(
        compute_collab_save_status(
            guest_h.app.doc_uid,
            guest_h.app.doc_gen,
            &guest_h.app.wb,
            guest_h.app.net.as_ref(),
            &guest_h.app.tasks,
            &guest_h.app.doc.collab,
        ),
        CollabSaveStatus::GuestSyncing,
        "queued outbox edit waiting to flush to host must be GuestSyncing"
    );
    guest_h.app.doc.collab.outbox.clear();

    // 2. Guest edits A1 = 42 WITHOUT pressing Ctrl+S (`delegated_save_pending` remains None!).
    //    Let TCP sync complete to host (before host autosave runs) -> `GuestSyncedWaitingHostSave`.
    edit_cell_commit(&mut guest_h.app, 0, 0, "42");
    assert!(guest_h.app.doc.collab.delegated_save_pending.is_none());
    wait_until(8_000, "guest edit synced to host", || {
        guest_h.app.drain_collab_outbox_frame();
        host.poll_net();
        guest_h.app.poll_net();
        host.wb.sheet(0).value(0, 0) == Value::Number(42.0)
            && guest_h.app.doc.collab.outbox.is_empty()
            && !guest_h
                .app
                .net
                .as_ref()
                .is_some_and(|n| n.has_unconfirmed_guest_edits())
    });
    assert!(guest_h.app.wb.dirty);
    assert!(guest_h.app.doc.collab.delegated_save_pending.is_none());
    let st_waiting = compute_collab_save_status(
        guest_h.app.doc_uid,
        guest_h.app.doc_gen,
        &guest_h.app.wb,
        guest_h.app.net.as_ref(),
        &guest_h.app.tasks,
        &guest_h.app.doc.collab,
    );
    assert_eq!(
        st_waiting,
        CollabSaveStatus::GuestSyncedWaitingHostSave {
            requesting_save: false,
            last_saved_hhmm: None,
        },
        "after ACK and before host save, status must be GuestSyncedWaitingHostSave"
    );

    // 3. Trigger NORMAL host background autosave (guest NEVER pressed Ctrl+S!).
    host.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
    host.tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(10));
    host.tick_autosave(None);
    assert!(host.has_pending_save(), "host background autosave must dispatch");
    wait_for_saves(&mut host);
    assert_eq!(
        sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
        Value::Number(42.0)
    );

    // Deliver host's `Msg::Saved` broadcast to guest.
    wait_until(8_000, "guest receives host autosave receipt", || {
        host.poll_net();
        guest_h.app.poll_net();
        guest_h.app.doc.collab.last_host_saved_hhmm.is_some() && !guest_h.app.wb.dirty
    });

    let (hh, mm) = guest_h
        .app
        .doc
        .collab
        .last_host_saved_hhmm
        .expect("normal host autosave must stamp guest last_host_saved_hhmm");
    assert!(hh < 24 && mm < 60, "invalid HH:MM ({hh}, {mm})");
    let st_saved = compute_collab_save_status(
        guest_h.app.doc_uid,
        guest_h.app.doc_gen,
        &guest_h.app.wb,
        guest_h.app.net.as_ref(),
        &guest_h.app.tasks,
        &guest_h.app.doc.collab,
    );
    assert_eq!(
        st_saved,
        CollabSaveStatus::GuestSyncedHostSaved {
            last_saved_hhmm: Some((hh, mm)),
        }
    );

    // Verify guest status bar renders the calm positive confirmation with HH:MM!
    let _ = guest_h.run(1.0, vec![]);
    let out = guest_h.run(1.1, vec![]);
    let expected_pill = format!("已同步 · 共享原件已保存 {hh:02}:{mm:02}");
    let all_text: String = painted_texts(&out)
        .into_iter()
        .map(|(t, _)| t)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains(&expected_pill),
        "guest status bar must display `{expected_pill}`; rendered:\n{all_text}"
    );

    // Leaving the room clears `last_host_saved_hhmm`.
    guest_h.app.leave_session();
    assert!(guest_h.app.doc.collab.last_host_saved_hhmm.is_none());
    host.leave_session();
}
