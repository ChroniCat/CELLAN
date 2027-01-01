//! Exercise the real collaboration, tab, close and disk paths with isolated workbooks.
#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;

fn wait(
    h: &mut SheetApp,
    g: &mut SheetApp,
    mut done: impl FnMut(&mut SheetApp, &mut SheetApp) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        g.drain_collab_outbox_frame();
        h.poll_net();
        h.poll_save();
        g.poll_net();
        g.poll_save();
        if done(h, g) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "host={} guest={} close={:?}",
            h.status,
            g.status,
            g.workspace.close_save_error
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn pair(env: &TestEnv, drive: bool) -> (PathBuf, Box<SheetApp>, Box<SheetApp>) {
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_SAVE_AS", "<cancel>");
    let (path, mut h, mut g) = if drive {
        sharing_fixes_tests::connect_shared_drive_delegated_pair(env, "drive.xlsx", book(10.))
    } else {
        let path = env.path("link.xlsx");
        sheetcore::xlsx::save_atomic(&path, &book(10.)).unwrap();
        let mut h = app();
        h.wb = sheetcore::xlsx::load(&path).unwrap();
        h.workspace.has_open_workbook = true;
        h.start_host();
        let (addr, secret) = h.active_share_addr_and_secret();
        let mut g = app();
        g.dialogs.collab_chart_app.join_addr =
            crate::session_lock::format_share_invite_message("link.xlsx", &addr.unwrap(), &secret);
        g.join_shared();
        wait(&mut h, &mut g, |_, g| {
            g.doc.collab.joined_doc && !g.doc.collab.in_snapshot
        });
        assert!(g.wb.path.is_none());
        (path, h, g)
    };
    for a in [&mut h, &mut g] {
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.name_onboarded = true;
    }
    (path, h, g)
}

fn edit(a: &mut SheetApp, value: &str) {
    a.sel = (0, 0);
    a.sel_end = a.sel;
    a.begin_edit(Some(value.into()));
    assert!(a.commit_edit(None), "{}", a.status);
    a.drain_collab_outbox_frame();
}

fn disk(path: &std::path::Path, expected: f64) {
    assert_eq!(
        sheetcore::xlsx::load(path).unwrap().sheet(0).value(0, 0),
        Value::Number(expected)
    );
}

#[test]
fn invitation_close_enter_saves_original_and_receipt_clears_only_covered_edits() {
    let env = TestEnv::new("invite-close-save");
    let (path, mut h, mut g) = pair(&env, false);
    edit(&mut g, "42");
    wait(&mut h, &mut g, |h, _| {
        h.wb.sheet(0).value(0, 0) == Value::Number(42.)
    });
    assert!(
        g.doc
            .audit
            .rev
            .iter()
            .any(|e| !e.remote && !e.cells.is_empty())
    );
    h.save(false);
    wait(&mut h, &mut g, |_, g| {
        !g.wb.dirty && g.doc.collab.last_host_saved_hhmm.is_some()
    });
    disk(&path, 42.);
    edit(&mut g, "98");
    let uid = g.doc_uid;
    let active = g.workspace.active_tab;
    g.request_close_tab(active);
    assert_eq!(g.workspace.tab_close_confirm, Some(uid));
    let ctx = egui::Context::default();
    let mut input = egui::RawInput::default();
    input.events.push(egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Default::default(),
    });
    let _ = ctx.run(input, |ctx| g.tab_close_confirm_dialog(ctx));
    assert!(
        g.doc.collab.delegated_save_pending.is_some(),
        "{}",
        g.status
    );
    wait(&mut h, &mut g, |_, g| {
        g.advance_save_and_exit(&ctx);
        !g.workspace.has_open_workbook || g.find_tab_by_uid(uid).is_none()
    });
    disk(&path, 98.);
    h.leave_session();
}

#[test]
fn save_all_includes_parked_shared_original_and_local_workbook() {
    for drive in [true, false] {
        let env = TestEnv::new("mixed-save-all");
        let (path, mut h, mut g) = pair(&env, drive);
        edit(&mut g, "42");
        let copy = env.path("in-flight.xlsx");
        if !drive {
            env.sc("SC_SAVE_AS", copy.to_str().unwrap());
            crate::doc_io::save::save_standalone_copy(&mut *g);
            assert!(g.tasks.exporting_copy);
        }
        g.open_in_new_tab(PathBuf::new());
        let local = env.path("own.xlsx");
        sheetcore::xlsx::save_atomic(&local, &book(11.)).unwrap();
        g.wb = sheetcore::xlsx::load(&local).unwrap();
        edit(&mut g, "52");
        let current = g.doc_uid;
        g.save_all_open_tabs();
        assert_eq!(g.doc_uid, current);
        assert!(
            parked(&g, 0).state.collab.delegated_save_pending.is_some(),
            "{}",
            g.status
        );
        wait(&mut h, &mut g, |_, g| {
            !g.has_pending_save() && !parked(g, 0).core.wb.dirty
        });
        disk(&path, 42.);
        disk(&local, 52.);
        if !drive {
            disk(&copy, 42.);
        }
        assert!(!parked(&g, 0).core.tasks.manual_save_queued);
        assert_eq!(g.doc_uid, current);
        g.switch_tab(0);
        g.leave_session();
        h.leave_session();
    }
}

#[test]
fn independent_copy_keeps_room_and_save_as_detaches_only_after_success() {
    for drive in [false, true] {
        let env = TestEnv::new("copy-versus-save-as");
        let (path, mut h, mut g) = pair(&env, drive);
        let before = g.wb.path.clone();
        edit(&mut g, "42");
        let copy = env.path("copy.xlsx");
        env.sc("SC_SAVE_AS", copy.to_str().unwrap());
        crate::doc_io::save::save_standalone_copy(&mut *g);
        assert!(g.tasks.exporting_copy, "{}", g.status);
        wait_for_background_saves(&mut g);
        disk(&copy, 42.);
        disk(&path, 10.);
        assert!(g.net.is_some() && g.wb.dirty && !g.tasks.exporting_copy);
        assert_eq!(g.wb.path, before);
        env.sc("SC_SAVE_AS", "<cancel>");
        g.save(true);
        assert!(g.net.is_some() && g.wb.dirty);
        let bad = env.path("bad.xlsx");
        std::fs::create_dir(&bad).unwrap();
        env.sc("SC_SAVE_AS", bad.to_str().unwrap());
        g.save(true);
        wait_for_background_saves(&mut g);
        assert!(g.net.is_some() && g.wb.dirty);
        assert_eq!(g.wb.path, before);
        let new_path = env.path("separate.xlsx");
        env.sc("SC_SAVE_AS", new_path.to_str().unwrap());
        g.save(true);
        assert!(g.tasks.saving.is_some() && g.net.is_some(), "{}", g.status);
        if drive {
            g.open_in_new_tab(PathBuf::new());
        }
        wait_for_background_saves(&mut g);
        if drive {
            g.switch_tab(0);
        }
        assert!(
            g.net.is_none() && g.doc.collab.shared_client_source.is_none(),
            "{}",
            g.status
        );
        assert_eq!(g.wb.path.as_deref(), Some(new_path.as_path()));
        assert!(g.doc.collab.room_password.is_empty());
        edit(&mut g, "98");
        g.save(false);
        wait_for_background_saves(&mut g);
        disk(&new_path, 98.);
        disk(&path, 10.);
        disk(&copy, 42.);
        h.leave_session();
    }
}

#[test]
fn original_receipt_during_independent_export_is_not_lost() {
    for drive in [false, true] {
        let env = TestEnv::new("copy-then-ctrl-s");
        let (path, mut h, mut g) = pair(&env, drive);
        let copy = env.path("copy.xlsx");
        env.sc("SC_SAVE_AS", copy.to_str().unwrap());
        edit(&mut g, "42");
        crate::doc_io::save::save_standalone_copy(&mut *g);
        assert!(g.tasks.exporting_copy, "{}", g.status);
        g.save(false);
        assert!(g.doc.collab.delegated_save_pending.is_some());
        let deadline = Instant::now() + Duration::from_secs(12);
        // Hold the local result until the original's receipt has been consumed.
        while g.wb.dirty || g.doc.collab.delegated_save_pending.is_some() {
            h.poll_net();
            h.poll_save();
            g.poll_net();
            assert!(Instant::now() < deadline, "{} / {}", h.status, g.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(g.tasks.exporting_copy);
        edit(&mut g, "52");
        wait_for_background_saves(&mut g);
        assert!(g.wb.dirty && g.net.is_some());
        disk(&path, 42.);
        disk(&copy, 42.);
        g.leave_session();
        h.leave_session();
    }
}

#[test]
fn invitation_room_toggle_survives_background_tab_and_promotion() {
    use crate::doc_session::{HostStartKind, HostStartPreflightOutcome};
    let env = TestEnv::new("autosave-promotion");
    let (_path, mut h, mut g) = pair(&env, false);
    wait(&mut h, &mut g, |_, g| {
        g.tasks.shared_autosave == Some(false)
    });
    assert!(g.net.as_ref().unwrap().set_room_autosave(true));
    g.open_in_new_tab(PathBuf::new());
    wait(&mut h, &mut g, |h, g| {
        h.tasks.shared_autosave == Some(true)
            && parked(g, 0).core.tasks.shared_autosave == Some(true)
    });
    assert!(g.tasks.shared_autosave.is_none() && !g.app.autosave);
    g.switch_tab(0);
    let connected = g.net.as_ref().unwrap();
    let current = connected.handle_id();
    let kind = HostStartKind::Promote {
        old_addr: connected.addr.clone(),
        original_room_id: connected.connected_room_id(),
        host_closed_gracefully: false,
    };
    let (uid, epoch) = (g.doc_uid, g.workspace.wb_epoch);
    g.apply_host_start_outcome(
        uid,
        epoch,
        None,
        kind,
        true,
        HostStartPreflightOutcome::ReadyToHost {
            session_id: "late-probe".into(),
            started_ms: 1,
            election: None,
            is_remote_share: false,
            mark_auto_join_tried: false,
        },
        None,
    );
    assert!(
        g.net
            .as_ref()
            .is_some_and(|n| !n.hosting && n.handle_id() == current)
    );
    h.leave_session();
    wait(&mut h, &mut g, |_, g| g.doc.collab.room_lost);
    g.promote_to_host();
    assert!(
        g.net
            .as_ref()
            .is_some_and(|n| n.hosting && n.room_autosave() == Some(true)),
        "{}",
        g.status
    );
    assert!(!g.active_share_addr_and_secret().1.is_empty());
    g.leave_session();
    assert!(g.tasks.shared_autosave.is_none() && !g.app.autosave);
}

#[cfg(windows)]
#[test]
fn failed_invitation_save_as_preserves_confirmed_original() {
    use std::os::windows::fs::OpenOptionsExt;
    let env = TestEnv::new("clean-invitation-save-as");
    let (path, mut h, mut g) = pair(&env, false);
    let locked = env.path("locked.xlsx");
    sheetcore::xlsx::save_atomic(&locked, &book(50.)).unwrap();
    let _hold = std::fs::File::options()
        .read(true)
        .share_mode(3)
        .open(&locked)
        .unwrap();
    env.sc("SC_SAVE_AS", locked.to_str().unwrap());
    assert!(!g.wb.dirty && g.wb.path.is_none());
    g.save(true);
    assert!(g.tasks.saving.is_some(), "{}", g.status);
    wait_for_background_saves(&mut g);
    assert!(!g.wb.dirty && g.wb.path.is_none() && g.net.as_ref().is_some_and(|n| n.is_live()));
    disk(&path, 10.);
    disk(&locked, 50.);
    g.save(true);
    assert!(g.tasks.saving.is_some());
    edit(&mut g, "31");
    let (_refresh, rx) = std::sync::mpsc::channel();
    g.pivot_ui.bg_rx = Some(rx);
    g.save(false);
    assert!(g.pivot_ui.save_after_refresh.is_none());
    assert!(g.tasks.manual_save_queued && g.doc.collab.delegated_save_pending.is_none());
    wait_for_background_saves(&mut g);
    g.pivot_ui.bg_rx = None;
    assert!(!g.tasks.manual_save_queued && g.wb.dirty && g.wb.path.is_none());
    disk(&path, 10.);
    g.save(false);
    wait(&mut h, &mut g, |_, g| !g.wb.dirty);
    disk(&path, 31.);
    g.leave_session();
    h.leave_session();
}

#[test]
fn unsupported_conditional_format_is_rejected_before_either_member_mutates() {
    let env = TestEnv::new("conditional-format-equal-rejection");
    let (path, mut h, mut g) = pair(&env, true);
    for a in [&mut h, &mut g] {
        let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
        a.net
            .as_ref()
            .unwrap()
            .set_conditional_paste_for_test(false);
        assert!(!a.mutate_cf("条件格式", |_| panic!(
            "unsupported room must reject before editing"
        )));
        assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before);
    }
    disk(&path, 10.);
    g.leave_session();
    h.leave_session();
}

#[test]
fn room_off_stops_autosave_before_the_next_ui_event_pump() {
    let env = TestEnv::new("room-policy-net-race");
    let (path, mut h, mut g) = pair(&env, true);
    wait(&mut h, &mut g, |_, g| {
        g.tasks.shared_autosave == Some(false)
    });
    assert!(g.net.as_ref().unwrap().set_room_autosave(true));
    wait(&mut h, &mut g, |h, g| {
        h.tasks.shared_autosave == Some(true) && g.tasks.shared_autosave == Some(true)
    });
    edit(&mut h, "57");
    assert!(g.net.as_ref().unwrap().set_room_autosave(false));
    let deadline = Instant::now() + Duration::from_secs(8);
    while h.net.as_ref().unwrap().room_autosave() != Some(false) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(h.tasks.shared_autosave, Some(true));
    h.tasks.last_edit = Some(Instant::now() - Duration::from_secs(60));
    h.tick_autosave(None);
    assert!(h.tasks.saving.is_none() && h.wb.dirty);
    disk(&path, 10.);
    g.leave_session();
    h.leave_session();
}
