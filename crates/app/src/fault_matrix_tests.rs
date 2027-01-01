#![cfg(test)]
//! One isolated room per run. Real app controllers, loopback TCP and XLSX files.
//! Only the network/heartbeat of the failed host is stopped, never the test process.
use super::*;
use sheetcore::structural::Structural;
use sheetcore::tx::{CellBatchIntent, CellWrite};
use std::path::Path;

fn open(path: &Path, index: usize) -> Box<SheetApp> {
    let mut p = app();
    p.app.my_name = format!("editor-{index}");
    p.workspace.has_open_workbook = true;
    p.workspace.show_start = false;
    p.app.autosave = false;
    p.wb = sheetcore::xlsx::load(path).unwrap();
    p.doc.calc.deps = sheetcore::formula::deps::Deps::build(&p.wb).into();
    p.doc.calc.deps_built = true;
    p.try_auto_join();
    p
}

fn host(p: &SheetApp) -> bool {
    p.net.as_ref().is_some_and(|n| n.hosting)
}

fn joined(peers: &[Box<SheetApp>], room: &str) -> bool {
    peers.iter().filter(|p| host(p)).count() == 1
        && peers.iter().all(|p| {
            p.net.as_ref().is_some_and(|n| {
                if n.hosting {
                    n.session_id == room && n.host_peer_count() == Some(peers.len() as u32)
                } else {
                    n.is_live()
                        && n.connected_room_id() == room
                        && p.doc.collab.joined_doc
                        && !p.doc.collab.room_lost
                        && !p.doc.collab.in_snapshot
                        && p.doc.collab.shift_intro.room_id == room
                }
            })
        })
}

fn poll(peers: &mut [Box<SheetApp>], ctx: &egui::Context, monitor: bool) {
    for p in peers {
        p.poll_net();
        p.drain_collab_outbox_frame();
        p.sync_history();
        p.sync_coord_epoch_side_effects();
        p.poll_audit_async();
        p.poll_silent_recalc();
        p.start_silent_recalc(ctx);
        p.poll_save();
        if p.app.backup_center.is_busy() {
            p.tick_backup_center(ctx);
        }
        if monitor {
            p.tick_session_monitor(ctx);
        }
    }
}

fn wait(
    peers: &mut [Box<SheetApp>],
    ctx: &egui::Context,
    phase: &str,
    mut condition: impl FnMut(&mut [Box<SheetApp>]) -> bool,
) {
    let t = Instant::now();
    loop {
        poll(peers, ctx, !matches!(phase, "disconnect" | "reconnect"));
        assert!(
            peers.iter().filter(|p| host(p)).count() <= 1,
            "multiple hosts at {phase}"
        );
        if condition(peers) {
            eprintln!(
                "MATRIX phase={phase} clients={} ms={}",
                peers.len(),
                t.elapsed().as_millis()
            );
            return;
        }
        if t.elapsed() > Duration::from_secs(35) {
            for p in peers.iter() {
                let c = &p.doc.collab;
                eprintln!(
                    "{} host={} joined={} snapshot={} lost={} dirty={} saving={} backup={} live={} marker={:?} A1={:?} B1={:?} status={}",
                    p.app.my_name,
                    host(p),
                    c.joined_doc,
                    c.in_snapshot,
                    c.room_lost,
                    p.wb.dirty,
                    p.tasks.saving.is_some(),
                    p.app.backup_center.is_busy(),
                    p.net.as_ref().is_some_and(|n| n.is_live()),
                    p.wb.sheet(0).value(2, 0),
                    p.wb.sheet(0).value(0, 0),
                    p.wb.sheet(0).value(0, 1),
                    p.status
                );
            }
            panic!("timeout at {phase}");
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn write(p: &mut SheetApp, row: u32, col: u32, value: i32) {
    let cell = Cell {
        value: Value::Number(value as f64),
        formula: None,
    };
    let intent = CellBatchIntent::new(0, vec![CellWrite::cell(row, col, cell)]);
    let edit = p
        .execute_cell_batch_edit(intent, "matrix input", (0, row, col))
        .unwrap();
    assert_ne!(edit.entry_id, 0);
}

fn cell(wb: &Workbook, row: u32, col: u32, value: i32) -> bool {
    wb.sheet(0).value(row, col) == Value::Number(value as f64)
        && wb.sheet(0).formula_of(row, col).is_none()
}

fn ledger(wb: &Workbook, expected: &[i32], shifted: bool, amount: i32) -> bool {
    let marker = if shifted { 2 } else { 1 };
    cell(wb, marker, 0, 1207)
        && wb.sheet(0).value(3 - marker, 0) == Value::Empty
        && cell(wb, 0, 0, amount)
        && wb.sheet(0).formula_of(0, 1) == Some("=A1*2")
        && wb.sheet(0).value(0, 1) == Value::Number((2 * amount) as f64)
        && expected
            .iter()
            .enumerate()
            .all(|(i, &v)| cell(wb, 0, i as u32 + 2, v))
}

// The save callback can enqueue a separate vault job. Give the UI its
// result before the host leaves, without adding vault time to the XLSX timer.
fn drain_backups(peers: &mut [Box<SheetApp>], ctx: &egui::Context) {
    wait(peers, ctx, "backup_drained", |ps| {
        ps.iter().all(|p| !p.app.backup_center.is_busy())
    });
}

fn autosave(
    peers: &mut [Box<SheetApp>],
    ctx: &egui::Context,
    path: &Path,
    expected: &[i32],
    amount: i32,
) {
    let h = peers.iter().position(|p| host(p)).unwrap();
    assert!(peers[h].wb.dirty);
    assert!(peers[h].net.as_ref().unwrap().set_room_autosave(true));
    let mut started = false;
    wait(peers, ctx, "autosave", |ps| {
        ps[h].tick_autosave(None);
        started |= ps[h].tasks.saving.is_some();
        assert!(ps.iter().all(|p| host(p) || p.tasks.saving.is_none()));
        started && ps.iter().all(|p| !p.wb.dirty && p.tasks.saving.is_none())
    });
    assert!(peers[h].net.as_ref().unwrap().set_room_autosave(false));
    drain_backups(peers, ctx);
    let disk = sheetcore::xlsx::load(path).unwrap();
    assert_eq!(disk.sheet(0).freeze, Some((2, 1)));
    assert_eq!(
        session_lock::read(path).unwrap().session,
        peers[h].net.as_ref().unwrap().session_id
    );
    for p in peers.iter() {
        assert_eq!(
            p.wb.package_digest_for_current_path(),
            disk.package_digest_for_current_path(),
            "wrong saved revision on {}",
            p.app.my_name
        );
    }
    assert!(
        ledger(&disk, expected, true, amount),
        "disk mismatch after autosave {amount}"
    );
}

fn crash(p: &mut SheetApp, path: &Path) {
    assert!(p.tasks.saving.is_none());
    let lock = session_lock::lock_path(path);
    let elect = session_lock::elect_path(path);
    let before = std::fs::read(&lock).unwrap();
    let election = std::fs::read(&elect).ok();
    p.stop_host_heartbeat();
    p.net.take().unwrap().shutdown();
    session_lock::ensure_sidecar_dir(path).unwrap();
    std::fs::write(lock, before).unwrap();
    if let Some(bytes) = election {
        std::fs::write(elect, bytes).unwrap();
    }
    assert!(session_lock::is_fresh(&session_lock::read(path).unwrap()));
}

fn scenario(count: usize) {
    let env = crate::test_env::TestEnv::new("shared-fault-matrix");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("room/ledger.xlsx");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut initial = book(10.);
    initial.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(20.),
            formula: Some("=A1*2".into()),
        },
    );
    initial.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(1207.),
            formula: None,
        },
    );
    sheetcore::xlsx::save_atomic(&path, &initial).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let ctx = egui::Context::default();
    let start = Instant::now();
    let mut peers = Vec::with_capacity(count);
    let mut seed = 0x74c2u32;
    eprintln!("MATRIX start clients={count} seed={seed}");
    for i in 0..count {
        peers.push(open(&path, i));
        poll(&mut peers, &ctx, false);
    }
    let room = peers[0].net.as_ref().unwrap().session_id.clone();
    wait(&mut peers, &ctx, "join", |ps| joined(ps, &room));

    // Fixed-seed bursts. Each write owns a column so the expected values
    // are independent of delivery order. Do not wait between individual writes.
    let mut expected = vec![0; count * 8];
    for round in 0..8 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        for j in 0..count {
            let i = (seed as usize + j) % count;
            let key = round * count + i;
            expected[key] = (round * 1000 + i + 1) as i32;
            write(&mut peers[i], 0, key as u32 + 2, expected[key]);
        }
        poll(&mut peers, &ctx, false);
    }
    wait(&mut peers, &ctx, "burst", |ps| {
        ps.iter().all(|p| ledger(&p.wb, &expected, false, 10))
    });
    let last = count - 1;
    let net = peers[last].net.as_ref().unwrap();
    let old = net.outbox_session_id();
    net.disconnect_socket_for_test();
    wait(&mut peers, &ctx, "disconnect", |ps| {
        ps[last].doc.collab.room_lost && !ps[last].net.as_ref().unwrap().is_live()
    });
    write(&mut peers[0], 0, 0, 17);
    peers[0].structural(Structural::InsertRows { at: 1, n: 1 });
    assert!(!peers[last].net.as_ref().unwrap().is_live());
    wait(&mut peers, &ctx, "reconnect", |ps| {
        joined(ps, &room)
            && ps[last].net.as_ref().unwrap().outbox_session_id() != old
            && ps.iter().all(|p| ledger(&p.wb, &expected, true, 17))
    });
    for redo in [false, true] {
        peers[0].do_undo(redo);
        wait(&mut peers, &ctx, if redo { "redo" } else { "undo" }, |ps| {
            ps.iter().all(|p| ledger(&p.wb, &expected, redo, 17))
        });
    }
    peers[0].sel = (2, 1);
    peers[0].sel_end = peers[0].sel;
    peers[0].ribbon_action("FreezePanes", &ctx);
    wait(&mut peers, &ctx, "freeze", |ps| {
        ps.iter().all(|p| p.wb.sheet(0).freeze == Some((2, 1)))
    });
    autosave(&mut peers, &ctx, &path, &expected, 17);

    // Fail the host with a newer, replicated edit that isn't in the file.
    write(&mut peers[1], 0, 0, 23);
    let acknowledged = peers[1]
        .doc
        .collab
        .peer
        .as_ref()
        .unwrap()
        .cells
        .get(&(0, 0, 0))
        .unwrap()
        .ts;
    wait(&mut peers, &ctx, "replicated", |ps| {
        ps[1].net.as_ref().unwrap().acked_op_ts() >= acknowledged
            && ps.iter().all(|p| {
                ledger(&p.wb, &expected, true, 23)
                    && (host(p) || !p.net.as_ref().unwrap().has_unconfirmed_guest_edits())
            })
    });
    assert!(ledger(
        &sheetcore::xlsx::load(&path).unwrap(),
        &expected,
        true,
        17
    ));
    let mut failed = peers.remove(0);
    crash(&mut failed, &path);
    assert_eq!(session_lock::read(&path).unwrap().session, room);
    wait(&mut peers, &ctx, "takeover", |ps| {
        let Some(n) = ps.iter().find(|p| host(p)).and_then(|p| p.net.as_ref()) else {
            return false;
        };
        n.session_id != room && joined(ps, &n.session_id)
    });
    let successor = session_lock::read(&path).unwrap().session;
    assert!(joined(&peers, &successor));
    assert!(peers.iter().all(|p| ledger(&p.wb, &expected, true, 23)));
    peers.push(open(&path, count));
    wait(&mut peers, &ctx, "late_join", |ps| {
        joined(ps, &successor) && ps.iter().all(|p| ledger(&p.wb, &expected, true, 23))
    });
    write(&mut peers[last], 0, 0, 31);
    wait(&mut peers, &ctx, "late_edit", |ps| {
        ps.iter().all(|p| ledger(&p.wb, &expected, true, 31))
    });
    autosave(&mut peers, &ctx, &path, &expected, 31);
    assert!(joined(&peers, &successor));
    for p in peers.iter_mut().filter(|p| !host(p)) {
        p.leave_session();
    }
    peers.iter_mut().find(|p| host(p)).unwrap().leave_session();
    drop(peers);
    drop(failed);
    drop(ctx);
    drop(env);
    eprintln!(
        "MATRIX scenario_done clients={count} burst={} ms={}",
        count * 8,
        start.elapsed().as_millis()
    );
}

#[test]
fn host_save_during_guest_edit_advances_only_after_covering_receipt() {
    let env = crate::test_env::TestEnv::new("shared-save-during-guest-edit");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("room/concurrent.xlsx");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    sheetcore::xlsx::save_atomic(&path, &book(10.)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let ctx = egui::Context::default();
    let mut peers = vec![open(&path, 0), open(&path, 1)];
    let room = peers[0].net.as_ref().unwrap().session_id.clone();
    wait(&mut peers, &ctx, "join", |ps| joined(ps, &room));
    let original = peers[1].wb.package_digest_for_current_path().unwrap();
    write(&mut peers[0], 0, 0, 17);
    wait(&mut peers, &ctx, "first_edit", |ps| {
        cell(&ps[1].wb, 0, 0, 17)
    });

    // Hold the guest's UI queue until it has made a newer edit. The first
    // receipt may link two disk versions, but cannot acknowledge this edit.
    assert!(peers[0].net.as_ref().unwrap().set_room_autosave(true));
    wait(&mut peers[..1], &ctx, "first_save", |ps| {
        ps[0].tick_autosave(None);
        !ps[0].wb.dirty && ps[0].tasks.saving.is_none()
    });
    let first = peers[0].wb.package_digest_for_current_path().unwrap();
    assert_ne!(original, first);
    write(&mut peers[1], 0, 1, 23);
    wait(&mut peers, &ctx, "partial_receipt", |ps| {
        ps[1].doc.collab.pending_ooxml.is_some() && cell(&ps[0].wb, 0, 1, 23)
    });
    assert!(peers[1].wb.dirty);
    assert_eq!(
        peers[1].wb.package_digest_for_current_path(),
        Some(original)
    );
    wait(&mut peers, &ctx, "covering_receipt", |ps| {
        ps[0].tick_autosave(None);
        ps.iter().all(|p| !p.wb.dirty && p.tasks.saving.is_none())
    });
    drain_backups(&mut peers, &ctx);
    let disk = sheetcore::xlsx::load(&path).unwrap();
    assert!(cell(&disk, 0, 0, 17) && cell(&disk, 0, 1, 23));
    assert!(peers[1].doc.collab.pending_ooxml.is_none());
    assert_eq!(
        peers[1].wb.package_digest_for_current_path(),
        disk.package_digest_for_current_path()
    );
    peers[1].leave_session();
    peers[0].leave_session();
}

/// 主持人在别人的修改落盘前掉线，之后没有人再编辑。接任者要自己把这笔修改存进文件，
/// 不能等到下一次输入。
#[test]
fn successor_autosaves_a_replicated_edit_without_any_further_input() {
    let env = crate::test_env::TestEnv::new("shared-idle-successor");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("room/idle.xlsx");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    sheetcore::xlsx::save_atomic(&path, &book(10.)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let ctx = egui::Context::default();
    let mut peers: Vec<_> = (0..3).map(|i| open(&path, i)).collect();
    let room = peers[0].net.as_ref().unwrap().session_id.clone();
    wait(&mut peers, &ctx, "join", |ps| joined(ps, &room));

    write(&mut peers[1], 0, 0, 23);
    wait(&mut peers, &ctx, "replicated", |ps| {
        ps.iter().all(|p| {
            cell(&p.wb, 0, 0, 23)
                && (host(p) || !p.net.as_ref().unwrap().has_unconfirmed_guest_edits())
        })
    });
    assert!(cell(&sheetcore::xlsx::load(&path).unwrap(), 0, 0, 10));
    let mut failed = peers.remove(0);
    crash(&mut failed, &path);
    wait(&mut peers, &ctx, "takeover", |ps| {
        let Some(n) = ps.iter().find(|p| host(p)).and_then(|p| p.net.as_ref()) else {
            return false;
        };
        n.session_id != room && joined(ps, &n.session_id)
    });

    // Nobody types from here on. Only the successor's own timer may write the file.
    let successor = peers.iter().find(|p| host(p)).unwrap();
    assert!(successor.net.as_ref().unwrap().set_room_autosave(true));
    let mut started = false;
    wait(&mut peers, &ctx, "idle_autosave", |ps| {
        for p in ps.iter_mut() {
            p.tick_autosave(None);
            assert!(host(p) || p.tasks.saving.is_none(), "a guest wrote the shared file");
        }
        started |= ps.iter().any(|p| p.tasks.saving.is_some());
        started && ps.iter().all(|p| !p.wb.dirty && p.tasks.saving.is_none())
    });
    drain_backups(&mut peers, &ctx);
    let disk = sheetcore::xlsx::load(&path).unwrap();
    assert!(cell(&disk, 0, 0, 23));
    for p in &peers {
        assert!(cell(&p.wb, 0, 0, 23));
        assert_eq!(
            p.wb.package_digest_for_current_path(),
            disk.package_digest_for_current_path()
        );
    }
    for p in peers.iter_mut().filter(|p| !host(p)) {
        p.leave_session();
    }
    peers.iter_mut().find(|p| host(p)).unwrap().leave_session();
}

#[test]
fn faults_07() {
    scenario(7);
}

#[test]
fn faults_17() {
    scenario(17);
}

#[test]
fn faults_29() {
    scenario(29);
}
