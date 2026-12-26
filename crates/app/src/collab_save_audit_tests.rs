//! Saving in a shared room when edits are refused or the host changes.
use super::*;
use sheetcore::model::Cell;
use sheetcore::{Value, Workbook};
use std::time::{Duration, Instant};
use crate::document_tests::{app, book};
use crate::document_tests::sharing_fixes_tests::connect_shared_drive_delegated_pair;
use crate::document_tasks::{SavePhaseHookPoint, lock_save_phase_hook_for_test, set_save_phase_hook};

fn type_cell(app: &mut SheetApp, r: u32, c: u32, text: &str) {
    app.sel = (r, c);
    app.sel_end = (r, c);
    app.begin_edit(Some(text.into()));
    assert!(app.commit_edit(None), "{}", app.status);
}

fn frame(apps: &mut [&mut SheetApp]) {
    for p in apps.iter_mut() {
        p.poll_net();
        p.drain_collab_outbox_frame();
        p.sync_history();
        p.poll_save();
    }
}

fn frames_until(apps: &mut [&mut SheetApp], secs: u64, mut done: impl FnMut(&[&mut SheetApp]) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done(apps) {
        if Instant::now() > deadline {
            return false;
        }
        frame(apps);
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

fn state(a: &SheetApp) -> String {
    format!(
        "dirty={} waiting={} covers={} unconfirmed={} clock={:?} status={}",
        a.wb.dirty,
        a.doc.collab.delegated_save_pending.is_some(),
        a.host_receipt_covers_workbook(),
        a.net.as_ref().is_some_and(|n| n.has_unconfirmed_guest_edits()),
        a.doc.collab.peer.as_ref().map(|p| p.clock),
        a.status
    )
}

/// The host starts typing in D4, and the guest changes D4 before it hears of that.
fn refused_guest_edit(tag: &str, change: impl FnOnce(&mut SheetApp)) {
    let env = crate::test_env::TestEnv::new(tag);
    let (path, mut host, mut guest) = connect_shared_drive_delegated_pair(&env, "refused.xlsx", book(1.0));
    type_cell(&mut guest, 0, 0, "7");
    assert!(frames_until(&mut [&mut host, &mut guest], 8, |a| a[0].wb.sheet(0).value(0, 0) == Value::Number(7.0)));
    host.sel = (3, 3);
    host.sel_end = (3, 3);
    host.begin_edit(Some("5".into()));
    assert!(frames_until(&mut [&mut host], 1, |a| a[0].doc.collab.my_lock.is_some()));
    change(&mut guest);
    let _ = guest.drain_collab_outbox_frame();
    std::thread::sleep(Duration::from_millis(300));
    for _ in 0..60 {
        frame(&mut [&mut host, &mut guest]);
        std::thread::sleep(Duration::from_millis(5));
    }
    host.cancel_edit();
    let refused = state(&guest);
    assert!(!guest.wb.styles.get(guest.wb.sheet(0).style_of(3, 3)).bold, "{refused}");
    assert_eq!(guest.wb.sheet(0).value(3, 3), Value::Empty, "{refused}");
    guest.save(false);
    let saved = frames_until(&mut [&mut host, &mut guest], 6, |a| !a[1].wb.dirty && a[1].doc.collab.delegated_save_pending.is_none());
    assert!(saved, "after the refusal: {refused}\nafter saving: {}\nhost: {}", state(&guest), state(&host));
    // An accepted edit afterwards can be saved too.
    type_cell(&mut guest, 5, 0, "8");
    guest.save(false);
    let saved = frames_until(&mut [&mut host, &mut guest], 6, |a| !a[1].wb.dirty && a[1].doc.collab.delegated_save_pending.is_none());
    assert!(saved, "after another edit: {}", state(&guest));
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(5, 0), Value::Number(8.0));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn guest_can_save_after_the_host_refused_its_format() {
    refused_guest_edit("save-refused-format", |g| {
        g.sel = (3, 3);
        g.sel_end = (3, 3);
        assert!(g.apply_style_xy(|st, _, _| st.bold = true));
    });
}

#[test]
fn guest_can_save_after_the_host_refused_its_merge() {
    refused_guest_edit("save-refused-merge", |g| {
        g.sel = (3, 3);
        g.sel_end = (3, 4);
        g.toggle_merge(true);
    });
}

#[test]
fn guest_can_save_after_the_host_refused_its_cell() {
    refused_guest_edit("save-refused-cell", |g| type_cell(g, 3, 3, "99"));
}

#[test]
fn guest_save_waits_for_edits_that_arrive_right_behind_it() {
    let env = crate::test_env::TestEnv::new("save-behind-edits");
    let (path, mut host, mut guest) = connect_shared_drive_delegated_pair(&env, "behind.xlsx", book(1.0));
    type_cell(&mut guest, 0, 0, "7");
    guest.save(false);
    // Another edit reaches the host before its next frame.
    std::thread::sleep(Duration::from_millis(150));
    type_cell(&mut guest, 1, 0, "8");
    let _ = guest.drain_collab_outbox_frame();
    std::thread::sleep(Duration::from_millis(300));
    let saved = frames_until(&mut [&mut host, &mut guest], 6, |a| !a[1].wb.dirty);
    assert!(saved, "{}", state(&guest));
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(1, 0), Value::Number(8.0));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn next_host_can_save_when_the_last_save_finished_after_the_room_closed() {
    room_closes_during_a_save("save-finishes-after-leave", false);
}

#[test]
fn next_host_can_save_when_the_last_host_switched_tabs_after_closing_the_room() {
    room_closes_during_a_save("save-finishes-after-leave-tab", true);
}

fn room_closes_during_a_save(tag: &str, switch_tab: bool) {
    let env = crate::test_env::TestEnv::new(tag);
    let (path, mut host, mut guest) = connect_shared_drive_delegated_pair(&env, "late.xlsx", book(1.0));
    let before = host.wb.package_digest_for_current_path();
    type_cell(&mut host, 0, 0, "17");
    assert!(frames_until(&mut [&mut host, &mut guest], 8, |a| a[1].wb.sheet(0).value(0, 0) == Value::Number(17.0)));
    // The room closes while the save is being written.
    host.save(false);
    assert!(host.tasks.saving.is_some());
    host.leave_session_when_saved();
    if switch_tab {
        host.workspace.has_open_workbook = true;
        host.open_in_new_tab(std::path::PathBuf::new());
        assert_eq!(host.workspace.tabs.len(), 2);
        let ctx = egui::Context::default();
        let shared = |a: &SheetApp| matches!(&a.workspace.tabs[0], TabSlot::Parked(d) if d.core.net.is_some());
        assert!(shared(&host));
        let deadline = Instant::now() + Duration::from_secs(8);
        while shared(&host) {
            assert!(Instant::now() < deadline, "still shared from the background tab");
            host.poll_net_frame(&ctx);
            host.poll_save();
            std::thread::sleep(Duration::from_millis(5));
        }
        host.switch_tab(0);
    }
    assert!(frames_until(&mut [&mut host], 8, |a| a[0].tasks.saving.is_none() && a[0].net.is_none()));
    assert_ne!(host.wb.package_digest_for_current_path(), before);
    assert!(frames_until(&mut [&mut guest], 8, |a| a[0].doc.collab.room_lost));
    guest.promote_to_host();
    assert!(guest.net.as_ref().is_some_and(|n| n.hosting), "{}", guest.status);
    type_cell(&mut guest, 0, 1, "23");
    guest.save(false);
    let saved = frames_until(&mut [&mut guest], 8, |a| a[0].tasks.saving.is_none() && !a[0].wb.dirty);
    assert!(saved, "{} notice={:?}", state(&guest), guest.doc.load.notice);
    let disk = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!((disk.sheet(0).value(0, 0), disk.sheet(0).value(0, 1)), (Value::Number(17.0), Value::Number(23.0)));
    guest.leave_session();
}

#[test]
fn losing_host_keeps_edits_whose_save_is_still_running() {
    let _hook = lock_save_phase_hook_for_test();
    let env = crate::test_env::TestEnv::new("save-running-demoted");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("demoted.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(100.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let mut winner = app();
    winner.app.my_name = "甲".into();
    winner.workspace.show_start = false;
    winner.wb = sheetcore::xlsx::load(&path).unwrap();
    winner.start_host_auto(&path);
    let card = session_lock::read(&path).unwrap();

    let mut loser = app();
    loser.workspace.show_start = false;
    loser.workspace.has_open_workbook = true;
    loser.app.my_name = "乙".into();
    loser.wb = sheetcore::xlsx::load(&path).unwrap();
    loser.doc.collab.wb_base_hash = loser.wb.package_digest_for_current_path().map(hex::encode).unwrap();
    loser.doc.collab.auto_share = true;
    let (net, _) = net::host_for_test(9, "乙", "demoted.xlsx", "pw");
    loser.net = Some(net);
    let mut peer = sheetcore::sync::Peer::new(9);
    peer.seed_workbook(&loser.wb);
    loser.doc.collab.peer = Some(peer);
    loser.doc.collab.joined_doc = true;
    type_cell(&mut loser, 0, 0, "987");
    assert!(loser.wb.dirty);

    let (go, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    set_save_phase_hook(Some(std::sync::Arc::new(move |point, _| {
        if point == SavePhaseHookPoint::AfterInSaveRecalc {
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
        }
    })));
    loser.save(false);
    let running = loser.tasks.saving.is_some();
    loser.demote_conflicting_host(crate::collaboration::HostDemotion::Conflict(&card));
    let _ = frames_until(&mut [&mut winner, &mut loser], 3, |a| a[1].wb.sheet(0).value(0, 0) == Value::Number(100.0));
    drop(go);
    let _ = frames_until(&mut [&mut winner, &mut loser], 8, |a| a[1].tasks.saving.is_none());
    set_save_phase_hook(None);
    assert!(running, "{}", loser.status);
    assert_eq!(loser.wb.sheet(0).value(0, 0), Value::Number(987.0), "{} winner has {:?}", state(&loser), winner.wb.sheet(0).value(0, 0));
    assert!(loser.wb.dirty || sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0) == Value::Number(987.0));
    winner.leave_session();
}

fn sheets_text(wb: &Workbook) -> Vec<String> {
    let mut out: Vec<String> = wb
        .sheets
        .iter()
        .flat_map(|s| s.iter().map(move |(at, c)| format!("{} {at:?} {}", s.name, c.value.display())))
        .collect();
    out.sort();
    out
}

/// The guest types into B5 and its edit is on the way while `change` is taking effect.
fn edit_crossing_a_room_change(tag: &str, kept_by_change: bool, change: impl FnOnce(&mut SheetApp)) {
    let env = crate::test_env::TestEnv::new(tag);
    let mut wb = book(1.0);
    for r in 0..12 {
        wb.sheets[0].set(r, 1, Cell { value: Value::Number(f64::from(100 + r)), formula: None });
    }
    wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
    let (path, mut host, mut guest) = connect_shared_drive_delegated_pair(&env, "cross.xlsx", wb);
    change(&mut host);
    for _ in 0..40 {
        frame(&mut [&mut host]);
        std::thread::sleep(Duration::from_millis(5));
    }
    // The guest has not seen the change yet.
    type_cell(&mut guest, 4, 1, "987");
    let _ = guest.drain_collab_outbox_frame();
    std::thread::sleep(Duration::from_millis(200));
    let kept = |a: &SheetApp| sheets_text(&a.wb).iter().filter(|l| l.ends_with(" 987")).count();
    let edits = usize::from(kept_by_change);
    let settled = frames_until(&mut [&mut host, &mut guest], 6, |a| {
        sheets_text(&a[0].wb) == sheets_text(&a[1].wb) && kept(a[0]) == edits && a[1].doc.collab.outbox.is_empty()
    });
    assert!(settled, "host {:?} guest {:?}; {}", sheets_text(&host.wb), sheets_text(&guest.wb), state(&guest));
    let drafted = guest.doc.collab.cancelled_offline_drafts.len();
    guest.save(false);
    let saved = frames_until(&mut [&mut host, &mut guest], 6, |a| a.iter().all(|a| a.tasks.saving.is_none() && !a.wb.dirty));
    assert!(saved, "host {}; guest {}", state(&host), state(&guest));
    let disk = sheets_text(&sheetcore::xlsx::load(&path).unwrap());
    assert_eq!(sheets_text(&host.wb), disk);
    assert_eq!(sheets_text(&guest.wb), disk, "{}", state(&guest));
    if !kept_by_change {
        assert_eq!(drafted, 1, "{}", guest.status);
    }
    guest.leave_session();
    host.leave_session();
}

#[test]
fn guest_edit_crossing_a_row_insert_matches_the_file() {
    edit_crossing_a_room_change("cross-insert-row", true, |h| h.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 2 }));
}

#[test]
fn guest_edit_crossing_a_row_delete_matches_the_file() {
    edit_crossing_a_room_change("cross-delete-row", true, |h| h.structural(sheetcore::structural::Structural::DeleteRows { at: 0, n: 1 }));
}

#[test]
fn guest_edit_crossing_a_sheet_move_matches_the_file() {
    edit_crossing_a_room_change("cross-move-sheet", true, |h| h.move_sheet(0, 1));
}

#[test]
fn guest_edit_in_a_row_that_was_just_deleted_becomes_a_draft() {
    edit_crossing_a_room_change("cross-delete-own-row", false, |h| h.structural(sheetcore::structural::Structural::DeleteRows { at: 4, n: 1 }));
}

/// The host types while a member's row insert has reached the room but not its own window.
#[test]
fn host_edit_crossing_a_guest_row_insert_matches_the_file() {
    let env = crate::test_env::TestEnv::new("cross-guest-insert");
    let mut wb = book(1.0);
    for r in 0..12 {
        wb.sheets[0].set(r, 1, Cell { value: Value::Number(f64::from(100 + r)), formula: None });
    }
    let (path, mut host, mut guest) = connect_shared_drive_delegated_pair(&env, "cross.xlsx", wb);
    guest.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 2 });
    let arrived = Instant::now() + Duration::from_secs(8);
    while !host.net.as_ref().unwrap().host_shift_pending_ack() {
        assert!(Instant::now() < arrived, "{}", state(&guest));
        frame(&mut [&mut guest]);
        host.poll_net();
        std::thread::sleep(Duration::from_millis(1));
    }
    // The host merged two cells just before the insert reached the room, but sends it after.
    host.wb.sheets[0].merge_range(4, 1, 4, 2);
    host.wb.sheets[0].merges_dirty = true;
    host.wb.dirty = true;
    let _ = host.enqueue_collab_merge(0, (4, 1, 4, 2), true);
    let settled = frames_until(&mut [&mut host, &mut guest], 8, |a| {
        a.iter().all(|a| a.wb.sheets[0].merges.to_vec() == vec![(6, 1, 6, 2)]) && sheets_text(&a[0].wb) == sheets_text(&a[1].wb)
    });
    assert!(settled, "host {:?} guest {:?}; {}", sheets_text(&host.wb), sheets_text(&guest.wb), state(&host));
    guest.save(false);
    assert!(frames_until(&mut [&mut host, &mut guest], 6, |a| a.iter().all(|a| a.tasks.saving.is_none() && !a.wb.dirty)), "{}", state(&guest));
    let file = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(sheets_text(&file), sheets_text(&host.wb));
    assert_eq!(file.sheets[0].merges.to_vec(), vec![(6, 1, 6, 2)]);
    guest.leave_session();
    host.leave_session();
}

/// The guest loses the connection, keeps working and comes back.
#[test]
fn guest_can_save_what_it_changed_while_disconnected() {
    let env = crate::test_env::TestEnv::new("offline-save");
    let (path, mut host, mut guest) = connect_shared_drive_delegated_pair(&env, "offline.xlsx", book(1.0));
    guest.doc.collab.room_lost = true;
    guest.resync_room_cell_shift();
    let covered = |a: &crate::SheetApp| a.only_shared_or_pending_outbox_edits();
    type_cell(&mut guest, 4, 1, "987");
    assert!(covered(&guest), "typing: {}", state(&guest));
    guest.sel = (6, 1);
    guest.sel_end = (6, 1);
    guest.clear_values();
    assert!(covered(&guest), "clearing: {}", state(&guest));
    guest.apply_style_xy(|st, _, _| st.bold = true);
    assert!(covered(&guest), "format: {}", state(&guest));
    guest.sel = (15, 1);
    guest.sel_end = (15, 2);
    guest.toggle_merge(true);
    assert!(covered(&guest), "merge: {}", state(&guest));
    let back = frames_until(&mut [&mut host, &mut guest], 10, |a| {
        a.iter().all(|a| a.wb.sheet(0).value(4, 1) == Value::Number(987.0) && a.wb.sheet(0).value(6, 1) == Value::Empty)
            && !a[1].doc.collab.room_lost && !a[1].doc.collab.in_snapshot
    });
    assert!(back, "{}", state(&guest));
    let _ = frames_until(&mut [&mut host, &mut guest], 1, |_| false);
    guest.save(false);
    let saved = frames_until(&mut [&mut host, &mut guest], 6, |a| a.iter().all(|a| a.tasks.saving.is_none() && !a.wb.dirty));
    assert!(saved, "{}", state(&guest));
    let file = sheetcore::xlsx::load(&path).unwrap();
    let disk = sheets_text(&file);
    assert_eq!(sheets_text(&host.wb), disk);
    assert_eq!(sheets_text(&guest.wb), disk);
    assert_eq!(file.sheets[0].value(4, 1), Value::Number(987.0));
    assert!(file.styles.get(file.sheets[0].style_of(6, 1)).bold);
    assert!(file.sheets[0].merges.contains(&(15, 1, 15, 2)));
    guest.leave_session();
    host.leave_session();
}

/// The host drops a merge that crossed its own insert, and the guest comes back without it.
#[test]
fn guest_can_save_after_its_merge_crossed_a_room_change() {
    let env = crate::test_env::TestEnv::new("cross-merge");
    let (path, mut host, mut guest) = connect_shared_drive_delegated_pair(&env, "merge.xlsx", book(1.0));
    host.structural(sheetcore::structural::Structural::InsertCols { at: 4, n: 1 });
    guest.sel = (15, 1);
    guest.sel_end = (15, 2);
    guest.toggle_merge(true);
    let _ = guest.drain_collab_outbox_frame();
    let _ = frames_until(&mut [&mut host, &mut guest], 2, |_| false);
    type_cell(&mut guest, 4, 1, "987");
    let arrived = frames_until(&mut [&mut host, &mut guest], 8, |a| {
        a[0].wb.sheet(0).value(4, 1) == Value::Number(987.0) && !a[1].doc.collab.in_snapshot
    });
    assert!(arrived, "{}", state(&guest));
    guest.save(false);
    let saved = frames_until(&mut [&mut host, &mut guest], 6, |a| {
        a.iter().all(|a| a.tasks.saving.is_none() && !a.wb.dirty) && a[1].doc.collab.delegated_save_pending.is_none()
    });
    assert!(saved, "{}", state(&guest));
    let file = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(sheets_text(&guest.wb), sheets_text(&file));
    assert_eq!(guest.wb.sheets[0].merges.to_vec(), file.sheets[0].merges.to_vec());
    guest.leave_session();
    host.leave_session();
}

/// A comment made without a connection never reaches the host. Saving must not claim it did.
#[test]
fn guest_is_not_told_that_an_unsent_comment_was_saved() {
    let env = crate::test_env::TestEnv::new("offline-note");
    let (path, mut host, mut guest) = connect_shared_drive_delegated_pair(&env, "note.xlsx", book(1.0));
    guest.doc.collab.room_lost = true;
    guest.resync_room_cell_shift();
    guest.doc_gen += 1;
    guest.wb.sheets[0].notes.insert(
        sheetcore::model::CellRef { row: 9, col: 1 },
        sheetcore::notes::Note { r: 9, c: 1, text: "只在本机".into(), author: "Guest".into() },
    );
    guest.wb.sheets[0].notes_dirty = true;
    guest.wb.dirty = true;
    type_cell(&mut guest, 4, 1, "987");
    let back = frames_until(&mut [&mut host, &mut guest], 10, |a| {
        a[0].wb.sheet(0).value(4, 1) == Value::Number(987.0) && !a[1].doc.collab.in_snapshot
    });
    assert!(back, "{}", state(&guest));
    guest.save(false);
    let _ = frames_until(&mut [&mut host, &mut guest], 3, |_| false);
    let in_file = !sheetcore::xlsx::load(&path).unwrap().sheets[0].notes.is_empty();
    let on_screen = !guest.wb.sheets[0].notes.is_empty();
    assert!(in_file == on_screen || guest.wb.dirty, "{}", state(&guest));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn guest_can_save_when_it_joined_after_an_unsaved_picture() {
    let env = crate::test_env::TestEnv::new("save-unsaved-picture");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("pic.xlsx");
    let pic = env.path("p.png");
    image::RgbImage::from_pixel(12, 8, image::Rgb([200, 30, 30])).save(&pic).unwrap();
    sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();
    let mut host = app();
    host.workspace.show_start = false;
    host.workspace.has_open_workbook = true;
    host.app.my_name = "H".into();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.start_host_auto(&path);
    host.sel = (3, 3);
    host.sel_end = (3, 3);
    host.insert_picture_file(&pic);
    for _ in 0..40 {
        frame(&mut [&mut host]);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.wb.sheet(0).pictures.len(), 1, "{}", host.status);
    let (Some(addr), secret) = host.active_share_addr_and_secret() else { panic!("host listens") };
    let mut guest = app();
    guest.workspace.show_start = false;
    guest.workspace.has_open_workbook = true;
    guest.app.my_name = "G".into();
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, path.clone()));
    guest.dialogs.collab_chart_app.join_addr = addr;
    guest.doc.collab.room_password = secret;
    guest.join_shared();
    assert!(frames_until(&mut [&mut host, &mut guest], 8, |a| a[1].doc.collab.joined_doc && !a[1].doc.collab.in_snapshot && a[1].wb.sheet(0).pictures.len() == 1));
    type_cell(&mut guest, 0, 0, "55");
    let _ = frames_until(&mut [&mut host, &mut guest], 1, |_| false);
    guest.save(false);
    let saved = frames_until(&mut [&mut host, &mut guest], 6, |a| !a[1].wb.dirty);
    assert!(saved, "{}", state(&guest));
    let disk = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!((disk.sheet(0).value(0, 0), disk.sheet(0).pictures.len()), (Value::Number(55.0), 1));
    guest.leave_session();
    host.leave_session();
}
