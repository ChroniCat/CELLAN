use super::refresh_tests::{number, report_app, text};
use super::{
    BG_PIVOT_PREPARED_ADOPTED, SheetApp, UI_PIVOT_COORD_DIFFS_BUILT, UI_PIVOT_FULL_DELTAS_BUILT,
};
use crate::{data_reorder::until, note_editor_dialog, test_env::TestEnv};
use eframe::egui;
use sheetcore::{CellRef, Value, Workbook, sync::SheetMetaKind, xlsx};
use std::time::{Duration, Instant};

fn counters() -> (usize, usize, usize) {
    (
        BG_PIVOT_PREPARED_ADOPTED.with(|n| n.get()),
        UI_PIVOT_FULL_DELTAS_BUILT.with(|n| n.get()),
        UI_PIVOT_COORD_DIFFS_BUILT.with(|n| n.get()),
    )
}

fn finish(app: &mut SheetApp) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.pivot_ui.bg_rx.is_some() {
        app.poll_pivot_model_bg();
        assert!(Instant::now() < deadline, "{}", app.status);
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn report(rows: u32) -> Box<SheetApp> {
    let mut app = report_app(false);
    app.app.autosave = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
    let data = app.wb.sheet_mut(0);
    for row in 1..=rows {
        data.set(row, 0, text(if row % 2 == 0 { "East" } else { "West" }));
        data.set(row, 1, number(1.));
    }
    let p = &mut app.wb.pivots[0];
    p.spec.source = (0, 0, rows, 1);
    p.options.auto_expand_source = false;
    let id = p.id;
    assert!(app.recompute_pivot_by_id_checked(id, "Initialize", false));
    assert_eq!(app.pivot_ui.bg_rx.is_some(), rows > 8_000);
    finish(&mut app);
    assert_eq!(app.wb.pivots[0].rect, (0, 0, 3, 1));
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(f64::from(rows)));
    app
}

fn launch(app: &mut SheetApp) {
    app.sheet_idx = 1;
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.pivot_ui.active_pivot_id = Some(app.wb.pivots[0].id);
    app.ribbon_action("PivotRefresh", &egui::Context::default());
    assert!(app.pivot_ui.bg_rx.is_some(), "{}", app.status);
}

fn note(wb: &Workbook, col: u32) -> Option<&str> {
    wb.sheet(1).notes.get(&CellRef::new(19, col)).map(|n| n.text.as_str())
}

fn incoming_note(app: &mut SheetApp, col: u32, content: Option<&str>) {
    app.handle_remote_sheet_meta(8, 1, SheetMetaKind::Note {
        row: 19, col, author: "Owner".into(), text: content.map(str::to_owned),
    }, false, true, false);
}

#[test]
fn pivot_writeback_keeps_live_threads_views_and_independent_history() {
    use sheetcore::notes::{ThreadEntry, ThreadedComment};
    let env = TestEnv::new("pivot-live-metadata");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = report(8_001);
    app.wb.sheet_mut(0).set(1, 1, number(7.));
    let key = CellRef::new(19, 25);
    let thread = |s: &str| ThreadedComment {
        r: 19, c: 25, resolved: false,
        entries: vec![ThreadEntry {
            id: sheetcore::notes::new_ooxml_guid(), author: "Owner".into(),
            timestamp: "2026-12-28T09:00:00Z".into(), text: s.into(),
        }],
    };
    let receive = |a: &mut SheetApp, s| {
        a.handle_remote_sheet_meta(8, 1, SheetMetaKind::Thread {
            row: 19, col: 25, thread: Some(thread(s)),
        }, false, false, false);
    };
    receive(&mut app, "Before");
    incoming_note(&mut app, 23, Some("Remove"));
    assert!(app.wb.sheet(1).threads_dirty && app.wb.sheet(1).notes_dirty);
    let depth = app.undo.depth().0;
    let (adopted, full, coords) = counters();
    launch(&mut app);
    // Both dirty flags were already set. A length or dirty-bit comparison cannot
    // distinguish the replacement from the previous thread.
    receive(&mut app, "During");
    incoming_note(&mut app, 23, None);
    incoming_note(&mut app, 24, Some("New"));
    app.handle_remote_sheet_meta(8, 1, SheetMetaKind::Freeze(Some((1, 1))), false, false, false);
    let notes = app.wb.sheet(1).notes.clone();
    let threads = app.wb.sheet(1).threads.clone();
    finish(&mut app);
    assert_eq!(counters(), (adopted + 1, full, coords));
    assert_eq!(app.undo.depth(), (depth + 1, 0));
    assert!(notes.ptr_eq(&app.wb.sheet(1).notes));
    assert!(threads.ptr_eq(&app.wb.sheet(1).threads));
    let check = |wb: &Workbook, sum| {
        let sh = wb.sheet(1);
        assert_eq!(sh.value(3, 1), Value::Number(sum));
        assert_eq!(sh.threads[&key].entries[0].text, "During");
        assert_eq!(note(wb, 23), None);
        assert_eq!(note(wb, 24), Some("New"));
        assert_eq!(sh.freeze, Some((1, 1)));
    };
    check(&app.wb, 8007.);
    assert!(app.apply_undo(false));
    check(&app.wb, 8001.);
    assert!(app.apply_undo(true));
    check(&app.wb, 8007.);
    let sh = app.wb.sheet(1);
    assert!(sh.threads_dirty && sh.notes_dirty && sh.freeze_dirty);
    let path = env.path("threads.xlsx");
    xlsx::save_atomic(&path, &app.wb).unwrap();
    check(&xlsx::load(&path).unwrap(), 8007.);
    incoming_note(&mut app, 24, Some("After"));
    assert_eq!(note(&app.wb, 24), Some("After"));
}

#[test]
fn pivot_writeback_recomputes_new_source_and_rejects_output_collision() {
    let env = TestEnv::new("pivot-inflight-changes");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = report(8_001);
    let mut other = app.wb.sheet(0).clone();
    app.wb.sheet_mut(0).set(1, 1, number(7.));
    let base = app.undo.depth().0;
    launch(&mut app);
    // Independently edited copies can have the same numeric revision.
    other.set(1, 1, number(9.));
    assert_eq!(other.cell_revision(), app.wb.sheet(0).cell_revision());
    assert_ne!(other.cell_version(), app.wb.sheet(0).cell_version());
    app.wb.sheets[0] = other;
    finish(&mut app);
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(8009.));
    assert_eq!(app.undo.depth(), (base + 1, 0));

    app.wb.pivots[0].source_name = Some("Invoices".into());
    app.wb.names.push(("Invoices".into(), None, "Data!$A$1:$B$8002".into()));
    launch(&mut app);
    app.wb.names.last_mut().unwrap().2 = "Data!$A$1:$B$8001".into();
    finish(&mut app);
    // A name-only change took the source back below the worker threshold.
    assert_eq!(app.wb.pivots[0].spec.source.2, 8_000);
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(8008.));
    assert_eq!(app.undo.depth(), (base + 2, 0));

    app.wb.names.last_mut().unwrap().2 = "Data!$A$1:$B$8002".into();
    app.wb.sheet_mut(0).set(8_001, 0, text("North"));
    launch(&mut app);
    app.wb.sheet_mut(1).set(4, 1, number(12345.));
    incoming_note(&mut app, 25, Some("Reviewed"));
    let prior = (app.undo.depth(), app.doc_gen, app.wb.dirty, counters());
    finish(&mut app);
    assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty, counters()), prior);
    let path = env.path("blocked-growth.xlsx");
    xlsx::save_atomic(&path, &app.wb).unwrap();
    let saved = xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(1).value(3, 1), Value::Number(8008.));
    assert_eq!(saved.sheet(1).value(4, 1), Value::Number(12345.));
    assert_eq!(note(&saved, 25), Some("Reviewed"));
}

#[test]
fn pivot_writeback_rechecks_date_formats_without_source_value_changes() {
    let env = TestEnv::new("pivot-input-dates");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = report(8_001);
    for r in 1..=8_001 {
        app.wb.sheet_mut(0).set(r, 0, number(45_292.));
    }
    let fmt = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    let values = app.wb.sheet(0).cell_version().clone();
    let before = counters();
    launch(&mut app);
    app.wb.sheet_mut(0).set_col_style(0, fmt);
    assert_eq!(&values, app.wb.sheet(0).cell_version());
    app.poll_running_pivot(Some(Duration::from_secs(20)));
    assert!(app.pivot_ui.bg_rx.is_some());
    assert_eq!(counters(), before, "a stale caption must never be installed");
    finish(&mut app);
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::text("2024/1/1"));
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(8001.));
}

#[test]
fn pivot_writeback_adopts_outside_explicit_styles_and_rechecks_inside_dates() {
    let env = TestEnv::new("pivot-source-style-region");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = report(9_000);
    let fmt = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    app.wb.sheet_mut(0).set(1, 1, number(7.));
    let (adopted, full, coords) = counters();
    let undo = app.undo.depth().0;
    launch(&mut app);
    // The report reads Data!A1:B9001. Both edits share row pages with its inputs.
    app.wb.sheet_mut(0).set_style(19, 25, fmt);
    app.wb.sheet_mut(0).set_style(9_001, 0, fmt);
    app.poll_running_pivot(Some(Duration::from_secs(20)));
    assert!(app.pivot_ui.bg_rx.is_none(), "unrelated styles must not start another refresh");
    assert_eq!(counters(), (adopted + 1, full, coords));
    assert_eq!(app.undo.depth(), (undo + 1, 0));
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(9006.));
    assert_eq!(app.wb.sheet(0).explicit_style_of(19, 25), Some(fmt));
    assert_eq!(app.wb.sheet(0).explicit_style_of(9_001, 0), Some(fmt));

    for row in 1..=9_000 {
        app.wb.sheet_mut(0).set(row, 0, number(45_292.));
    }
    let before = counters();
    let values = app.wb.sheet(0).cell_version().clone();
    launch(&mut app);
    app.wb.sheet_mut(0).set_style_rect(1, 0, 9_000, 0, fmt);
    assert_eq!(&values, app.wb.sheet(0).cell_version());
    app.poll_running_pivot(Some(Duration::from_secs(20)));
    assert!(app.pivot_ui.bg_rx.is_some());
    assert_eq!(counters(), before, "do not install stale numeric row labels");
    assert_eq!(app.undo.depth(), (undo + 1, 0));
    finish(&mut app);
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::text("2024/1/1"));
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(9006.));
    assert_eq!(app.undo.depth(), (undo + 2, 0));
}

#[test]
fn pivot_writeback_replays_only_report_on_live_target_change() {
    let env = TestEnv::new("pivot-report-replay");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = report(8_001);
    for width_only in [true, false] {
        let new_amount = if width_only { 7. } else { 12. };
        app.wb.sheet_mut(0).set(1, 1, number(new_amount));
        let (adopted, full, coords) = counters();
        launch(&mut app);
        if width_only {
            app.handle_remote_sheet_meta(8, 1, SheetMetaKind::ColWidths(vec![(1, 251.)]), false, false, false);
        } else {
            app.wb.sheet_mut(1).set(21, 26, number(222.));
        }
        incoming_note(&mut app, 25, Some("Reviewed"));
        finish(&mut app);
        assert_eq!(counters(), (adopted, full + 1, coords));
        assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(8000. + new_amount));
        assert_eq!(app.wb.sheet(1).cols.size(1), 251.);
        assert_eq!(note(&app.wb, 25), Some("Reviewed"));
        if !width_only {
            assert_eq!(app.wb.sheet(1).value(21, 26), Value::Number(222.));
        }
    }
}

fn room(path: &std::path::Path) -> (Box<SheetApp>, Box<SheetApp>) {
    use sheetcore::sync::{Cursor, Peer};
    let instance = |name: &str| {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.doc.collab.auto_share = false;
        app.app.my_name = name.into();
        app.app.prefs.user_name = name.into();
        app.wb = xlsx::load(path).unwrap();
        app.recalc_all_and_deps_adaptive();
        app
    };
    let mut host = instance("Host");
    let mut guest = instance("Guest");
    let (net, port) = crate::net::host_for_test(1, "Host", "pivot.xlsx", "pw");
    let mut peer = Peer::new(1);
    peer.seed_workbook(&host.wb);
    net.seed_snapshot(&peer, &host.wb, Cursor {
        site: 1, name: "Host".into(), color: 1, sheet: 0,
        row: 0, col: 0, end_row: None, end_col: None,
    });
    host.net = Some(net);
    host.doc.collab.peer = Some(peer);
    host.doc.collab.joined_doc = true;
    host.undo.begin_host_history(1);
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, path.into()));
    guest.net = Some(crate::net::join(
        2, "Guest".into(), "pivot.xlsx".into(), &format!("127.0.0.1:{port}"), "pw".into(),
    ).unwrap());
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.doc.collab.in_snapshot = true;
    guest.undo.set_site(2);
    until(&mut host, &mut guest, |_, g| g.doc.collab.joined_doc && !g.doc.collab.in_snapshot);
    (host, guest)
}

fn add_reviewed(guest: &mut SheetApp) {
    let ctx = egui::Context::default();
    guest.sheet_idx = 1;
    guest.sel = (19, 25);
    guest.sel_end = guest.sel;
    guest.open_note_editor(Some(&ctx));
    let mut frame = |events, modifiers| {
        let _ = ctx.run(egui::RawInput {
            events, modifiers,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000., 700.))),
            ..Default::default()
        }, |ctx| guest.note_dialog(ctx));
    };
    for _ in 0..4 {
        frame(vec![], egui::Modifiers::default());
    }
    frame(vec![egui::Event::Text("Reviewed".into())], egui::Modifiers::default());
    let ctrl = egui::Modifiers { ctrl: true, command: true, ..Default::default() };
    frame(vec![egui::Event::Key {
        key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: ctrl,
    }], ctrl);
    assert!(guest.dialogs.note.note_edit.is_none());
    assert_eq!(note(&guest.wb, 25), Some("Reviewed"));
}

#[test]
fn pivot_room_refresh_keeps_guest_note_insert_update_and_delete_through_save() {
    use note_editor_dialog::{NoteDialogAction, NoteDialogTarget, apply_note_dialog_actions};
    let env = TestEnv::new("pivot-room-notes");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("pivot.xlsx");
    let mut seed = report(9_000);
    incoming_note(&mut seed, 23, Some("Remove"));
    incoming_note(&mut seed, 24, Some("Before"));
    xlsx::save_atomic(&path, &seed.wb).unwrap();
    drop(seed);
    let (mut host, mut guest) = room(&path);
    for app in [&host, &guest] {
        assert_eq!(note(&app.wb, 23), Some("Remove"));
        assert_eq!(note(&app.wb, 24), Some("Before"));
        assert_eq!(note(&app.wb, 25), None);
    }
    host.sheet_idx = 0;
    host.sel = (1, 1);
    host.sel_end = host.sel;
    host.begin_edit(Some("7".into()));
    assert!(host.commit_edit(None));
    until(&mut host, &mut guest, |_, g| g.wb.sheet(0).value(1, 1) == Value::Number(7.));
    assert_eq!(host.wb.sheet(1).value(3, 1), Value::Number(9000.));
    let (adopted, full, coords) = counters();
    launch(&mut host);
    add_reviewed(&mut guest);
    for (col, action) in [
        (24, NoteDialogAction::CommitNote { text: "Edited".into(), apply: true, step_dir: None }),
        (23, NoteDialogAction::DeleteNote),
    ] {
        guest.sel = (19, col);
        guest.sel_end = guest.sel;
        apply_note_dialog_actions(&mut *guest, None, NoteDialogTarget { sheet_idx: 1, row: 19, col }, vec![action]);
    }
    let received = |wb: &Workbook| {
        note(wb, 23).is_none() && note(wb, 24) == Some("Edited") && note(wb, 25) == Some("Reviewed")
    };
    assert!(received(&guest.wb));
    // Poll the real transports before taking the worker's result, even if it
    // finished on a faster machine while the note editor was still open.
    until(&mut host, &mut guest, |h, _| received(&h.wb));
    assert!(host.pivot_ui.bg_rx.is_some());
    assert!(host.wb.sheet(1).notes_dirty);
    finish(&mut host);
    assert_eq!(counters(), (adopted + 1, full, coords));
    assert!(received(&host.wb));
    let done = |wb: &Workbook| received(wb) && wb.sheet(1).value(3, 1) == Value::Number(9006.);
    until(&mut host, &mut guest, |h, g| done(&h.wb) && done(&g.wb));
    host.save(false);
    assert!(host.has_pending_save(), "{}", host.status);
    let ctx = egui::Context::default();
    let limit = Instant::now() + Duration::from_secs(20);
    while host.has_pending_save() {
        for app in [&mut host, &mut guest] {
            app.poll_silent_recalc();
            app.poll_net();
            app.poll_save();
            app.poll_audit_async();
            app.start_silent_recalc(&ctx);
        }
        assert!(Instant::now() < limit, "{}", host.status);
        std::thread::sleep(Duration::from_millis(3));
    }
    assert!(!host.wb.dirty, "{}", host.status);
    assert!(host.net.as_ref().unwrap().is_live() && guest.net.as_ref().unwrap().is_live());
    assert!(done(&host.wb) && done(&guest.wb));
    assert!(done(&xlsx::load(&path).unwrap()));
}
