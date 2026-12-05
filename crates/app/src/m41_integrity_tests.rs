//! Cross-feature regressions required by the data integrity gate.
use super::SheetApp;
use crate::ai_sandbox::{HostRequest, HostResponse, SandboxHost, host_ops::WorkbookBridge};
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use eframe::egui;
use sheetcore::{
    Cell, Sheet, Value, Workbook,
    tx::{CellBatchIntent, CellWrite},
};

fn text(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

#[test]
fn m41_import_switch() {
    let _env = TestEnv::new("review-import");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.workspace.has_open_workbook = true;
    let uid = a.doc_uid;
    let (tx, rx) = std::sync::mpsc::channel();
    a.tasks.import_wb_rx = Some((uid, rx));
    a.open_in_new_tab(std::path::PathBuf::new());
    assert_ne!(a.doc_uid, uid);
    let mut w = Workbook::new_blank();
    w.sheets[0].name = "PRIVATE_FROM_A".into();
    tx.send(Ok(w)).unwrap();
    a.poll_bg_import_and_macro(&ctx);
    assert!(!a.wb.sheets.iter().any(|s| s.name == "PRIVATE_FROM_A"));
    a.switch_tab(0);
    assert_eq!(a.doc_uid, uid);
    a.poll_bg_import_and_macro(&ctx);
    assert_eq!(
        a.wb.sheets
            .iter()
            .filter(|s| s.name == "PRIVATE_FROM_A")
            .count(),
        1
    );
}

#[test]
fn m41_ai_partial() {
    let _env = TestEnv::new("review-ai");
    let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
    a.wb.sheets[0].name = "One".into();
    a.wb.sheets.push(Sheet::new("Two"));
    let mut st = a.wb.styles.get(0).clone();
    st.locked = false;
    let sid = a.wb.styles.intern(st);
    a.wb.sheets[1].set_style(0, 0, sid);
    a.wb.sheets[1].protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    });
    let mut b = WorkbookBridge::from_app(&a, &[], None).unwrap();
    let r = b.handle_call(HostRequest {
        name: "wb_set_cells".into(),
        args: vec![serde_json::json!([
            {"cell":"A1","sheet":"One","value":777},
            {"cell":"A1","sheet":"Two","bold":true}
        ])],
        kwargs: Default::default(),
    });
    assert!(matches!(r, HostResponse::Ok { .. }));
    let depth = a.undo.depth();
    let dirty = a.wb.dirty;
    let e = b.into_patch().commit_to_app(&mut a).unwrap_err();
    assert!(!e.is_empty());
    assert_eq!(a.undo.depth(), depth);
    assert_eq!(a.wb.dirty, dirty);
    assert_eq!(a.wb.sheets[1].style_of(0, 0), sid);
    assert_eq!(a.wb.sheets[0].value(0, 0), Value::Empty);
}

#[test]
fn m41_mixed_permission() {
    let _env = TestEnv::new("review-mix");
    let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
    let mut st = a.wb.styles.get(0).clone();
    st.locked = false;
    let sid = a.wb.styles.intern(st.clone());
    a.wb.sheets[0].set_style(0, 0, sid);
    st.bold = true;
    let bold = a.wb.styles.intern(st);
    a.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    });
    let outcome = a.execute_cell_batch_tx_opts(
        CellBatchIntent {
            sheet: 0,
            writes: vec![CellWrite::cell_and_style(0, 0, text("value"), bold)],
        },
        None,
        (0, 0, 0),
        false,
        true,
    );
    assert!(outcome.is_err());
    assert_eq!(a.undo.depth(), (0, 0));
    assert_eq!(a.wb.sheets[0].value(0, 0), Value::Empty);
    assert_eq!(a.wb.sheets[0].style_of(0, 0), sid);
}

#[test]
fn m41_style_undo_other_value() {
    let env = TestEnv::new("review-style");
    let (mut h, mut g) = sort_apps_with_baseline(&env, |_| {});
    g.execute_cell_batch_tx_opts(
        CellBatchIntent {
            sheet: 0,
            writes: vec![CellWrite::cell(6, 0, text("guest"))],
        },
        None,
        (0, 6, 0),
        false,
        true,
    )
    .unwrap();
    until(&mut h, &mut g, |h, _| {
        h.wb.sheets[0].value(6, 0) == Value::Text("guest".into())
    });
    let mut st = h.wb.styles.get(0).clone();
    st.italic = true;
    let sid = h.wb.styles.intern(st);
    h.execute_cell_batch_tx_opts(
        CellBatchIntent {
            sheet: 0,
            writes: vec![CellWrite::style(6, 0, sid)],
        },
        None,
        (0, 6, 0),
        false,
        true,
    )
    .unwrap();
    until(&mut h, &mut g, |_, g| {
        g.wb.styles.get(g.wb.sheets[0].style_of(6, 0)).italic
    });
    let author = h
        .doc
        .collab
        .peer
        .as_ref()
        .unwrap()
        .cells
        .get(&(0, 6, 0))
        .unwrap()
        .site;
    for redo in [false, true, false] {
        assert!(h.apply_undo(redo), "{}", h.status);
        until(&mut h, &mut g, |_, guest| {
            guest
                .wb
                .styles
                .get(guest.wb.sheets[0].style_of(6, 0))
                .italic
                == redo
        });
        for app in [&h, &g] {
            assert_eq!(
                app.wb.styles.get(app.wb.sheets[0].style_of(6, 0)).italic,
                redo
            );
            assert_eq!(app.wb.sheets[0].value(6, 0), Value::Text("guest".into()));
            assert_eq!(
                app.doc
                    .collab
                    .peer
                    .as_ref()
                    .unwrap()
                    .cells
                    .get(&(0, 6, 0))
                    .unwrap()
                    .site,
                author
            );
        }
    }

    // The toolbar records a pre-applied Action instead of a CellBatch.
    h.sel = (6, 0);
    h.sel_end = h.sel;
    h.apply_style(|st| st.italic = true);
    until(&mut h, &mut g, |_, g| {
        g.wb.styles.get(g.wb.sheets[0].style_of(6, 0)).italic
    });
    assert!(h.apply_undo(false), "{}", h.status);
    until(&mut h, &mut g, |_, g| {
        !g.wb.styles.get(g.wb.sheets[0].style_of(6, 0)).italic
    });
    assert_eq!(
        h.doc
            .collab
            .peer
            .as_ref()
            .unwrap()
            .cells
            .get(&(0, 6, 0))
            .unwrap()
            .site,
        author
    );
}

fn prepare_replace_fragments(h: &mut SheetApp, g: &mut SheetApp) {
    h.workspace.has_open_workbook = true;
    for r in 0..10000 {
        h.wb.sheets[0].set(r, 2, text("before"));
        g.wb.sheets[0].set(r, 2, text("before"));
    }
    h.find.find = "before".into();
    h.find.replace = "after".into();
    h.replace_all();
    let start = std::time::Instant::now();
    while h.find_jobs.find_scan.is_some() {
        h.poll_find_scan();
        assert!(start.elapsed().as_secs() < 15);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(h.wb.sheets[0].value(9999, 2), Value::Text("after".into()));
    assert!(
        !h.find_jobs.replace_broadcast.is_empty(),
        "must switch before delivery completes"
    );
}

fn check_replace_disconnect(
    name: &str,
    sender_is_host: bool,
    disconnect: impl FnOnce(&mut SheetApp),
) {
    let env = TestEnv::new(name);
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    let (sender, receiver) = if sender_is_host {
        (&mut host, &mut guest)
    } else {
        (&mut guest, &mut host)
    };
    prepare_replace_fragments(sender, receiver);
    disconnect(sender);
    assert!(sender.net.is_none(), "the original session must actually close");
    assert!(sender.find_jobs.replace_broadcast.is_empty());
    assert_replace_received(name, receiver);
}

fn assert_replace_received(name: &str, receiver: &mut SheetApp) {
    // Only pump the surviving peer. Neither another sender frame nor reopening
    // the document should be necessary to deliver the committed replacement.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let expected = Value::Text("after".into());
    while receiver.wb.sheet(0).value(9999, 2) != expected
        && std::time::Instant::now() < deadline
    {
        receiver.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    for row in 0..10_000 {
        assert_eq!(
            receiver.wb.sheet(0).value(row, 2), expected,
            "{name}: missing replacement at C{} after disconnect", row + 1
        );
    }
}

#[test]
fn m41_replace_disconnect_parked_tab_close() {
    check_replace_disconnect("m41-replace-parked-tab-close", false, |app| {
        let uid = app.doc_uid;
        app.open_in_new_tab(std::path::PathBuf::new());
        assert_ne!(app.doc_uid, uid);
        assert!(matches!(&app.workspace.tabs[0], crate::TabSlot::Parked(doc)
            if doc.core.doc_uid == uid && doc.core.net.is_some()));
        app.force_close_tab(0);
        assert_eq!(app.workspace.tabs.len(), 1);
    });
}

#[test]
fn m41_replace_disconnect_direct_window_drop() {
    let name = "m41-replace-direct-window-drop";
    let env = TestEnv::new(name);
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    prepare_replace_fragments(&mut host, &mut guest);
    drop(host);
    assert_replace_received(name, &mut guest);
}

#[test]
fn m41_replace_disconnect_host_leave() {
    check_replace_disconnect("m41-replace-host-leave", true, SheetApp::leave_session);
}

#[test]
fn m41_replace_disconnect_guest_leave() {
    check_replace_disconnect("m41-replace-guest-leave", false, SheetApp::leave_session);
}

#[test]
fn m41_replace_disconnect_guest_navigation() {
    check_replace_disconnect(
        "m41-replace-guest-navigation",
        false,
        SheetApp::detach_session_for_navigation,
    );
}

#[test]
fn m41_replace_disconnect_active_tab_close() {
    check_replace_disconnect("m41-replace-tab-close", true, |app| {
        let uid = app.doc_uid;
        app.force_close_tab(app.workspace.active_tab);
        assert_ne!(app.doc_uid, uid);
    });
}

#[test]
fn m41_replace_disconnect_host_after_ui_queue_drained() {
    check_replace_disconnect("m41-replace-net-flush", true, |app| {
        while app.drain_replace_broadcast() {}
        assert!(app.find_jobs.replace_broadcast.is_empty());
        app.leave_session();
    });
}

#[test]
fn m41_replace_switch() {
    let env = TestEnv::new("review-replace");
    let (mut h, mut g) = sort_apps_with_baseline(&env, |_| {});
    prepare_replace_fragments(&mut h, &mut g);
    let uid = h.doc_uid;
    h.open_in_new_tab(std::path::PathBuf::new());
    assert_ne!(h.doc_uid, uid);
    h.switch_tab(0);
    assert_eq!(h.doc_uid, uid);
    until(&mut h, &mut g, |_, g| {
        g.wb.sheets[0].value(9999, 2) == Value::Text("after".into())
    });
    for row in 0..10000 {
        assert_eq!(
            g.wb.sheets[0].value(row, 2),
            Value::Text("after".into()),
            "row {row}"
        );
    }
}

#[test]
fn m41_paste_permission_merge_only_change_is_atomic() {
    let _env = TestEnv::new("m41-merge-permission");
    let ctx = egui::Context::default();
    crate::clear_test_clipboard();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let unlocked = app.wb.styles.intern(sheetcore::style::CellStyle {
        locked: false,
        ..Default::default()
    });
    let sh = &mut app.wb.sheets[0];
    for r in 0..2 {
        for c in 0..2 {
            sh.set_style(r, c, unlocked);
        }
    }
    sh.set(0, 0, text("source"));
    sh.merge_range(0, 0, 0, 1);
    sh.set(1, 0, text("target"));
    sh.set(1, 1, text("keep"));
    sh.protection = Some(Default::default());
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clip_copy(false, &ctx);
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.clip_paste(false, app.clipboard.clip_stamp.clone());
    assert!(app.status.contains("受保护"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(1, 0), text("target").value);
    assert_eq!(app.wb.sheet(0).value(1, 1), text("keep").value);
    assert!(app.wb.sheet(0).merge_at(1, 0).is_none());
    assert_eq!(app.undo.depth(), (0, 0));
    app.wb.sheets[0].protection.as_mut().unwrap().perms.format_cells = true;
    app.clip_paste(false, app.clipboard.clip_stamp.clone());
    assert_eq!(app.wb.sheet(0).merge_at(1, 0), Some((1, 0, 1, 1)));
}

#[test]
fn m41_rich_copy() {
    let _env = crate::test_env::TestEnv::new("review-rich");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();
    let runs = vec![
        sheetcore::richtext::RichRun::plain("a"),
        sheetcore::richtext::RichRun {
            bold: true,
            ..sheetcore::richtext::RichRun::plain("b")
        },
    ];
    a.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("ab".into()),
            formula: None,
        },
    );
    a.wb.sheets[0].rich.insert((0, 0), runs.clone());
    a.sel = (0, 0);
    a.sel_end = a.sel;
    a.clip_copy(false, &ctx);
    // The snapshot must not read the current source at paste time.
    a.wb.sheets[0].rich.remove(&(0, 0));
    a.sel = (1, 0);
    a.sel_end = a.sel;
    a.clip_paste(false, a.clipboard.clip_stamp.clone());
    assert_eq!(a.wb.sheets[0].value(1, 0), Value::Text("ab".into()));
    assert_eq!(a.wb.sheets[0].rich.get(&(1, 0)), Some(&runs));
    assert!(a.apply_undo(false), "{}", a.status);
    assert_eq!(a.wb.sheets[0].value(1, 0), Value::Empty);
    assert!(!a.wb.sheets[0].rich.contains_key(&(1, 0)));
    assert!(a.apply_undo(true), "{}", a.status);
    assert_eq!(a.wb.sheets[0].rich.get(&(1, 0)), Some(&runs));

    // A repeated paste over identical literals has no value delta. History
    // must still restore the previous character runs, including an empty set.
    let old = vec![sheetcore::richtext::RichRun {
        italic: true,
        ..sheetcore::richtext::RichRun::plain("ab")
    }];
    for r in 3..=4 {
        a.wb.sheets[0].set(r, 1, text("ab"));
    }
    a.wb.sheets[0].rich.insert((3, 1), old.clone());
    a.sel = (3, 1);
    a.sel_end = (4, 1);
    a.clip_paste(false, a.clipboard.clip_stamp.clone());
    for r in 3..=4 {
        assert_eq!(a.wb.sheets[0].rich.get(&(r, 1)), Some(&runs));
    }
    assert!(a.apply_undo(false), "{}", a.status);
    assert_eq!(a.wb.sheets[0].rich.get(&(3, 1)), Some(&old));
    assert!(!a.wb.sheets[0].rich.contains_key(&(4, 1)));
    assert!(a.apply_undo(true), "{}", a.status);
    a.sel = (3, 1);
    a.sel_end = a.sel;
    a.clip_paste(true, a.clipboard.clip_stamp.clone());
    assert_eq!(a.wb.sheets[0].value(3, 1), Value::Text("ab".into()));
    assert!(!a.wb.sheets[0].rich.contains_key(&(3, 1)));
    assert!(a.apply_undo(false), "{}", a.status);
    assert_eq!(a.wb.sheets[0].rich.get(&(3, 1)), Some(&runs));
}
