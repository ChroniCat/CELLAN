//! Let real save/load and connection workers run, but delay their foreground
//! polls until after the competing user action. No receiver is replaced.
use super::*;
use crate::document_tasks::JoinStep;

fn local_book(path: &std::path::Path) -> Box<SheetApp> {
    let mut app = new_app();
    app.wb = sheetcore::xlsx::load(path).unwrap();
    app.doc.collab.auto_share = false;
    app.app.autosave = false;
    app
}

fn member_host(env: &TestEnv, value: f64) -> (Box<SheetApp>, PathBuf, String) {
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("shared.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book_with_num(value)).unwrap();
    let mut host = local_book(&path);
    host.app.my_name = "Host".into();
    host.start_host();
    session_lock::flush_io_queue_bounded();
    let lock = session_lock::read(&path).expect("host is ready");
    (host, path, lock.host)
}

fn async_guest(path: &std::path::Path) -> Box<SheetApp> {
    let mut app = local_book(path);
    app.app.my_name = "Guest".into();
    app.doc.collab.host_start_wake_ctx = Some(egui::Context::default());
    app
}

fn joined(host: &mut SheetApp, guest: &mut SheetApp) -> u64 {
    wait_until(12_000, "member join snapshot", || {
        host.poll_net();
        guest.poll_open();
        guest.poll_save();
        guest.poll_net();
        guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot
    });
    assert!(guest.tasks.member_join.is_none());
    guest.net.as_ref().unwrap().handle_id()
}

fn validate_b1(app: &mut SheetApp) {
    use sheetcore::dv::{DataValidation, DvKind, DvStyle};
    app.wb.sheets[0].dv.push(DataValidation {
        ranges: vec![(0, 1, 0, 1)],
        kind: DvKind::Whole,
        f1: "1".into(),
        f2: "10".into(),
        error_style: DvStyle::Warning,
        show_error: true,
        ..Default::default()
    });
}

fn warning_in_b1(app: &mut SheetApp) {
    app.sel = (0, 1);
    app.sel_end = app.sel;
    app.begin_edit(Some("888".into()));
    assert!(!app.commit_edit(None));
    assert!(app.editing.is_none());
    assert_eq!(app.editor.dv_alert.as_ref().unwrap().buf, "888");
}

#[test]
fn member_recovery_rechecks_the_file_room_and_keeps_newer_form_input() {
    use crate::doc_session::DetectedHost;
    let env = TestEnv::new("member-room-and-form");
    let (mut host, path, addr) = member_host(&env, 73.0);
    let lock = session_lock::read(&path).unwrap();
    assert!(!lock.session.is_empty());
    let unrelated = env.path("other.xlsx");
    sheetcore::xlsx::save_atomic(&unrelated, &book_with_num(91.0)).unwrap();
    for mode in ["wrong-file", "new-room", "observed", "fresh", "manual"] {
        let file = if mode == "wrong-file" { &unrelated } else { &path };
        let mut guest = async_guest(file);
        let uid = guest.doc_uid;
        let history = guest.undo.depth();
        let observed = match mode {
            "new-room" => "previous-room".to_string(),
            "observed" => lock.session.clone(),
            _ => String::new(),
        };
        guest.doc.collab.collab_ui_probe_path = Some(file.clone());
        guest.doc.collab.collab_ui_cache = Some((Instant::now(), Some(Arc::new(DetectedHost {
            addr: addr.clone(),
            session: observed.clone(),
        })), false, false));
        guest.dialogs.collab_chart_app.join_addr = addr.clone();
        if mode == "manual" {
            guest.join_shared();
        } else {
            guest.join_detected_host_clean(addr.clone());
            let join = guest.tasks.member_join.as_ref().unwrap();
            assert!(join.step == JoinStep::Probing);
            assert_eq!(join.expected_room, (!observed.is_empty()).then_some(observed));
        }
        // The next form is a different user action, even with the old
        // document still visible while the first probe runs.
        guest.dialogs.collab_chart_app.join_addr = "other input".into();
        guest.dialogs.collab_chart_app.join_password = "unsent test input".into();
        if matches!(mode, "wrong-file" | "new-room") {
            wait_until(10_000, "rejected member probe", || {
                host.poll_net();
                guest.poll_pending_join_probe();
                !guest.tasks.joining_at(JoinStep::Probing)
            });
            assert!(guest.net.is_none() && guest.tasks.member_join.is_none(), "{mode}");
            assert!(guest.status.contains("未加入协作"), "{mode}: {}", guest.status);
            assert_eq!(guest.wb.sheet(0).value(0, 0),
                Value::Number(if mode == "wrong-file" { 91.0 } else { 73.0 }));
            assert_eq!(guest.undo.depth(), history);
        } else {
            wait_until(10_000, "file-bound connection", || {
                host.poll_net();
                guest.poll_pending_join_probe();
                guest.net.is_some()
            });
            if mode != "manual" {
                assert_eq!(guest.tasks.member_join.as_ref().unwrap().expected_room.as_ref(),
                    Some(&lock.session));
            }
            joined(&mut host, &mut guest);
            assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(73.0));
        }
        assert_eq!(guest.doc_uid, uid);
        assert_eq!(guest.dialogs.collab_chart_app.join_addr, "other input", "{mode}");
        assert!(guest.dialogs.collab_chart_app.join_password == "unsent test input", "{mode}");
        if guest.net.is_some() {
            guest.leave_session();
            host.poll_net();
        }
    }
    host.leave_session();
}

#[test]
fn pending_probe_rejects_edited_saved_and_replaced_versions() {
    let env = TestEnv::new("member-join-probe");
    let (mut host, path, addr) = member_host(&env, 100.0);
    for mode in ["edit", "copy", "undo", "instance"] {
        let mut guest = async_guest(&path);
        guest.join_detected_host_clean(addr.clone());
        assert!(guest.tasks.joining_at(JoinStep::Probing));
        if mode == "instance" {
            // Same path, uid and displayed value, new in-place workbook instance.
            guest.doc.bump_instance_epoch();
        } else {
            edit_cell_commit(&mut guest, 0, 0, "555");
            if mode == "copy" {
                let copy = env.path("save-as.xlsx");
                let target = sheetcore::xlsx::SaveTarget::for_workbook(&guest.wb, &copy).unwrap();
                let app = &mut *guest;
                SheetApp::start_document_save_to(
                    &mut app.wb, &mut app.tasks, None, true, &[], None, app.doc_gen,
                    None, Some(target), None,
                ).unwrap();
                wait_for_saves(app);
                assert_eq!(app.wb.path.as_ref(), Some(&copy));
                assert!(!app.wb.dirty);
                assert_eq!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).value(0, 0), Value::Number(555.0));
            } else if mode == "undo" {
                guest.do_undo(false);
                assert!(guest.undo.can_redo());
            }
        }
        let history = guest.undo.depth();
        let gen_before = guest.doc_gen;
        assert!(guest.tasks.joining_at(JoinStep::Probing));
        wait_until(10_000, "probe receipt", || {
            host.poll_net();
            guest.poll_net();
            !guest.tasks.joining_at(JoinStep::Probing)
        });
        assert!(guest.net.is_none() && guest.tasks.member_join.is_none(), "{mode}");
        assert_eq!(guest.doc_gen, gen_before);
        assert_eq!(guest.undo.depth(), history);
        let changed = matches!(mode, "edit" | "copy");
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(if changed { 555.0 } else { 100.0 }));
        if changed {
            guest.do_undo(false);
            assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
        }
    }
    let mut guest = async_guest(&path);
    guest.join_detected_host_clean(addr.clone());
    let first = guest.tasks.member_join.as_ref().unwrap().id;
    guest.join_detected_host_clean(addr);
    assert_ne!(guest.tasks.member_join.as_ref().unwrap().id, first);
    let connection = joined(&mut host, &mut guest);
    guest.poll_net();
    assert_eq!(guest.net.as_ref().unwrap().handle_id(), connection);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn handshake_rechecks_input_before_snapshot_installation() {
    let env = TestEnv::new("member-join-intro");
    let (mut host, path, addr) = member_host(&env, 100.0);
    let mut guest = async_guest(&path);
    let ctx = egui::Context::default();
    guest.caches.ui_ctx = Some(ctx.clone());
    guest.join_detected_host_clean(addr);
    wait_until(10_000, "probe only", || {
        host.poll_net();
        guest.poll_pending_join_probe();
        guest.net.is_some()
    });
    let handle = guest.net.as_ref().unwrap().handle_id();
    assert!(guest.tasks.joining_at(JoinStep::Connecting(handle)));
    // Hold back only foreground polling. Each dispatch pass carries new text,
    // so neither a late Welcome nor the final chunk may replace the workbook.
    wait_until(10_000, "cancel late intro", || {
        host.poll_net();
        let _ = ctx.run(egui::RawInput {
            events: vec![egui::Event::Text("8".into())], ..Default::default()
        }, |_| guest.poll_net());
        guest.net.is_none()
    });
    assert!(guest.status.contains("已保留本地内容"), "{}", guest.status);
    assert!(!guest.doc.collab.joined_doc && guest.tasks.member_join.is_none());
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
    host.leave_session();
}

#[test]
fn member_probe_preserves_a_draft_parked_for_cross_book_reference() {
    let env = TestEnv::new("member-probe-reference");
    let (mut host, path, addr) = member_host(&env, 100.0);
    let other = env.path("lookup.xlsx");
    sheetcore::xlsx::save_atomic(&other, &book_with_num(222.0)).unwrap();
    let mut guest = async_guest(&path);
    let source = guest.doc_uid;
    guest.open_in_new_tab(other);
    wait_for_open(&mut guest);
    let lookup = guest.doc_uid;
    guest.switch_tab(0);
    assert_eq!(guest.doc_uid, source);

    guest.join_detected_host_clean(addr.clone());
    assert!(guest.tasks.joining_at(JoinStep::Probing));
    guest.begin_edit(Some("=100+".into()));
    guest.switch_tab_for_ref(1);
    assert_eq!(guest.doc_uid, lookup);
    assert_eq!(guest.editor.edit_doc_uid, Some(source));
    host.poll_net();
    guest.poll_net();
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(222.0));
    assert_eq!(guest.editing.as_ref().unwrap().buf, "=100+");
    guest.switch_tab_for_ref(0);
    wait_until(10_000, "probe returns with reference draft", || {
        host.poll_net();
        guest.poll_net();
        guest.tasks.member_join.is_none()
    });
    assert_eq!(guest.doc_uid, source);
    assert!(guest.net.is_none() && !guest.doc.collab.joined_doc);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
    assert_eq!(guest.editor.edit_doc_uid, Some(source));
    assert_eq!(guest.editing.as_ref().unwrap().buf, "=100+");

    // During the next connection, edits are already gated before the first
    // snapshot. No new formula can be parked in this second interval.
    guest.cancel_edit();
    guest.join_detected_host_clean(addr);
    wait_until(10_000, "connect without consuming the snapshot", || {
        host.poll_net();
        guest.poll_pending_join_probe();
        guest.net.is_some()
    });
    guest.begin_edit(Some("=200+".into()));
    assert!(guest.editing.is_none());
    assert!(guest.status.contains("正在接收共享工作簿"), "{}", guest.status);
    joined(&mut host, &mut guest);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn saved_copy_preserves_later_draft_warning_and_commit() {
    let env = TestEnv::new("member-copy-draft");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("original.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book_with_num(100.0)).unwrap();
    for mode in ["draft", "warning", "commit", "ime", "incoming"] {
        let mut guest = local_book(&path);
        let uid = guest.doc_uid;
        if mode == "warning" {
            validate_b1(&mut guest);
        }
        edit_cell_commit(&mut guest, 0, 0, "999");
        let copy = env.path(&format!("{mode}.xlsx"));
        guest.save_copy_to_path_and_join_host(copy.clone(), "127.0.0.1:9".into()).unwrap();
        assert!(guest.tasks.joining_at(JoinStep::Saving));
        match mode {
            "warning" => warning_in_b1(&mut guest),
            "commit" => edit_cell_commit(&mut guest, 0, 1, "888"),
            "ime" => guest.editor.idle_ime_composing = true,
            "incoming" => {}
            _ => {
                guest.sel = (0, 1);
                guest.sel_end = guest.sel;
                guest.begin_edit(Some("888".into()));
            }
        }
        let history = guest.undo.depth();
        if mode == "incoming" {
            let ctx = egui::Context::default();
            guest.caches.ui_ctx = Some(ctx.clone());
            wait_until(10_000, "save poll before text delivery", || {
                let _ = ctx.run(egui::RawInput {
                    events: vec![egui::Event::Text("8".into())], ..Default::default()
                }, |ctx| {
                    guest.poll_save();
                    assert!(SheetApp::incoming_cell_text(ctx));
                });
                !guest.has_pending_save()
            });
        } else {
            wait_for_saves(&mut guest);
        }
        guest.poll_open();
        assert!(guest.tasks.member_join.is_none() && guest.tasks.open_rx.is_none());
        assert!(guest.net.is_none());
        assert_eq!(guest.doc_uid, uid);
        assert_eq!(guest.wb.path.as_ref(), Some(&copy));
        assert_eq!(guest.undo.depth(), history);
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(999.0));
        match mode {
            "warning" => assert_eq!(guest.editor.dv_alert.as_ref().unwrap().buf, "888"),
            "draft" => assert_eq!(guest.editing.as_ref().unwrap().buf, "888"),
            "ime" => assert!(guest.editor.idle_ime_composing),
            "incoming" => assert!(guest.editing.is_none()),
            _ => {
                assert!(guest.wb.dirty);
                assert_eq!(guest.wb.sheet(0).value(0, 1), Value::Number(888.0));
                guest.do_undo(false);
                assert_eq!(guest.wb.sheet(0).value(0, 1), Value::Empty);
            }
        }
        let disk = sheetcore::xlsx::load(&copy).unwrap();
        assert_eq!(disk.sheet(0).value(0, 0), Value::Number(999.0));
        assert_eq!(disk.sheet(0).value(0, 1), Value::Empty);
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(100.0));
    }
}

#[test]
fn parked_copy_waits_for_foreground_validation_and_reloads_only_its_owner() {
    let env = TestEnv::new("member-copy-switch");
    let (mut host, path, addr) = member_host(&env, 100.0);
    let other = env.path("other.xlsx");
    sheetcore::xlsx::save_atomic(&other, &book_with_num(222.0)).unwrap();
    for mode in ["warning", "draft", "free"] {
        let mut guest = async_guest(&path);
        let owner = guest.doc_uid;
        guest.open_in_new_tab(other.clone());
        wait_for_open(&mut guest);
        let sibling = guest.doc_uid;
        assert_ne!(sibling, owner);
        if mode == "warning" {
            validate_b1(&mut guest);
        }
        edit_cell_commit(&mut guest, 0, 0, "555");
        let history = guest.undo.depth();
        guest.switch_tab(0);
        assert_eq!(guest.doc_uid, owner);
        edit_cell_commit(&mut guest, 0, 0, "999");
        let copy = env.path(&format!("saved-{mode}.xlsx"));
        guest.save_copy_to_path_and_join_host(copy.clone(), addr.clone()).unwrap();
        guest.switch_tab(1);
        assert_eq!(guest.doc_uid, sibling);
        match mode {
            "warning" => warning_in_b1(&mut guest),
            "draft" => {
                guest.sel = (0, 1);
                guest.sel_end = guest.sel;
                guest.begin_edit(Some("888".into()));
            }
            _ => {}
        }
        wait_for_saves(&mut guest);
        if mode != "free" {
            assert_eq!(guest.doc_uid, sibling);
            assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(555.0));
            assert!(guest.tasks.open_rx.is_none() && guest.tasks.member_join.is_none());
            assert_eq!(guest.undo.depth(), history);
            let TabSlot::Parked(a) = &guest.workspace.tabs[0] else { panic!("missing A") };
            assert!(a.core.tasks.joining_at(JoinStep::AwaitingReload));
            assert_eq!(a.core.wb.path.as_ref(), Some(&copy));
            if mode == "warning" {
                assert_eq!(guest.editor.dv_alert.as_ref().unwrap().buf, "888");
                guest.resolve_dv_alert(DvAlertChoice::Secondary);
            }
            assert_eq!(guest.editing.as_ref().unwrap().buf, "888");
            guest.cancel_edit();
            guest.poll_save();
            assert_eq!(guest.doc_uid, sibling, "no repeated automatic switch");
            guest.switch_tab(0);
            guest.poll_save();
        }
        assert_eq!(guest.doc_uid, owner);
        assert!(guest.tasks.joining_at(JoinStep::Loading));
        assert_eq!(guest.tasks.open_path.as_ref(), Some(&path));
        let connection = joined(&mut host, &mut guest);
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
        guest.switch_tab(1);
        assert_eq!(guest.doc_uid, sibling);
        assert_eq!(guest.wb.path.as_ref(), Some(&other));
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(555.0));
        assert!(guest.wb.dirty);
        assert_eq!(guest.undo.depth(), history);
        guest.do_undo(false);
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(222.0));
        guest.switch_tab(0);
        assert_eq!(joined(&mut host, &mut guest), connection);
        guest.leave_session();
        assert_eq!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).value(0, 0), Value::Number(999.0));
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(100.0));
        assert_eq!(sheetcore::xlsx::load(&other).unwrap().sheet(0).value(0, 0), Value::Number(222.0));
    }
    host.leave_session();
}

#[test]
fn parked_reload_joins_once_on_activation_and_ignores_pointer_motion() {
    let env = TestEnv::new("member-parked-reload");
    let (mut host, path, addr) = member_host(&env, 417.0);
    let mut guest = async_guest(&path);
    let owner = guest.doc_uid;
    edit_cell_commit(&mut guest, 0, 0, "999");
    let previous = (guest.doc_gen, guest.doc.instance_epoch);
    guest.discard_local_edits_and_join_host(addr);
    assert!(guest.tasks.joining_at(JoinStep::Loading));
    guest.open_in_new_tab(PathBuf::new());
    let sibling = guest.doc_uid;
    edit_cell_commit(&mut guest, 0, 0, "222");
    wait_until(10_000, "load on parked A", || {
        guest.poll_open();
        matches!(&guest.workspace.tabs[0], TabSlot::Parked(a)
            if a.core.tasks.joining_at(JoinStep::Loaded) && a.core.tasks.open_rx.is_none())
    });
    for _ in 0..3 {
        guest.poll_net();
        guest.poll_open();
    }
    assert_eq!(guest.doc_uid, sibling);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(222.0));
    assert!(guest.net.is_none());
    let TabSlot::Parked(a) = &guest.workspace.tabs[0] else { panic!("missing A") };
    assert!(a.core.net.is_none() && a.core.tasks.joining_at(JoinStep::Loaded));
    assert_eq!(a.core.wb.sheet(0).value(0, 0), Value::Number(417.0));
    assert_eq!(a.core.doc_gen, previous.0);
    assert_ne!(a.state.instance_epoch, previous.1);
    assert!(!a.core.undo.can_undo());
    guest.switch_tab(0);
    assert_eq!(guest.doc_uid, owner);
    let ctx = egui::Context::default();
    guest.caches.ui_ctx = Some(ctx.clone());
    let _ = ctx.run(egui::RawInput {
        events: vec![egui::Event::PointerMoved(egui::pos2(80.0, 80.0))], ..Default::default()
    }, |_| guest.poll_open());
    assert!(guest.tasks.joining_at(JoinStep::Probing));
    let handle = joined(&mut host, &mut guest);
    guest.switch_tab(1);
    assert_eq!(guest.doc_uid, sibling);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(222.0));
    guest.switch_tab(0);
    assert_eq!(joined(&mut host, &mut guest), handle);
    assert_eq!(guest.wb.path.as_ref(), Some(&path));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn failed_cancelled_and_superseded_reloads_keep_local_history() {
    let env = TestEnv::new("member-reload-abort");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["failed", "cancelled", "replaced"] {
        let path = env.path(&format!("{mode}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &book_with_num(417.0)).unwrap();
        let mut guest = async_guest(&path);
        edit_cell_commit(&mut guest, 0, 0, "999");
        let generation = guest.doc_gen;
        let history = guest.undo.depth();
        if mode == "failed" {
            std::fs::rename(&path, env.path("moved.xlsx")).unwrap();
        }
        guest.discard_local_edits_and_join_host("127.0.0.1:9".into());
        assert!(guest.tasks.joining_at(JoinStep::Loading));
        if mode == "cancelled" {
            guest.tasks.open_ctrl.as_ref().unwrap().cancel();
        } else if mode == "replaced" {
            guest.doc.bump_instance_epoch();
        }
        wait_for_open(&mut guest);
        guest.poll_open();
        guest.poll_net();
        assert!(guest.net.is_none() && guest.tasks.member_join.is_none(), "{mode}");
        assert_eq!(guest.doc_gen, generation);
        assert_eq!(guest.undo.depth(), history);
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(999.0));
        guest.do_undo(false);
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(417.0));
    }
}

#[test]
fn parked_copy_survives_foreground_paste_and_visiting_formula() {
    let env = TestEnv::new("member-copy-reference");
    let (mut host, path, addr) = member_host(&env, 100.0);
    let mut guest = async_guest(&path);
    let owner = guest.doc_uid;
    edit_cell_commit(&mut guest, 0, 0, "999");
    let copy = env.path("copy.xlsx");
    guest.save_copy_to_path_and_join_host(copy.clone(), addr).unwrap();
    guest.open_in_new_tab(PathBuf::new());
    let sibling = guest.doc_uid;
    edit_cell_commit(&mut guest, 0, 0, "222");
    guest.sel = (0, 0);
    guest.sel_end = guest.sel;
    // The save poll runs before background paste delivery in a real frame.
    let paste = guest.begin_background_paste(false);
    wait_for_saves(&mut guest);
    assert_eq!(guest.doc_uid, sibling);
    let TabSlot::Parked(a) = &guest.workspace.tabs[0] else { panic!("missing A") };
    assert!(a.core.tasks.joining_at(JoinStep::AwaitingReload));
    let join_id = a.core.tasks.member_join.as_ref().unwrap().id;
    let xml = r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table><Row><Cell><Data ss:Type="Number">42</Data></Cell></Row></Table></Worksheet></Workbook>"#;
    paste.send(Ok(sheetcore::clipboard_xmlss::parse_sparse_ext(xml, false).unwrap())).unwrap();
    guest.poll_background_paste();
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(42.0));
    guest.do_undo(false);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(222.0));

    // B visits the saved copy before A's reload has been claimed.
    guest.begin_edit(Some("=100+".into()));
    guest.switch_tab_for_ref(0);
    guest.poll_save();
    guest.poll_open();
    assert_eq!(guest.doc_uid, owner);
    assert_eq!(guest.wb.path.as_ref(), Some(&copy));
    assert!(guest.tasks.joining_at(JoinStep::AwaitingReload));
    assert_eq!(guest.editor.edit_doc_uid, Some(sibling));
    assert_eq!(guest.editing.as_ref().unwrap().buf, "=100+");
    guest.cancel_edit();
    assert_eq!(guest.doc_uid, sibling);

    // A normal activation starts the loader. Until it installs the original,
    // another pick stays on B; after installation the pick may visit A.
    guest.switch_tab(0);
    guest.poll_save();
    assert!(guest.tasks.joining_at(JoinStep::Loading));
    guest.switch_tab(1);
    guest.begin_edit(Some("=200+".into()));
    guest.switch_tab_for_ref(0);
    assert_eq!(guest.doc_uid, sibling);
    assert_eq!(guest.editing.as_ref().unwrap().buf, "=200+");
    wait_until(10_000, "parked replacement delivered", || {
        guest.poll_open();
        matches!(&guest.workspace.tabs[0], TabSlot::Parked(a)
            if a.core.tasks.joining_at(JoinStep::Loaded) && a.core.tasks.open_rx.is_none())
    });
    guest.switch_tab_for_ref(0);
    guest.poll_open();
    guest.poll_save();
    assert_eq!(guest.doc_uid, owner);
    assert_eq!(guest.wb.path.as_ref(), Some(&path));
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
    assert!(guest.net.is_none() && guest.tasks.joining_at(JoinStep::Loaded));
    assert_eq!(guest.tasks.member_join.as_ref().unwrap().id, join_id);
    assert_eq!(guest.editor.edit_doc_uid, Some(sibling));
    assert_eq!(guest.editing.as_ref().unwrap().buf, "=200+");
    guest.cancel_edit();
    assert_eq!(guest.doc_uid, sibling);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(222.0));
    guest.switch_tab(0);
    joined(&mut host, &mut guest);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
    assert_eq!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).value(0, 0), Value::Number(999.0));
    guest.leave_session();
    host.leave_session();
}

fn assert_reload_stopped(guest: &SheetApp, owner: u64) -> &str {
    assert_eq!(guest.doc_uid, owner);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(999.0));
    assert!(guest.net.is_none() && guest.tasks.member_join.is_none());
    assert!(guest.tasks.open_rx.is_none() && guest.tasks.open_path.is_none() && !guest.tasks.busy);
    assert!(guest.tasks.open_ctrl.is_none() && guest.tasks.pending_duplicate_owner.is_none());
    assert!(guest.tasks.open_aux_rx.is_none() && guest.tasks.base_hash_rx.is_none());
    assert!(guest.tasks.pending_open_password.is_none() && guest.dialogs.security.pw_prompt.is_none());
    let load = &guest.doc.load;
    let notice = load.notice.iter().chain(&load.notice_queue)
        .find(|n| n.tag == Some("member_reload_failed")).expect("reload feedback on its own tab");
    assert_eq!(notice.target_doc_uid, Some(owner));
    assert!(notice.detail.contains("已保留"), "{}", notice.detail);
    &notice.detail
}

#[test]
fn delayed_copy_reload_yields_to_newer_tab_opening_the_original() {
    let env = TestEnv::new("member-copy-duplicate");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("original.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book_with_num(100.0)).unwrap();
    std::fs::create_dir_all(env.path("alias")).unwrap();
    for parked in [false, true] {
        let mut guest = async_guest(&path);
        let owner = guest.doc_uid;
        edit_cell_commit(&mut guest, 0, 0, "999");
        let copy = env.path(&format!("copy-{parked}.xlsx"));
        guest.save_copy_to_path_and_join_host(copy.clone(), "127.0.0.1:9".into()).unwrap();
        guest.open_in_new_tab(PathBuf::new());
        let sibling = guest.doc_uid;
        guest.begin_edit(Some("222".into()));
        wait_for_saves(&mut guest);
        assert_eq!(guest.doc_uid, sibling);
        guest.cancel_edit();
        // C already owns a load request, but has not polled its worker. A is
        // the older document, so comparing just the uids would miss this.
        let request = if parked { env.path("alias").join("..").join("original.xlsx") } else { path.clone() };
        guest.open_in_new_tab(request);
        assert_eq!(guest.workspace.tabs.len(), 3);
        assert!(guest.doc_uid > owner && guest.tasks.open_rx.is_some());
        guest.switch_tab(0);
        guest.poll_save();
        assert!(guest.tasks.joining_at(JoinStep::Loading));
        if parked { guest.switch_tab(1); }
        wait_until(10_000, "both open workers", || {
            guest.poll_open();
            guest.tasks.open_rx.is_none() && guest.workspace.tabs.iter().all(|tab|
                !matches!(tab, TabSlot::Parked(doc) if doc.core.tasks.open_rx.is_some()))
        });
        if parked {
            assert_eq!(guest.doc_uid, sibling);
            guest.switch_tab(0);
        }
        assert!(assert_reload_stopped(&guest, owner).contains("另一标签"));
        assert_eq!(guest.wb.path.as_ref(), Some(&copy));
        assert_eq!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).value(0, 0), Value::Number(999.0));
        assert_eq!(guest.workspace.tabs.len(), 3);
        guest.switch_tab(2);
        assert_eq!(std::fs::canonicalize(guest.wb.path.as_ref().unwrap()).unwrap(),
            std::fs::canonicalize(&path).unwrap());
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
    }
}

#[test]
fn parked_reload_failures_notify_only_owner_and_keep_undo() {
    let env = TestEnv::new("member-parked-failure");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["failed", "cancelled", "replaced"] {
        let path = env.path(&format!("{mode}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &book_with_num(417.0)).unwrap();
        let mut guest = async_guest(&path);
        let owner = guest.doc_uid;
        edit_cell_commit(&mut guest, 0, 0, "999");
        let history = guest.undo.depth();
        if mode == "failed" {
            std::fs::rename(&path, env.path("moved.xlsx")).unwrap();
        }
        guest.discard_local_edits_and_join_host("127.0.0.1:9".into());
        assert!(guest.tasks.joining_at(JoinStep::Loading));
        if mode == "cancelled" {
            guest.tasks.open_ctrl.as_ref().unwrap().cancel();
        } else if mode == "replaced" {
            guest.doc.bump_instance_epoch();
        }
        guest.open_in_new_tab(PathBuf::new());
        let sibling = guest.doc_uid;
        edit_cell_commit(&mut guest, 0, 0, "222");
        let status = guest.status.clone();
        wait_until(10_000, "parked reload failure", || {
            guest.poll_open();
            matches!(&guest.workspace.tabs[0], TabSlot::Parked(a) if a.core.tasks.open_rx.is_none())
        });
        assert_eq!(guest.doc_uid, sibling);
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(222.0));
        assert_eq!(guest.status, status);
        let load = &guest.doc.load;
        assert!(!load.notice.iter().chain(&load.notice_queue).any(|n| n.tag == Some("member_reload_failed")));
        guest.switch_tab(0);
        guest.poll_open();
        let expected = match mode { "cancelled" => "取消", "replaced" => "已变化", _ => "打开失败" };
        let detail = assert_reload_stopped(&guest, owner);
        assert!(detail.contains(expected), "{detail}");
        assert_eq!(guest.undo.depth(), history);
        guest.do_undo(false);
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(417.0));
    }
}

#[test]
fn member_password_reload_preserves_local_content_and_allows_manual_open() {
    let env = TestEnv::new("member-reload-prompt");
    env.sc("SC_AUTO_SHARE", "0");
    for save_copy in [false, true] {
        let path = env.path(&format!("original-{save_copy}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &book_with_num(417.0)).unwrap();
        let mut guest = async_guest(&path);
        let owner = guest.doc_uid;
        edit_cell_commit(&mut guest, 0, 0, "999");
        let copy = env.path("copy.xlsx");
        if save_copy {
            guest.save_copy_to_path_and_join_host(copy.clone(), "127.0.0.1:9".into()).unwrap();
            guest.open_in_new_tab(PathBuf::new());
            guest.begin_edit(Some("222".into()));
            wait_for_saves(&mut guest);
            guest.cancel_edit();
        }
        // The original now requires a prompt. Its ordinary open dialog cannot
        // resume on top of a dirty workbook or on a tab bound to a saved copy.
        let mut updated = sheetcore::xlsx::load(&path).unwrap();
        updated.encryption = Some(sheetcore::crypto::EncryptionSettings {
            password: "fixture".into(), spin: 1000,
        });
        sheetcore::xlsx::save_atomic(&path, &updated).unwrap();
        if save_copy {
            guest.switch_tab(0);
            guest.poll_save();
        } else {
            guest.discard_local_edits_and_join_host("127.0.0.1:9".into());
        }
        assert!(guest.tasks.joining_at(JoinStep::Loading));
        if save_copy {
            guest.switch_tab(1);
            wait_until(10_000, "parked password result", || {
                guest.poll_open();
                matches!(&guest.workspace.tabs[0], TabSlot::Parked(a) if a.core.tasks.open_rx.is_none())
            });
            assert!(guest.dialogs.security.pw_prompt.is_none());
            guest.switch_tab(0);
        }
        wait_for_open(&mut guest);
        let detail = assert_reload_stopped(&guest, owner);
        assert!(detail.contains("密码") && detail.contains("手动打开原文件"), "{detail}");
        if save_copy {
            assert_eq!(guest.wb.path.as_ref(), Some(&copy));
            assert_eq!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).value(0, 0), Value::Number(999.0));
            guest.open_in_new_tab(path.clone());
            wait_for_open(&mut guest);
            assert_ne!(guest.doc_uid, owner);
            assert_eq!(guest.dialogs.security.pw_prompt.as_ref().unwrap().0, path);
        } else {
            assert_eq!(guest.wb.path.as_ref(), Some(&path));
            assert!(guest.wb.dirty);
            guest.do_undo(false);
            assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(417.0));
        }
    }
}

#[test]
fn member_intro_rechecks_input_after_buffering_welcome() {
    use crate::net::NetEvent;
    let env = TestEnv::new("member-intro-frames");
    let (mut host, path, addr) = member_host(&env, 100.0);
    // The incoming snapshot must be distinguishable from the local file.
    edit_cell_commit(&mut host, 0, 0, "777");
    host.poll_net();
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(777.0));
    for late_text in [true, false] {
        let mut guest = async_guest(&path);
        let owner = guest.doc_uid;
        let generation = guest.doc_gen;
        let history = guest.undo.depth();
        let ctx = egui::Context::default();
        guest.caches.ui_ctx = Some(ctx.clone());
        guest.join_detected_host_clean(addr.clone());
        wait_until(10_000, "connect before polling member events", || {
            host.poll_net();
            guest.poll_pending_join_probe();
            guest.net.is_some()
        });
        let handle = guest.net.as_ref().unwrap().handle_id();
        let mut saw_welcome = false;
        wait_until(12_000, "member snapshot terminal receipt", || {
            host.poll_net();
            // Prefetch one real loopback event per frame, in FIFO order. The
            // connection, its receiver and the intro buffer stay in production.
            let net = guest.net.as_ref().expect("connection ended before snapshot");
            assert_eq!(net.handle_id(), handle);
            let Ok(event) = net.events.try_recv() else { return false };
            let welcome = matches!(&event, NetEvent::Welcome { .. });
            let done = matches!(&event, NetEvent::SnapshotDone
                | NetEvent::PreparedSnapshotDone(_) | NetEvent::DeltaSnapshotDone(_));
            let mut input = egui::RawInput::default();
            if done {
                assert!(saw_welcome && matches!(net.takeover.intro.first(), Some(NetEvent::Welcome { .. })));
                input.events.push(if late_text {
                    egui::Event::Text("8".into())
                } else {
                    egui::Event::PointerMoved(egui::pos2(80.0, 80.0))
                });
            }
            assert!(guest.doc.collab.pending_bg_net_events.is_empty());
            guest.doc.collab.pending_bg_net_events.push(event);
            let _ = ctx.run(input, |ctx| {
                if guest.doc.collab.pending_bg_net_events.is_empty() { return; }
                assert_eq!(SheetApp::incoming_cell_text(ctx), done && late_text);
                guest.doc.collab.pending_dispatch = Some((ctx.clone(), Instant::now()));
                guest.poll_net();
                if done && late_text {
                    assert!(SheetApp::incoming_cell_text(ctx), "join must leave input for the editor");
                }
            });
            if welcome {
                assert!(!saw_welcome);
                saw_welcome = true;
                let intro = &guest.net.as_ref().unwrap().takeover.intro;
                assert!(matches!(intro.as_slice(), [NetEvent::Welcome { .. }]));
            }
            if !done {
                assert!(guest.tasks.joining_at(JoinStep::Connecting(handle)));
                assert!(!guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot);
                assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
            }
            done
        });
        assert!(guest.tasks.member_join.is_none());
        if late_text {
            assert!(guest.net.is_none() && !guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot);
            assert!(guest.status.contains("已保留本地内容"), "{}", guest.status);
            assert_eq!(guest.doc_uid, owner);
            assert_eq!(guest.wb.path.as_ref(), Some(&path));
            assert_eq!(guest.doc_gen, generation);
            assert_eq!(guest.undo.depth(), history);
            assert!(!guest.wb.dirty);
            assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
        } else {
            assert!(guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot);
            assert_eq!(guest.net.as_ref().unwrap().handle_id(), handle);
            assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(777.0));
            guest.leave_session();
        }
    }
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(100.0));
    host.leave_session();
}

#[test]
fn ready_member_probe_waits_while_another_workbook_picks_a_reference() {
    let env = TestEnv::new("member-probe-visit");
    let (mut host, path, addr) = member_host(&env, 100.0);
    let other = env.path("formula.xlsx");
    sheetcore::xlsx::save_atomic(&other, &book_with_num(222.0)).unwrap();
    let mut guest = async_guest(&path);
    let owner = guest.doc_uid;
    guest.open_in_new_tab(other);
    wait_for_open(&mut guest);
    let sibling = guest.doc_uid;
    guest.switch_tab(0);
    // Only the A probe uses this context. Its worker requests repaint after
    // sending the receipt, so the test doesn't rely on sleeping long enough.
    let wake = egui::Context::default();
    let (tx, rx) = mpsc::channel();
    wake.set_request_repaint_callback(move |_| { let _ = tx.send(()); });
    guest.doc.collab.host_start_wake_ctx = Some(wake);
    guest.join_detected_host_clean(addr);
    assert!(guest.tasks.joining_at(JoinStep::Probing));
    let id = guest.tasks.member_join.as_ref().unwrap().id;
    guest.switch_tab(1);
    guest.begin_edit(Some("=222+".into()));
    guest.switch_tab_for_ref(0);
    assert_eq!(guest.doc_uid, owner);
    wait_until(10_000, "probe result posted", || {
        host.poll_net();
        rx.try_recv().is_ok()
    });
    guest.poll_pending_join_probe();
    guest.poll_net();
    assert!(guest.net.is_none() && guest.tasks.joining_at(JoinStep::Probing));
    assert_eq!(guest.tasks.member_join.as_ref().unwrap().id, id);
    assert_eq!(guest.editor.edit_doc_uid, Some(sibling));
    assert_eq!(guest.editing.as_ref().unwrap().buf, "=222+");
    guest.cancel_edit();
    assert_eq!(guest.doc_uid, sibling);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(222.0));
    guest.switch_tab(0);
    guest.poll_pending_join_probe();
    let handle = guest.net.as_ref().expect("resume the ready receipt").handle_id();
    assert!(guest.tasks.joining_at(JoinStep::Connecting(handle)));
    assert_eq!(guest.tasks.member_join.as_ref().unwrap().id, id);
    assert_eq!(joined(&mut host, &mut guest), handle);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
    guest.leave_session();
    host.leave_session();
}

fn parked_copy_receipt_frame(shortcut: Option<egui::Key>) {
    use egui::{Event, Key, Modifiers};

    let env = TestEnv::new("member-copy-frame");
    let (mut host, original, addr) = member_host(&env, 100.0);
    let copy = env.path("local-copy.xlsx");
    let other = env.path("foreground.xlsx");
    sheetcore::xlsx::save_atomic(&other, &book_with_num(222.0)).unwrap();
    let mut guest = async_guest(&original);
    guest.app.prefs.name_onboarded = true;
    guest.app.prefs.autorecover = false;
    guest.app.prefs.backup_enabled = false;
    guest.app.prefs.local_history = false;
    let ctx = guest.caches.ui_ctx.clone().unwrap();
    let mut frame = eframe::Frame::_new_kittest();
    let mut time = 0.0;
    let mut draw = |app: &mut SheetApp, events| {
        time += 0.04;
        let _ = ctx.run(egui::RawInput {
            time: Some(time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440., 900.))),
            events,
            modifiers: Modifiers::NONE,
            ..Default::default()
        }, |ctx| eframe::App::update(app, ctx, &mut frame));
    };
    let tap = |key, modifiers| {
        // Ctrl has already been released by the end of the frame.
        [true, false].into_iter().map(|pressed| Event::Key {
            key, physical_key: Some(key), pressed, repeat: false,
            modifiers: if pressed { modifiers } else { Modifiers::NONE },
        }).collect::<Vec<_>>()
    };

    let owner = guest.doc_uid;
    guest.open_in_new_tab(other.clone());
    wait_for_open(&mut guest);
    let foreground = guest.doc_uid;
    assert_ne!(foreground, owner);
    edit_cell_commit(&mut guest, 0, 0, "555");
    for _ in 0..3 {
        draw(&mut guest, vec![]);
    }
    assert_eq!(guest.undo.depth(), (1, 0));
    assert!(guest.wb.dirty && guest.editing.is_none());
    guest.switch_tab(0);
    assert_eq!(guest.doc_uid, owner);
    edit_cell_commit(&mut guest, 0, 0, "999");
    guest.save_copy_to_path_and_join_host(copy.clone(), addr).unwrap();
    let request = guest.tasks.member_join.as_ref().unwrap().id;
    guest.switch_tab(1);
    assert_eq!(guest.doc_uid, foreground);

    // With local history off there is no timeline handoff. The worker drops
    // its history sender after sending the save result. Wait on that channel
    // only, leaving the real receipt for phase 1 of the next app frame.
    wait_until(10_000, "parked copy worker completed", || {
        guest.poll_history_warnings();
        matches!(&guest.workspace.tabs[0], TabSlot::Parked(a)
            if a.core.tasks.history_warning.is_none())
    });
    assert!(matches!(&guest.workspace.tabs[0], TabSlot::Parked(a)
        if a.core.tasks.saving.is_some() && a.core.tasks.joining_at(JoinStep::Saving)));
    let events = match shortcut {
        Some(key) => tap(key, Modifiers { ctrl: true, command: true, ..Modifiers::NONE }),
        None => vec![Event::PointerMoved(egui::pos2(620., 360.))],
    };
    draw(&mut guest, events);

    assert_eq!(guest.workspace.tabs.len(), 2);
    if let Some(key) = shortcut {
        assert_eq!(guest.doc_uid, foreground, "Ctrl+{key:?} belongs to B");
        assert_eq!(guest.wb.path.as_ref(), Some(&other));
        assert_eq!(guest.workspace.tab_close_confirm, (key == Key::W).then_some(foreground));
        let TabSlot::Parked(a) = &guest.workspace.tabs[0] else { panic!("missing A") };
        assert_eq!(a.core.doc_uid, owner);
        assert_eq!(a.core.wb.path.as_ref(), Some(&copy));
        assert_eq!(a.core.wb.sheet(0).value(0, 0), Value::Number(999.0));
        assert_eq!(a.core.undo.depth(), (1, 0));
        assert!(a.core.tasks.saving.is_none() && a.core.tasks.open_rx.is_none());
        assert!(a.core.tasks.joining_at(JoinStep::AwaitingReload));
        assert_eq!(a.core.tasks.member_join.as_ref().unwrap().id, request);
        match key {
            Key::S => {
                wait_for_saves(&mut guest);
                assert!(!guest.wb.dirty);
            }
            Key::W => {
                draw(&mut guest, vec![]);
                draw(&mut guest, tap(Key::Escape, Modifiers::NONE));
                assert!(guest.workspace.tab_close_confirm.is_none());
                assert!(guest.wb.dirty);
            }
            Key::Z => assert_eq!(guest.undo.depth(), (0, 1)),
            _ => unreachable!(),
        }
        draw(&mut guest, vec![]);
        assert_eq!(guest.doc_uid, foreground, "no second automatic switch");
        guest.switch_tab(0);
    }
    // Movement alone allows the original automatic switch. A deferred
    // request must still join on manual activation without a second save.
    assert_eq!(guest.workspace.active_tab, 0);
    joined(&mut host, &mut guest);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));
    guest.leave_session();
    host.leave_session();
    guest.switch_tab(1);
    assert_eq!(guest.doc_uid, foreground);
    let undone = shortcut == Some(Key::Z);
    assert_eq!(guest.undo.depth(), if undone { (0, 1) } else { (1, 0) });
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(if undone { 222.0 } else { 555.0 }));
    let disk = |path: &std::path::Path| sheetcore::xlsx::load(path).unwrap().sheet(0).value(0, 0);
    assert_eq!(disk(&original), Value::Number(100.0));
    assert_eq!(disk(&copy), Value::Number(999.0));
    assert_eq!(disk(&other), Value::Number(if shortcut == Some(Key::S) { 555.0 } else { 222.0 }));
}

#[test]
fn parked_copy_receipt_keeps_ctrl_s_on_foreground_book() {
    parked_copy_receipt_frame(Some(egui::Key::S));
}

#[test]
fn parked_copy_receipt_keeps_ctrl_w_on_foreground_book() {
    parked_copy_receipt_frame(Some(egui::Key::W));
}

#[test]
fn parked_copy_receipt_keeps_ctrl_z_on_foreground_book() {
    parked_copy_receipt_frame(Some(egui::Key::Z));
}

#[test]
fn parked_copy_receipt_still_switches_on_pointer_motion_alone() {
    parked_copy_receipt_frame(None);
}
