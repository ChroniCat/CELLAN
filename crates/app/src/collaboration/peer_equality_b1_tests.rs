//! Comprehensive multi-peer TCP room tests for Batch 1 of CELLAN Full Peer Equality
//! (Host == Guest) with current, minimum-supported and capability-limited participants.
//! - AI equal access (`set_conditional_format`, `set_validation`, stale host warning removal)
//! - Forecast & Scenario Summary sheet creation via `RoomTxPatch::SheetTab` + structure lock
//! - Freeze Panes, Page Setup, Manual Page Breaks, Outline Grouping & Settings + undo/redo + `.xlsx` roundtrip
//! - Sheet Protection, Protected Ranges (unlock in collab + forged password rejection), Workbook Protection & ClearOpenPassword
//! - Sparklines, TabColor, Scenarios, IgnoredErrors, SheetView (zoom strictly local non-dirty), CalcSettings + delegated save coverage
//! - Guest Edit Audit opt-in / strict tamper upgrade over TCP (`Msg::AuditModeReq` -> `AuditSync` / `AuditModeRejected`)
//! - Invite-code guest remote host save (`Msg::SaveReq` -> `Msg::Saved` / `Msg::SaveRejected`)
//! - Minimum generation with/without RoomTx, plus a retired client.

use std::io::{BufRead, BufReader, Write};
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::json;
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::protection::{ProtectedRange, SheetProtection, WorkbookProtection};
use sheetcore::sync::{CalcSettings, OutlineState, Peer, ScenarioState, SheetMetaKind};

use crate::{SheetApp, ctx_menu_ops, net, small_dialogs, structural_ops};

fn cell_text(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn cell_num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn cell_formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn make_app(wb: Workbook, name: &str) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.my_name = name.into();
    app.wb = wb;
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.recalc_all_and_deps_adaptive();
    app
}

fn poll_until(
    peers: &mut [&mut SheetApp],
    timeout_ms: u64,
    label: &str,
    pred: impl Fn(&[&mut SheetApp]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        for p in peers.iter_mut() {
            p.poll_net();
            p.poll_audit_async();
            crate::doc_io::save::poll_save(*p);
        }
        if pred(peers) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for: {label}; statuses={:?}",
            peers.iter().map(|p| p.status.as_str()).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn make_host(wb: Workbook, host_net: net::Net) -> Box<SheetApp> {
    let mut host = make_app(wb, "Host");
    let mut host_peer = Peer::new(1);
    host_peer.seed_workbook(&host.wb);
    host_net.seed_snapshot(
        &host_peer,
        &host.wb,
        sheetcore::sync::Cursor {
            site: 1,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.net = Some(host_net);
    host.doc.collab.peer = Some(host_peer);
    host.doc.collab.joined_doc = true;
    host.undo.begin_host_history(1);
    host
}

fn connect_room(
    wb: Workbook,
    doc_title: &str,
    guest_shared_path: Option<std::path::PathBuf>,
) -> (Box<SheetApp>, Box<SheetApp>, u16) {
    let (host_net, port) = net::host_for_test(1, "Host", doc_title, "b1pw");
    let mut host = make_host(wb, host_net);

    let guest_wb = if let Some(p) = guest_shared_path.as_ref().filter(|p| p.exists()) {
        sheetcore::xlsx::load(p).unwrap_or_else(|_| Workbook::new_blank())
    } else {
        Workbook::new_blank()
    };
    let mut guest = make_app(guest_wb, "Guest");
    if let Some(p) = guest_shared_path {
        guest.wb.path = Some(p.clone());
        guest.doc.collab.shared_client_source = Some((guest.doc_uid, p));
    }
    guest.net = Some(
        net::join(
            2,
            "Guest".into(),
            doc_title.into(),
            &format!("127.0.0.1:{port}"),
            "b1pw".into(),
        )
        .expect("guest join"),
    );
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.doc.collab.in_snapshot = true;
    guest.undo.set_site(2);

    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest joins room and completes initial snapshot",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    (host, guest, port)
}

#[test]
fn b1_ai_guest_cf_dv_and_host_scope_equal_access() {
    let _env = crate::test_env::TestEnv::new("b1-ai-cf-dv");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, cell_num(10.0));
    wb.sheets[0].set(1, 0, cell_num(200.0));
    wb.dirty = false;
    let (mut host, mut guest, _port) = connect_room(wb, "ai-eq.xlsx", None);

    // 1. Host preview no longer emits stale host-only metadata warning.
    let (preview_label, _) = host
        .stage_ai_workbook_command(&crate::ai_agent::ToolCallSpec {
            name: "set_conditional_format".into(),
            arguments: json!({
                "sheet": "Sheet1",
                "range": "A1:A2",
                "operation": "data_bar"
            }),
        })
        .expect("host stage set_conditional_format");
    assert!(
        !preview_label.contains("保存在主持人文档中"),
        "stale host-only warning should be removed: {preview_label}"
    );

    // 2. Guest can execute AI `set_conditional_format`: queues a receipt-tracked conditional
    //    room transaction (no premature `ok: true`) and converges live on host!
    let (_msg, res_cf) = guest.ai_workbook_command(
        "set_conditional_format",
        &json!({
            "sheet": "Sheet1",
            "range": "A1:A2",
            "operation": "data_bar"
        }),
    );
    assert_eq!(
        res_cf["pending_conditional_paste"], true,
        "guest AI CF should queue receipt-tracked conditional room tx: {res_cf}"
    );
    let cf_tx = res_cf["pending_room_tx"]
        .as_u64()
        .expect("guest AI CF must return pending_room_tx");
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest AI set_conditional_format converges on host",
        |p| {
            !p[0].wb.sheet(0).cf.blocks.is_empty()
                && p[0].wb.sheet(0).cf == p[1].wb.sheet(0).cf
        },
    );
    assert!(
        guest.undo.room_tx_undo_id(cf_tx).is_some(),
        "guest AI CF receipt must bind confirmed undo_id"
    );

    // 3. Guest can execute AI `set_validation`: queues a receipt-tracked conditional
    //    room transaction (no premature `ok: true`) and converges live on host!
    let (_msg, res_dv) = guest.ai_workbook_command(
        "set_validation",
        &json!({
            "sheet": "Sheet1",
            "range": "B1:B3",
            "kind": "list",
            "items": ["高", "中", "低"]
        }),
    );
    assert_eq!(
        res_dv["pending_conditional_paste"], true,
        "guest AI DV should queue receipt-tracked conditional room tx: {res_dv}"
    );
    let dv_tx = res_dv["pending_room_tx"]
        .as_u64()
        .expect("guest AI DV must return pending_room_tx");
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest AI set_validation converges on host",
        |p| {
            p[0].wb.sheet(0).dv.len() == 1
                && p[0].wb.sheet(0).dv == p[1].wb.sheet(0).dv
        },
    );
    assert!(
        guest.undo.room_tx_undo_id(dv_tx).is_some(),
        "guest AI DV receipt must bind confirmed undo_id"
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_forecast_and_scenario_summary_sync_via_sheet_tab_tx_and_respect_structure_lock() {
    let _env = crate::test_env::TestEnv::new("b1-forecast-scen-tab");
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, cell_text("Period"));
        sh.set(0, 1, cell_text("Value"));
        for i in 1..=6u32 {
            sh.set(i, 0, cell_num(i as f64));
            sh.set(i, 1, cell_num((i * 10) as f64));
        }
        sh.set(0, 2, cell_formula("=B2*2"));
    }
    sheetcore::formula::recalc_all(&mut wb);
    wb.dirty = false;
    let (mut host, mut guest, _port) = connect_room(wb, "forecast.xlsx", None);

    // 1. Guest runs Forecast Sheet -> routes via SheetTabIntent::Append, converges on host & guest!
    guest.forecast_run("A1:B7", 3).expect("guest forecast_run");
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest forecast sheet converges on host & guest",
        |p| {
            p[0].wb.sheets.len() == 2
                && p[1].wb.sheets.len() == 2
                && p[0].wb.sheets[1].name == "预测"
                && p[1].wb.sheets[1].name == "预测"
                && p[0].wb.sheets[1].value(1, 1) == Value::Number(10.0)
        },
    );
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest forecast undo removes sheet on both peers",
        |p| p[0].wb.sheets.len() == 1 && p[1].wb.sheets.len() == 1,
    );

    // 2. Guest adds a shared scenario and builds Scenario Summary via SheetTabIntent::Append!
    let sc = sheetcore::scenarios::capture(guest.wb.sheet(0), "乐观", "", (1, 1, 1, 1)).unwrap();
    let before_sc = guest.wb.capture_scenario_state(0).unwrap();
    let after_sc = ScenarioState::from_parts(&[sc], &guest.wb.sheet(0).scenario_settings);
    guest
        .commit_peer_eq_meta(
            0,
            "添加方案",
            SheetMetaKind::Scenarios {
                before: Box::new(before_sc),
                after: Box::new(after_sc),
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "scenario syncs to host before summary",
        |p| p[0].wb.sheet(0).scenarios.len() == 1,
    );
    let summary_name = small_dialogs::what_if_formula::build_scenario_summary(&mut *guest, "C1")
        .expect("guest build_scenario_summary");
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "scenario summary sheet syncs to host & guest",
        |p| {
            p[0].wb.sheets.len() == 2
                && p[1].wb.sheets.len() == 2
                && p[0].wb.sheets[1].name == summary_name
                && p[1].wb.sheets[1].name == summary_name
        },
    );

    // 3. Locking workbook structure blocks both forecast_run and build_scenario_summary cleanly.
    let lock_wb = WorkbookProtection::new_with_password("s", true, false);
    host.commit_peer_eq_meta(
        0,
        "保护工作簿结构",
        SheetMetaKind::WorkbookProtection {
            before: None,
            after: Some(Box::new(lock_wb)),
            password: None,
        },
    )
    .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "wb lock_structure syncs to guest",
        |p| {
            p[1].wb
                .protection
                .as_ref()
                .is_some_and(|wp| wp.lock_structure)
        },
    );
    guest.switch_sheet_view(0);
    assert!(guest.forecast_run("A1:B7", 2).is_err());
    assert!(small_dialogs::what_if_formula::build_scenario_summary(&mut *guest, "C1").is_err());
    assert_eq!(host.wb.sheets.len(), 2);
    assert_eq!(guest.wb.sheets.len(), 2);

    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_split_sheets_sync_as_one_room_transaction_with_inherited_styles() {
    let _env = crate::test_env::TestEnv::new("b1-split-sheets");
    let mut wb = Workbook::new_blank();
    let shade = wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([10, 20, 30]),
        ..Default::default()
    });
    let sh = &mut wb.sheets[0];
    for (r, (dept, n)) in [("部门", 0.0), ("甲", 1.0), ("乙", 2.0), ("甲", 3.0)].iter().enumerate() {
        sh.set(r as u32, 0, cell_text(dept));
        sh.set(r as u32, 1, if r == 0 { cell_text("金额") } else { cell_num(*n) });
    }
    sh.col_styles.set(1, shade);
    wb.dirty = false;
    let (mut host, mut guest, _port) = connect_room(wb, "split.xlsx", None);
    let ctx = egui::Context::default();
    crate::wps_data_tools::split_tests::run_default_split(&mut guest, &ctx).unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "split sheets converge on host & guest",
        |p| p.iter().all(|a| a.wb.sheets.len() == 3),
    );
    for app in [&host, &guest] {
        assert_eq!((app.wb.sheets[1].name.as_str(), app.wb.sheets[2].name.as_str()), ("甲", "乙"));
        assert_eq!(app.wb.sheets[1].value(2, 1), Value::Number(3.0));
        let style = app.wb.styles.get(app.wb.sheets[1].style_of(2, 1));
        assert_eq!(style.fill, Some([10, 20, 30]), "整列底色在协作结果里也要保留");
    }
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "one undo removes every split sheet on both peers",
        |p| p.iter().all(|a| a.wb.sheets.len() == 1),
    );
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_remote_freeze_survives_stale_save_receipt_without_local_writes() {
    let env = crate::test_env::TestEnv::new("remote-freeze-receipt");
    let path = env.path("freeze.xlsx");
    sheetcore::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
    let (mut host, mut guest, _) = connect_room(
        sheetcore::xlsx::load(&path).unwrap(), "freeze.xlsx", Some(path.clone()),
    );
    assert!(guest.is_delegated_collab_client());
    let clock = host.doc.collab.peer.as_ref().unwrap().clock;
    let (old_seq, _) = host.net.as_ref().unwrap().current_watermark_cursor().unwrap();
    host.sel = (2, 1);
    host.sel_end = host.sel;
    host.ribbon_action("FreezePanes", &egui::Context::default());
    poll_until(&mut [&mut host, &mut guest], 8000, "host freeze and watermark", |p| {
        p[1].wb.sheet(0).freeze == Some((2, 1))
            && p[1].net.as_ref().unwrap().received_watermark_for_test() > old_seq
    });
    assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty);
    assert!(guest.host_receipt_covers_workbook());
    assert!(guest.doc.collab.peer.as_ref().unwrap().clock <= clock);
    // Deliver the old receipt deterministically after the actual TCP metadata update.
    guest.receive_host_save_with_watermark(clock, Some(old_seq));
    assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).freeze, None);
    host.save(false);
    poll_until(&mut [&mut host, &mut guest], 10000, "current save acknowledged", |p| {
        !p[0].wb.dirty && p[0].tasks.saving.is_none() && !p[1].wb.dirty
    });
    assert!(!guest.wb.sheet(0).freeze_dirty);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).freeze, Some((2, 1)));
    guest.leave_session();
    host.leave_session();
}

// Drive a real file join, holding back only the final event so the UI sees an
// exact frame boundary, independent of socket speed or worker scheduling.
pub(super) fn split_initial_file_join(path: &std::path::Path) -> (Box<SheetApp>, Box<SheetApp>, net::NetEvent) {
    let mut local = Workbook::new_blank();
    local.sheets[0].set(0, 0, cell_num(17.0));
    local.sheets[0].freeze = Some((1, 0));
    sheetcore::xlsx::save_atomic(path, &local).unwrap();
    let mut remote = sheetcore::xlsx::load(path).unwrap();
    remote.sheets[0].set(0, 0, cell_num(91.0));
    remote.sheets[0].freeze = Some((2, 1));
    remote.dirty = true;
    let (host_net, port) = net::host_for_test(1, "Host", "intro.xlsx", "b1pw");
    let addr = format!("127.0.0.1:{port}");
    crate::session_lock::write_session(
        path, &addr, "Host", &host_net.session_id, crate::session_lock::now_ms(),
    ).unwrap();
    let mut host = make_host(remote, host_net);
    let mut guest = make_app(sheetcore::xlsx::load(path).unwrap(), "Guest");
    assert!(!guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).freeze, Some((1, 0)));
    guest.doc.collab.room_password = "b1pw".into();
    guest.dialogs.collab_chart_app.join_addr = addr;
    guest.join_shared();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        host.poll_net();
        let Some(ev) = guest.net.as_ref().unwrap().events.try_recv().ok() else {
            assert!(Instant::now() < deadline, "waiting for initial snapshot");
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        if matches!(ev, net::NetEvent::SnapshotDone | net::NetEvent::PreparedSnapshotDone(_)) {
            assert!(guest.doc.collab.pending_bg_net_events.iter().any(|e|
                matches!(e, net::NetEvent::Welcome { delta_sync: false, .. })));
            return (host, guest, ev);
        }
        guest.doc.collab.pending_bg_net_events.push(ev);
    }
}

#[test]
fn b1_initial_join_interrupted_before_snapshot_preserves_clean_file() {
    let env = crate::test_env::TestEnv::new("initial-join-interrupted");
    let path = env.path("intro.xlsx");
    for failure in [
        net::NetEvent::Disconnected("10061 连接中断".into()),
        net::NetEvent::Denied("快照读取失败".into()),
    ] {
        let (mut host, mut guest, _done) = split_initial_file_join(&path);
        let denied = matches!(failure, net::NetEvent::Denied(_));
        guest.poll_net();
        assert!(!guest.doc.collab.joined_doc);
        guest.doc.collab.pending_bg_net_events.push(failure);
        guest.poll_net();
        assert!(guest.net.is_none());
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(17.0));
        assert_eq!(guest.wb.sheet(0).freeze, Some((1, 0)));
        assert_eq!(guest.wb.path.as_deref(), Some(path.as_path()));
        assert!(!guest.wb.dirty);
        assert!(guest.status.contains(if denied { "快照读取失败" } else { "10061" }));
        host.leave_session();
    }
}

#[test]
fn b1_initial_join_parked_tab_applies_only_complete_snapshot() {
    let env = crate::test_env::TestEnv::new("initial-join-parked");
    let (mut host, mut guest, done) = split_initial_file_join(&env.path("intro.xlsx"));
    guest.poll_net();
    guest.new_document();
    let active_uid = guest.doc_uid;
    let crate::TabSlot::Parked(doc) = &mut guest.workspace.tabs[0] else { panic!("file not parked") };
    assert_eq!(doc.core.wb.sheet(0).value(0, 0), Value::Number(17.0));
    assert_eq!(doc.core.wb.sheet(0).freeze, Some((1, 0)));
    assert!(!doc.state.collab.joined_doc);
    doc.state.collab.pending_bg_net_events.push(done);
    guest.poll_net();
    assert_eq!(guest.doc_uid, active_uid);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Empty);
    guest.switch_tab(0);
    assert!(guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(91.0));
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
    guest.leave_session();
    host.leave_session();
}

fn reconnect_to_successor(
    path: &std::path::Path,
    edit: impl FnOnce(&mut SheetApp, &mut SheetApp),
) -> (Box<SheetApp>, Box<SheetApp>) {
    sheetcore::xlsx::save_atomic(path, &Workbook::new_blank()).unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let start_host = |wb: Workbook, listener, room: &str| {
        let now = crate::session_lock::now_ms();
        crate::session_lock::write_session(path, &addr.to_string(), "Host", room, now).unwrap();
        let n = net::host_on_with_session(
            listener, 1, "Host".into(), "takeover.xlsx".into(), "b1pw".into(), room.into(), now,
        ).unwrap();
        make_host(wb, n)
    };
    let mut old = start_host(sheetcore::xlsx::load(path).unwrap(), listener, "room-a");
    let mut guest = make_app(sheetcore::xlsx::load(path).unwrap(), "Guest");
    guest.doc.collab.room_password = "b1pw".into();
    guest.dialogs.collab_chart_app.join_addr = addr.to_string();
    guest.join_shared();
    poll_until(&mut [&mut old, &mut guest], 8000, "guest joins old room", |p| {
        p[1].is_delegated_collab_client()
    });
    edit(&mut old, &mut guest);
    // The successor inherits the synchronized in-memory workbook, not a saved file.
    old.net.take().unwrap().shutdown();
    let host = start_host(old.wb.clone(), std::net::TcpListener::bind(addr).unwrap(), "room-b");
    (host, guest)
}

fn finish_takeover(host: &mut SheetApp, guest: &mut SheetApp) {
    poll_until(&mut [host, guest], 8000, "new room snapshot", |p| {
        p[1].doc.collab.shift_intro.room_id == "room-b" && p[1].is_delegated_collab_client()
    });
}

fn save_on_successor(host: &mut SheetApp, guest: &mut SheetApp) {
    host.save(false);
    poll_until(&mut [host, guest], 10000, "successor save received", |p| {
        !p[0].wb.dirty && p[0].tasks.saving.is_none() && !p[1].wb.dirty
    });
}

#[test]
fn b1_takeover_lower_watermark_confirms_synced_guest_freeze_only_after_save() {
    let env = crate::test_env::TestEnv::new("takeover-freeze-receipt");
    let path = env.path("takeover.xlsx");
    let mut old_seq = 0;
    let (mut host, mut guest) = reconnect_to_successor(&path, |old, guest| {
        let old_start = old.net.as_ref().unwrap().current_watermark_cursor().unwrap().0;
        guest.sel = (2, 1);
        guest.sel_end = guest.sel;
        guest.ribbon_action("FreezePanes", &egui::Context::default());
        poll_until(&mut [&mut *old, &mut *guest], 8000, "old host confirms guest freeze", |p| {
            p[0].wb.sheet(0).freeze == Some((2, 1))
                && p[1].net.as_ref().unwrap().received_watermark_for_test() > old_start
        });
        old_seq = old.net.as_ref().unwrap().current_watermark_cursor().unwrap().0;
        assert!(guest.net.as_ref().unwrap().save_watermark_satisfied(Some(old_seq)));
        assert!(guest.wb.dirty && old.wb.dirty);
    });
    finish_takeover(&mut host, &mut guest);
    let seq = host.net.as_ref().unwrap().current_watermark_cursor().unwrap().0;
    assert!(seq < old_seq);
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
    assert!(guest.wb.dirty && guest.host_receipt_covers_workbook());
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).freeze, None);
    assert!(guest.net.as_ref().unwrap().save_watermark_satisfied(Some(seq)),
        "the old room's acknowledged watermark must not block a new room save");
    save_on_successor(&mut host, &mut guest);
    assert!(!guest.wb.sheet(0).freeze_dirty);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).freeze, Some((2, 1)));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_queued_old_receipt_cannot_use_successor_watermark() {
    let env = crate::test_env::TestEnv::new("takeover-queued-receipt");
    let path = env.path("takeover.xlsx");
    let (mut host, mut guest) = reconnect_to_successor(&path, |old, guest| {
        let clock = old.doc.collab.peer.as_ref().unwrap().clock;
        let cursor = old.net.as_ref().unwrap().note_save_snapshot(clock).unwrap();
        old.sel = (2, 1);
        old.sel_end = old.sel;
        old.ribbon_action("FreezePanes", &egui::Context::default());
        poll_until(&mut [&mut *old, &mut *guest], 8000, "remote freeze before stale receipt", |p| {
            p[1].wb.sheet(0).freeze == Some((2, 1))
                && p[1].net.as_ref().unwrap().received_watermark_for_test() > cursor.0
        });
        assert!(!guest.net.as_ref().unwrap().save_watermark_satisfied(Some(cursor.0)));
        old.net.as_ref().unwrap().notify_saved_receipt(clock, Some(cursor));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let wait = deadline.saturating_duration_since(Instant::now());
            let ev = guest.net.as_ref().unwrap().events.recv_timeout(wait).unwrap();
            let saved = matches!(ev, net::NetEvent::Saved { .. });
            guest.doc.collab.pending_bg_net_events.push(ev);
            if saved { break; }
        }
    });
    // A parked tab may still have a prefetched batch while its reader reconnects.
    poll_until(&mut [&mut host], 10000, "reader accepts successor", |_| {
        let reader = guest.net.as_ref().unwrap();
        reader.connected_room_id() == "room-b" && reader.received_watermark_for_test() == 1
    });
    assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty);
    guest.poll_net();
    assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty,
        "an old receipt processed after the reader reconnects must not clear an unsaved freeze");
    finish_takeover(&mut host, &mut guest);
    save_on_successor(&mut host, &mut guest);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).freeze, Some((2, 1)));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_preserves_unconfirmed_guest_freeze_missing_from_successor() {
    let env = crate::test_env::TestEnv::new("takeover-pending-freeze");
    let path = env.path("takeover.xlsx");
    let (mut host, mut guest) = reconnect_to_successor(&path, |old, guest| {
        // Stop the host before its UI can accept the guest's optimistic change.
        let seq = old.net.as_ref().unwrap().current_watermark_cursor().unwrap().0;
        guest.sel = (2, 1);
        guest.sel_end = guest.sel;
        guest.ribbon_action("FreezePanes", &egui::Context::default());
        assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty);
        assert!(!guest.net.as_ref().unwrap().save_watermark_satisfied(Some(seq)));
        assert_eq!(old.wb.sheet(0).freeze, None);
    });
    poll_until(&mut [&mut host, &mut guest], 10000, "takeover decision", |p| {
        p[1].net.is_none()
            || (p[1].doc.collab.shift_intro.room_id == "room-b" && p[1].is_delegated_collab_client())
    });
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)),
        "a replacement snapshot must not overwrite an unconfirmed local change");
    assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty);
    assert_eq!(host.wb.sheet(0).freeze, None);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).freeze, None);
    let copy = env.path("recovered.xlsx");
    sheetcore::xlsx::save_atomic(&copy, &guest.wb).unwrap();
    assert_eq!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).freeze, Some((2, 1)));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_acknowledged_freeze_missing_from_successor_keeps_original() {
    let env = crate::test_env::TestEnv::new("takeover-missing-freeze");
    let path = env.path("takeover.xlsx");
    let (mut host, mut guest) = reconnect_to_successor(&path, |old, guest| {
        let before = old.net.as_ref().unwrap().current_watermark_cursor().unwrap().0;
        guest.sel = (2, 1);
        guest.sel_end = guest.sel;
        guest.ribbon_action("FreezePanes", &egui::Context::default());
        // The host's reader can ACK the change before the host's UI has consumed it.
        poll_until(&mut [&mut *guest], 8000, "old network acknowledgment", |p| {
            p[0].net.as_ref().unwrap().received_watermark_for_test() > before
        });
        let seq = guest.net.as_ref().unwrap().received_watermark_for_test();
        assert!(old.net.as_ref().unwrap().current_watermark_cursor().is_none());
        assert!(guest.net.as_ref().unwrap().save_watermark_satisfied(Some(seq)));
        assert_eq!(old.wb.sheet(0).freeze, None);
    });
    poll_until(&mut [&mut host, &mut guest], 10000, "successor layout checked", |p| {
        p[1].net.is_none()
            || (p[1].doc.collab.shift_intro.room_id == "room-b" && p[1].is_delegated_collab_client())
    });
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
    assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty);
    assert_eq!(host.wb.sheet(0).freeze, None);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).freeze, None);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_other_peers_cannot_confirm_a_pending_freeze() {
    let env = crate::test_env::TestEnv::new("takeover-unrelated-style");
    let path = env.path("takeover.xlsx");
    let (mut host, mut guest) = reconnect_to_successor(&path, |old, guest| {
        let n = old.net.as_ref().unwrap();
        let seq = n.current_watermark_cursor().unwrap().0;
        // A guest view request must wait for the host UI. Queue the freeze behind it so
        // neither can be acknowledged by the host reader before the independent changes.
        assert!(guest.commit_peer_eq_meta(0, "隐藏网格线", SheetMetaKind::SheetView {
            show_gridlines: false, show_headings: true,
        }).unwrap());
        guest.sel = (2, 1);
        guest.sel_end = guest.sel;
        guest.ribbon_action("FreezePanes", &egui::Context::default());
        // The old host's UI has yet to arbitrate the request while unrelated traffic continues.
        n.broadcast_style(0, vec![(9, 3, sheetcore::style::CellStyle { bold: true, ..Default::default() })]);
        n.broadcast_merge(0, (11, 0, 11, 1), true);
        let after = seq + 2;
        poll_until(&mut [&mut *guest], 8000, "independent room changes", |p| {
            p[0].net.as_ref().unwrap().received_watermark_for_test() >= after
        });
        assert_eq!(old.wb.sheet(0).freeze, None);
        assert!(!guest.net.as_ref().unwrap().save_watermark_satisfied(Some(after)),
            "an unrelated style and merge must not acknowledge the pending local freeze");
    });
    poll_until(&mut [&mut host, &mut guest], 10000, "protect unsynced draft", |p| {
        p[1].net.is_none()
            || (p[1].doc.collab.shift_intro.room_id == "room-b" && p[1].is_delegated_collab_client())
    });
    assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty);
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
    guest.leave_session();
    host.leave_session();
}

fn sync_cell_and_guest_freeze(old: &mut SheetApp, guest: &mut SheetApp) {
    old.begin_edit(Some("17".into()));
    assert!(old.commit_edit(None));
    poll_until(&mut [&mut *old, &mut *guest], 8000, "old room input", |p| {
        p[1].wb.sheet(0).value(0, 0) == Value::Number(17.0)
    });
    guest.sel = (2, 1);
    guest.sel_end = guest.sel;
    guest.ribbon_action("FreezePanes", &egui::Context::default());
    poll_until(&mut [old, guest], 8000, "guest freeze acknowledged", |p| {
        p[0].wb.sheet(0).freeze == Some((2, 1))
            && p[0].net.as_ref().unwrap().current_watermark_cursor().is_some_and(|(seq, _)|
                p[1].net.as_ref().unwrap().received_watermark_for_test() == seq)
    });
}

#[test]
fn b1_takeover_interrupted_snapshot_keeps_local_cells_and_layout() {
    let env = crate::test_env::TestEnv::new("takeover-interrupted");
    let path = env.path("takeover.xlsx");
    let (mut host, mut guest) = reconnect_to_successor(&path, sync_cell_and_guest_freeze);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        host.poll_net();
        let Some(ev) = guest.net.as_ref().unwrap().events.try_recv().ok() else {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let welcome = matches!(&ev, net::NetEvent::Welcome { room_id, .. } if room_id == "room-b");
        guest.doc.collab.pending_bg_net_events.push(ev);
        if welcome { break; }
    }
    // Stop the introduction exactly after the verified Welcome, before any snapshot.
    guest.doc.collab.pending_bg_net_events.push(net::NetEvent::Disconnected("连接中断".into()));
    guest.poll_net();
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(17.0));
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
    assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty);
    assert!(guest.net.is_none());
    guest.leave_session();
    host.leave_session();
}

/// 旧占用卡指向的端口已被别人占用时，访客的首次接管会以哪种方式失败。
#[derive(Clone, Copy, Debug, PartialEq)]
enum StaleAddress {
    Rejects,
    Drops,
    RejectsLiveConnection,
}

/// 访客持有已同步但未保存的修改，且第一次接管失败。返回原宿主的最终内容。
fn guest_after_failed_takeover(
    path: &std::path::Path,
    mode: StaleAddress,
    edit: impl FnOnce(&mut SheetApp, &mut SheetApp),
) -> (Workbook, Box<SheetApp>) {
    let mut base = Workbook::new_blank();
    base.sheets[0].set(0, 1, cell_num(3.0));
    sheetcore::xlsx::save_atomic(path, &base).unwrap();
    let (mut old, mut guest, _) =
        connect_room(sheetcore::xlsx::load(path).unwrap(), "takeover.xlsx", Some(path.to_owned()));
    guest.doc.collab.room_password = "b1pw".into();
    edit(&mut old, &mut guest);
    guest.drain_collab_outbox_all();
    poll_until(&mut [&mut old, &mut guest], 8000, "old room acknowledged", |p| {
        p[0].net.as_ref().unwrap().current_watermark_cursor().is_some_and(|(seq, _)|
            p[1].net.as_ref().unwrap().received_watermark_for_test() == seq
                && p[1].net.as_ref().unwrap().save_watermark_satisfied(Some(seq)))
    });
    assert!(guest.wb.dirty);
    old.net.take().unwrap().shutdown();
    poll_until(&mut [&mut guest], 8000, "guest loses old room", |p| p[0].doc.collab.room_lost);
    if mode == StaleAddress::RejectsLiveConnection {
        guest.doc.collab.pending_bg_net_events.push(net::NetEvent::Denied("共享地址已变更".into()));
        guest.poll_net();
    } else {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        crate::session_lock::write_session(
            path, &addr.to_string(), "Stale", "stale-room", crate::session_lock::now_ms(),
        ).unwrap();
        let stranger = if mode == StaleAddress::Rejects {
            Some(net::host_on_with_session(
                listener, 9, "Stranger".into(), "other.xlsx".into(), "other-password".into(),
                "stranger".into(), crate::session_lock::now_ms(),
            ).unwrap())
        } else {
            std::thread::spawn(move || listener.accept().is_ok());
            None
        };
        let card = crate::session_lock::read(path).unwrap();
        guest.join_lock(&card);
        assert!(guest.net.is_some(), "首次接管应当真正发起连接");
        poll_until(&mut [&mut guest], 8000, "first takeover fails", |p| p[0].net.is_none());
        guest.join_lock(&card);
        assert!(guest.net.is_none(), "刚失败的同一地址要先退避，不能连续重试");
        if let Some(stranger) = stranger { stranger.shutdown(); }
    }
    assert!(guest.net.is_none() && guest.wb.dirty);
    (old.wb.clone(), guest)
}

fn successor(path: &std::path::Path, wb: Workbook, room: &str) -> Box<SheetApp> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let now = crate::session_lock::now_ms();
    crate::session_lock::write_session(
        path, &listener.local_addr().unwrap().to_string(), "Host", room, now,
    ).unwrap();
    let n = net::host_on_with_session(
        listener, 1, "Host".into(), "takeover.xlsx".into(), "b1pw".into(), room.into(), now,
    ).unwrap();
    make_host(wb, n)
}

fn retry_joins_successor(mode: StaleAddress) {
    let env = crate::test_env::TestEnv::new("takeover-retry");
    let path = env.path("takeover.xlsx");
    let (wb, mut guest) = guest_after_failed_takeover(&path, mode, sync_cell_and_guest_freeze);
    let mut host = successor(&path, wb, "room-b");
    guest.join_lock(&crate::session_lock::read(&path).unwrap());
    finish_takeover(&mut host, &mut guest);
    assert!(guest.wb.dirty, "接管成功不等于已经保存");
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(17.0));
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
    assert!(guest.doc.collab.guest_rejoin.is_none(), "接管完成后不得留下旧基线");
    save_on_successor(&mut host, &mut guest);
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(0).value(0, 0), Value::Number(17.0));
    assert_eq!(saved.sheet(0).freeze, Some((2, 1)));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_retries_after_stale_address_rejects_guest() {
    retry_joins_successor(StaleAddress::Rejects);
}

#[test]
fn b1_takeover_retries_after_stale_address_drops_connection() {
    retry_joins_successor(StaleAddress::Drops);
}

#[test]
fn b1_takeover_retries_after_established_connection_is_denied() {
    retry_joins_successor(StaleAddress::RejectsLiveConnection);
}

#[test]
fn b1_takeover_retry_never_overwrites_edits_made_while_disconnected() {
    let env = crate::test_env::TestEnv::new("takeover-retry-offline-edit");
    let path = env.path("takeover.xlsx");
    let (wb, mut guest) = guest_after_failed_takeover(&path, StaleAddress::Rejects, |old, guest| {
        old.sel = (0, 1);
        old.sel_end = old.sel;
        old.begin_edit(Some("9".into()));
        assert!(old.commit_edit(None));
        poll_until(&mut [old, guest], 8000, "room edit", |p| {
            p[1].wb.sheet(0).value(0, 1) == Value::Number(9.0)
        });
    });
    // 断开后改回磁盘上的旧值。只与已保存的文件比较会误以为没有本地修改。
    guest.sel = (0, 1);
    guest.sel_end = guest.sel;
    guest.begin_edit(Some("3".into()));
    assert!(guest.commit_edit(None));
    let mut host = successor(&path, wb, "room-b");
    let card = crate::session_lock::read(&path).unwrap();
    guest.join_lock(&card);
    assert!(guest.net.is_some());
    poll_until(&mut [&mut host, &mut guest], 8000, "unsynced edit is protected", |p| p[1].net.is_none());
    assert_eq!(guest.wb.sheet(0).value(0, 1), Value::Number(3.0));
    assert!(guest.wb.dirty);
    assert_eq!(guest.status, format!("加入失败：{}", net::UNCONFIRMED_TAKEOVER));
    guest.join_lock(&card);
    assert!(guest.net.is_none(), "核对不通过后不得反复自动加入");
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_failed_first_join_keeps_independent_edits_offline() {
    let env = crate::test_env::TestEnv::new("takeover-first-join-failed");
    let path = env.path("takeover.xlsx");
    sheetcore::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    crate::session_lock::write_session(
        &path, &listener.local_addr().unwrap().to_string(), "Stale", "stale-room",
        crate::session_lock::now_ms(),
    ).unwrap();
    std::thread::spawn(move || listener.accept().is_ok());
    let mut guest = make_app(sheetcore::xlsx::load(&path).unwrap(), "Guest");
    guest.doc.collab.room_password = "b1pw".into();
    guest.join_lock(&crate::session_lock::read(&path).unwrap());
    assert!(guest.net.is_some());
    poll_until(&mut [&mut guest], 8000, "first join fails", |p| p[0].net.is_none());
    guest.begin_edit(Some("independent".into()));
    assert!(guest.commit_edit(None));
    let mut host = successor(&path, Workbook::new_blank(), "room-b");
    guest.join_lock(&crate::session_lock::read(&path).unwrap());
    assert!(guest.net.is_none(), "从未入房的独立修改不得被自动加入替换");
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Text("independent".into()));
    host.leave_session();
}

#[test]
fn b1_takeover_retry_reaches_successor_from_a_background_tab() {
    let env = crate::test_env::TestEnv::new("takeover-retry-parked");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("takeover.xlsx");
    let (wb, mut guest) =
        guest_after_failed_takeover(&path, StaleAddress::Rejects, sync_cell_and_guest_freeze);
    guest.doc.collab.auto_share = true;
    let uid = guest.doc_uid;
    guest.open_in_new_tab(std::path::PathBuf::new());
    assert_ne!(guest.doc_uid, uid);
    let mut host = successor(&path, wb, "room-b");
    let ctx = egui::Context::default();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        host.poll_net();
        guest.tick_session_monitor(&ctx);
        guest.poll_net();
        let joined = guest.workspace.tabs.iter().any(|t| matches!(t, crate::TabSlot::Parked(d)
            if d.core.doc_uid == uid && d.state.collab.joined_doc && !d.state.collab.in_snapshot
                && d.state.collab.shift_intro.room_id == "room-b"
                && d.core.wb.sheet(0).value(0, 0) == Value::Number(17.0)
                && d.core.wb.sheet(0).freeze == Some((2, 1))));
        if joined { break; }
        assert!(Instant::now() < deadline, "后台标签没有自动连回接任的主持人");
        std::thread::sleep(Duration::from_millis(10));
    }
    host.leave_session();
}

#[test]
fn b1_takeover_new_address_preserves_pending_guest_freeze() {
    let env = crate::test_env::TestEnv::new("takeover-new-address");
    let path = env.path("takeover.xlsx");
    sheetcore::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
    let (mut old, mut guest, _) = connect_room(
        sheetcore::xlsx::load(&path).unwrap(), "takeover.xlsx", Some(path.clone()),
    );
    let old_room = guest.net.as_ref().unwrap().connected_room_id();
    // Keep the freeze queued behind an operation that requires the old host UI.
    // A freeze by itself can be acknowledged by the socket reader before shutdown.
    assert!(guest.commit_peer_eq_meta(0, "隐藏网格线", SheetMetaKind::SheetView {
        show_gridlines: false, show_headings: true,
    }).unwrap());
    guest.sel = (2, 1);
    guest.sel_end = guest.sel;
    guest.ribbon_action("FreezePanes", &egui::Context::default());
    let (host_net, port) = net::host_for_test(1, "Host", "takeover.xlsx", "b1pw");
    let mut host = make_host(sheetcore::xlsx::load(&path).unwrap(), host_net);
    let addr = format!("127.0.0.1:{port}");
    let room = host.net.as_ref().unwrap().session_id.clone();
    crate::session_lock::write_session(&path, &addr, "Host", &room, crate::session_lock::now_ms()).unwrap();
    old.net.take().unwrap().shutdown();
    poll_until(&mut [&mut guest], 8000, "old room disconnected", |p| p[0].doc.collab.room_lost);
    let previous = guest.net.as_ref().unwrap();
    assert!(!previous.save_watermark_satisfied(Some(previous.received_watermark_for_test())));
    guest.doc.collab.room_password = "b1pw".into();
    guest.join_lock(&crate::session_lock::read(&path).unwrap());
    assert_eq!(guest.net.as_ref().unwrap().connected_room_id(), old_room,
        "auto-discovery must not replace a session with unconfirmed changes");
    assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty);
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
    guest.leave_session();
    host.leave_session();
}

fn takeover_at_new_address(
    path: &std::path::Path,
    prepare: impl FnOnce(&mut Workbook),
    edit: impl FnOnce(&mut SheetApp, &mut SheetApp),
    change_successor: impl FnOnce(&mut Workbook),
) -> (Box<SheetApp>, Box<SheetApp>) {
    takeover_with_session(path, false, prepare, edit, change_successor)
}

fn takeover_with_session(
    path: &std::path::Path,
    reuse_room: bool,
    prepare: impl FnOnce(&mut Workbook),
    edit: impl FnOnce(&mut SheetApp, &mut SheetApp),
    change_successor: impl FnOnce(&mut Workbook),
) -> (Box<SheetApp>, Box<SheetApp>) {
    let mut base = Workbook::new_blank();
    base.sheets[0].set(0, 1, cell_num(3.0));
    sheetcore::xlsx::save_atomic(path, &base).unwrap();
    let mut prior = sheetcore::xlsx::load(path).unwrap();
    prepare(&mut prior);
    let (mut old, mut guest, old_port) = connect_room(prior, "takeover.xlsx", Some(path.to_owned()));
    edit(&mut old, &mut guest);
    guest.drain_collab_outbox_all();
    poll_until(&mut [&mut old, &mut guest], 8000, "old room acknowledged", |p| {
        p[0].net.as_ref().unwrap().current_watermark_cursor().is_some_and(|(seq, _)|
            p[1].net.as_ref().unwrap().received_watermark_for_test() == seq
                && p[1].net.as_ref().unwrap().save_watermark_satisfied(Some(seq)))
    });
    assert!(guest.wb.dirty);
    let host_net = if reuse_room {
        net::host_on_with_session(
            std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap(),
            1, "Host".into(), "takeover.xlsx".into(), "b1pw".into(),
            old.net.as_ref().unwrap().session_id.clone(), crate::session_lock::now_ms(),
        ).unwrap()
    } else {
        net::host_for_test(1, "Host", "takeover.xlsx", "b1pw").0
    };
    let port = host_net.port;
    assert_ne!(port, old_port);
    let room = host_net.session_id.clone();
    let mut snapshot = old.wb.clone();
    change_successor(&mut snapshot);
    let mut host = make_host(snapshot, host_net);
    crate::session_lock::write_session(
        path, &format!("127.0.0.1:{port}"), "Host", &room, crate::session_lock::now_ms(),
    ).unwrap();
    old.net.take().unwrap().shutdown();
    poll_until(&mut [&mut guest], 8000, "disconnected guest", |p| p[0].doc.collab.room_lost);
    guest.doc.collab.room_password = "b1pw".into();
    guest.join_lock(&crate::session_lock::read(path).unwrap());
    poll_until(&mut [&mut host, &mut guest], 8000, "replacement snapshot checked", |p| {
        p[1].net.is_none()
            || (p[1].doc.collab.shift_intro.room_id == room && p[1].is_delegated_collab_client())
    });
    (host, guest)
}

#[test]
fn b1_takeover_new_address_same_session_does_not_restore_deleted_input() {
    let env = crate::test_env::TestEnv::new("takeover-same-room-deletion");
    let (mut host, mut guest) = takeover_with_session(
        &env.path("takeover.xlsx"), true, |_| {}, |old, guest| {
            assert_eq!(guest.wb.sheet(0).value(0, 1), Value::Number(3.0));
            old.sel = (0, 1);
            old.sel_end = old.sel;
            crate::cell_edit_ops::CellStyleHost::clear_selection_contents(old);
            poll_until(&mut [old, guest], 8000, "room deletion", |p| {
                p[1].wb.sheet(0).value(0, 1) == Value::Empty
            });
        }, |wb| wb.sheets[0].set(0, 1, cell_num(3.0)),
    );
    assert!(guest.net.is_none() && guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).value(0, 1), Value::Empty);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_new_address_accepts_synced_inputs_and_layout_then_saves() {
    let env = crate::test_env::TestEnv::new("takeover-new-synced");
    let path = env.path("takeover.xlsx");
    let (mut host, mut guest) = takeover_at_new_address(
        &path, |_| {}, sync_cell_and_guest_freeze,
        |wb| {
            wb.sheets[0].set(0, 1, cell_num(9.0));
            wb.sheets[0].set_with_dynamic_declaration(0, 3, cell_formula("=7"), true);
        },
    );
    assert!(guest.is_delegated_collab_client() && guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(17.0));
    assert_eq!(guest.wb.sheet(0).value(0, 1), Value::Number(9.0));
    assert!(guest.wb.sheet(0).is_declared_dynamic_formula(0, 3));
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
    save_on_successor(&mut host, &mut guest);
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(0).value(0, 0), Value::Number(17.0));
    assert_eq!(saved.sheet(0).value(0, 1), Value::Number(9.0));
    assert!(saved.sheet(0).is_declared_dynamic_formula(0, 3));
    assert_eq!(saved.sheet(0).freeze, Some((2, 1)));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_new_address_rejects_missing_acknowledged_freeze() {
    let env = crate::test_env::TestEnv::new("takeover-new-stale-layout");
    let (mut host, mut guest) = takeover_at_new_address(
        &env.path("takeover.xlsx"), |_| {}, sync_cell_and_guest_freeze,
        |wb| wb.sheets[0].freeze = None,
    );
    assert!(guest.net.is_none() && guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_new_address_rejects_formula_replaced_by_its_value() {
    let env = crate::test_env::TestEnv::new("takeover-stale-input");
    let (mut host, mut guest) = takeover_at_new_address(&env.path("takeover.xlsx"), |_| {}, |old, guest| {
        guest.begin_edit(Some("=B1+14".into()));
        poll_until(&mut [&mut *old, &mut *guest], 8000, "edit granted", |p| p[1].editing.is_some());
        assert!(guest.commit_edit(None));
        guest.drain_collab_outbox_all();
        poll_until(&mut [old, guest], 8000, "old host received formula", |p| {
            p[0].wb.sheet(0).formula_of(0, 0).is_some()
                && p[1].net.as_ref().unwrap().acked_op_ts() > 1
        });
    }, |wb| wb.sheets[0].set(0, 0, cell_num(17.0)));
    assert!(guest.net.is_none() && guest.wb.dirty);
    assert!(guest.wb.sheet(0).formula_of(0, 0).is_some());
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(17.0));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_new_address_preserves_input_reverted_after_host_save() {
    let env = crate::test_env::TestEnv::new("takeover-save-baseline");
    let path = env.path("takeover.xlsx");
    let (mut host, mut guest) = takeover_at_new_address(&path, |_| {}, |old, guest| {
        let change = |old: &mut SheetApp, guest: &mut SheetApp, n: i32| {
            old.sel = (0, 1);
            old.sel_end = old.sel;
            old.begin_edit(Some(n.to_string()));
            assert!(old.commit_edit(None));
            poll_until(&mut [old, guest], 8000, "old room edit", |p| {
                p[1].wb.sheet(0).value(0, 1) == Value::Number(n as f64)
            });
        };
        change(old, guest, 8);
        save_on_successor(old, guest);
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 1), Value::Number(8.0));
        change(old, guest, 3);
    }, |wb| wb.sheets[0].set(0, 1, cell_num(8.0)));
    assert!(guest.net.is_none() && guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).value(0, 1), Value::Number(3.0));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_new_address_rejects_missing_dynamic_declaration() {
    let env = crate::test_env::TestEnv::new("takeover-stale-declaration");
    let (mut host, mut guest) = takeover_at_new_address(&env.path("takeover.xlsx"), |wb| {
        wb.sheets[0].set_with_dynamic_declaration(0, 0, cell_formula("=7"), true);
        wb.dirty = true;
    }, |old, guest| {
        assert!(guest.wb.sheet(0).is_declared_dynamic_formula(0, 0));
        old.sel = (1, 1);
        old.sel_end = old.sel;
        old.begin_edit(Some("22".into()));
        assert!(old.commit_edit(None));
        poll_until(&mut [old, guest], 8000, "room edit", |p| {
            p[1].wb.sheet(0).value(1, 1) == Value::Number(22.0)
        });
    }, |wb| wb.sheets[0].set_dynamic_formula_declaration(0, 0, false));
    assert!(guest.net.is_none() && guest.wb.dirty);
    assert!(guest.wb.sheet(0).is_declared_dynamic_formula(0, 0));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_new_address_rejects_missing_guest_style() {
    let env = crate::test_env::TestEnv::new("takeover-stale-style");
    let (mut host, mut guest) = takeover_at_new_address(&env.path("takeover.xlsx"), |_| {}, |old, guest| {
        guest.ribbon_action("Bold", &egui::Context::default());
        guest.drain_collab_outbox_all();
        poll_until(&mut [old, guest], 8000, "guest style", |p| {
            p[0].wb.styles.get(p[0].wb.sheet(0).style_of(0, 0)).bold
        });
    }, |wb| wb.sheets[0].set_style(0, 0, 0));
    assert!(guest.net.is_none() && guest.wb.dirty);
    assert!(guest.wb.styles.get(guest.wb.sheet(0).style_of(0, 0)).bold);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_new_address_rejects_missing_guest_note() {
    let env = crate::test_env::TestEnv::new("takeover-stale-note");
    let key = sheetcore::model::CellRef::new(2, 4);
    let (mut host, mut guest) = takeover_at_new_address(&env.path("takeover.xlsx"), |_| {}, |old, guest| {
        assert_eq!(guest.set_comment_cell(0, 2, 4, "甲", Some("Guest"), false), Ok(true));
        guest.drain_collab_outbox_all();
        poll_until(&mut [old, guest], 8000, "guest note", |p| {
            p[0].wb.sheet(0).notes.contains_key(&key)
        });
    }, |wb| { wb.sheets[0].notes.remove(&key); });
    assert!(guest.net.is_none() && guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).notes[&key].text, "甲");
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_new_address_rejects_missing_guest_tab_color() {
    let env = crate::test_env::TestEnv::new("takeover-stale-tab-color");
    let color = Some([12, 140, 80]);
    let (mut host, mut guest) = takeover_at_new_address(&env.path("takeover.xlsx"), |_| {}, |old, guest| {
        ctx_menu_ops::run_ctx_menu_action(
            guest, ctx_menu_ops::CtxAct::TabColor(color), 0, &egui::Context::default(),
        );
        poll_until(&mut [old, guest], 8000, "guest tab color", |p| {
            p[0].wb.sheet(0).tab_color == color && p[1].wb.sheet(0).tab_color_dirty
        });
    }, |wb| wb.sheets[0].tab_color = None);
    assert!(guest.net.is_none() && guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).tab_color, color);
    assert!(guest.wb.sheet(0).tab_color_dirty);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_new_address_rejects_missing_sheet_filter() {
    let env = crate::test_env::TestEnv::new("takeover-stale-filter");
    let (mut host, mut guest) = takeover_at_new_address(&env.path("takeover.xlsx"), |wb| {
        wb.sheets[0].set(0, 0, cell_text("Item"));
        wb.sheets[0].set(1, 0, cell_num(11.0));
        wb.sheets[0].set(2, 0, cell_num(22.0));
    }, |old, guest| {
        old.sel = (0, 0);
        old.sel_end = (2, 0);
        old.start_filter();
        poll_until(&mut [old, guest], 8000, "room sheet filter", |p| {
            p[0].wb.sheet(0).filter.is_some() && p[1].wb.sheet(0).filter == p[0].wb.sheet(0).filter
                && p[1].wb.sheet(0).filter_dirty
        });
    }, |wb| wb.sheets[0].filter = None);
    assert!(guest.net.is_none() && guest.wb.dirty);
    assert!(guest.wb.sheet(0).filter.is_some() && guest.wb.sheet(0).filter_dirty);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_takeover_parked_tab_keeps_latest_of_two_completed_snapshots() {
    parked_takeover(false);
}

#[test]
fn b1_takeover_rejected_third_room_retains_second_snapshot_and_freeze() {
    parked_takeover(true);
}

fn parked_takeover(keep_second: bool) {
    fn park_through_snapshot(host: &mut SheetApp, guest: &mut SheetApp) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            host.poll_net();
            while let Ok(ev) = guest.net.as_ref().unwrap().events.try_recv() {
                let done = matches!(ev, net::NetEvent::SnapshotDone
                    | net::NetEvent::PreparedSnapshotDone(_) | net::NetEvent::DeltaSnapshotDone(_));
                guest.doc.collab.pending_bg_net_events.push(ev);
                if done { return; }
            }
            assert!(Instant::now() < deadline, "snapshot did not arrive");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    let env = crate::test_env::TestEnv::new("takeover-parked-twice");
    let path = env.path("takeover.xlsx");
    let (mut second, mut guest) = reconnect_to_successor(&path, |old, guest| {
        if keep_second { sync_cell_and_guest_freeze(old, guest); }
    });
    if keep_second {
        assert_eq!(second.wb.sheet(0).value(0, 0), Value::Number(17.0));
        assert_eq!(second.wb.sheet(0).freeze, Some((2, 1)));
    }
    park_through_snapshot(&mut second, &mut guest);
    let addr = ("127.0.0.1", second.net.as_ref().unwrap().port);
    second.net.take().unwrap().shutdown();
    let listener = std::net::TcpListener::bind(addr).unwrap();
    let now = crate::session_lock::now_ms();
    crate::session_lock::write_session(
        &path, &listener.local_addr().unwrap().to_string(), "Host", "room-c", now,
    ).unwrap();
    let n = net::host_on_with_session(
        listener, 1, "Host".into(), "takeover.xlsx".into(), "b1pw".into(), "room-c".into(), now,
    ).unwrap();
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    wb.sheets[0].set(2, 3, cell_num(91.0));
    let mut third = make_host(wb, n);
    park_through_snapshot(&mut third, &mut guest);
    // Process both room introductions in one UI turn, after the reader completed both.
    guest.poll_net();
    if keep_second {
        assert!(guest.net.is_none());
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(17.0));
        assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
        assert_eq!(guest.wb.sheet(0).value(2, 3), Value::Empty);
        assert!(guest.wb.dirty && guest.wb.sheet(0).freeze_dirty);
    } else {
        assert_eq!(guest.doc.collab.shift_intro.room_id, "room-c");
        assert!(guest.is_delegated_collab_client());
        assert_eq!(guest.wb.sheet(0).value(2, 3), Value::Number(91.0),
            "room B must not consume room C's prepared workbook");
    }
    guest.leave_session();
    third.leave_session();
}

#[test]
fn b1_takeover_lower_clock_confirms_synced_cells_only_after_save() {
    let env = crate::test_env::TestEnv::new("takeover-cell-clock");
    let path = env.path("takeover.xlsx");
    let (mut host, mut guest) = reconnect_to_successor(&path, |old, guest| {
        old.begin_edit(Some("78".into()));
        assert!(old.commit_edit(None));
        poll_until(&mut [&mut *old, &mut *guest], 8000, "cell in old room", |p| {
            p[1].wb.sheet(0).value(0, 0) == Value::Number(78.0)
                && p[1].doc.collab.peer.as_ref().unwrap().clock > 1
        });
        assert!(guest.wb.dirty && old.wb.dirty);
    });
    finish_takeover(&mut host, &mut guest);
    assert!(guest.wb.dirty && guest.host_receipt_covers_workbook());
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(78.0));
    assert!(guest.doc.collab.peer.as_ref().unwrap().clock <= host.doc.collab.peer.as_ref().unwrap().clock,
        "the previous room's Lamport clock must not block a new room save");
    save_on_successor(&mut host, &mut guest);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(78.0));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_freeze_page_setup_breaks_and_outline_guest_host_sync_undo_roundtrip() {
    let env = crate::test_env::TestEnv::new("b1-freeze-page-outline");
    let path = env.path("meta-roundtrip.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, cell_text("Item"));
    wb.sheets[0].set(1, 0, cell_num(10.0));
    wb.sheets[0].set(2, 0, cell_num(20.0));
    wb.sheets[0].set(3, 0, cell_formula("=SUM(A2:A3)"));
    sheetcore::formula::recalc_all(&mut wb);
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();

    let (mut host, mut guest, port) = connect_room(loaded, "meta-roundtrip.xlsx", Some(path.clone()));
    host.wb.path = Some(path.clone());
    let ctx = egui::Context::default();

    // 1. Guest FreezePanes syncs live to host!
    guest.sel = (2, 1);
    guest.sel_end = (2, 1);
    guest.ribbon_action("FreezePanes", &ctx);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest FreezePanes syncs to host",
        |p| p[0].wb.sheet(0).freeze == Some((2, 1)) && p[1].wb.sheet(0).freeze == Some((2, 1)),
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "host receipt must cover protection & open-password clear: dirty={}, only_shared={}, doc_gen={}, shared_gen={:?}, wb_prot_dirty={}, synced_wb_prot={:?}, enc={:?}, src_enc={:?}, cleared={:?}, prot_dirty={}, pr_dirty={}, sm={:?}",
        guest.wb.dirty,
        guest.only_shared_cell_edits(),
        guest.doc_gen,
        guest.doc.collab.shared_cell_generation,
        guest.wb.protection_dirty,
        guest.doc.collab.synced_wb_protection.is_some(),
        guest.wb.encryption.is_some(),
        guest.wb.source_encryption.is_some(),
        guest.doc.collab.synced_open_password_cleared,
        guest.wb.sheet(0).protect_dirty,
        guest.wb.sheet(0).protected_ranges_dirty,
        guest
            .doc
            .collab
            .synced_structural_meta
            .get(&(guest.doc_uid, guest.wb.sheet(0).identity)),
    );

    // 2. Guest PageSetup + PrintArea + PageBreakInsert + move_page_break + undo/redo!
    guest.sel = (0, 0);
    guest.sel_end = (3, 0);
    guest.ribbon_action("PrintAreaSet", &ctx);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest PrintAreaSet syncs to host",
        |p| p[0].wb.sheet(0).page.print_area == Some((0, 0, 3, 0)),
    );
    guest.sel = (3, 2);
    guest.sel_end = (3, 2);
    guest.ribbon_action("PageBreakInsert", &ctx);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest PageBreakInsert syncs to host",
        |p| {
            p[0].wb.sheet(0).page.row_breaks == vec![3]
                && p[0].wb.sheet(0).page.col_breaks == vec![2]
        },
    );
    guest.move_page_break(true, 3, 5);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest move_page_break syncs to host",
        |p| p[0].wb.sheet(0).page.row_breaks == vec![5],
    );
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest page break undo syncs to host",
        |p| p[0].wb.sheet(0).page.row_breaks == vec![3],
    );
    assert!(guest.apply_undo(true), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest page break redo syncs to host",
        |p| p[0].wb.sheet(0).page.row_breaks == vec![5],
    );

    // 3. Guest Outline grouping (auto_outline, group_rows, outline settings) + undo/redo!
    structural_ops::auto_outline(&mut *guest);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest auto_outline syncs to host",
        |p| {
            p[0].wb.sheet(0).row_levels.get(&1) == Some(&1)
                && p[0].wb.sheet(0).row_levels.get(&2) == Some(&1)
        },
    );
    let before_out = guest.wb.capture_outline_state(0).unwrap();
    let mut after_out = before_out.clone();
    after_out.summary_below = false;
    after_out.symbols = false;
    guest
        .commit_peer_eq_meta(
            0,
            "分级显示设置",
            SheetMetaKind::Outline {
                before: Box::new(before_out),
                after: Box::new(after_out),
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest outline settings sync to host",
        |p| !p[0].wb.sheet(0).outline_summary_below && !p[0].wb.sheet(0).outline_symbols,
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "host receipt must cover protection & open-password clear: dirty={}, only_shared={}, doc_gen={}, shared_gen={:?}, wb_prot_dirty={}, synced_wb_prot={:?}, enc={:?}, src_enc={:?}, cleared={:?}, prot_dirty={}, pr_dirty={}, sm={:?}",
        guest.wb.dirty,
        guest.only_shared_cell_edits(),
        guest.doc_gen,
        guest.doc.collab.shared_cell_generation,
        guest.wb.protection_dirty,
        guest.doc.collab.synced_wb_protection.is_some(),
        guest.wb.encryption.is_some(),
        guest.wb.source_encryption.is_some(),
        guest.doc.collab.synced_open_password_cleared,
        guest.wb.sheet(0).protect_dirty,
        guest.wb.sheet(0).protected_ranges_dirty,
        guest
            .doc
            .collab
            .synced_structural_meta
            .get(&(guest.doc_uid, guest.wb.sheet(0).identity)),
    );

    // 4. Late joiner receives freeze + page setup + outline levels + outline settings via overlay!
    let mut late = make_app(Workbook::new_blank(), "Late");
    late.net = Some(
        net::join(
            3,
            "Late".into(),
            "meta-roundtrip.xlsx".into(),
            &format!("127.0.0.1:{port}"),
            "b1pw".into(),
        )
        .unwrap(),
    );
    late.doc.collab.peer = Some(Peer::new(3));
    late.doc.collab.in_snapshot = true;
    poll_until(
        &mut [&mut host, &mut guest, &mut late],
        8000,
        "late joiner converges on freeze/page/outline",
        |p| p[2].doc.collab.joined_doc && !p[2].doc.collab.in_snapshot,
    );
    assert_eq!(late.wb.sheet(0).freeze, Some((2, 1)));
    assert_eq!(late.wb.sheet(0).page.print_area, Some((0, 0, 3, 0)));
    assert_eq!(late.wb.sheet(0).page.row_breaks, vec![5]);
    assert_eq!(late.wb.sheet(0).row_levels.get(&1), Some(&1));
    assert!(!late.wb.sheet(0).outline_summary_below);
    assert!(!late.wb.sheet(0).outline_symbols);
    late.leave_session();

    // 5. Host saves & .xlsx roundtrip preserves all metadata + guest delegated receipt clears dirty!
    host.save(false);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host save clears guest dirty flags",
        |p| !p[0].wb.dirty && p[0].tasks.saving.is_none() && !p[1].wb.dirty,
    );
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheet(0).freeze, Some((2, 1)));
    assert_eq!(reopened.sheet(0).page.print_area, Some((0, 0, 3, 0)));
    assert_eq!(reopened.sheet(0).page.row_breaks, vec![5]);
    assert_eq!(reopened.sheet(0).row_levels.get(&1), Some(&1));
    assert!(!reopened.sheet(0).outline_summary_below);

    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_protection_ranges_wb_protection_clear_open_password_and_security() {
    let env = crate::test_env::TestEnv::new("b1-protection-security");
    let path = env.path("sec.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, cell_num(1.0));
    let enc = sheetcore::crypto::EncryptionSettings::new("open123");
    wb.encryption = Some(enc.clone());
    wb.source_encryption = Some(enc.clone());
    wb.dirty = false;

    let (mut host, mut guest, _port) = connect_room(wb, "sec.xlsx", Some(path.clone()));
    host.wb.path = Some(path);
    guest.wb.encryption = Some(enc.clone());
    guest.wb.source_encryption = Some(enc);

    // 1. Guest protects sheet with password + password-protected range "AreaA"!
    let prot = SheetProtection::new_with_password("s3cr3t");
    let range = ProtectedRange::new("AreaA", vec![(0, 0, 1, 0)], "rng1");
    guest
        .commit_peer_eq_meta(
            0,
            "保护工作表",
            SheetMetaKind::SheetProtection {
                before: None,
                after: Some(Box::new(prot.clone())),
                before_ranges: Vec::new(),
                after_ranges: vec![range.clone()],
                password: None,
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest SheetProtection & ProtectedRange sync to host",
        |p| {
            p[0].wb.sheet(0).protection.as_ref() == Some(&prot)
                && p[0].wb.sheet(0).protected_ranges == vec![range.clone()]
        },
    );

    // 2. A4-app: End-to-end TCP unlock for password-protected range "AreaA" (A1:A2):
    //    - wrong-password RangeUnlockReq is rejected by host;
    //    - valid RangeUnlockReq grants per-peer host authorization;
    //    - guest cell edit inside A1:A2 converges live on BOTH host & guest;
    //    - guest cell edit outside A1:A2 (C1) is rejected & reverted by host!
    let sh_id = guest.wb.sheet(0).identity;
    assert!(!guest.range_edit_allowed(sh_id, &range));
    assert!(guest.request_protected_range_unlock(0, "AreaA", "BAD-PW").is_err());
    assert!(
        guest
            .net
            .as_ref()
            .unwrap()
            .request_range_unlock(0, "AreaA".into(), "FORGED-PW".into())
    );
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host rejects wrong-password RangeUnlockReq",
        |p| p[1].status.contains("不正确") || p[1].status.contains("拒绝"),
    );
    assert!(!guest.range_edit_allowed(sh_id, &range));
    assert!(host.doc.collab.peer_range_grants.is_empty());

    assert_eq!(
        guest
            .request_protected_range_unlock(0, "AreaA", "rng1")
            .expect("guest requests AreaA unlock"),
        false
    );
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host verifies RangeUnlockReq and grants guest per-peer AreaA access",
        |p| {
            p[1].range_edit_allowed(sh_id, &range)
                && !p[0].doc.collab.peer_range_grants.is_empty()
        },
    );
    // Guest edits cell A1 (0, 0) inside unlocked AreaA via real UI edit flow -> converges on host & guest!
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.begin_edit(Some("777".into()));
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest acquires edit lock on unlocked AreaA cell A1",
        |p| p[1].editing.is_some(),
    );
    assert!(guest.commit_edit(None));
    guest.drain_collab_outbox_all();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest edit inside unlocked AreaA converges on host",
        |p| {
            p[0].wb.sheet(0).value(0, 0) == Value::Number(777.0)
                && p[1].wb.sheet(0).value(0, 0) == Value::Number(777.0)
        },
    );
    // Guest attempts forged write to locked cell C1 (0, 2) outside AreaA -> host rejects & reverts!
    let forged_op = guest
        .doc
        .collab
        .peer
        .as_mut()
        .unwrap()
        .local_set(0, 0, 2, &cell_num(999.0));
    guest.wb.sheets[0].set(0, 2, cell_num(999.0));
    guest.net.as_ref().unwrap().broadcast_ops(vec![forged_op]);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host rejects and reverts guest write outside unlocked AreaA",
        |p| {
            p[0].wb.sheet(0).value(0, 2) == Value::Empty
                && p[1].wb.sheet(0).value(0, 2) == Value::Empty
                && p[0].status.contains("拦截")
        },
    );

    // 3. SECURITY: Forged guest SheetProtection unprotect with WRONG password MUST be rejected by host!
    let forged = SheetMetaKind::SheetProtection {
        before: Some(Box::new(prot.clone())),
        after: None,
        before_ranges: vec![range.clone()],
        after_ranges: vec![range.clone()],
        password: Some("WRONG-PW".into()),
    };
    assert!(guest.net.as_ref().unwrap().broadcast_sheet_meta(0, forged));
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host rejects forged unprotect and notifies guest",
        |p| p[1].status.contains("恢复主持人"),
    );
    assert_eq!(
        host.wb.sheet(0).protection.as_ref(),
        Some(&prot),
        "host protection MUST remain intact after forged wrong-password unprotect"
    );
    assert_eq!(guest.wb.sheet(0).protection.as_ref(), Some(&prot));

    // 4. Legitimate guest unprotect with CORRECT password succeeds, syncs, and clears stale range_grants!
    guest
        .commit_peer_eq_meta(
            0,
            "撤销工作表保护",
            SheetMetaKind::SheetProtection {
                before: Some(Box::new(prot.clone())),
                after: None,
                before_ranges: vec![range.clone()],
                after_ranges: vec![range.clone()],
                password: Some("s3cr3t".into()),
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "legitimate guest unprotect syncs to host",
        |p| p[0].wb.sheet(0).protection.is_none() && p[1].wb.sheet(0).protection.is_none(),
    );
    assert!(
        guest.doc.analysis.range_grants.is_empty(),
        "stale range_grants must be cleared when protection changes"
    );
    assert!(
        host.doc.collab.peer_range_grants.is_empty(),
        "host peer_range_grants must be cleared when sheet protection changes"
    );

    // 5. WorkbookProtection set & unset with password verification!
    let wb_prot = WorkbookProtection::new_with_password("wbpw", true, false);
    guest
        .commit_peer_eq_meta(
            0,
            "保护工作簿结构",
            SheetMetaKind::WorkbookProtection {
                before: None,
                after: Some(Box::new(wb_prot.clone())),
                password: None,
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest WorkbookProtection syncs to host",
        |p| p[0].wb.protection.as_ref() == Some(&wb_prot),
    );
    assert!(
        guest
            .commit_peer_eq_meta(
                0,
                "撤销工作簿保护",
                SheetMetaKind::WorkbookProtection {
                    before: Some(Box::new(wb_prot.clone())),
                    after: None,
                    password: Some("bad".into()),
                },
            )
            .is_err()
    );
    guest
        .commit_peer_eq_meta(
            0,
            "撤销工作簿保护",
            SheetMetaKind::WorkbookProtection {
                before: Some(Box::new(wb_prot)),
                after: None,
                password: Some("wbpw".into()),
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest WorkbookProtection removal syncs to host",
        |p| p[0].wb.protection.is_none() && p[1].wb.protection.is_none(),
    );

    // 6. A6 ClearOpenPassword: forged wrong password fails & does not leave guest stuck silently;
    //    correct password clears both host & guest; stale repeat echoes redacted clear without disconnect!
    guest.status = "已向主持人发送取消打开密码请求…".into();
    assert!(
        guest
            .net
            .as_ref()
            .unwrap()
            .broadcast_sheet_meta(0, SheetMetaKind::ClearOpenPassword { password: "nope".into() })
    );
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "forged ClearOpenPassword triggers host resync feedback and guest recovers cleanly",
        |p| {
            p[0].wb.encryption.is_some()
                && p[1].status != "已向主持人发送取消打开密码请求…"
                && p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[1].net.as_ref().is_some_and(|n| n.is_live())
        },
    );
    assert!(
        host.wb.encryption.is_some(),
        "forged ClearOpenPassword must NOT clear host encryption"
    );
    guest
        .commit_peer_eq_meta(
            0,
            "取消打开密码",
            SheetMetaKind::ClearOpenPassword {
                password: "open123".into(),
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "legitimate ClearOpenPassword clears encryption on host & guest",
        |p| p[0].wb.encryption.is_none() && p[1].wb.encryption.is_none(),
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "host receipt must cover protection & open-password clear: dirty={}, only_shared={}, doc_gen={}, shared_gen={:?}, wb_prot_dirty={}, synced_wb_prot={:?}, enc={:?}, src_enc={:?}, cleared={:?}, prot_dirty={}, pr_dirty={}, sm={:?}",
        guest.wb.dirty,
        guest.only_shared_cell_edits(),
        guest.doc_gen,
        guest.doc.collab.shared_cell_generation,
        guest.wb.protection_dirty,
        guest.doc.collab.synced_wb_protection.is_some(),
        guest.wb.encryption.is_some(),
        guest.wb.source_encryption.is_some(),
        guest.doc.collab.synced_open_password_cleared,
        guest.wb.sheet(0).protect_dirty,
        guest.wb.sheet(0).protected_ranges_dirty,
        guest
            .doc
            .collab
            .synced_structural_meta
            .get(&(guest.doc_uid, guest.wb.sheet(0).identity)),
    );
    // Stale ClearOpenPassword when host encryption is already None echoes redacted clear cleanly!
    guest.wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new("stale"));
    assert!(
        guest
            .net
            .as_ref()
            .unwrap()
            .broadcast_sheet_meta(0, SheetMetaKind::ClearOpenPassword { password: "stale".into() })
    );
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "stale ClearOpenPassword converges guest to cleared without disconnect",
        |p| p[1].wb.encryption.is_none(),
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_sparklines_tab_color_scenarios_ignored_errors_view_zoom_and_calc_settings() {
    let env = crate::test_env::TestEnv::new("b1-remaining-meta");
    let path = env.path("all-meta.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, cell_num(10.0));
    wb.sheets[0].set(0, 1, cell_num(20.0));
    wb.sheets[0].set(0, 2, cell_num(30.0));
    wb.sheets[0].set(1, 0, cell_formula("=A1+B1"));
    sheetcore::formula::recalc_all(&mut wb);
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();

    let (mut host, mut guest, _port) = connect_room(loaded, "all-meta.xlsx", Some(path.clone()));
    host.wb.path = Some(path);
    let ctx = egui::Context::default();

    // 1. Zoom stays strictly local and NEVER dirties wb.dirty or sh.view_dirty!
    assert!(!guest.wb.dirty && !guest.wb.sheet(0).view_dirty);
    guest.set_zoom(1.5);
    assert_eq!(guest.wb.sheet(0).zoom_scale, 150);
    assert!(!guest.wb.dirty, "local zoom must NOT dirty wb.dirty");
    assert!(!guest.wb.sheet(0).view_dirty, "local zoom must NOT set view_dirty");
    assert_eq!(host.wb.sheet(0).zoom_scale, 100);

    // 2. SheetView (`ShowGridlines` / `ShowHeadings`) syncs live!
    guest.ribbon_action("ShowGridlines", &ctx);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest ShowGridlines syncs to host",
        |p| !p[0].wb.sheet(0).show_gridlines && !p[0].doc.view.show_gridlines,
    );
    guest.ribbon_action("ShowHeadings", &ctx);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest ShowHeadings syncs to host",
        |p| !p[0].wb.sheet(0).show_headings && !p[0].doc.view.show_headings,
    );

    // 3. Sparklines sync live + undo/redo!
    let sp = sheetcore::sparkline::Sparkline {
        r: 2,
        c: 0,
        rect: (0, 0, 0, 2),
        ..Default::default()
    };
    guest
        .commit_peer_eq_meta(
            0,
            "创建迷你图",
            SheetMetaKind::Sparklines {
                before: Vec::new(),
                after: vec![sp.clone()],
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest Sparklines sync to host",
        |p| p[0].wb.sheet(0).sparklines == vec![sp.clone()],
    );
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest Sparklines undo syncs to host",
        |p| p[0].wb.sheet(0).sparklines.is_empty(),
    );
    assert!(guest.apply_undo(true), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest Sparklines redo syncs to host",
        |p| p[0].wb.sheet(0).sparklines == vec![sp.clone()],
    );

    // 4. TabColor via ctx_menu_ops syncs live!
    ctx_menu_ops::run_ctx_menu_action(&mut *guest, ctx_menu_ops::CtxAct::TabColor(Some([12, 140, 80])), 0, &ctx);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest TabColor syncs to host",
        |p| p[0].wb.sheet(0).tab_color == Some([12, 140, 80]),
    );

    // 5. Scenarios sync live & keep host_receipt_covers_workbook true!
    let sc = sheetcore::scenarios::capture(guest.wb.sheet(0), "基准", "", (0, 0, 0, 1)).unwrap();
    let before_sc = guest.wb.capture_scenario_state(0).unwrap();
    let after_sc = ScenarioState::from_parts(&[sc], &guest.wb.sheet(0).scenario_settings);
    guest
        .commit_peer_eq_meta(
            0,
            "保存方案",
            SheetMetaKind::Scenarios {
                before: Box::new(before_sc),
                after: Box::new(after_sc),
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest Scenarios sync to host",
        |p| p[0].wb.sheet(0).scenarios.len() == 1 && p[0].wb.sheet(0).scenarios[0].name == "基准",
    );

    // 6. IgnoredErrors sync live!
    guest
        .commit_peer_eq_meta(
            0,
            "忽略错误",
            SheetMetaKind::IgnoredErrors(vec![(1, 0, true)]),
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest IgnoredErrors sync to host",
        |p| p[0].wb.sheet(0).ignored_errors.contains(&(1, 0)),
    );

    // 7. WorkbookCalcSettings (`CalcManual` / `CalcAuto` / `CalcSettings`) sync live!
    guest.ribbon_action("CalcManual", &ctx);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest CalcManual syncs to host",
        |p| p[0].wb.calc_manual && p[0].doc.calc.manual_calc,
    );
    let before_calc = guest.wb.capture_calc_settings();
    let after_calc = CalcSettings {
        calc_manual: false,
        calc_iterate: true,
        calc_max_iterations: 200,
        calc_max_change: 0.0005,
        precision_as_displayed: true,
        date_1904: true,
    };
    guest
        .commit_peer_eq_meta(
            0,
            "更改计算设置",
            SheetMetaKind::CalcSettings {
                before: Box::new(before_calc),
                after: Box::new(after_calc.clone()),
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest CalcSettings sync to host",
        |p| p[0].wb.capture_calc_settings() == after_calc && !p[0].doc.calc.manual_calc,
    );

    // 8. Delegated save coverage holds across ALL newly synced metadata and clears all dirty flags!
    assert!(
        guest.host_receipt_covers_workbook(),
        "guest host_receipt_covers_workbook MUST be true after syncing all Batch 1 metadata"
    );
    host.save(false);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host save clears all dirty flags on guest",
        |p| !p[0].wb.dirty && p[0].tasks.saving.is_none() && !p[1].wb.dirty,
    );
    let gsh = guest.wb.sheet(0);
    assert!(
        !gsh.sparklines_dirty
            && !gsh.tab_color_dirty
            && !gsh.scenarios_dirty
            && !gsh.ignored_errors_dirty
            && !gsh.view_dirty
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_guest_audit_opt_in_and_strict_upgrade_over_tcp() {
    let env = crate::test_env::TestEnv::new("b1-guest-audit");
    let path = env.path("audit.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, cell_num(42.0));
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();

    let (mut host, mut guest, _port) = connect_room(loaded, "audit.xlsx", None);
    host.wb.path = Some(path);
    assert!(host.wb.audit.log.is_none() && guest.wb.audit.log.is_none());

    // 1. Guest requests normal edit audit -> host enables & broadcasts AuditSync -> guest converges!
    guest.opt_in_audit_for_current_workbook(false);
    poll_until(
        &mut [&mut host, &mut guest],
        10_000,
        "guest audit opt-in converges on host & guest via AuditSync",
        |p| {
            p[0].wb.audit.log.as_ref().is_some_and(|l| !l.is_strict_tamper_alert())
                && p[1].wb.audit.log.as_ref().is_some_and(|l| !l.is_strict_tamper_alert())
        },
    );

    // 2. Guest requests strict upgrade -> host signs strict commit & broadcasts AuditSync -> guest converges!
    guest.upgrade_audit_to_strict_for_current_workbook();
    poll_until(
        &mut [&mut host, &mut guest],
        10_000,
        "guest strict audit upgrade converges on host & guest via AuditSync",
        |p| {
            p[0].wb.audit.log.as_ref().is_some_and(|l| l.is_strict_tamper_alert())
                && p[1].wb.audit.log.as_ref().is_some_and(|l| l.is_strict_tamper_alert())
        },
    );
    guest.leave_session();
    host.leave_session();

    // 3. Host rejects guest audit request on unsupported .xls format with AuditModeRejected.
    let mut xls_wb = Workbook::new_blank();
    xls_wb.path = Some(env.path("legacy.xls"));
    let (mut host2, mut guest2, _port2) = connect_room(xls_wb, "legacy.xls", None);
    guest2.opt_in_audit_for_current_workbook(false);
    poll_until(
        &mut [&mut host2, &mut guest2],
        8000,
        "host rejects .xls audit opt-in via AuditModeRejected",
        |p| p[1].status.contains(".xlsx") || p[1].status.contains("不支持"),
    );
    assert!(host2.wb.audit.log.is_none() && guest2.wb.audit.log.is_none());
    guest2.leave_session();
    host2.leave_session();
}

#[test]
fn b1_invite_code_guest_request_host_save_saved_and_untitled() {
    let env = crate::test_env::TestEnv::new("b1-invite-save-req");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, cell_num(10.0));
    wb.dirty = false;

    // 1. Untitled/unsaved host workbook: invite-code guest request_host_save receives clear SaveRejected!
    let (mut host, mut guest, _port) = connect_room(wb, "未命名", None);
    assert!(host.wb.path.is_none() && guest.wb.path.is_none());
    assert!(!guest.shared_source_requires_host(), "invite guest retains local Save As");
    assert!(guest.request_host_save());
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "untitled host rejects guest SaveReq with clear status",
        |p| {
            p[1].doc.collab.delegated_save_pending.is_none()
                && p[1].status.contains("尚未保存")
        },
    );

    // 2. Host saves to disk path; guest edits cell and clicks Request Host Save -> host saves & guest receives Saved!
    let host_path = env.path("shared-host.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &host.wb).unwrap();
    host.wb.path = Some(host_path.clone());

    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("999".into()));
    assert!(guest.commit_edit(None));
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest cell edit reaches host",
        |p| p[0].wb.sheet(0).value(0, 1) == Value::Number(999.0),
    );
    assert!(guest.wb.dirty);
    assert!(guest.request_host_save());
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host saves workbook and guest clears dirty on Saved receipt",
        |p| {
            !p[0].wb.dirty
                && p[0].tasks.saving.is_none()
                && !p[1].wb.dirty
                && p[1].doc.collab.delegated_save_pending.is_none()
                && p[1].status.contains("主持人已保存")
        },
    );
    let reopened = sheetcore::xlsx::load(&host_path).unwrap();
    assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(999.0));

    // 3. If guest has an unsynced local edit, request_host_save refuses cleanly and keeps wb.dirty = true!
    guest.wb.sheet_mut(0).tables_dirty = true;
    guest.wb.dirty = true;
    assert!(!guest.host_receipt_covers_workbook());
    assert!(!guest.request_host_save());
    assert!(guest.wb.dirty);

    guest.leave_session();
    host.leave_session();
}

#[test]
// Historical registration key retained in the mandatory integrity manifest.
fn b1_gen6_gen5_interop_gates_peer_eq_meta_and_guides_late_gen5_upgrade() {
    metadata_with_full_and_limited_minimum_generation_peers();
}

fn metadata_with_full_and_limited_minimum_generation_peers() {
    let _env = crate::test_env::TestEnv::new("b1-capability-interop");
    let mut wb = Workbook::new_blank();
    wb.dirty = false;
    let (mut host, mut current_guest, port) = connect_room(wb, "interop.xlsx", None);

    let handshake = move |site: u32, generation: u16, room_tx: bool| {
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut r = BufReader::new(stream.try_clone().unwrap());
        let mut ch_line = String::new();
        r.read_line(&mut ch_line).unwrap();
        let ch: serde_json::Value = serde_json::from_str(ch_line.trim()).unwrap();
        let salt = sheetcore::wire::b64_decode(ch["salt"].as_str().unwrap()).unwrap();
        let room_salt = sheetcore::wire::b64_decode(ch["room_salt"].as_str().unwrap()).unwrap();
        let rk = sheetcore::wire::RoomKey::derive("b1pw", &room_salt);
        let mut sess = sheetcore::wire::Session::client_side(&rk, &salt);
        let hello = json!({
            "t": "Hello", "site": site, "name": format!("Gen{generation}Peer{site}"), "doc": "interop.xlsx",
            "proof": rk.proof(ch["nonce"].as_u64().unwrap()), "auth": format!("g{generation}-{site}"),
            "protocol_gen": generation,
            "min_protocol_gen": generation - 1,
            "base_hash": "", "reorder_tx": true, "cell_shifts_v2": true, "room_tx": room_tx,
            "full_tx_overlay": true, "conditional_paste": true, "table_image_sync": true,
            "overlay_unicode_labels": true, "pivot_sync": true, "validation_sync": true,
            "table_filter_sync": true, "sort_permutation": true, "palette_styles": true,
            "binary_v3": false, "compact_v3": false
        });
        let mut sealed = sess.seal(&hello.to_string());
        sealed.push('\n');
        w.write_all(sealed.as_bytes()).unwrap();
        w.flush().unwrap();
        let mut resp_line = String::new();
        r.read_line(&mut resp_line).unwrap();
        let resp: serde_json::Value =
            serde_json::from_str(&sess.open(resp_line.trim()).unwrap()).unwrap();
        (stream, sess, resp)
    };

    let wait_hs = |host: &mut SheetApp,
                   current_guest: &mut SheetApp,
                   jh: std::thread::JoinHandle<(std::net::TcpStream, sheetcore::wire::Session, serde_json::Value)>| {
        let deadline = Instant::now() + Duration::from_secs(6);
        while !jh.is_finished() {
            host.poll_net();
            current_guest.poll_net();
            assert!(Instant::now() < deadline, "handshake timeout");
            std::thread::sleep(Duration::from_millis(10));
        }
        jh.join().unwrap()
    };

    // Keep the original refusal cases and include the immediate predecessor.
    for retired_gen in 5u16..sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED {
        let (_, _, retired) = wait_hs(
            &mut host,
            &mut current_guest,
            std::thread::spawn(move || handshake(7, retired_gen, true)),
        );
        assert_eq!(retired["t"], "Denied", "{retired}");
        assert!(retired["reason"].as_str().unwrap_or("").contains("升级客户端"));
    }
    let min_gen = sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED;
    eprintln!("current={} minimum={min_gen} retired={} RoomTx=both",
              sheetcore::sync::PROTOCOL_GEN_CURRENT, sheetcore::sync::PROTOCOL_GEN_PEER_EQ_META);
    let (_full_stream, _, full) =
        wait_hs(&mut host, &mut current_guest, std::thread::spawn(move || handshake(6, min_gen, true)));
    assert_eq!(full["t"], "Welcome", "{full}");
    assert!(host.net.as_ref().unwrap().supports_peer_eq_meta());

    // A N-1 peer without RoomTx may join only before the room has used peer-equality metadata.
    let (limited_stream, _limited_sess, welcome) =
        wait_hs(&mut host, &mut current_guest, std::thread::spawn(move || handshake(3, min_gen, false)));
    assert_eq!(welcome["t"], "Welcome", "limited minimum-generation peer should join: {welcome}");
    poll_until(
        &mut [&mut host, &mut current_guest],
        6000,
        "host sees limited minimum-generation peer online and gates peer_eq_meta",
        |p| !p[0].net.as_ref().unwrap().supports_peer_eq_meta(),
    );

    // 2. While limited minimum-generation peer is online:
    //    - Host cannot commit peer-eq TabColor (blocked cleanly with upgrade guidance);
    //    - Guest's peer-eq TabColor is rolled back by host!
    //    - Freeze STILL succeeds!
    let host_err = host
        .commit_peer_eq_meta(
            0,
            "标签颜色",
            SheetMetaKind::TabColor {
                before: None,
                after: Some([200, 10, 10]),
            },
        )
        .unwrap_err();
    assert!(host_err.contains("升级"), "expected upgrade guidance: {host_err}");
    current_guest
        .commit_peer_eq_meta(
            0,
            "标签颜色",
            SheetMetaKind::TabColor {
                before: None,
                after: Some([10, 200, 10]),
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut current_guest],
        6000,
        "host rolls back guest TabColor while limited minimum-generation peer online",
        |p| p[0].wb.sheet(0).tab_color.is_none() && p[1].wb.sheet(0).tab_color.is_none(),
    );
    host.commit_peer_eq_meta(0, "冻结", SheetMetaKind::Freeze(Some((1, 0))))
        .expect("Freeze must remain allowed with limited minimum-generation peer online");
    poll_until(
        &mut [&mut host, &mut current_guest],
        6000,
        "Freeze syncs even with limited minimum-generation peer online",
        |p| p[1].wb.sheet(0).freeze == Some((1, 0)),
    );

    // 3. limited minimum-generation peer leaves -> peer-eq metadata commits & latches `used_peer_eq_meta_sync`!
    drop(limited_stream);
    poll_until(
        &mut [&mut host, &mut current_guest],
        6000,
        "host re-enables peer_eq_meta after limited minimum-generation peer leaves",
        |p| p[0].net.as_ref().unwrap().supports_peer_eq_meta(),
    );
    let before_out = OutlineState::capture(current_guest.wb.sheet(0));
    let mut after_out = before_out.clone();
    after_out.row_levels.push((1, 1));
    current_guest
        .commit_peer_eq_meta(
            0,
            "组合行",
            SheetMetaKind::Outline {
                before: Box::new(before_out),
                after: Box::new(after_out),
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut current_guest],
        6000,
        "guest Outline commits after limited minimum-generation peer leaves",
        |p| p[0].wb.sheet(0).row_levels.get(&1) == Some(&1),
    );

    // 4. Reject both a limited N-1 rejoin and a retired peer.
    let (_, _, limited) =
        wait_hs(&mut host, &mut current_guest, std::thread::spawn(move || handshake(5, min_gen, false)));
    assert_eq!(limited["t"], "Denied", "{limited}");
    assert!(limited["reason"].as_str().unwrap_or("").contains("工作表元数据"));
    let (_late_s, _late_sess, denied) =
        wait_hs(&mut host, &mut current_guest, std::thread::spawn(move || handshake(4, sheetcore::sync::PROTOCOL_GEN_PEER_EQ_META, true)));
    assert_eq!(denied["t"], "Denied", "retired peer must be denied: {denied}");
    assert!(
        denied["reason"].as_str().unwrap_or("").contains("升级"),
        "expected upgrade guidance for retired peer: {denied}"
    );

    current_guest.leave_session();
    host.leave_session();
}

#[test]
fn b1_oversize_meta_outline_layout_mask_and_outbox_workbook_meta() {
    let env = crate::test_env::TestEnv::new("b1-audit-a2-a3-a5");
    let path = env.path("audit-guards.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, cell_num(42.0));
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();
    let (mut host, mut guest, _port) = connect_room(loaded, "audit-guards.xlsx", Some(path.clone()));
    host.wb.path = Some(path);

    // 1. A2: Oversize/unsendable workbook metadata MUST fail BEFORE local mutation, undo push, or dirtying!
    let depth_before = guest.undo.depth();
    let page_before = guest.wb.sheet(0).page.clone();
    let mut oversize_page = page_before.clone();
    oversize_page.header = "H".repeat(sheetcore::sync::MAX_THREAD_ENTRY_TEXT_BYTES + 1);
    let err = guest
        .commit_peer_eq_meta(
            0,
            "超大页眉",
            SheetMetaKind::PageSetup {
                before: Box::new(page_before.clone()),
                after: Box::new(oversize_page),
            },
        )
        .expect_err("oversize PageSetup must be rejected before mutating");
    assert!(err.contains("上限") || err.contains("限制") || err.contains("取消"), "{err}");
    assert_eq!(guest.wb.sheet(0).page, page_before);
    assert!(!guest.wb.sheet(0).page_dirty);
    assert!(!guest.wb.dirty);
    assert_eq!(guest.undo.depth(), depth_before);
    assert!(guest.host_receipt_covers_workbook());

    // 2. A3: Synced Outline edit MUST NOT mask a prior unsynced local layout_dirty change!
    guest.wb.sheets[0].cols.set(0, 222.0);
    guest.wb.sheets[0].layout_dirty = true;
    guest.wb.dirty = true;
    assert!(
        !guest.host_receipt_covers_workbook(),
        "unsynced local col-width must make host_receipt_covers_workbook false"
    );
    let before_out = OutlineState::capture(guest.wb.sheet(0));
    let mut after_out = before_out.clone();
    after_out.row_levels.push((2, 1));
    guest
        .commit_peer_eq_meta(
            0,
            "组合行",
            SheetMetaKind::Outline {
                before: Box::new(before_out),
                after: Box::new(after_out),
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest Outline syncs to host",
        |p| p[0].wb.sheet(0).row_levels.get(&2) == Some(&1),
    );
    assert!(
        !guest.host_receipt_covers_workbook(),
        "Outline sync must NEVER overwrite synced_layout_revs and mask prior unsynced col-width!"
    );

    guest.leave_session();
    host.leave_session();

    // 3. A5: CollabOutbox sheet-tab insert/delete/reorder MUST keep workbook-level metas pinned at sheet 0!
    let mut outbox = crate::collab_outbox::CollabOutbox::new();
    let blank_wb = Workbook::new_blank();
    let calc_before = Box::new(CalcSettings::capture(&blank_wb));
    let mut calc_after = CalcSettings::capture(&blank_wb);
    calc_after.calc_manual = true;
    outbox.enqueue_sheet_meta(
        1,
        "s1",
        0,
        SheetMetaKind::CalcSettings {
            before: calc_before,
            after: Box::new(calc_after),
        },
    );
    outbox.enqueue_sheet_meta(
        1,
        "s1",
        0,
        SheetMetaKind::WorkbookProtection {
            before: None,
            after: None,
            password: None,
        },
    );
    outbox.enqueue_sheet_meta(
        1,
        "s1",
        0,
        SheetMetaKind::ClearOpenPassword {
            password: "pw".into(),
        },
    );
    outbox.enqueue_sheet_meta(
        1,
        "s1",
        0,
        SheetMetaKind::TabColor {
            before: None,
            after: Some([10, 20, 30]),
        },
    );
    let pre = vec!["Sheet1".to_string(), "Sheet2".to_string()];
    let pre_after_ins = vec![
        "Inserted".to_string(),
        "Sheet1".to_string(),
        "Sheet2".to_string(),
    ];
    let ins_patch = sheetcore::tx::SheetTabPatch {
        base_sheets: pre.clone(),
        after_sheets: pre_after_ins.clone(),
        ops: vec![sheetcore::tx::SheetTabOp::Insert {
            index: 0,
            sheet: Box::new(sheetcore::room_tx::PortableNewSheet::blank("Inserted")),
        }],
    };
    outbox.remap_sheet_tab(1, "s1", &pre, &ins_patch, true);
    let del_patch = sheetcore::tx::SheetTabPatch {
        base_sheets: pre_after_ins.clone(),
        after_sheets: pre.clone(),
        ops: vec![sheetcore::tx::SheetTabOp::Delete {
            index: 0,
            name: "Inserted".into(),
        }],
    };
    outbox.remap_sheet_tab(1, "s1", &pre_after_ins, &del_patch, true);
    let reorder_patch = sheetcore::tx::SheetTabPatch {
        base_sheets: pre.clone(),
        after_sheets: vec!["Sheet2".to_string(), "Sheet1".to_string()],
        ops: vec![sheetcore::tx::SheetTabOp::Move { from: 0, to: 1 }],
    };
    outbox.remap_sheet_tab(1, "s1", &pre, &reorder_patch, true);

    let mut drained = Vec::new();
    outbox.drain_matching(1, "s1", None, |payload| {
        if let crate::collab_outbox::OutboxPayload::SheetMeta { sheet, kind } = payload {
            drained.push((sheet, kind));
        }
        Ok(())
    });
    assert_eq!(drained.len(), 4, "no workbook-level meta may be deleted on sheet 0 delete");
    assert_eq!(drained[0].0, 0, "CalcSettings must remain pinned at sheet 0");
    assert_eq!(drained[1].0, 0, "WorkbookProtection must remain pinned at sheet 0");
    assert_eq!(drained[2].0, 0, "ClearOpenPassword must remain pinned at sheet 0");
    assert_eq!(drained[3].0, 1, "sheet-level TabColor must still remap with sheet Move 0 -> 1");
}

mod diagonal_draft_regressions {
    use super::*;
    use crate::{i18n::{self, AppLang}, test_env::TestEnv};
    use egui::{Context, Event, FullOutput, Key, Modifiers, PointerButton, Pos2};
    use sheetcore::{diagonal_header as dh, xlsx};
    use std::path::PathBuf;

    struct Lang(AppLang);
    impl Drop for Lang {
        fn drop(&mut self) {
            i18n::set_current_lang(self.0);
        }
    }

    fn title(w: &Workbook, row: u32) -> Option<String> {
        dh::detect_existing_diagonal_header(w.sheet(0), &w.styles, w.date_system, row, 1)
            .map(|spec| spec.top_right)
    }

    fn initial_header(w: &mut Workbook, row: u32, text: &str) {
        let spec = dh::DiagonalHeaderSpec {
            top_right: text.into(), bottom_left: "Region".into(), ..Default::default()
        };
        let plan = dh::plan_diagonal_header(w.sheet(0), &w.styles, row, 1, &spec);
        dh::apply_plan_to_workbook(w, 0, &plan).unwrap();
    }

    fn point(out: &FullOutput, name: &str) -> Option<Pos2> {
        fn find(s: &egui::Shape, name: &str) -> Option<Pos2> {
            match s {
                egui::Shape::Text(t) if t.galley.text() == name =>
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center()),
                egui::Shape::Vec(parts) => parts.iter().find_map(|s| find(s, name)),
                _ => None,
            }
        }
        out.shapes.iter().find_map(|s| find(&s.shape, name))
    }

    struct Room {
        host: Box<SheetApp>,
        guest: Box<SheetApp>,
        hc: Context,
        gc: Context,
        path: PathBuf,
        _lang: Lang,
    }

    impl Room {
        fn new(env: &TestEnv, case: &str, other_title: bool) -> Self {
            env.sc("SC_HOST_ADDR", "127.0.0.1");
            env.sc("SC_AUTO_SHARE", "0");
            let lang = Lang(i18n::current_lang());
            i18n::set_current_lang(AppLang::ZhCn);
            let path = env.path(&format!("header-{case}.xlsx"));
            let mut seed = Workbook::new_blank();
            seed.sheet_mut(0).set(0, 1, cell_formula("=6+5"));
            initial_header(&mut seed, 1, "Jan");
            if other_title {
                initial_header(&mut seed, 2, "March");
            } else {
                seed.sheet_mut(0).set(2, 1, cell_formula("=9+8"));
            }
            sheetcore::formula::recalc_all_force(&mut seed);
            xlsx::save_atomic(&path, &seed).unwrap();
            let (mut host, mut guest, _) =
                connect_room(xlsx::load(&path).unwrap(), "header.xlsx", Some(path.clone()));
            let hc = Context::default();
            let gc = Context::default();
            for (app, ctx) in [(&mut *host, &hc), (&mut *guest, &gc)] {
                crate::install_fonts(ctx);
                app.app.autosave = false;
                app.app.prefs.autosave = false;
                app.app.prefs.autorecover = false;
                app.app.prefs.backup_enabled = false;
                app.app.prefs.local_history = false;
                app.app.prefs.name_onboarded = true;
                app.app.prefs.user_name = app.app.my_name.clone();
                app.app.prefs.lang = AppLang::ZhCn as u8;
                app.doc.collab.auto_share = false;
                app.net.as_ref().unwrap().set_wake_ctx(ctx);
            }
            i18n::set_current_lang(AppLang::ZhCn);
            assert!(guest.is_delegated_collab_client());
            let mut room = Self { host, guest, hc, gc, path, _lang: lang };
            room.wait(|a, b| !a.doc.calc.deps_pending && !b.doc.calc.deps_pending);
            for book in [&room.host.wb, &room.guest.wb] {
                assert_eq!(title(book, 1).as_deref(), Some("Jan"));
                assert_eq!(book.sheet(0).formula_of(0, 1), Some("=6+5"));
                if other_title {
                    assert_eq!(title(book, 2).as_deref(), Some("March"));
                } else {
                    assert_eq!(book.sheet(0).formula_of(2, 1), Some("=9+8"));
                }
            }
            room
        }

        fn frame(&mut self, host_input: bool, events: Vec<Event>) -> FullOutput {
            fn step(a: &mut SheetApp, ctx: &Context, events: Vec<Event>) -> FullOutput {
                let modifiers = events.iter().find_map(|e| match e {
                    Event::Key { modifiers, .. } => Some(*modifiers),
                    _ => None,
                }).unwrap_or_default();
                let mut frame = eframe::Frame::_new_kittest();
                ctx.run(egui::RawInput {
                    events, modifiers,
                    screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(1540., 880.))),
                    ..Default::default()
                }, |ctx| eframe::App::update(a, ctx, &mut frame))
            }
            if host_input {
                let _ = step(&mut self.guest, &self.gc, vec![]);
                step(&mut self.host, &self.hc, events)
            } else {
                let _ = step(&mut self.host, &self.hc, vec![]);
                step(&mut self.guest, &self.gc, events)
            }
        }

        fn wait(&mut self, done: impl Fn(&SheetApp, &SheetApp) -> bool) {
            let start = Instant::now();
            loop {
                let _ = self.frame(false, vec![]);
                let a = &self.host;
                let b = &self.guest;
                if b.doc.collab.joined_doc && !b.doc.collab.in_snapshot
                    && !b.doc.collab.room_lost && b.net.as_ref().is_some_and(|n| n.is_live())
                    && b.doc.collab.outbox.is_empty()
                    && !b.net.as_ref().unwrap().has_unconfirmed_guest_edits()
                    && !a.net.as_ref().unwrap().pending_structure()
                    && !b.net.as_ref().unwrap().pending_structure()
                    && done(a, b)
                {
                    return;
                }
                assert!(start.elapsed().as_secs() < 12, "host={} guest={}", a.status, b.status);
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn key(&mut self, on_host: bool, key: Key) {
            for pressed in [true, false] {
                let _ = self.frame(on_host, vec![Event::Key {
                    key, physical_key: Some(key), pressed, repeat: false,
                    modifiers: Modifiers { ctrl: true, command: true, ..Default::default() },
                }]);
            }
        }

        fn draft(&mut self) {
            self.guest.sel = (1, 1);
            self.guest.sel_end = self.guest.sel;
            self.guest.ribbon_action("DiagonalHeader", &self.gc);
            for _ in 0..6 {
                let _ = self.frame(false, vec![]);
            }
            let out = self.frame(false, vec![]);
            assert!(self.guest.dialogs.data.wps_data_dialog.is_some());
            for label in ["Jan", "Region", "清除斜线表头", "应用"] {
                assert!(point(&out, label).is_some(), "{label}");
            }
            self.key(false, Key::A);
            let _ = self.frame(false, vec![Event::Text("Feb".into())]);
            let out = self.frame(false, vec![]);
            assert!(point(&out, "Feb").is_some());
            assert_eq!(title(&self.guest.wb, 1).as_deref(), Some("Jan"));
            assert_eq!(self.guest.undo.depth(), (0, 0));
        }

        fn click(&mut self, label: &str) {
            for _ in 0..3 {
                let _ = self.frame(false, vec![]);
            }
            let out = self.frame(false, vec![]);
            let pos = point(&out, label).unwrap_or_else(|| panic!("no {label} button"));
            let _ = self.frame(false, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = self.frame(false, vec![Event::PointerMoved(pos), Event::PointerButton {
                    pos, pressed, button: PointerButton::Primary, modifiers: Modifiers::NONE,
                }]);
            }
            self.wait(|_, _| true);
        }

        fn save_and_reopen(&mut self) -> Workbook {
            assert_eq!(self.host.wb.path.as_ref(), Some(&self.path));
            assert!(self.host.wb.dirty);
            self.key(true, Key::S);
            self.wait(|h, _| !h.has_pending_save() && !h.wb.dirty && !h.tasks.busy);
            let mut wb = xlsx::load(&self.path).unwrap();
            sheetcore::formula::recalc_all_force(&mut wb);
            wb
        }

        fn finish(&mut self) {
            self.guest.leave_session();
            self.host.leave_session();
        }
    }

    #[test]
    fn unchanged_diagonal_target_still_accepts_apply_and_clear() {
        let env = TestEnv::new("diagonal-same-target");
        for case in ["apply", "clear", "height", "below"] {
            let mut room = Room::new(&env, case, false);
            room.draft();
            match case {
                "height" => {
                    room.host.apply_row_heights_undoable(vec![(1, 94.)], "调整行高".into());
                    room.wait(|h, g| [h, g].iter().all(|a| (a.wb.sheet(0).rows.size(1) - 94.).abs() < 0.1));
                }
                "below" => {
                    let epoch = room.guest.wb.coord_epoch();
                    room.host.sel = (3, 0);
                    room.host.sel_end = room.host.sel;
                    room.host.ribbon_action("DeleteRow", &room.hc);
                    room.wait(|_, g| g.wb.coord_epoch() != epoch);
                }
                _ => {}
            }
            assert_eq!(title(&room.guest.wb, 1).as_deref(), Some("Jan"));
            let clear = case == "clear";
            room.click(if clear { "清除斜线表头" } else { "应用并替换原内容" });
            assert!(room.guest.dialogs.data.wps_data_dialog.is_none(), "{case}: {}", room.guest.status);
            assert_eq!(room.guest.undo.depth(), (1, 0), "{case}");
            let want = (!clear).then_some("Feb");
            room.wait(|h, g| [h, g].iter().all(|a| title(&a.wb, 1).as_deref() == want));
            let disk = room.save_and_reopen();
            for wb in [&room.host.wb, &room.guest.wb, &disk] {
                assert_eq!(title(wb, 1).as_deref(), want, "{case}");
                assert_eq!(wb.sheet(0).formula_of(0, 1), Some("=6+5"));
                assert_eq!(wb.sheet(0).formula_of(2, 1), Some("=9+8"));
                if clear {
                    assert_eq!(wb.sheet(0).value(1, 1), Value::Empty);
                }
            }
            room.finish();
        }
    }

    fn moved_target(env: &TestEnv, case: &str, insert: bool, clear: bool) {
        let mut room = Room::new(env, case, clear);
        room.draft();
        let epoch = room.guest.wb.coord_epoch();
        let new_row = if insert { 2 } else { 0 };
        let moved_formula = if insert { "=6+5" } else { "=9+8" };
        room.host.sel = (0, 0);
        room.host.sel_end = room.host.sel;
        room.host.ribbon_action(if insert { "InsertRow" } else { "DeleteRow" }, &room.hc);
        room.wait(|h, g| g.wb.coord_epoch() != epoch && [h, g].iter().all(|a| {
            title(&a.wb, new_row).as_deref() == Some("Jan")
        }));
        let untouched = |wb: &Workbook| {
            if clear {
                assert_eq!(title(wb, 1).as_deref(), Some("March"), "{case}: cleared the neighbour");
            } else {
                assert_eq!(wb.sheet(0).formula_of(1, 1), Some(moved_formula), "{case}: B2");
                assert_eq!(wb.sheet(0).value(1, 1), Value::Number(if insert { 11. } else { 17. }));
                assert!(title(wb, 1).is_none());
                if insert {
                    assert_eq!(wb.sheet(0).formula_of(3, 1), Some("=9+8"));
                }
            }
        };
        untouched(&room.host.wb);
        untouched(&room.guest.wb);
        assert_eq!(room.guest.undo.depth(), (0, 0));
        let out = room.frame(false, vec![]);
        assert!(point(&out, "Feb").is_some(), "lost the original draft on incoming change");
        // The edit changed Jan to Feb. An existing title or a new formula
        // at the anchor requires an explicit replacement action.
        let button = if clear { "清除斜线表头" } else { "应用并替换原内容" };
        room.click(button);
        untouched(&room.guest.wb);
        // Either a proven mapping changed the intended header, or the dialog
        // explicitly refused the stale target and kept the editable text.
        let want = if room.guest.dialogs.data.wps_data_dialog.is_some() {
            let out = room.frame(false, vec![]);
            assert!(point(&out, "Feb").is_some());
            assert!(
                point(&out, "无法应用斜线表头").is_some()
                    || room.guest.status.contains("重新打开")
                    || room.guest.status.contains("重新选择"),
                "expected explicit stale-target feedback, got {}", room.guest.status
            );
            assert_eq!(room.guest.undo.depth(), (0, 0));
            assert!(room.guest.doc.collab.outbox.is_empty());
            Some("Jan")
        } else {
            assert_eq!(room.guest.undo.depth(), (1, 0));
            (!clear).then_some("Feb")
        };
        assert_eq!(title(&room.guest.wb, new_row).as_deref(), want);
        room.wait(|h, _| title(&h.wb, new_row).as_deref() == want);
        untouched(&room.host.wb);
        let disk = room.save_and_reopen();
        for wb in [&room.host.wb, &room.guest.wb, &disk] {
            untouched(wb);
            assert_eq!(title(wb, new_row).as_deref(), want, "{case}");
        }
        room.finish();
    }

    #[test]
    fn diagonal_apply_after_peer_delete_keeps_the_formula_that_moved_into_b2() {
        let env = TestEnv::new("diagonal-delete");
        moved_target(&env, "delete", false, false);
    }

    #[test]
    fn diagonal_apply_after_peer_insert_keeps_the_formula_that_moved_into_b2() {
        let env = TestEnv::new("diagonal-insert");
        moved_target(&env, "insert", true, false);
    }

    #[test]
    fn diagonal_clear_after_peer_delete_cannot_remove_a_different_title() {
        let env = TestEnv::new("diagonal-clear-other");
        moved_target(&env, "clear-other", false, true);
    }
}

#[cfg(test)]
mod proof_receipt_tests {
    use super::*;
    use crate::test_env::TestEnv;
    use egui::{Context, Event as E, Key as K, Modifiers as M, PointerButton, Pos2};
    use std::path::PathBuf;
    fn step(a: &mut SheetApp, ctx: &Context, events: Vec<E>) -> egui::FullOutput {
        let mut f = eframe::Frame::_new_kittest();
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                E::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        ctx.run(
            egui::RawInput {
                modifiers,
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(1540., 880.),
                )),
                ..Default::default()
            },
            |ctx| eframe::App::update(a, ctx, &mut f),
        )
    }
    fn pos(out: &egui::FullOutput, goal: &str) -> Option<Pos2> {
        fn find(s: &egui::Shape, k: &str) -> Option<Pos2> {
            match s {
                egui::Shape::Text(t) if t.galley.text() == k => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()).center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| find(s, k)),
                _ => None,
            }
        }
        out.shapes.iter().find_map(|s| find(&s.shape, goal))
    }
    struct Pair {
        h: Box<SheetApp>,
        g: Box<SheetApp>,
        hc: Context,
        gc: Context,
        key: String,
        file: PathBuf,
        hsave: bool,
        gsave: bool,
        greq: bool,
    }
    impl Pair {
        fn new(env: &TestEnv, key: &str) -> Self {
            let file = env.path(&format!("{key}.xlsx"));
            let mut w = Workbook::new_blank();
            let s = w.sheet_mut(0);
            s.set(0, 0, cell_text("保留Ａ"));
            s.set(1, 0, cell_text("修复Ｂ"));
            sheetcore::formula::recalc_all_force(&mut w);
            sheetcore::xlsx::save_atomic(&file, &w).unwrap();
            let wb = sheetcore::xlsx::load(&file).unwrap();
            let (mut h, mut g, _) = connect_room(wb, "trial.xlsx", Some(file.clone()));
            let hc = Context::default();
            let gc = Context::default();
            for (a, c) in [(&mut *h, &hc), (&mut *g, &gc)] {
                crate::install_fonts(c);
                a.app.autosave = false;
                a.app.prefs.autosave = false;
                a.app.prefs.autorecover = false;
                a.app.prefs.backup_enabled = false;
                a.doc.collab.auto_share = false;
                a.app.prefs.name_onboarded = true;
                a.app.prefs.user_name = a.app.my_name.clone();
                a.net.as_ref().unwrap().set_wake_ctx(c);
            }
            assert_eq!(h.wb.path.as_deref(), Some(file.as_path()));
            assert!(g.is_delegated_collab_client());
            let mut p = Self {
                h,
                g,
                hc,
                gc,
                key: key.into(),
                file,
                hsave: false,
                gsave: false,
                greq: false,
            };
            p.wait(
                |p| !p.h.doc.calc.deps_pending && !p.g.doc.calc.deps_pending && p.ready(),
                7000,
            );
            p.drain(8);
            p
        }
        fn ready(&self) -> bool {
            self.g.doc.collab.joined_doc
                && !self.g.doc.collab.in_snapshot
                && !self.g.doc.collab.room_lost
                && self.g.net.as_ref().is_some_and(|n| n.is_live())
        }
        fn frame(&mut self, on_host: bool, events: Vec<E>) -> egui::FullOutput {
            let out = if on_host {
                let _ = step(&mut self.g, &self.gc, vec![]);
                step(&mut self.h, &self.hc, events)
            } else {
                let _ = step(&mut self.h, &self.hc, vec![]);
                step(&mut self.g, &self.gc, events)
            };
            self.hsave |= self.h.has_pending_save();
            self.gsave |= self.g.has_pending_save();
            self.greq |= self.g.doc.collab.delegated_save_pending.is_some();
            out
        }
        fn drain(&mut self, count: usize) {
            for _ in 0..count {
                let _ = self.frame(false, vec![]);
                std::thread::sleep(Duration::from_millis(6));
            }
        }
        fn wait(&mut self, f: impl Fn(&Self) -> bool, ms: u64) {
            let start = Instant::now();
            while !f(self) {
                self.drain(1);
                if start.elapsed() > Duration::from_millis(ms) {
                    panic!("{} wait timeout", self.key);
                }
            }
        }
        fn choose(&mut self, on_host: bool, goal: &str) -> bool {
            self.drain(3);
            let out = self.frame(on_host, vec![]);
            let Some(p) = pos(&out, goal) else {
                return false;
            };
            let _ = self.frame(on_host, vec![E::PointerMoved(p)]);
            for pressed in [true, false] {
                let _ = self.frame(
                    on_host,
                    vec![
                        E::PointerMoved(p),
                        E::PointerButton {
                            pos: p,
                            button: PointerButton::Primary,
                            pressed,
                            modifiers: M::NONE,
                        },
                    ],
                );
            }
            true
        }
        fn joined(&mut self) {
            self.wait(
                |p| {
                    p.ready()
                        && p.g.doc.collab.outbox.is_empty()
                        && p.g
                            .net
                            .as_ref()
                            .is_some_and(|n| !n.has_unconfirmed_guest_edits())
                },
                10000,
            );
            self.drain(16);
        }
        fn key(&mut self, on_host: bool, key: K, ctrl: bool) {
            for pressed in [true, false] {
                let modifiers = if ctrl { M::CTRL | M::COMMAND } else { M::NONE };
                let _ = self.frame(
                    on_host,
                    vec![E::Key {
                        key,
                        physical_key: Some(key),
                        pressed,
                        repeat: false,
                        modifiers,
                    }],
                );
            }
        }
        fn end(&mut self) {
            self.g.leave_session();
            self.h.leave_session();
        }
    }
    impl Pair {
        fn select(&mut self, host: bool, row: u32, col: u32) {
            let a = if host { &mut self.h } else { &mut self.g };
            a.sel = (row, col);
            a.sel_end = a.sel;
            self.drain(3);
        }
        fn action(&mut self, host: bool, command: &str) {
            if host {
                self.h.ribbon_action(command, &self.hc)
            } else {
                self.g.ribbon_action(command, &self.gc)
            }
            self.drain(5);
        }
        fn axis(&mut self, host: bool, cmd: &str, row: u32) {
            if !cmd.is_empty() {
                self.select(host, row, 0);
                self.action(host, cmd);
                self.joined();
                self.drain(8);
            }
        }
        fn viewer(&self, host: bool) -> &SheetApp {
            if host { &self.h } else { &self.g }
        }
    }

    #[test]
    fn peer_insert_cannot_redirect_proofing_to_another_full_width_letter() {
        use crate::i18n::pick;
        let env = TestEnv::new("proof-peer-insert");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        env.sc("SC_AUTO_SHARE", "0");
        for (key, host, op, row, one, explicit) in [
            ("peer", false, "InsertRow", 0, false, false),
            ("host", true, "InsertRow", 0, false, false),
            ("one", false, "InsertRow", 0, true, false),
            ("rescan", false, "InsertRow", 0, false, true),
            ("control", false, "", 0, false, false),
        ] {
            let mut p = Pair::new(&env, key);
            p.select(host, 1, 0);
            p.key(host, K::F7, false);
            p.drain(3);
            assert!(p.choose(host, pick("只查选区", "Selection only")));
            assert!(p.choose(host, pick("关闭", "Close")));
            p.drain(4);
            p.key(host, K::F7, false);
            p.drain(4);
            let review = &p.viewer(host).dialogs.review;
            assert!(review.proof_only_sel && review.proof_dlg);
            assert_eq!(review.proof_list.len(), 1);
            assert_eq!(review.proof_list[0].row, 1);
            p.axis(!host, op, row);
            let offset = u32::from(!op.is_empty());
            p.wait(
                |p| {
                    [&p.h, &p.g].iter().all(|a| {
                        a.wb.sheet(0).value(offset, 0) == Value::Text("保留Ａ".into())
                            && a.wb.sheet(0).value(offset + 1, 0) == Value::Text("修复Ｂ".into())
                    })
                },
                10000,
            );
            assert_eq!(p.viewer(host).sel, (offset + 1, 0));
            if explicit {
                if !p.viewer(host).dialogs.review.proof_dlg {
                    p.key(host, K::F7, false);
                }
                assert!(p.choose(host, pick("重新检查", "Recheck")));
                p.drain(3);
            }
            let label = if one {
                pick("修正此单元格", "Fix Active Cell")
            } else {
                pick("修正全部", "Fix All")
            };
            let hit = p.choose(host, label);
            if explicit || op.is_empty() {
                assert!(hit);
            }
            p.joined();
            for a in [&p.h, &p.g] {
                assert_eq!(
                    a.wb.sheet(0).value(offset, 0),
                    Value::Text("保留Ａ".into()),
                    "{key}"
                );
            }
            if p.viewer(host).wb.sheet(0).value(offset + 1, 0) == Value::Text("修复Ｂ".into()) {
                assert!(!explicit && !op.is_empty(), "{key}");
                if !p.viewer(host).dialogs.review.proof_dlg {
                    p.key(host, K::F7, false);
                }
                assert!(p.choose(host, pick("重新检查", "Recheck")));
                assert!(p.choose(host, label));
                p.joined();
            }
            p.wait(
                |p| {
                    [&p.h, &p.g]
                        .iter()
                        .all(|a| a.wb.sheet(0).value(offset + 1, 0) == Value::Text("修复B".into()))
                },
                10000,
            );
            if p.viewer(host).dialogs.review.proof_dlg {
                assert!(p.choose(host, pick("关闭", "Close")));
                p.drain(4);
            }
            p.key(true, K::S, true);
            p.drain(8);
            p.wait(
                |p| !p.h.has_pending_save() && !p.g.has_pending_save() && !p.h.wb.dirty,
                18000,
            );
            let disk = sheetcore::xlsx::load(&p.file).unwrap();
            for w in [&p.h.wb, &p.g.wb, &disk] {
                if offset == 1 {
                    assert_eq!(w.sheet(0).value(0, 0), Value::Empty);
                }
                assert_eq!(
                    w.sheet(0).value(offset, 0),
                    Value::Text("保留Ａ".into()),
                    "{key}"
                );
                assert_eq!(
                    w.sheet(0).value(offset + 1, 0),
                    Value::Text("修复B".into()),
                    "{key}"
                );
            }
            p.end();
        }
    }
}

/// Every visible text of one full frame.
fn frame_texts(app: &mut SheetApp, ctx: &egui::Context, time: f64, events: Vec<egui::Event>) -> Vec<(String, egui::Pos2)> {
    fn visit(s: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
        match s {
            egui::Shape::Text(t) => out.push((
                t.galley.text().to_string(),
                egui::Rect::from_min_size(t.pos, t.galley.size()).center(),
            )),
            egui::Shape::Vec(v) => v.iter().for_each(|s| visit(s, out)),
            _ => {}
        }
    }
    let mut frame = eframe::Frame::_new_kittest();
    let out = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1800., 900.))),
            time: Some(time),
            events,
            ..Default::default()
        },
        |ctx| eframe::App::update(app, ctx, &mut frame),
    );
    let mut texts = Vec::new();
    out.shapes.iter().for_each(|s| visit(&s.shape, &mut texts));
    texts
}

#[test]
fn m314x_host_save_hints_do_not_cover_what_the_guest_is_still_typing() {
    let env = crate::test_env::TestEnv::new("m314x-guest-draft");
    env.sc("SC_AUTO_SHARE", "0");
    crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
    for shared in [true, false] {
        let path = env.path(&format!("ledger-{shared}.xlsx"));
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, cell_num(10.));
        wb.sheets[0].set(1, 1, cell_num(2.));
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let wb = sheetcore::xlsx::load(&path).unwrap();
        let (mut host, mut guest, _) = connect_room(wb, "guest.xlsx", shared.then(|| path.clone()));
        for a in [&mut host, &mut guest] {
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            a.app.prefs.name_onboarded = true;
        }
        assert_eq!(guest.is_delegated_collab_client(), shared);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let pill = |g: &mut SheetApp, t: f64| {
            frame_texts(g, &ctx, t, vec![]);
            frame_texts(g, &ctx, t + 0.1, vec![]).into_iter().map(|x| x.0).collect::<Vec<_>>()
        };
        guest.sel = (0, 0);
        guest.sel_end = (0, 0);
        guest.begin_edit(Some("11".into()));
        assert!(guest.commit_edit(None));
        poll_until(&mut [&mut host, &mut guest], 8000, "A1 reaches the host", |p| {
            p[0].wb.sheet(0).value(0, 0) == Value::Number(11.) && p[1].host_receipt_covers_workbook()
        });
        guest.sel = (1, 1);
        guest.sel_end = (1, 1);
        guest.begin_edit(Some("=3+4".into()));
        assert!(guest.editing.is_some());
        assert!(guest.request_host_save(), "{}", guest.status);
        assert_eq!(guest.status, "已请求主持人保存已提交的内容，正在输入的内容不会写入");
        poll_until(&mut [&mut host, &mut guest], 8000, "host saves", |p| {
            p[1].doc.collab.delegated_save_pending.is_none() && !p[0].has_pending_save()
        });
        assert_eq!(guest.status, "主持人已保存已提交的内容，正在输入的内容还没有保存");
        let disk = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!((disk.sheet(0).value(0, 0), disk.sheet(0).value(1, 1)), (Value::Number(11.), Value::Number(2.)));
        assert_eq!(guest.editing.as_ref().unwrap().buf, "=3+4");
        let texts = pill(&mut guest, 1.);
        assert!(texts.iter().any(|t| t == "编辑中 · 仅保存已提交的内容"), "{shared}: {texts:?}");
        assert!(!texts.iter().any(|t| t.starts_with("已同步 · 主持人已保存")), "{shared}: {texts:?}");
        // Committed: the ordinary hints are back and the next host save writes the value.
        assert!(guest.commit_edit(None));
        poll_until(&mut [&mut host, &mut guest], 8000, "B2 reaches the host", |p| {
            p[0].wb.sheet(0).value(1, 1) == Value::Number(7.) && p[1].host_receipt_covers_workbook()
        });
        assert!(guest.request_host_save(), "{}", guest.status);
        assert_eq!(guest.status, "已向主持人发送保存请求…");
        poll_until(&mut [&mut host, &mut guest], 8000, "host saves again", |p| {
            p[1].doc.collab.delegated_save_pending.is_none() && !p[0].has_pending_save()
        });
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(1, 1), Value::Number(7.));
        let texts = pill(&mut guest, 2.);
        assert!(!texts.iter().any(|t| t.contains("仅保存已提交")), "{shared}: {texts:?}");
    }
}

#[test]
fn m314x_disconnected_hint_never_claims_unsaved_edits_are_saved() {
    let env = crate::test_env::TestEnv::new("m314x-room-lost");
    env.sc("SC_AUTO_SHARE", "0");
    crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
    for dirty in [true, false] {
        let mut app = make_app(Workbook::new_blank(), "Guest");
        app.app.autosave = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.name_onboarded = true;
        app.wb.sheets[0].set(0, 0, cell_num(9.));
        app.wb.dirty = dirty;
        app.doc.collab.auto_share = false;
        app.doc.collab.room_lost = true;
        app.doc.collab.joined_doc = true;
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        for i in 0..6 {
            frame_texts(&mut app, &ctx, 1. + f64::from(i) * 0.1, vec![]);
        }
        let texts = frame_texts(&mut app, &ctx, 2., vec![]);
        let at = texts.iter().find(|(t, p)| t.contains("断开") && p.y < 90.).unwrap_or_else(|| panic!("{texts:?}")).1;
        frame_texts(&mut app, &ctx, 2.1, vec![egui::Event::PointerMoved(at)]);
        for i in 0..15 {
            frame_texts(&mut app, &ctx, 2.2 + f64::from(i) * 0.1, vec![]);
        }
        let hint: Vec<_> = frame_texts(&mut app, &ctx, 3.9, vec![]).into_iter().map(|t| t.0.replace('\n', "")).filter(|t| t.contains("协作连接已断开")).collect();
        assert_eq!(hint.len(), 1, "{hint:?}");
        assert!(!hint[0].contains("仅在本地保存"), "{hint:?}");
        assert_eq!(hint[0].contains("还没有保存到文件"), dirty, "{hint:?}");
    }
}

#[path = "takeover_settings_tests.rs"]
mod takeover_settings_tests;
