//! Exercise the real tab and save handlers without creating a native window.

#[path = "sharing_fixes_tests.rs"]
pub(crate) mod sharing_fixes_tests;

#[path = "fault_matrix_tests.rs"]
mod fault_matrix_tests;

#[cfg(test)]
mod autosave_stress_tests;
mod room_saves;

use super::*;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

pub(super) fn app() -> Box<SheetApp> {
    SheetApp::new_with_context(&egui::Context::default(), None)
}

fn put(wb: &mut Workbook, number: f64) {
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(number), formula: None });
    wb.dirty = true;
}

#[test]
fn overlapping_background_edits_keep_both_closures_and_reuse_the_index() {
    let mut app = app();
    let ctx = egui::Context::default();
    for r in 1..=650 {
        for (col, formula) in ["=$A$1", "=$B$1"].into_iter().enumerate() {
            app.wb.sheets[0].set(r, col as u32, Cell {
                value: Value::Number(0.0), formula: Some(formula.into()),
            });
        }
    }
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.doc.calc.deps_built = true;
    let original = app.doc.calc.deps.clone();
    for (col, value) in [11.0, 22.0].into_iter().enumerate() {
        app.wb.sheets[0].set(0, col as u32, Cell { value: Value::Number(value), formula: None });
        app.doc_gen += 1;
        app.fast_recalc_cells(&[(0, 0, col as u32)]);
        assert!(!app.tasks.needs_full);
        assert_eq!(app.tasks.dirty_recalc_seeds.len(), col + 1);
        app.start_silent_recalc(&ctx);
        assert!(app.doc.calc.bg_recalc_rx.is_some());
    }
    app.add_cf(sheetcore::cf::CfKind::Expr { formula: "A1>0".into(), dxf: 0 });
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.tasks.recalc_pending() && Instant::now() < deadline {
        app.poll_silent_recalc();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.tasks.recalc_pending());
    assert!(std::sync::Arc::ptr_eq(&original, &app.doc.calc.deps));
    assert!(!app.wb.sheets[0].cf.blocks.is_empty());
    assert_eq!(app.wb.sheets[0].value(650, 0), Value::Number(11.0));
    assert_eq!(app.wb.sheets[0].value(650, 1), Value::Number(22.0));
}

fn dirty_large_autosave_tab(app: &mut SheetApp, path: PathBuf, age: u64) {
    app.wb.path = Some(path);
    for row in 1..=50_000 {
        app.wb.sheets[0].set(row, 0, Cell { value: Value::Number(row as f64), formula: None });
    }
    assert!(!DocumentTasks::large_for_autosave(&app.wb));
    put(&mut app.wb, age as f64);
    assert!(DocumentTasks::large_for_autosave(&app.wb));
    let since = Instant::now() - Duration::from_secs(age);
    app.tasks.last_edit = Some(since);
    app.tasks.autosave_dirty_since = Some(since);
}

#[test]
fn large_autosave_slow_previous_write_only_limits_continuous_edits() {
    let env = crate::test_env::TestEnv::new("large-autosave-idle");
    let mut app = app();
    app.app.autosave = true;
    app.workspace.has_open_workbook = true;
    let path = env.path("idle.xlsx");
    dirty_large_autosave_tab(&mut app, path.clone(), 4);
    {
        let (tasks, wb) = (&mut app.tasks, &app.wb);
        let now = Instant::now();
        tasks.last_save_ms = Some(4_000);
        assert_eq!(tasks.autosave_windows(wb), (1_500, 32_000));
        tasks.last_edit = Some(now);
        assert!(!tasks.autosave_due(wb, None));
        tasks.last_edit = Some(Instant::now() - Duration::from_millis(1_550));
        assert!(tasks.autosave_due(wb, None));
        assert!(!tasks.autosave_due_while_editing_and_recalc(wb, None, false, None, true));
        tasks.last_edit = Some(now - Duration::from_secs(3));
        assert!(tasks.autosave_due(wb, None));
        assert!(!tasks.autosave_due_while_editing(wb, None, true, Some(now)));
        assert!(tasks.autosave_due_while_editing_and_recalc(wb, None, false, None, true));
        tasks.autosave_retry_at = Some(now + Duration::from_secs(12));
        assert!(!tasks.autosave_due(wb, None));
        tasks.autosave_retry_at = None;
        tasks.last_edit = Some(now);
        tasks.autosave_dirty_since = Some(now - Duration::from_secs(33));
        assert!(tasks.autosave_due(wb, None));
        tasks.last_save_ms = Some(7_500);
        assert!(!tasks.autosave_due(wb, None));
        tasks.autosave_dirty_since = Some(now - Duration::from_secs(3));
        tasks.last_edit = None;
    }
    app.tick_autosave(None);
    assert!(app.tasks.large_autosave_running);
    wait_for_background_saves(&mut app);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(4.0));
}

#[test]
fn large_autosave_waits_without_snapshot_and_rechecks_tab_after_switch() {
    let env = crate::test_env::TestEnv::new("large-autosave-tabs");
    let mut app = app();
    app.app.autosave = true;
    app.workspace.has_open_workbook = true;
    let a = env.path("first.xlsx");
    let b = env.path("older.xlsx");
    dirty_large_autosave_tab(&mut app, a.clone(), 10);
    app.open_in_new_tab(PathBuf::new());
    dirty_large_autosave_tab(&mut app, b.clone(), 20);
    app.tick_autosave(None);
    assert!(app.tasks.large_autosave_running);
    let waiting = parked(&app, 0);
    assert!(waiting.core.wb.dirty && waiting.core.tasks.saving.is_none());
    app.switch_tab(0);
    put(&mut app.wb, 99.0);
    app.tick_autosave(None);
    assert!(app.tasks.saving.is_none() && app.wb.dirty);
    assert!(parked(&app, 1).core.tasks.large_autosave_running);
    wait_for_background_saves(&mut app);
    assert!(!parked(&app, 1).core.tasks.large_autosave_running);
    assert_eq!(sheetcore::xlsx::load(&b).unwrap().sheet(0).value(0, 0), Value::Number(20.0));
    app.tasks.shared_autosave = Some(false);
    app.tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(61));
    app.tick_autosave(None);
    assert!(app.wb.dirty && !a.exists() && app.tasks.saving.is_none());
    app.tasks.shared_autosave = Some(true);
    app.tick_autosave(None);
    assert!(app.tasks.large_autosave_running);
    wait_for_background_saves(&mut app);
    assert_eq!(sheetcore::xlsx::load(&a).unwrap().sheet(0).value(0, 0), Value::Number(99.0));
}

#[test]
fn large_autosave_allows_queued_ctrl_s_and_releases_slot_on_error() {
    let env = crate::test_env::TestEnv::new("large-autosave-priority");
    let mut app = app();
    app.app.autosave = true;
    app.workspace.has_open_workbook = true;
    let blocked = env.path("blocked.xlsx");
    let manual = env.path("manual.xlsx");
    dirty_large_autosave_tab(&mut app, blocked.clone(), 10);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    session_lock::write_session(&blocked, &listener.local_addr().unwrap().to_string(), "other", "other-session", 1).unwrap();
    app.open_in_new_tab(PathBuf::new());
    dirty_large_autosave_tab(&mut app, manual.clone(), 8);
    app.tick_autosave(None);
    assert!(parked(&app, 0).core.tasks.large_autosave_running);
    assert!(app.tasks.saving.is_none());
    app.tasks.manual_save_queued = true;
    app.tick_autosave(None);
    assert!(app.tasks.saving.as_ref().is_some_and(|save| !save.quiet));
    assert!(!app.tasks.manual_save_queued && !app.tasks.large_autosave_running);
    wait_for_background_saves(&mut app);
    let failed = parked(&app, 0);
    assert!(
        failed.core.wb.dirty
            && failed.core.tasks.autosave_paused_for_foreign_host.is_some()
            && failed.core.tasks.autosave_retry_at.is_none()
    );
    assert!(!failed.core.tasks.large_autosave_running && !blocked.exists());
    assert_eq!(sheetcore::xlsx::load(&manual).unwrap().sheet(0).value(0, 0), Value::Number(8.0));
}

#[test]
fn autosave_probes_a_foreign_host_only_after_idle_and_backoff() {
    let env = crate::test_env::TestEnv::new("autosave-probe");
    let path = env.path("shared.xlsx");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut app = app();
    app.app.autosave = true;
    app.wb.path = Some(path.clone());
    app.wb.dirty = true;
    session_lock::write_session(&path, &listener.local_addr().unwrap().to_string(), "other", "other-session", 1).unwrap();
    app.tasks.last_edit = Some(Instant::now());
    app.tick_autosave(None);
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(6));
    app.tick_autosave(None);
    wait_for_background_saves(&mut app);
    assert!(listener.accept().is_ok());
    assert!(app.tasks.saving.is_none() && app.wb.dirty);
    assert!(app.status.contains("阻止直接覆盖"));
    assert!(
        app.tasks.autosave_paused_for_foreign_host.is_some()
            && app.tasks.autosave_retry_at.is_none()
    );
    app.tick_autosave(None);
    assert!(app.tasks.saving.is_none());
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    // A foreign-host pause belongs only to the workbook whose save was blocked.
    app.workspace.has_open_workbook = true;
    app.open_in_new_tab(PathBuf::new());
    let second = env.path("second.xlsx");
    app.wb.path = Some(second.clone());
    put(&mut app.wb, 22.0);
    app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(1));
    app.tick_autosave(None);
    wait_for_background_saves(&mut app);
    assert_eq!(sheetcore::xlsx::load(&second).unwrap().sheets[0].value(0, 0), Value::Number(22.0));
    drop(listener);
    session_lock::remove(&path);
    app.switch_tab(0);
    app.doc.collab.clear_foreign_host_block();
    app.tasks.clear_foreign_host_autosave_pause();
    app.tick_autosave(None);
    wait_for_background_saves(&mut app);
    assert!(path.is_file() && !app.wb.dirty);
}

fn wait_for_background_saves(app: &mut SheetApp) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.has_pending_save() && Instant::now() < deadline {
        app.poll_save();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.has_pending_save(), "save worker did not finish");
}

#[test]
fn imported_ods_stays_intact_through_autosave_and_manual_save_as() {
    let env = crate::test_env::TestEnv::new("autosave-ods");
    let source = env.path("budget.ods");
    let original = include_bytes!("../../core/tests/fixtures/import-budget.ods");
    std::fs::write(&source, original).unwrap();
    let mut app = app();
    app.app.autosave = true;
    app.open_path(source.clone());
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.tasks.open_rx.is_some() && Instant::now() < deadline {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.tasks.busy && !app.wb.load_incomplete);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(25.0));
    app.begin_edit(Some("80".into()));
    assert!(app.commit_edit(None));
    app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(1));
    app.tick_autosave(None);
    assert!(app.wb.dirty && !app.has_pending_save());
    assert!(sheetcore::xlsx::save_atomic(&source, &app.wb).is_err());
    assert!(sheetcore::xlsx::save(&source, &app.wb).is_err());
    let copy = env.path("budget.xlsx");
    env.sc("SC_SAVE_AS", copy.to_str().unwrap());
    app.save(false);
    wait_for_background_saves(&mut app);
    assert_eq!(app.wb.path.as_ref(), Some(&copy));
    assert_eq!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).value(0, 0), Value::Number(80.0));
    assert_eq!(sheetcore::xlsx::load(&source).unwrap().sheet(0).value(0, 0), Value::Number(25.0));
    assert_eq!(std::fs::read(&source).unwrap().as_slice(), original);
}

#[test]
fn autosave_guest_writes_its_local_copy_without_writing_host_original() {
    check_guest_copy_save(false);
}

#[test]
// Keep the registered test name. Check the local write before the other
// participant polls, then check that the shared writer saved the same edits.
fn deferred_ctrl_s_saves_only_the_parked_guests_local_copy() {
    check_guest_copy_save(true);
}

pub(super) fn join_local_workbook_copy(
    env: &crate::test_env::TestEnv,
    initial: &Workbook,
    deferred: bool,
) -> (Box<SheetApp>, Box<SheetApp>, PathBuf, PathBuf) {
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let original = env.path("host.xlsx");
    let local = env.path("local.xlsx");
    sheetcore::xlsx::save_atomic(&original, initial).unwrap();
    std::fs::copy(&original, &local).unwrap();
    let mut host = app();
    host.wb = sheetcore::xlsx::load(&original).unwrap();
    host.doc.collab.room_password = "room".into();
    host.start_host();
    let address = session_lock::read(&original).unwrap().host;
    let mut guest = app();
    guest.app.autosave = !deferred;
    guest.wb = sheetcore::xlsx::load(&local).unwrap();
    guest.doc.collab.room_password = "room".into();
    guest.dialogs.collab_chart_app.join_addr = address;
    // 显式模拟打开本地副本文件并用 --join 就地接入宿主的非委托访客
    guest.join_shared_in_place();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !guest.doc.collab.joined_doc && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc && !guest.is_delegated_collab_client());
    (host, guest, original, local)
}

fn check_guest_copy_save(deferred: bool) {
    let env = crate::test_env::TestEnv::new(if deferred { "manual-parked-guest" } else { "autosave-local-guest" });
    let (mut host, mut guest, original, local) = join_local_workbook_copy(&env, &book(1.), deferred);
    guest.begin_edit(Some("99".into()));
    assert!(guest.commit_edit(None));
    if deferred {
        guest.request_silent_bg_recalc();
        guest.start_silent_recalc(&egui::Context::default());
        guest.save(false);
        assert!(guest.tasks.save_after_recalc, "{}", guest.status);
        guest.open_in_new_tab(PathBuf::new());
        assert!(parked(&guest, 0).state.calc.parked_pivot.as_ref().unwrap().has_pending_save());
    } else {
        guest.tasks.last_edit = Some(Instant::now() - Duration::from_secs(1));
    }
    guest.tick_autosave(None);
    if deferred {
        finish_parked_formula_save(&mut guest, &egui::Context::default());
    }
    wait_for_background_saves(&mut guest);
    assert_eq!(sheetcore::xlsx::load(&local).unwrap().sheet(0).value(0, 0), Value::Number(99.0));
    assert_eq!(sheetcore::xlsx::load(&original).unwrap().sheet(0).value(0, 0), Value::Number(1.0));
    if deferred {
        assert!(!parked(&guest, 0).core.tasks.manual_save_queued);
        assert!(parked(&guest, 0).state.collab.delegated_save_pending.is_some());
        guest.switch_tab(0);
        // A second Ctrl+S during an in-flight write uses the ordinary manual
        // queue. Parking must also let that request finish on the local copy.
        for value in ["101", "102"] {
            guest.sel = (0, 0);
            guest.sel_end = guest.sel;
            guest.begin_edit(Some(value.into()));
            assert!(guest.commit_edit(None), "{}", guest.status);
            guest.save(false);
            assert!(guest.tasks.saving.is_some(), "{}", guest.status);
        }
        assert!(guest.tasks.manual_save_queued);
        guest.switch_tab(1);
        wait_for_background_saves(&mut guest);
        guest.tick_autosave(None);
        wait_for_background_saves(&mut guest);
        assert!(!parked(&guest, 0).core.tasks.manual_save_queued);
        assert_eq!(sheetcore::xlsx::load(&local).unwrap().sheet(0).value(0, 0), Value::Number(102.0));
        assert_eq!(sheetcore::xlsx::load(&original).unwrap().sheet(0).value(0, 0), Value::Number(1.0));
        guest.switch_tab(0);
        assert!(guest.doc.collab.delegated_save_pending.is_some(), "{}", guest.status);
        let end = Instant::now() + Duration::from_secs(12);
        while guest.doc.collab.delegated_save_pending.is_some() {
            host.poll_net();
            host.poll_save();
            host.tick_autosave(None);
            guest.poll_net();
            assert!(Instant::now() < end, "{} / {}", host.status, guest.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(guest.doc.collab.last_host_saved_hhmm.is_some());
        assert_eq!(sheetcore::xlsx::load(&original).unwrap().sheet(0).value(0, 0), Value::Number(102.0));
    }
    guest.leave_session();
    host.leave_session();
}

#[test]
fn shared_save_rejection_survives_copy_success_and_preserves_local_chart_deletions() {
    let env = crate::test_env::TestEnv::new("shared-rejected-before-copy");
    let (mut host, mut guest, original, local) = join_local_workbook_copy(&env, &book(1.), true);
    host.app.autosave = false;
    guest.begin_edit(Some("76".into()));
    guest.save(false);
    assert!(guest.doc.collab.delegated_save_pending.is_some() && guest.tasks.saving.is_some());
    guest.net.as_ref().unwrap().inject_event_for_test(net::NetEvent::SaveRejected {
        reason: "原件暂时不可写".into(),
    });
    guest.poll_net();
    assert!(guest.doc.collab.delegated_save_pending.is_none());
    wait_for_background_saves(&mut guest);
    assert_eq!(guest.status, "本地副本已保存");
    assert!(guest.doc.load.notice.as_ref().is_some_and(|n| {
        n.tag == Some("shared_original_unsaved") && n.detail.contains("原件暂时不可写")
    }));
    assert_eq!(sheetcore::xlsx::load(&local).unwrap().sheet(0).value(0, 0), Value::Number(76.));
    assert_eq!(sheetcore::xlsx::load(&original).unwrap().sheet(0).value(0, 0), Value::Number(1.));
    let name = guest.wb.sheet(0).name.clone();
    let deletion = ("xl/drawings/drawing1.xml".into(), "xl/charts/chart1.xml".into());
    guest.wb.sheet_mut(0).deleted_charts.push(deletion.clone());
    crate::doc_io::save::receive_host_save_with_receipts(
        &mut *guest, u64::MAX, u64::MAX, Some(42), None,
        Some(sheetcore::sync::OoxmlChartSaveReceipt {
            assigned_parts: Vec::new(),
            cleared_deleted: vec![(name, deletion.0.clone(), deletion.1.clone())],
        }),
    );
    assert!(guest.wb.sheet(0).deleted_charts.contains(&deletion));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn autosave_two_successive_cell_commits_reach_disk_promptly() {
    let env = crate::test_env::TestEnv::new("autosave-wallclock");
    let path = env.path("budget.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(0.0)).unwrap();
    let mut app = app();
    app.app.autosave = true;
    app.workspace.has_open_workbook = true;
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    for (row, amount) in [(0, 125.0), (1, 248.0)] {
        app.sel = (row, 0);
        app.sel_end = app.sel;
        app.begin_edit(Some(amount.to_string()));
        let started = Instant::now();
        assert!(app.commit_edit(None));
        assert!(app.wb.dirty);
        while app.wb.dirty || app.has_pending_save() {
            assert!(started.elapsed() < Duration::from_secs(8), "autosave pending: status={}, prior write={:?} ms, retry={:?}",app.status,app.tasks.last_save_ms,app.tasks.autosave_retry_at);
            app.tick_autosave(None);
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        let disk = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(disk.sheet(0).value(0, 0), Value::Number(125.0));
        assert_eq!(disk.sheet(0).value(row, 0), Value::Number(amount));
        eprintln!("autosave A{} commit to disk readback: {} ms", row + 1, started.elapsed().as_millis());
    }
}

// Keep the control outside shared_perf_tests:: so the timed four-test gate
// continues to measure the delegated workload with AutoSave enabled.
#[test]
fn three_shared_originals_sync_with_host_autosave_off() {
    crate::shared_perf_tests::run_shared_edits(true, false);
}

#[test]
fn autosave_writes_committed_edits_while_typing_and_after_switching_tabs() {
    let env = crate::test_env::TestEnv::new("autosave-edit-tabs");
    let mut app = app();
    app.app.autosave = true;
    app.workspace.has_open_workbook = true;
    let a = env.path("a.xlsx");
    app.wb.path = Some(a.clone());
    put(&mut app.wb, 11.0);
    app.sel = (3, 2);
    app.sel_end = app.sel;
    app.tasks.last_edit = Some(Instant::now());
    app.tick_autosave(None);
    assert!(app.tasks.saving.is_none());
    app.open_in_new_tab(PathBuf::new());
    let b = env.path("b.xlsx");
    app.wb.path = Some(b.clone());
    put(&mut app.wb, 22.0);
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.begin_edit(Some("uncommitted".into()));
    // The user keeps committing other edits, so the short debounce never expires.
    app.tasks.last_edit = Some(Instant::now());
    app.tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(3));
    if let TabSlot::Parked(first) = &mut app.workspace.tabs[0] {
        first.core.tasks.last_edit = Some(Instant::now() - Duration::from_secs(1));
    }
    app.tick_autosave(None);
    assert!(parked(&app, 0).core.tasks.saving.as_ref().is_some_and(|s| s.quiet));
    assert!(app.tasks.saving.as_ref().is_some_and(|s| s.quiet));
    wait_for_background_saves(&mut app);
    assert_eq!(app.editing.as_ref().unwrap().buf, "uncommitted");
    assert_eq!(crate::open_positions::lookup(&a).unwrap().sel, (3, 2));
    assert_eq!(crate::open_positions::lookup(&b).unwrap().sel, (1, 0));
    assert_eq!(sheetcore::xlsx::load(&a).unwrap().sheets[0].value(0, 0), Value::Number(11.0));
    let saved = sheetcore::xlsx::load(&b).unwrap();
    assert_eq!(saved.sheets[0].value(0, 0), Value::Number(22.0));
    assert!(saved.sheets[0].get(1, 0).is_none());
}

#[test]
fn private_workbook_revisions_stay_in_this_session() {
    let env = crate::test_env::TestEnv::new("private-revisions");
    let mut app = app();
    let path = env.path("private.xlsx");
    app.wb.path = Some(path.clone());
    let before = Cell { value: Value::Number(21.0), formula: None };
    let after = Cell { value: Value::Number(42.0), formula: Some("21*2".into()) };
    let delta = sheetcore::undo::CellDelta {
        dynamic: None,
        sheet: 0, row: 0, col: 0, before: before.clone(), after: after.clone(),
        before_style: 0, after_style: 0,
    };
    app.wb.sheets[0].set(0, 0, after);
    let enc = sheetcore::crypto::EncryptionSettings::new("test-open-password");
    for (source, output) in [(false, true), (true, true), (true, false)] {
        app.wb.source_encryption = source.then(|| enc.clone());
        app.wb.encryption = output.then(|| enc.clone());
        app.doc.audit.rev.clear();
        app.record_revision("local", std::slice::from_ref(&delta));
        app.record_remote_ops(&[sheetcore::sync::Op {
            sheet: 0, row: 0, col: 0, value: sheetcore::sync::ValueWire::Number(42.0),
            formula: Some("21*2".into()), ts: 1, site: 7,
        }], vec![Some(before.clone())]);
        app.reload_revisions();
        assert_eq!(app.doc.audit.rev.len(), 2);
        assert!(app.doc.audit.rev[1].remote);
        assert!(!sheetcore::revision::dir_for(&path).exists());
        assert!(!env.path(".~sheetflow-history").exists());
    }
    app.wb.encryption = None;
    app.wb.source_encryption = None;
    app.doc.audit.rev.clear();
    app.record_revision("in_memory_only", &[delta]);
    app.reload_revisions();
    assert_eq!(app.doc.audit.rev.len(), 1);
    assert_eq!(app.doc.audit.rev[0].label, "in_memory_only");
    assert!(!sheetcore::revision::dir_for(&path).exists());
    assert!(!env.path(".~sheetflow-history").exists());
}

#[test]
fn shared_directory_auto_hosts_and_peers_auto_join_silently_without_passwords() {
    let env = crate::test_env::TestEnv::new("silent-auto-collaboration");
    unsafe {
        std::env::set_var("SC_HOST_ADDR", "127.0.0.1");
    }

    // 1. 普通私有未共享目录：无他人占用卡时不主动监听端口
    let local_dir = env.path("private-local");
    std::fs::create_dir_all(&local_dir).unwrap();
    let local_path = local_dir.join("draft.xlsx");
    sheetcore::xlsx::save(&local_path, &book(1.0)).unwrap();
    let mut local_app = app();
    local_app.wb.path = Some(local_path.clone());
    local_app.try_auto_join();
    local_app.auto_discovery_tick();
    assert!(local_app.net.is_none());
    assert!(!session_lock::lock_path(&local_path).exists());

    // 2. 共享目录：甲和乙零口令、零手工点击，打开同一文件即自动建房并连入实时同步
    let shared_dir = env.path("team-shared");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let shared_path = shared_dir.join("book.xlsx");
    sheetcore::xlsx::save(&shared_path, &book(10.0)).unwrap();
    session_lock::set_dir_marked_shared(&shared_path, true).unwrap();

    let mut host_a = app();
    host_a.app.my_name = "甲".into();
    host_a.wb = book(25.0);
    host_a.wb.path = Some(shared_path.clone());
    assert!(host_a.doc.collab.room_password.is_empty() && host_a.doc.collab.auto_share);
    host_a.try_auto_join();
    assert!(
        host_a.net.as_ref().is_some_and(|n| n.hosting),
        "甲打开共享目录文件应静默自动开启宿主"
    );

    let mut peer_b = app();
    peer_b.app.my_name = "乙".into();
    peer_b.wb = book(10.0);
    peer_b.wb.path = Some(shared_path.clone());
    assert!(peer_b.doc.collab.room_password.is_empty() && peer_b.doc.collab.auto_share);
    peer_b.try_auto_join();
    assert!(
        peer_b.net.as_ref().is_some_and(|n| !n.hosting),
        "乙打开同一文件应静默自动加入甲的会话"
    );

    for _ in 0..40 {
        host_a.poll_net();
        peer_b.poll_net();
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(peer_b.doc.collab.joined_doc, "乙应无阻塞完成快照同步");
    assert_eq!(peer_b.wb.sheets[0].value(0, 0), Value::Number(25.0));
    assert_eq!(host_a.doc.collab.peers_list.len(), 2, "甲应立即看到在线 2 人");
    assert_eq!(peer_b.doc.collab.peers_list.len(), 2, "乙应立即看到在线 2 人");

    peer_b.leave_session();
    host_a.leave_session();
    unsafe {
        std::env::remove_var("SC_HOST_ADDR");
    }
}

#[test]
fn room_password_belongs_to_its_workbook_tab() {
    let _env = crate::test_env::TestEnv::new("room-password-tabs");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    app.doc.collab.room_password = "first-room".into();
    app.open_in_new_tab(PathBuf::new());
    assert!(app.doc.collab.room_password.is_empty());
    app.doc.collab.room_password = "second-room".into();
    app.switch_tab(0);
    assert_eq!(app.doc.collab.room_password, "first-room");
    app.switch_tab(1);
    assert_eq!(app.doc.collab.room_password, "second-room");
}

pub(super) fn book(number: f64) -> Workbook {
    let mut wb = Workbook::new_blank();
    put(&mut wb, number);
    wb.dirty = false;
    wb
}

pub(super) fn delayed_save(app: &mut SheetApp, target: &str) -> Sender<Result<(sheetcore::xlsx::SaveReceipt, Option<document_tasks::SaveCalculation>, Duration), String>> {
    let (tx, rx) = mpsc::channel();
    app.tasks.saving = Some(document_tasks::PendingSave {
        used_dirty_graph: false,
        target: target.into(),
        rx,
        quiet: false,
        host: None,
        original: None,
        adopted_encryption: None,
    });
    app.wb.dirty = false;
    tx
}

#[test]
fn update_restart_waits_for_local_edits_collaboration_and_background_writes() {
    let _env = crate::test_env::TestEnv::new("restart-pending-work");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    assert!(app.safe_to_restart_after_update());

    app.editing = Some(EditState::new("pending value".into()));
    assert!(!app.safe_to_restart_after_update());
    app.editing = None;
    app.doc.collab.pending_edit = Some("waiting for cell lock".into());
    assert!(!app.safe_to_restart_after_update());
    app.doc.collab.pending_edit = None;
    app.doc.collab.delegated_save_pending = Some((app.doc_uid, Instant::now()));
    assert!(!app.safe_to_restart_after_update());
    app.doc.collab.delegated_save_pending = None;
    put(&mut app.wb, 23.0);
    assert!(!app.safe_to_restart_after_update());

    let _pending_write = delayed_save(&mut app, "pending.xlsx");
    assert!(!app.safe_to_restart_after_update());
    app.open_in_new_tab(PathBuf::new());
    assert!(!app.safe_to_restart_after_update());
    app.switch_tab(0);
    app.tasks.saving = None;
    // 多标签打开时禁止无人值守自动重启（避免丢失其余标签页），但允许用户手动点击立即重启（自动保存并恢复多标签会话）。
    assert!(!app.safe_to_restart_after_update());
    assert!(app.can_manual_restart_after_update());
    app.force_close_tab(1);
    assert!(app.safe_to_restart_after_update());
}

fn parked(app: &SheetApp, index: usize) -> &DocSession {
    match &app.workspace.tabs[index] {
        TabSlot::Parked(doc) => doc,
        TabSlot::Active => panic!("expected parked document"),
    }
}

#[test]
fn parking_reclaims_empty_buffers_and_preserves_live_document_state() {
    let _env = crate::test_env::TestEnv::new("park-reclaim-buffers");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.editing = Some(EditState::new("17".into()));
    assert!(app.commit_edit(None));
    app.doc.calc.pending_dep_updates.clear();
    let deps = app.doc.calc.deps.clone();
    app.doc.calc.pending_dep_updates.reserve(4_096);
    app.doc.calc.open_edited_keys.reserve(4_096);
    app.doc.calc.bg_recalc_concurrent_edits.reserve(4_096);
    app.doc.view.extra_sel.reserve(4_096);
    app.tasks.save_concurrent_edits.reserve(4_096);
    app.tasks.save_tracked_revs.reserve(4_096);
    app.doc.analysis.trace_arrows.push(((0, 0, 0, 0), (2, 3)));

    app.open_in_new_tab(PathBuf::new());
    let first = parked(&app, 0);
    assert!(first.state.calc.pending_dep_updates.capacity() <= 64);
    assert!(first.state.calc.open_edited_keys.capacity() <= 64);
    assert!(first.state.calc.bg_recalc_concurrent_edits.capacity() <= 64);
    assert!(first.state.view.extra_sel.capacity() <= 64);
    assert!(first.core.tasks.save_concurrent_edits.capacity() <= 64);
    assert!(first.core.tasks.save_tracked_revs.capacity() <= 64);
    assert!(std::sync::Arc::ptr_eq(&first.state.calc.deps, &deps));
    assert_eq!(first.core.undo.depth(), (1, 0));
    assert!(first.core.wb.dirty);

    app.tasks.save_tracked_revs.push(42);
    app.tasks.save_concurrent_edits.push((0, 3, 4));
    app.switch_tab(0);
    let second = parked(&app, 1);
    assert_eq!(second.core.tasks.save_tracked_revs, [42]);
    assert_eq!(second.core.tasks.save_concurrent_edits, [(0, 3, 4)]);
    assert!(std::sync::Arc::ptr_eq(&app.doc.calc.deps, &deps));
    assert_eq!(app.doc.analysis.trace_arrows, [((0, 0, 0, 0), (2, 3))]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(17.0));
    assert_eq!(app.undo.depth(), (1, 0));
}

#[test]
fn closing_and_replacing_workbooks_retire_only_discarded_dependencies() {
    use crate::recalc_sched::{DISPOSED_LARGE_DEPS, LARGE_WORKBOOK_DISPOSAL_CELLS};
    use sheetcore::formula::deps::Deps;
    use std::sync::{Arc, Weak, atomic::Ordering};

    fn fill(app: &mut SheetApp, value: &str) -> Weak<Deps> {
        app.editing = Some(EditState::new(value.into()));
        assert!(app.commit_edit(None));
        for row in 1..LARGE_WORKBOOK_DISPOSAL_CELLS as u32 {
            app.wb.sheets[0].set(row, 0, Cell { value: Value::Number(row as f64), formula: None });
        }
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1+1".into()) });
        app.doc.calc.pending_dep_updates.clear();
        app.doc.calc.deps = Deps::build(&app.wb).into();
        assert!(!app.doc.calc.deps.is_empty());
        Arc::downgrade(&app.doc.calc.deps)
    }

    let _env = crate::test_env::TestEnv::new("close-discarded-workbooks");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    let first = fill(&mut app, "11");
    app.open_in_new_tab(PathBuf::new());
    let second = fill(&mut app, "22");
    app.open_in_new_tab(PathBuf::new());
    let third = fill(&mut app, "33");
    let before = DISPOSED_LARGE_DEPS.load(Ordering::Relaxed);

    app.force_close_tab(1); // parked
    assert!(Arc::ptr_eq(&third.upgrade().unwrap(), &app.doc.calc.deps));
    assert_eq!(app.undo.depth(), (1, 0));
    app.force_close_tab(1); // active, returns to first
    assert!(Arc::ptr_eq(&first.upgrade().unwrap(), &app.doc.calc.deps));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.0));
    assert_eq!(app.undo.depth(), (1, 0));
    app.install_blank_doc_state(Workbook::new_blank());
    assert_eq!(app.undo.depth(), (0, 0));
    let last = fill(&mut app, "44");
    app.force_close_tab(0);
    assert!(!app.workspace.has_open_workbook);
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(DISPOSED_LARGE_DEPS.load(Ordering::Relaxed) >= before + 4);
    let discarded = [first, second, third, last];
    let deadline = Instant::now() + Duration::from_secs(5);
    while discarded.iter().any(|deps| deps.strong_count() != 0) {
        assert!(Instant::now() < deadline, "closed document still owns its dependency graph");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn save_completion_updates_its_parked_document_only() {
    let mut app = app();
    put(&mut app.wb, 11.0);
    let tx = delayed_save(&mut app, "a-saved.xlsx");
    app.open_in_new_tab(PathBuf::new());
    put(&mut app.wb, 22.0);
    tx.send(Ok((sheetcore::xlsx::SaveReceipt::default(), None, Duration::ZERO))).unwrap();
    app.poll_save();

    assert_eq!(app.wb.path, None, "A must not assign its save path to B");
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(22.0));
    assert!(app.wb.dirty);
    assert_eq!(parked(&app, 0).core.wb.path, Some(PathBuf::from("a-saved.xlsx")));
    assert_eq!(parked(&app, 0).title, "a-saved.xlsx");
    app.switch_tab(0);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(11.0));
    assert!(!app.wb.dirty);
}

#[test]
fn saves_completing_out_of_order_keep_their_own_paths() {
    let mut app = app();
    let a = delayed_save(&mut app, "a.xlsx");
    app.open_in_new_tab(PathBuf::new());
    let b = delayed_save(&mut app, "b.xlsx");
    b.send(Ok((sheetcore::xlsx::SaveReceipt::default(), None, Duration::ZERO))).unwrap();
    app.poll_save();
    assert_eq!(app.wb.path, Some(PathBuf::from("b.xlsx")));
    assert!(parked(&app, 0).core.tasks.saving.is_some());
    app.switch_tab(0);
    a.send(Ok((sheetcore::xlsx::SaveReceipt::default(), None, Duration::ZERO))).unwrap();
    app.poll_save();
    assert_eq!(app.wb.path, Some(PathBuf::from("a.xlsx")));
    assert_eq!(parked(&app, 1).core.wb.path, Some(PathBuf::from("b.xlsx")));
}

#[test]
fn failed_or_disconnected_save_keeps_owner_dirty() {
    for disconnected in [false, true] {
        let mut app = app();
        let tx = delayed_save(&mut app, "a.xlsx");
        app.open_in_new_tab(PathBuf::new());
        if !disconnected {
            tx.send(Err("disk full".into())).unwrap();
        }
        drop(tx);
        app.poll_save();
        assert!(!app.wb.dirty, "failure in A must not dirty B");
        assert!(parked(&app, 0).core.wb.dirty);
        assert_eq!(parked(&app, 0).core.wb.path, None);
        assert!(parked(&app, 0).core.tasks.saving.is_none());
    }
}

#[test]
fn unsupported_xls_save_keeps_formula_and_shows_compatibility_warning() {
    let dir = crate::test_env::scratch("sc_app_xls_compat");
    let target = dir.join("keep.xls");
    std::fs::write(&target, b"ORIGINAL").unwrap();
    let mut app = app();
    app.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(7.0),
            formula: Some("=SUM(A1#)".into()),
        },
    );
    app.wb.path = Some(target.clone());
    app.wb.dirty = true;
    app.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.has_pending_save() && Instant::now() < deadline {
        app.poll_save();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.has_pending_save(), "保存线程未结束");
    assert_eq!(app.wb.sheets[0].get(0, 0).unwrap().formula.as_deref(), Some("=SUM(A1#)"));
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(7.0));
    assert!(app.wb.dirty, "保存失败必须保持脏位");
    assert_eq!(std::fs::read(&target).unwrap(), b"ORIGINAL", "失败不得改写目标");
    assert!(app.status.contains("兼容提示"), "应显示兼容提示：{}", app.status);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn loading_and_recalculation_follow_the_tab_that_started_them() {
    let mut app = app();
    let (tx, rx) = mpsc::channel();
    app.tasks.open_rx = Some(rx);
    app.tasks.busy = true;
    app.open_in_new_tab(PathBuf::new());
    put(&mut app.wb, 99.0);
    tx.send(OpenMsg::Loaded(Box::new(book(10.0)), false, Box::new(sheetcore::xlsx::LoadDiag::default()), String::new())).unwrap();
    tx.send(OpenMsg::Recalced(
        Box::new(book(20.0)), Box::new(sheetcore::formula::deps::Deps::empty()),
    )).unwrap();
    app.poll_open();
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(99.0));
    app.switch_tab(0);
    app.poll_open();
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(20.0));
    assert!(app.tasks.open_rx.is_none());
    assert!(!app.tasks.busy);
    assert_eq!(parked(&app, 1).core.wb.sheets[0].value(0, 0), Value::Number(99.0));
}

#[test]
fn loaded_workbooks_restore_sheet_zoom_in_foreground_and_background_tabs() {
    let _env = crate::test_env::TestEnv::new("open-sheet-zoom");
    for background in [false, true] {
        let mut app = app();
        app.doc.view.zoom = 1.5;
        let (tx, rx) = mpsc::channel();
        app.tasks.open_rx = Some(rx);
        if background {
            app.open_in_new_tab(PathBuf::new());
        }
        let mut wb = book(10.0);
        wb.sheets[0].hidden = true;
        wb.sheets.push(sheetcore::model::Sheet::new("Packing"));
        wb.sheets[1].zoom_scale = 65;
        wb.sheets.push(sheetcore::model::Sheet::new("Details"));
        wb.sheets[2].zoom_scale = 125;
        tx.send(OpenMsg::Loaded(Box::new(wb), false, Box::default(), String::new())).unwrap();
        let foreground_zoom = app.doc.view.zoom;
        app.poll_open();
        if background {
            assert_eq!(app.doc.view.zoom, foreground_zoom);
            app.switch_tab(0);
        }
        assert_eq!(app.sheet_idx, 1);
        assert_eq!(app.doc.view.zoom, 0.65);
        assert!(app.switch_sheet_view(2));
        assert_eq!(app.doc.view.zoom, 1.25);
        assert!(app.switch_sheet_view(1));
        assert_eq!(app.doc.view.zoom, 0.65);
    }
}

#[test]
fn stale_recalculation_still_respects_edits_after_switching_tabs() {
    let mut app = app();
    let (tx, rx) = mpsc::channel();
    app.tasks.open_rx = Some(rx);
    app.tasks.busy = true;
    app.doc_gen = 1;
    put(&mut app.wb, 42.0);
    app.open_in_new_tab(PathBuf::new());
    tx.send(OpenMsg::Recalced(
        Box::new(book(10.0)), Box::new(sheetcore::formula::deps::Deps::empty()),
    )).unwrap();
    app.switch_tab(0);
    app.poll_open();
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(42.0));
    assert!(app.tasks.needs_full);
    assert!(app.wb.dirty);
}

#[test]
fn recalculation_cannot_restore_the_path_from_before_save_as() {
    let mut app = app();
    app.wb = book(42.0);
    app.wb.path = Some(PathBuf::from("old.xlsx"));
    app.wb.dirty = true;
    let old_snapshot = app.wb.clone();
    let save = delayed_save(&mut app, "new.xlsx");
    save.send(Ok((sheetcore::xlsx::SaveReceipt::default(), None, Duration::ZERO))).unwrap();
    app.poll_save();
    let (tx, rx) = mpsc::channel();
    app.tasks.open_rx = Some(rx);
    tx.send(OpenMsg::Recalced(
        Box::new(old_snapshot), Box::new(sheetcore::formula::deps::Deps::empty()),
    )).unwrap();
    app.poll_open();
    assert_eq!(app.wb.path, Some(PathBuf::from("new.xlsx")));
    assert!(!app.wb.dirty, "old calculation must not restore old save state");
}

#[test]
fn recalculation_preserves_current_input_and_output_passwords() {
    let _env = crate::test_env::TestEnv::new("recalc-passwords");
    for manual in [false, true] {
        for removing in [false, true] {
            let mut app = app();
            let previous = sheetcore::crypto::EncryptionSettings::new("earlier");
            app.wb.encryption = Some(previous.clone());
            app.wb.source_encryption = Some(previous);
            let snapshot = app.wb.clone();
            app.wb.encryption = (!removing).then(|| sheetcore::crypto::EncryptionSettings::new("chosen"));
            app.wb.source_encryption = Some(sheetcore::crypto::EncryptionSettings::new("saved"));
            let (tx, rx) = mpsc::channel();
            app.tasks.open_rx = Some(rx);
            let wb = Box::new(snapshot);
            let deps = Box::new(sheetcore::formula::deps::Deps::empty());
            let msg = if manual {
                OpenMsg::RecalcedWb(wb, deps, app.workspace.wb_epoch, app.doc_gen, true)
            } else {
                OpenMsg::Recalced(wb, deps)
            };
            tx.send(msg).unwrap();
            app.poll_open();
            assert!(app.wb.encryption.as_ref().map(|e| e.password.as_str()) == (!removing).then_some("chosen"));
            assert!(app.wb.source_encryption.as_ref().is_some_and(|e| e.password == "saved"));
        }
    }
}

#[test]
fn opening_another_file_while_saving_preserves_the_saving_tab() {
    let mut app = app();
    let tx = delayed_save(&mut app, "a.xlsx");
    // The load may fail, but its result must belong to the new tab.
    app.open_path(std::env::temp_dir().join("sheetflow-no-such-doc-for-save-test.xlsx"));
    assert_eq!(app.workspace.tabs.len(), 2);
    assert_eq!(app.workspace.active_tab, 1);
    tx.send(Ok((sheetcore::xlsx::SaveReceipt::default(), None, Duration::ZERO))).unwrap();
    app.poll_save();
    assert_eq!(app.wb.path, None);
    assert_eq!(parked(&app, 0).core.wb.path, Some(PathBuf::from("a.xlsx")));
}

#[test]
fn closing_a_saving_tab_waits_for_its_result() {
    let mut app = app();
    let tx = delayed_save(&mut app, "a.xlsx");
    app.open_in_new_tab(PathBuf::new());
    app.close_tab(0);
    assert_eq!(app.workspace.tabs.len(), 2);
    app.switch_tab(0);
    app.close_tab(0);
    assert_eq!(app.workspace.tabs.len(), 2);
    tx.send(Ok((sheetcore::xlsx::SaveReceipt::default(), None, Duration::ZERO))).unwrap();
    app.poll_save();
    app.close_tab(0);
    assert_eq!(app.workspace.tabs.len(), 1);
    assert_eq!(app.wb.path, None);
}

#[test]
fn rejected_edit_survives_tab_switch_new_tab_and_save() {
    let mut app = app();
    app.open_in_new_tab(PathBuf::new());
    app.switch_tab(0);
    app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: sheetcore::dv::DvKind::Whole,
        f1: "1".into(),
        f2: "10".into(),
        ..Default::default()
    });
    app.editing = Some(EditState::new("99".into()));
    app.switch_tab(1);
    assert_eq!(app.workspace.active_tab, 0);
    assert_eq!(app.editing.as_ref().unwrap().buf, "99");
    app.open_in_new_tab(PathBuf::new());
    assert_eq!(app.workspace.tabs.len(), 2);
    assert_eq!(app.editing.as_ref().unwrap().buf, "99");
    app.save(false);
    assert!(app.tasks.saving.is_none());
    assert_eq!(app.editing.as_ref().unwrap().buf, "99");
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty);
}

#[test]
fn failed_save_in_the_close_frame_keeps_the_window_open() {
    let _env = crate::test_env::TestEnv::new("failed-save-close-frame");
    let mut app = app();
    let tx = delayed_save(&mut app, "a.xlsx");
    app.open_in_new_tab(PathBuf::new());
    tx.send(Err("disk full".into())).unwrap();
    let ctx = egui::Context::default();
    let mut input = egui::RawInput::default();
    input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap()
        .events.push(egui::ViewportEvent::Close);
    let output = ctx.run(input, |ctx| {
        app.commit_edit_before_close(ctx);
        app.poll_save();
        app.advance_save_and_exit(ctx);
    });
    assert!(!app.has_pending_save());
    assert_eq!(app.workspace.tab_close_confirm, Some(parked(&app, 0).core.doc_uid));
    assert!(output.viewport_output[&egui::ViewportId::ROOT].commands.iter()
        .any(|command| matches!(command, egui::ViewportCommand::CancelClose)));
    assert!(parked(&app, 0).core.wb.dirty);
    assert!(app.status.contains("磁盘空间不足"), "actual: {}", app.status);
}

#[test]
fn pending_validation_input_survives_close_save_tab_switch_and_ai() {
    for style in [sheetcore::dv::DvStyle::Warning, sheetcore::dv::DvStyle::Information] {
        let mut app = app();
        app.open_in_new_tab(PathBuf::new());
        app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 0, 0, 0)], kind: sheetcore::dv::DvKind::Whole,
            f1: "1".into(), f2: "10".into(), error_style: style, ..Default::default()
        });
        app.editing = Some(EditState::new("99".into()));
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().events.push(egui::ViewportEvent::Close);
        let output = ctx.run(input, |ctx| app.commit_edit_before_close(ctx));
        assert!(output.viewport_output[&egui::ViewportId::ROOT].commands.iter()
            .any(|cmd| matches!(cmd, egui::ViewportCommand::CancelClose)));
        app.save(false);
        app.switch_tab(0);
        app.toggle_ai_assistant(Some(true));
        app.start_ai_prompt("查看金额".into());
        assert_eq!(app.workspace.active_tab, 1);
        assert_eq!(app.editor.dv_alert.as_ref().unwrap().buf, "99");
        assert!(!app.ai.busy && !app.has_pending_save());
    }
}

#[test]
fn save_and_exit_refuses_to_overwrite_another_open_document() {
    let env = crate::test_env::TestEnv::new("close-path-conflict");
    let path = env.path("shared-name.xlsx");
    let mut app = app();
    app.wb.path = Some(path.clone());
    app.open_in_new_tab(PathBuf::new());
    put(&mut app.wb, 22.0);
    app.wb.path = Some(path.clone());
    app.workspace.save_all_before_exit = true;
    app.advance_save_and_exit(&egui::Context::default());
    assert!(!app.has_pending_save() && !app.workspace.save_all_before_exit);
    assert!(app.wb.dirty && !path.exists());
    assert!(app.status.contains("其他标签页"));
}

#[test]
fn close_tab_counts_both_real_saves_when_a_late_edit_requires_another_write() {
    let env = crate::test_env::TestEnv::new("close-late-two-saves");
    let path = env.path("changing.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(11.0)).unwrap();
    let mut app = app();
    app.app.autosave = false;
    app.workspace.has_open_workbook = true;
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    let start = document_tasks::save_dispatches_for_test();
    put(&mut app.wb, 22.0);
    app.save(false);
    assert!(app.tasks.saving.is_some());
    app.request_close_tab(0);
    put(&mut app.wb, 45.0);
    let ctx = egui::Context::default();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut successor = false;
    while app.workspace.has_open_workbook && Instant::now() < deadline {
        let before = app.tasks.saving.is_some();
        app.poll_save();
        app.advance_save_and_exit(&ctx);
        successor |= before && app.tasks.saving.is_some()
            && document_tasks::save_dispatches_for_test() == start + 2;
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.workspace.has_open_workbook && !app.has_pending_save());
    assert!(app.workspace.close_save_error.is_none());
    assert!(successor, "the second dispatch must be visible even within one frame");
    assert_eq!(document_tasks::save_dispatches_for_test() - start, 2);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(45.0));
}

#[test]
fn close_named_tab_during_a_save_flushes_later_edits_without_another_click() {
    let env = crate::test_env::TestEnv::new("close-tab-later-edit");
    let path = env.path("changing.xlsx");
    let mut app = app();
    app.app.autosave = false;
    app.wb.path = Some(path.clone());
    let tx = delayed_save(&mut app, path.to_str().unwrap());
    app.request_close_tab(0);
    assert!(app.workspace.has_open_workbook && app.workspace.tab_close_confirm.is_none());
    put(&mut app.wb, 45.0);
    tx.send(Ok((Default::default(), None, Duration::ZERO))).unwrap();
    let ctx = egui::Context::default();
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.workspace.has_open_workbook && Instant::now() < deadline {
        app.poll_save();
        app.advance_save_and_exit(&ctx);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.workspace.has_open_workbook);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(45.0));
}

#[test]
fn close_window_with_expired_host_request_requires_a_decision_and_keeps_original() {
    let env = crate::test_env::TestEnv::new("close-host-timeout");
    let path = env.path("shared.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(12.0)).unwrap();
    let mut app = app();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    put(&mut app.wb, 99.0);
    app.doc.collab.shared_client_source = Some((app.doc_uid, path.clone()));
    app.doc.collab.delegated_save_pending = Some((app.doc_uid, Instant::now() - Duration::from_secs(9)));
    app.workspace.save_all_before_exit = true;
    app.advance_save_and_exit(&egui::Context::default());
    assert!(app.wb.dirty && !app.has_pending_save() && !app.workspace.save_all_before_exit);
    assert_eq!(app.workspace.tab_close_confirm, Some(app.doc_uid));
    assert!(app.workspace.close_save_error.as_deref().unwrap().contains("主持人"));
    app.save(false);
    assert!(app.wb.dirty && !app.has_pending_save() && app.status.contains("主持人"));
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(12.0));
}

#[test]
fn native_window_close_commits_the_edit_and_prompts_before_overwriting_named_file() {
    let env = crate::test_env::TestEnv::new("window-event-close");
    // 1) 选择“保存”：写入原文件并关闭窗口
    for autosave in [false, true] {
        let path = env.path(&format!("auto-{autosave}.xlsx"));
        let mut app = app();
        app.app.autosave = autosave;
        app.wb.path = Some(path.clone());
        app.editing = Some(EditState::new("52".into()));
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().events.push(egui::ViewportEvent::Close);
        let closing = ctx.run(raw, |ctx| {
            app.commit_edit_before_close(ctx);
            app.advance_save_and_exit(ctx);
        });
        assert!(closing.viewport_output[&egui::ViewportId::ROOT].commands.contains(&egui::ViewportCommand::CancelClose));
        assert_eq!(app.workspace.tab_close_confirm, Some(app.doc_uid), "关闭脏文件应先弹出保存确认框");
        assert!(!path.exists(), "未确认前不能静默写回磁盘");
        // 按 Enter 确认“保存”
        let mut confirm = egui::RawInput::default();
        confirm.events.push(egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        });
        let _ = ctx.run(confirm, |ctx| app.tab_close_confirm_dialog(ctx));
        assert!(app.has_pending_save() && app.workspace.tab_close_confirm.is_none());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut closed = false;
        while !closed && Instant::now() < deadline {
            app.poll_save();
            let frame = ctx.run(Default::default(), |ctx| app.advance_save_and_exit(ctx));
            closed = frame.viewport_output[&egui::ViewportId::ROOT].commands.contains(&egui::ViewportCommand::Close);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(closed && app.workspace.tab_close_confirm.is_none());
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(52.0));
    }
    // 2) 选择“取消”（Esc）：保留工作簿且不写回原文件
    let path_keep = env.path("keep-orig.xlsx");
    sheetcore::xlsx::save_atomic(&path_keep, &book(10.0)).unwrap();
    let mut app = app();
    app.wb = sheetcore::xlsx::load(&path_keep).unwrap();
    put(&mut app.wb, 99.0);
    app.request_close_tab(0);
    assert_eq!(app.workspace.tab_close_confirm, Some(app.doc_uid));
    let ctx = egui::Context::default();
    let mut esc = egui::RawInput::default();
    esc.events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Default::default(),
    });
    let _ = ctx.run(esc, |ctx| app.tab_close_confirm_dialog(ctx));
    assert!(app.workspace.tab_close_confirm.is_none() && app.workspace.has_open_workbook && app.wb.dirty);
    assert_eq!(sheetcore::xlsx::load(&path_keep).unwrap().sheets[0].value(0, 0), Value::Number(10.0));
}

#[test]
fn close_unnamed_tab_waits_for_its_first_path() {
    let env = crate::test_env::TestEnv::new("close-new-tab");
    let path = env.path("first.xlsx");
    let mut app = app();
    put(&mut app.wb, 78.0);
    app.request_close_tab(0);
    assert_eq!(app.workspace.tab_close_confirm, Some(app.doc_uid));
    assert!(app.wb.dirty && !app.has_pending_save());
    env.sc("SC_SAVE_AS", path.to_str().unwrap());
    let ctx = egui::Context::default();
    let input = egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    };
    let _ = ctx.run(input, |ctx| app.tab_close_confirm_dialog(ctx));
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.workspace.has_open_workbook && Instant::now() < deadline {
        app.poll_save();
        app.advance_save_and_exit(&ctx);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.workspace.has_open_workbook);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(78.0));
}

#[test]
fn save_and_exit_waits_for_dirty_background_documents_and_newer_edits() {
    let env = crate::test_env::TestEnv::new("save-all-close");
    let mut app = app();
    let a = env.path("a.xlsx");
    let b = env.path("b.xlsx");
    app.wb.path = Some(a.clone());
    put(&mut app.wb, 11.0);
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(b.clone());
    put(&mut app.wb, 22.0);
    let ctx = egui::Context::default();
    app.workspace.save_all_before_exit = true;
    app.advance_save_and_exit(&ctx);
    assert!(app.has_pending_save());
    put(&mut app.wb, 23.0);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut closed = false;
    while app.workspace.save_all_before_exit && Instant::now() < deadline {
        app.poll_save();
        let output = ctx.run(Default::default(), |ctx| app.advance_save_and_exit(ctx));
        closed |= output.viewport_output[&egui::ViewportId::ROOT].commands.iter()
            .any(|cmd| matches!(cmd, egui::ViewportCommand::Close));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(closed && !app.has_pending_save());
    assert_eq!(sheetcore::xlsx::load(&a).unwrap().sheets[0].value(0, 0), Value::Number(11.0));
    assert_eq!(sheetcore::xlsx::load(&b).unwrap().sheets[0].value(0, 0), Value::Number(23.0));
}

#[test]
fn save_and_exit_waits_for_in_flight_background_recalc_instead_of_recalculating_again() {
    let env = crate::test_env::TestEnv::new("save-exit-waits-bg-recalc");
    let mut app = app();
    let path = env.path("recalc.xlsx");
    app.wb.path = Some(path.clone());
    put(&mut app.wb, 31.0);
    // A background recalculation for the pending edit is still running.
    let (bg_tx, bg_rx) = mpsc::channel();
    app.doc.calc.bg_recalc_rx = Some(bg_rx);
    app.tasks.dirty_recalc_seeds.insert((0, 0, 0));
    let ctx = egui::Context::default();
    app.workspace.save_all_before_exit = true;
    app.advance_save_and_exit(&ctx);
    assert!(
        !app.has_pending_save(),
        "closing must not start a save that recalculates the snapshot the worker is calculating"
    );
    assert!(app.workspace.save_all_before_exit, "the close keeps waiting, it is not cancelled");
    // The background result lands and is adopted: nothing is left to recalculate.
    drop(bg_tx);
    app.doc.calc.bg_recalc_rx = None;
    app.tasks.dirty_recalc_seeds.clear();
    app.advance_save_and_exit(&ctx);
    assert!(app.has_pending_save());
    assert!(!app.tasks.save_recalculating, "the save writes adopted results without recalculating");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut closed = false;
    while app.workspace.save_all_before_exit && Instant::now() < deadline {
        app.poll_save();
        let output = ctx.run(Default::default(), |ctx| app.advance_save_and_exit(ctx));
        closed |= output.viewport_output[&egui::ViewportId::ROOT].commands.iter()
            .any(|cmd| matches!(cmd, egui::ViewportCommand::Close));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(closed && !app.has_pending_save());
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(31.0));
}

#[test]
fn ctrl_s_during_background_recalc_saves_once_the_result_is_adopted() {
    let env = crate::test_env::TestEnv::new("ctrl-s-waits-bg-recalc");
    let mut app = app();
    let path = env.path("deferred.xlsx");
    app.wb.path = Some(path.clone());
    put(&mut app.wb, 41.0);
    let (bg_tx, bg_rx) = mpsc::channel();
    app.doc.calc.bg_recalc_rx = Some(bg_rx);
    crate::doc_io::save::save(&mut *app, false);
    assert!(!app.has_pending_save());
    assert!(app.tasks.save_after_recalc);
    let ctx = egui::Context::default();
    app.advance_save_and_exit(&ctx);
    assert!(!app.has_pending_save(), "still waiting for the background result");
    drop(bg_tx);
    app.doc.calc.bg_recalc_rx = None;
    app.advance_save_and_exit(&ctx);
    assert!(app.has_pending_save());
    assert!(!app.tasks.save_after_recalc);
    wait_for_background_saves(&mut app);
    assert!(!app.wb.dirty);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(41.0));
}

#[test]
fn deferred_ctrl_s_leaves_the_next_uncommitted_draft_alone() {
    let env = crate::test_env::TestEnv::new("deferred-save-draft");
    let path = env.path("draft.xlsx");
    let ctx = egui::Context::default();
    let mut app = start_deferred_formula_save(&path, &ctx);
    app.sel = (0, 2);
    app.sel_end = app.sel;
    app.begin_edit(Some("777".into()));
    let history = app.undo.depth();
    let deadline = Instant::now() + Duration::from_secs(15);
    while app.tasks.save_after_recalc && Instant::now() < deadline {
        app.poll_silent_recalc();
        app.advance_save_and_exit(&ctx);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.tasks.save_after_recalc);
    assert!(app.has_pending_save(), "{}", app.status);
    wait_for_background_saves(&mut app);
    assert_eq!(app.editing.as_ref().map(|ed| ed.buf.as_str()), Some("777"));
    assert_eq!(app.undo.depth(), history);
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Empty);
    assert_deferred_formula_on_disk(&path);
    assert!(app.commit_edit(None));
    assert!(app.wb.dirty);
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Number(777.0));
}

fn start_deferred_formula_save(path: &std::path::Path, ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = app();
    queue_deferred_formula_save(&mut app, path, ctx);
    assert!(!app.has_pending_save());
    app
}

fn queue_deferred_formula_save(app: &mut SheetApp, path: &std::path::Path, ctx: &egui::Context) {
    app.app.autosave = false;
    app.wb.path = Some(path.to_owned());
    for row in 0..650 {
        app.wb.sheets[0].set(row, 1, Cell {
            value: Value::Number(0.0),
            formula: Some("=$A$1*2".into()),
        });
    }
    put(&mut app.wb, 21.0);
    app.doc_gen += 1;
    // Use the full worker directly. A fast CPU can finish the interactive plan synchronously.
    app.request_silent_bg_recalc();
    app.start_silent_recalc(ctx);
    assert!(app.doc.calc.bg_recalc_rx.is_some());
    app.save(false);
    assert!(app.tasks.save_after_recalc);
    assert!(app.tasks.saving.is_none());
}

fn finish_parked_formula_save(app: &mut SheetApp, ctx: &egui::Context) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let foreground = app.doc_uid;
    while app.has_pending_save() {
        app.poll_parked_pivot_refreshes(ctx);
        app.poll_save();
        assert!(Instant::now() < deadline, "{}", app.status);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.doc_uid, foreground);
}

fn assert_deferred_formula_on_disk(path: &std::path::Path) {
    let wb = sheetcore::xlsx::load(path).unwrap();
    assert_eq!(wb.sheets[0].value(0, 0), Value::Number(21.0));
    assert_eq!(wb.sheets[0].value(0, 2), Value::Empty);
    assert_eq!(wb.sheets[0].formula_of(649, 1), Some("=$A$1*2"));
    assert_eq!(wb.sheets[0].value(649, 1), Value::Number(42.0));
}

#[test]
fn deferred_ctrl_s_rechecks_committed_edits_before_saving_calculated_values() {
    let env = crate::test_env::TestEnv::new("deferred-save-later-edit");
    let path = env.path("edited.xlsx");
    let ctx = egui::Context::default();
    let mut app = start_deferred_formula_save(&path, &ctx);
    // Commit another input before the earlier worker has been polled.
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.begin_edit(Some("33".into()));
    assert!(app.commit_edit(None), "{}", app.status);
    let deadline = Instant::now() + Duration::from_secs(15);
    while app.tasks.save_after_recalc && Instant::now() < deadline {
        app.poll_silent_recalc();
        app.start_silent_recalc(&ctx);
        app.advance_save_and_exit(&ctx);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.tasks.save_after_recalc);
    wait_for_background_saves(&mut app);
    let saved = sheetcore::xlsx::load(&path).unwrap();
    for wb in [&app.wb, &saved] {
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(33.0));
        assert_eq!(wb.sheet(0).formula_of(649, 1), Some("=$A$1*2"));
        assert_eq!(wb.sheet(0).value(649, 1), Value::Number(66.0));
    }
    assert!(!app.wb.dirty);
    assert_eq!(app.undo.depth(), (1, 0));
}

#[test]
fn deferred_ctrl_s_survives_switching_workbooks_with_autosave_off() {
    let env = crate::test_env::TestEnv::new("deferred-save-park");
    let path = env.path("first.xlsx");
    let ctx = egui::Context::default();
    let mut app = start_deferred_formula_save(&path, &ctx);
    app.open_in_new_tab(PathBuf::new());
    let other = env.path("other.xlsx");
    app.wb.path = Some(other.clone());
    put(&mut app.wb, 88.0);
    app.advance_save_and_exit(&ctx);
    app.tick_autosave(Some(&ctx));
    assert!(parked(&app, 0).state.calc.parked_pivot.as_ref().unwrap().has_pending_save());
    finish_parked_formula_save(&mut app, &ctx);
    assert_deferred_formula_on_disk(&path);
    let first = &parked(&app, 0).core;
    assert!(!first.wb.dirty && !first.tasks.save_after_recalc && !first.tasks.manual_save_queued);
    assert!(!other.exists());
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(88.0));
    assert!(app.wb.dirty);
}

#[test]
fn deferred_guest_copy_and_second_workbook_save_independently_with_active_draft() {
    let env = crate::test_env::TestEnv::new("deferred-guest-and-local");
    let ctx = egui::Context::default();
    let mut initial = book(1.);
    initial.sheet_mut(0).set(0, 1, Cell { value: Value::Number(2.), formula: Some("=A1*2".into()) });
    let (mut host, mut guest, original, local) = join_local_workbook_copy(&env, &initial, true);
    guest.begin_edit(Some("99".into()));
    assert!(guest.commit_edit(None));
    guest.request_silent_bg_recalc();
    guest.start_silent_recalc(&ctx);
    guest.save(false);
    assert!(guest.tasks.save_after_recalc, "{}", guest.status);
    guest.open_in_new_tab(PathBuf::new());
    let second = env.path("second.xlsx");
    queue_deferred_formula_save(&mut guest, &second, &ctx);
    guest.open_in_new_tab(PathBuf::new());
    put(&mut guest.wb, 88.);
    guest.begin_edit(Some("777".into()));
    finish_parked_formula_save(&mut guest, &ctx);
    assert_eq!(guest.editing.as_ref().unwrap().buf, "777");
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(88.));
    assert!(guest.wb.dirty && guest.wb.path.is_none());
    for (idx, path) in [&local, &second].into_iter().enumerate() {
        let doc = parked(&guest, idx);
        assert_eq!(doc.core.wb.path.as_ref(), Some(path));
        assert!(!doc.core.wb.dirty && !doc.core.tasks.manual_save_queued && !doc.core.tasks.save_after_recalc);
    }
    assert_deferred_formula_on_disk(&second);
    for (path, n) in [(&original, 1.), (&local, 99.)] {
        let saved = sheetcore::xlsx::load(path).unwrap();
        assert_eq!(saved.sheet(0).value(0, 0), Value::Number(n));
        assert_eq!(saved.sheet(0).formula_of(0, 1), Some("=A1*2"));
        assert_eq!(saved.sheet(0).value(0, 1), Value::Number(n * 2.));
    }
    guest.switch_tab(0);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn deferred_ctrl_s_keeps_incompatible_xls_dirty_while_other_workbook_saves() {
    let env = crate::test_env::TestEnv::new("deferred-xls-declaration");
    let ctx = egui::Context::default();
    let first = env.path("first.xlsx");
    let legacy = env.path("legacy.xls");
    let recovery = env.path("legacy-recovered.xlsx");
    sheetcore::xls_write::write(&legacy, &book(5.)).unwrap();
    let original = std::fs::read(&legacy).unwrap();
    let mut app = start_deferred_formula_save(&first, &ctx);
    app.open_in_new_tab(PathBuf::new());
    app.wb = sheetcore::xlsx::load(&legacy).unwrap();
    // The scalar result has no spill tail. BIFF8 could encode the formula
    // itself, but cannot encode the explicit dynamic-array declaration.
    app.wb.sheet_mut(0).set_with_dynamic_declaration(
        1, 1, Cell { value: Value::Number(10.), formula: Some("=A1*2".into()) }, true,
    );
    app.wb.dirty = true;
    app.doc_gen += 1;
    app.request_silent_bg_recalc();
    app.start_silent_recalc(&ctx);
    app.save(false);
    assert!(app.tasks.save_after_recalc, "{}", app.status);
    app.open_in_new_tab(PathBuf::new());
    put(&mut app.wb, 88.);
    app.begin_edit(Some("777".into()));
    finish_parked_formula_save(&mut app, &ctx);
    assert_deferred_formula_on_disk(&first);
    assert!(!parked(&app, 0).core.wb.dirty);
    assert!(app.editing.is_some());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(88.));
    let failed = parked(&app, 1);
    assert!(failed.core.wb.dirty, "a missing declaration must not be acknowledged as saved");
    assert!(std::fs::read(&legacy).unwrap() == original);
    assert!(failed.core.wb.sheet(0).is_declared_dynamic_formula(1, 1));
    let warning = failed.state.load.notice.as_ref().expect("owning tab needs the save error");
    assert_eq!(warning.target_doc_uid, Some(failed.core.doc_uid));
    assert!(warning.detail.contains("动态数组"), "{}", warning.detail);
    sheetcore::xlsx::save_atomic(&recovery, &failed.core.wb).unwrap();
    let recovered = sheetcore::xlsx::load(&recovery).unwrap();
    assert!(recovered.sheet(0).is_declared_dynamic_formula(1, 1));
    assert_eq!(recovered.sheet(0).value(1, 1), Value::Number(10.));
    assert_eq!(recovered.sheet(0).formula_of(1, 1), Some("=A1*2"));
}

#[test]
fn deferred_ctrl_s_is_consumed_when_switching_back_and_saving_directly() {
    let env = crate::test_env::TestEnv::new("deferred-save-return");
    let path = env.path("first.xlsx");
    let ctx = egui::Context::default();
    let mut app = start_deferred_formula_save(&path, &ctx);
    app.open_in_new_tab(PathBuf::new());
    app.switch_tab(0);
    app.save(false);
    assert!(app.has_pending_save(), "{}", app.status);
    wait_for_background_saves(&mut app);
    assert_deferred_formula_on_disk(&path);
    assert!(!app.tasks.manual_save_queued && !app.tasks.save_after_recalc);
    app.sel = (0, 2);
    app.sel_end = app.sel;
    app.begin_edit(Some("777".into()));
    assert!(app.commit_edit(None));
    app.tick_autosave(Some(&ctx));
    assert!(app.wb.dirty && !app.has_pending_save());
    assert_deferred_formula_on_disk(&path);
}

#[test]
fn save_and_exit_waits_for_bg_deps_or_unwinding_deps_instead_of_full_recalc() {
    let env = crate::test_env::TestEnv::new("save-exit-waits-deps-unwind");
    let mut app = app();
    let path = env.path("deps-wait.xlsx");
    app.wb.path = Some(path.clone());
    put(&mut app.wb, 55.0);
    app.wb.sheets[0].set(1, 0, Cell { value: Value::Empty, formula: Some("=A1*2".into()) });
    app.doc.calc.deps = std::sync::Arc::new(sheetcore::formula::deps::Deps::build(&app.wb));
    app.doc.calc.deps_built = true;
    app.tasks.dirty_recalc_seeds.insert((0, 0, 0));
    // Simulate a cancelled background worker still holding Arc<Deps> while a dep update is queued.
    let worker_hold = app.doc.calc.deps.clone();
    app.doc.calc.pending_dep_updates.push((0, 1, 0));

    let ctx = egui::Context::default();
    app.workspace.save_all_before_exit = true;
    app.advance_save_and_exit(&ctx);
    assert!(
        !app.has_pending_save(),
        "must wait for unwinding Arc<Deps> rather than falling back to full-workbook recalc"
    );
    drop(worker_hold);
    app.advance_save_and_exit(&ctx);
    assert!(app.has_pending_save(), "once Arc<Deps> is unique, save starts immediately with incremental deps");
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.workspace.save_all_before_exit && Instant::now() < deadline {
        app.poll_save();
        let _ = ctx.run(Default::default(), |ctx| app.advance_save_and_exit(ctx));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.has_pending_save());
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheets[0].value(1, 0), Value::Number(110.0));
}

#[test]
fn save_and_exit_stops_on_background_failure_and_preserves_dirty_workbook() {
    let mut app = app();
    let tx = delayed_save(&mut app, "background.xlsx");
    app.open_in_new_tab(PathBuf::new());
    app.workspace.save_all_before_exit = true;
    tx.send(Err("disk full".into())).unwrap();
    app.poll_save();
    let ctx = egui::Context::default();
    let output = ctx.run(Default::default(), |ctx| app.advance_save_and_exit(ctx));
    assert!(!app.workspace.save_all_before_exit);
    assert!(parked(&app, 0).core.wb.dirty);
    assert!(app.status.contains("磁盘空间不足"), "actual: {}", app.status);
    assert!(!output.viewport_output[&egui::ViewportId::ROOT].commands.iter()
        .any(|cmd| matches!(cmd, egui::ViewportCommand::Close)));
}

#[test]
fn sheet_handlers_update_references_dependencies_and_indexed_state() {
    let mut app = app();
    app.editing = Some(EditState::new("1".into()));
    app.commit_edit(None);
    assert_eq!(app.undo.depth().0, 1);
    let mut other = sheetcore::Sheet::new("Other");
    other.set(0, 0, Cell { value: Value::Number(0.0), formula: Some("=Sheet1!A1".into()) });
    app.wb.sheets.push(other);
    app.wb.names.push(("LocalValue".into(), Some(1), "Other!$A$1".into()));
    assert!(app.set_sheet_name(0, "源表"));
    // P0 #26: 工作表重命名应写入撤销栈而非清空已有撤销历史（1 条编辑 + 1 条改名）。
    assert_eq!(app.undo.depth(), (2, 0));
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(1.0));
    put(&mut app.wb, 10.0);
    sheetcore::formula::recalc_dirty(&mut app.wb, &app.doc.calc.deps, &[(0, 0, 0)]);
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(10.0));
    app.move_sheet(0, 1);
    assert_eq!(app.wb.sheets[0].name, "Other");
    assert_eq!(app.wb.names[0].1, Some(0));
    app.delete_sheet(1);
    assert!(app.dialogs.collab_chart_app.delete_sheet_confirm.is_some());
    assert!(app.confirm_delete_sheet());
    assert_eq!(app.wb.sheets.len(), 1);
    assert_eq!(app.wb.sheets[0].value(0, 0).display(), "#REF!");
}

#[test]
fn drag_reordering_preserves_active_sheet_and_local_scope() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.wb.names.push(("LocalValue".into(), Some(0), "Sheet1!$A$1".into()));
    app.wb.dirty = false;
    assert!(app.swap_sheet_positions(1, 0));
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.wb.sheets[app.sheet_idx].name, "Sheet1");
    assert_eq!(app.wb.names[0].1, Some(1));
    assert!(app.wb.dirty);
    let (_tx, rx) = mpsc::channel();
    app.tasks.open_rx = Some(rx);
    assert!(!app.swap_sheet_positions(0, 1));
    assert_eq!(app.wb.sheets[1].name, "Sheet1");
}

#[test]
fn failed_open_restores_dependencies_of_the_retained_document() {
    let mut app = app();
    put(&mut app.wb, 1.0);
    app.wb.sheets[0].set(0, 1, Cell { value: Value::Number(2.0), formula: Some("=A1+1".into()) });
    app.reset_editor_state();
    let (tx, rx) = mpsc::channel();
    app.tasks.open_rx = Some(rx);
    tx.send(OpenMsg::Failed("cannot read workbook".into())).unwrap();
    app.poll_open();
    app.editing = Some(EditState::new("10".into()));
    app.commit_edit(None);
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(11.0));
}

#[test]
fn duplicate_sheet_recalculates_its_array_without_false_obstruction() {
    let mut app = app();
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(2)".into()) });
    sheetcore::formula::recalc_all(&mut app.wb);
    app.duplicate_sheet(0);
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(1.0));
    assert_eq!(app.wb.sheets[1].value(1, 0), Value::Number(2.0));
}

#[test]
fn duplicate_insertion_keeps_existing_local_name_scopes() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.wb.names.push(("LocalValue".into(), Some(1), "Other!$A$1".into()));
    app.duplicate_sheet(0);
    assert_eq!(app.wb.sheets.len(), 3);
    assert_eq!(app.wb.sheets[1].source_part, None);
    assert_eq!(app.wb.sheets[2].name, "Other");
    assert_eq!(app.wb.names[0].1, Some(2));
}

#[test]
fn macro_save_as_never_redirects_to_an_unselected_sibling() {
    let env = crate::test_env::TestEnv::new("confirmed-macro-save-as");
    let source = env.path("source.xlsm");
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/data/real_macro.xlsm"),
        &source,
    ).unwrap();
    let selected = env.path("ledger.xlsx");
    let sibling = env.path("ledger.xlsm");
    sheetcore::xlsx::save_atomic(&sibling, &book(1000.0)).unwrap();
    let untouched = std::fs::read(&sibling).unwrap();
    let mut app = app();
    app.wb = sheetcore::xlsx::load(&source).unwrap();
    assert!(app.wb.has_vba);
    put(&mut app.wb, 11.0);
    env.sc("SC_SAVE_AS", selected.to_str().unwrap());
    app.save(true);
    wait_for_background_saves(&mut app);
    assert!(app.status.contains(".xlsm"), "{}", app.status);
    assert!(app.wb.dirty);
    assert_eq!(app.wb.path.as_ref(), Some(&source));
    assert!(!selected.exists());
    assert_eq!(std::fs::read(&sibling).unwrap(), untouched);
    assert_eq!(sheetcore::xlsx::load(&sibling).unwrap().sheets[0].value(0, 0), Value::Number(1000.0));

    let approved = env.path("approved.xlsm");
    env.sc("SC_SAVE_AS", approved.to_str().unwrap());
    app.save(true);
    wait_for_background_saves(&mut app);
    let saved = sheetcore::xlsx::load(&approved).unwrap();
    assert_eq!(app.wb.path.as_ref(), Some(&approved));
    assert!(saved.has_vba);
    assert_eq!(saved.sheets[0].value(0, 0), Value::Number(11.0));
    assert_eq!(std::fs::read(&sibling).unwrap(), untouched);
}

#[test]
fn save_as_worker_keeps_a_target_created_after_selection() {
    let env = crate::test_env::TestEnv::new("worker-save-as-race");
    let target = env.path("posted.xlsx");
    let mut app = app();
    put(&mut app.wb, 11.0);
    app.tasks.start_save_checked(&mut app.wb, target.clone(), None, None, None, |target| {
        sheetcore::xlsx::save_atomic(target, &book(1000.0)).unwrap();
        None
    });
    wait_for_background_saves(&mut app);
    assert!(app.wb.dirty, "{}", app.status);
    assert!(app.status.contains("其他进程"), "{}", app.status);
    assert_eq!(sheetcore::xlsx::load(&target).unwrap().sheets[0].value(0, 0), Value::Number(1000.0));
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(11.0));
}

#[test]
fn ctrl_s_preserves_external_changes_and_save_as_keeps_local_work() {
    let env = crate::test_env::TestEnv::new("ctrl-s-save-conflict");
    let original = env.path("original.xlsx");
    let local = env.path("local.xlsx");
    sheetcore::xlsx::save_atomic(&original, &book(1.0)).unwrap();
    let mut app = app();
    app.wb = sheetcore::xlsx::load(&original).unwrap();
    let mut external = sheetcore::xlsx::load(&original).unwrap();
    external.sheets[0].set(0, 1, Cell { value: Value::Number(22.0), formula: None });
    external.sheets.push(sheetcore::Sheet::new("Receipts"));
    sheetcore::xlsx::save_atomic(&original, &external).unwrap();
    let expected = std::fs::read(&original).unwrap();

    put(&mut app.wb, 11.0);
    app.save(false);
    wait_for_background_saves(&mut app);
    assert!(app.wb.dirty, "conflicted local edits must remain available");
    assert!(app.status.contains("其他进程"), "{}", app.status);
    assert_eq!(std::fs::read(&original).unwrap(), expected);

    env.sc("SC_SAVE_AS", local.to_str().unwrap());
    app.save(true);
    wait_for_background_saves(&mut app);
    assert_eq!(app.wb.path.as_ref(), Some(&local), "{}", app.status);
    assert_eq!(sheetcore::xlsx::load(&local).unwrap().sheets[0].value(0,0), Value::Number(11.0));
    assert_eq!(std::fs::read(original).unwrap(), expected);
}

#[test]
fn ordinary_app_save_keeps_real_file_history_and_later_edits() {
    let env = crate::test_env::TestEnv::new("sheetflow-app-save");
    let dir = env.root().to_path_buf();
    let path = dir.join("book.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(11.0)).unwrap();
    let mut app = app();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    put(&mut app.wb, 22.0);
    let hold = crate::document_tasks::hold_async_legacy_timeline_for_test();
    app.save(false);
    assert!(app.tasks.saving.is_some());
    put(&mut app.wb, 33.0);
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.tasks.saving.is_some() && Instant::now() < deadline {
        app.poll_save();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(app.tasks.saving.is_none(), "save did not complete");
    assert!(app.wb.dirty, "edits after the snapshot must remain unsaved");
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(33.0));
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(22.0));
    let root = env.profile().join("CELLAN/versions");
    assert_eq!(sheetcore::backup::timeline::list(&root, &path).unwrap().len(), 1);
    drop(hold);
    crate::document_tasks::flush_async_legacy_timeline_for_test();
    let history = sheetcore::backup::timeline::list(&env.profile().join("CELLAN/versions"), &path).unwrap();
    assert_eq!(history.len(), 2, "preserve the prior original and the successful save: {:?}",app.doc.load.notice);
    let latest = env.path("latest.xlsx");
    history[0].export_new(&latest).unwrap();
    assert_eq!(sheetcore::xlsx::load(&latest).unwrap().sheet(0).value(0, 0), Value::Number(22.0));
    let previous = env.path("previous.xlsx");
    history[1].export_new(&previous).unwrap();
    assert_eq!(sheetcore::xlsx::load(&previous).unwrap().sheet(0).value(0,0), Value::Number(11.0));
    assert!(history[0].export_new(&path).is_err());
    assert!(sheetcore::backup::list(&path).is_empty(), "leave the legacy TEMP cache untouched");
    assert!(!dir.join(".~sheetflow-history").exists());
    assert!(sheetcore::backup::list(&path.with_extension("xlsx.tmp")).is_empty());
}

#[test]
fn history_preference_and_failed_storage_do_not_lose_a_successful_save() {
    let env = crate::test_env::TestEnv::new("version-history-failure");
    let path = env.path("book.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(1.0)).unwrap();
    let mut app = app();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    let root = crate::version_history::storage_root().unwrap();
    app.app.prefs.local_history = false;
    app.app.prefs.save();
    put(&mut app.wb, 2.0);
    app.save(false);
    wait_for_background_saves(&mut app);
    assert!(!root.exists());
    app.app.prefs.local_history = true;
    app.app.prefs.save();
    std::fs::write(&root,b"unavailable").unwrap();
    put(&mut app.wb, 3.0);
    app.save(false);
    wait_for_background_saves(&mut app);
    app.poll_history_warnings();
    assert_eq!(app.doc.load.notice.as_ref().and_then(|n| n.tag), Some("local_history"));
    assert!(!app.wb.dirty);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0,0),Value::Number(3.0));
}

#[test]
fn xls_save_as_uses_native_format_history_and_its_owning_tab() {
    let env = crate::test_env::TestEnv::new("sheetflow-app-xls-save");
    let dir = env.root();
    let source = dir.join("source.xlsx");
    let target = dir.join("book.XLS");
    sheetcore::xlsx::save_atomic(&source, &book(11.0)).unwrap();
    sheetcore::xls_write::write(&target, &book(10.0)).unwrap();
    let mut app = app();
    app.wb = sheetcore::xlsx::load(&source).unwrap();
    put(&mut app.wb, 22.0);
    app.tasks.start_save(&mut app.wb, target.clone());
    put(&mut app.wb, 33.0);
    app.open_in_new_tab(PathBuf::new());
    put(&mut app.wb, 99.0);
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.has_pending_save() && Instant::now() < deadline {
        app.poll_save();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.has_pending_save(), "save did not complete");
    let owner = parked(&app, 0);
    assert_eq!(owner.core.wb.path.as_ref(), Some(&target));
    assert!(owner.core.wb.dirty);
    assert_eq!(owner.core.wb.sheets[0].value(0, 0), Value::Number(33.0));
    assert_eq!(app.wb.path, None);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(99.0));
    assert!(std::fs::read(&target).unwrap().starts_with(&[0xD0, 0xCF, 0x11, 0xE0]));
    assert_eq!(sheetcore::xlsx::load(&target).unwrap().sheets[0].value(0, 0), Value::Number(22.0));
    assert_eq!(sheetcore::xlsx::load(&source).unwrap().sheets[0].value(0, 0), Value::Number(11.0));
    assert!(sheetcore::backup::list(&target).is_empty());
    assert!(!dir.join(".~sheetflow-history").exists());
}

#[test]
fn xls_save_with_formula_succeeds() {
    let env = crate::test_env::TestEnv::new("sheetflow-app-xls-formula");
    let target = env.path("book.xls");
    sheetcore::xls_write::write(&target, &book(11.0)).unwrap();
    let mut app = app();
    app.wb = sheetcore::xlsx::load(&target).unwrap();
    app.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(3.0),
            formula: Some("=1+2".into()),
        },
    );
    app.wb.dirty = true;
    app.save(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.has_pending_save() && Instant::now() < deadline {
        app.poll_save();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.has_pending_save(), "save did not complete");
    assert!(!app.wb.dirty, "存成功后应清掉脏位：{}", app.status);
    assert_eq!(app.wb.path.as_ref(), Some(&target));
    // 写出来的 .xls 必须还能被我们自己读回来，且值是公式算出来的那个
    let back = sheetcore::xlsx::load(&target).unwrap();
    match &back.sheets[0].get(0, 0).unwrap().value {
        Value::Number(n) => assert!((n - 3.0).abs() < 1e-9),
        v => panic!("A1 应为数字 3，得到 {v:?}"),
    }
}


#[test]
fn compatibility_warning_is_visible_on_open() {
    let mut app = app();
    let (tx, rx) = mpsc::channel();
    app.tasks.open_rx = Some(rx);
    app.tasks.busy = true;
    app.open_in_new_tab(PathBuf::new());
    let mut diag = sheetcore::xlsx::LoadDiag::default();
    diag.push(
        Some("Other"),
        "xl/worksheets/sheet1.xml",
        "兼容提示",
        "外部工作簿三维引用暂不参与重算；保留文件缓存".into(),
        false,
    );
    tx.send(OpenMsg::Loaded(Box::new(book(1.0)), false, Box::new(diag), String::new())).unwrap();
    app.switch_tab(0);
    app.poll_open();
    assert!(app.doc.load.show_load_diag, "兼容诊断必须可见，不能只在状态栏一闪而过");
    assert!(app.doc.load.load_diag.as_ref().is_some_and(|d| d.problems.iter().any(|p| p.what == "兼容提示")));
    assert!(!app.has_pending_save());
}


#[test]
fn preserved_biff_references_keep_diagnostics_in_the_owning_tab() {
    let env = crate::test_env::TestEnv::new("xls-reference-diagnostics");
    let path = env.path("reference.xls");
    let mut source = book(7.0);
    source.sheets[0].set(0, 1, Cell {
        formula: Some("=IFERROR(A1,0)".into()),
        value: Value::Number(7.0),
    });
    sheetcore::xls_write::write(&path, &source).unwrap();
    let (wb, diag) = sheetcore::xlsx::load_diag(&path).unwrap();
    assert!(sheetcore::xlsx::is_preserved_biff_reference_warning(&wb, &diag), "{diag:?}");

    let mut app = app();
    app.workspace.has_open_workbook = true;
    let (tx, rx) = mpsc::channel();
    app.tasks.open_rx = Some(rx);
    tx.send(OpenMsg::Loaded(Box::new(wb.clone()), true, Box::new(diag.clone()), String::new())).unwrap();
    app.poll_open();
    assert!(!app.doc.load.show_load_diag);
    assert!(!app.doc.load.notice.as_ref().is_some_and(|n| n.tag == Some("load_incomplete")));
    assert_eq!(app.doc.load.load_diag.as_ref(), Some(&diag));
    tx.send(OpenMsg::Recalced(Box::new(wb.clone()), Box::new(sheetcore::formula::deps::Deps::empty()))).unwrap();
    app.poll_open();
    assert!(!app.status.contains("会丢数据"), "{}", app.status);
    assert!(app.wb.load_incomplete);

    // A second workbook reports a separate read failure while its tab is parked.
    app.open_in_new_tab(PathBuf::new());
    let (tx, rx) = mpsc::channel();
    app.tasks.open_rx = Some(rx);
    app.switch_tab(0);
    let mut damaged = diag.clone();
    damaged.push(None, "Workbook", "读取失败", "工作表内容无法完整读入".into(), true);
    tx.send(OpenMsg::Loaded(Box::new(wb), false, Box::new(damaged), String::new())).unwrap();
    app.poll_open();
    assert!(!app.doc.load.show_load_diag);
    app.switch_tab(1);
    assert!(app.doc.load.show_load_diag);
    app.switch_tab(0);
    assert!(!app.doc.load.show_load_diag);
    assert_eq!(app.doc.load.load_diag.as_ref(), Some(&diag));
}

#[test]
fn load_diag_close_button_and_window_open_dismiss_modal() {
    let mut app = app();
    let mut diag = sheetcore::xlsx::LoadDiag::default();
    diag.push(
        Some("Sheet1"),
        "xl/worksheets/sheet1.xml",
        "读取警告",
        "示例非致命诊断".into(),
        false,
    );
    app.doc.load.load_diag = Some(diag);
    app.doc.load.show_load_diag = true;

    let ctx = egui::Context::default();
    fn run_diag_frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1000.0, 720.0),
        ));
        raw.events = events;
        let _ = ctx.run(raw, |ctx| {
            app.load_diag_ui(ctx);
        });
    }

    // 第 1 帧：弹窗可见且打上对话框标记
    run_diag_frame(&mut app, &ctx, vec![]);
    assert!(ui_kit::take_dialog_shown(&ctx), "第 1 帧应渲染工作簿加载诊断");

    // Escape 关闭后，下一帧不应再渲染窗口（即使 self.load_diag 仍保留供状态栏重开）
    run_diag_frame(&mut app, &ctx, vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]);
    assert!(!app.doc.load.show_load_diag, "Escape 应关闭诊断弹窗");
    let _ = ui_kit::take_dialog_shown(&ctx);
    run_diag_frame(&mut app, &ctx, vec![]);
    assert!(!ui_kit::take_dialog_shown(&ctx), "关闭后的下一帧不得继续渲染弹窗");
    assert!(app.doc.load.load_diag.is_some(), "保留 diag 以便状态栏再次查看");

    // 通过 ui_kit::window(.open(&mut false)) 验证即使直接传 false 也不渲染
    let mut forced_closed = false;
    let mut raw = egui::RawInput::default();
    raw.screen_rect = Some(egui::Rect::from_min_size(
        egui::pos2(0.0, 0.0),
        egui::vec2(1000.0, 720.0),
    ));
    let mut body_ran = false;
    let _ = ctx.run(raw, |ctx| {
        ui_kit::window(ctx, "工作簿加载诊断", 560.0)
            .open(&mut forced_closed)
            .show(ctx, |_| {
                body_ran = true;
            });
    });
    assert!(!body_ran, "open=false 时 Dlg::show 必须直接返回且不渲染窗口");
    assert!(!ui_kit::take_dialog_shown(&ctx));

    // 点击底部「关闭」按钮（Tab / Enter 命中主按钮「关闭」）同样必须关闭弹窗并清模态
    app.doc.load.show_load_diag = true;
    run_diag_frame(&mut app, &ctx, vec![]);
    assert!(ui_kit::take_dialog_shown(&ctx));
    run_diag_frame(&mut app, &ctx, vec![egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]);
    assert!(!app.doc.load.show_load_diag, "点击/触发「关闭」主按钮必须关闭工作簿加载诊断");
    let _ = ui_kit::take_dialog_shown(&ctx);
    run_diag_frame(&mut app, &ctx, vec![]);
    assert!(!ui_kit::take_dialog_shown(&ctx), "点击关闭后不得残留对话框");
}


#[test]
fn actual_external_3d_fixture_opens_cleanly_without_compatibility_warning() {
    let env = crate::test_env::TestEnv::new("external-3d");
    let mut app = app();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/c11_external_3d.xlsx");
    let copy = env.path("external-3d.xlsx");
    std::fs::copy(&fixture, &copy).unwrap();
    app.open_path(copy.clone());
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && (app.tasks.busy || app.tasks.open_rx.is_some()) {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(20));
    }
    app.poll_open();
    assert!(!app.tasks.busy && app.tasks.open_rx.is_none());
    assert_eq!(app.wb.path.as_ref(), Some(&copy));
    assert!(!app.doc.load.show_load_diag, "原生支持外部三维引用后不应再弹加载诊断警告");
    assert!(app.doc.load.load_diag.is_none(), "c11_external_3d.xlsx 应完整加载无警告：{:?}", app.doc.load.load_diag);
    let cell = app.wb.sheets[0].get(0, 0).expect("fixture A1");
    assert_eq!(cell.formula.as_deref(), Some("=SUM([1]First:Third!A1)"));
    assert_eq!(cell.value, Value::Number(60.0));
}


#[test]
fn poll_open_requests_opens_distinct_file_in_new_tab_and_switches_to_parked_duplicate() {
    let env = crate::test_env::TestEnv::new("single_inst_tabs");
    let dir = env.path("docs");
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.xlsx");
    let b = dir.join("b.xlsx");
    let c = dir.join("c.xlsx");
    sheetcore::xlsx::save(&a, &book(11.0)).unwrap();
    sheetcore::xlsx::save(&b, &book(22.0)).unwrap();
    sheetcore::xlsx::save(&c, &book(33.0)).unwrap();

    let ctx = egui::Context::default();
    let mut app = app();
    let drain_open = |app: &mut SheetApp| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && (app.tasks.busy || app.tasks.open_rx.is_some()) {
            app.poll_open();
            std::thread::sleep(Duration::from_millis(15));
        }
        app.poll_open();
    };

    app.open_path(a.clone());
    drain_open(&mut app);
    app.open_in_new_tab(b.clone());
    drain_open(&mut app);
    assert_eq!(app.workspace.tabs.len(), 2);
    assert_eq!(app.workspace.active_tab, 1);

    let (tx, rx) = mpsc::channel();
    app.app.open_requests = Some(rx);

    // 1. 重复双击已在后台标签页 0 打开的 a.xlsx：切回标签 0，不得再开新标签
    tx.send(a.clone()).unwrap();
    app.poll_open_requests(&ctx);
    assert_eq!(app.workspace.tabs.len(), 2);
    assert_eq!(app.workspace.active_tab, 0);
    assert_eq!(app.wb.path.as_ref(), Some(&a));

    // 2. 双击全新文件 c.xlsx：自动并入第 3 个标签页并激活
    tx.send(c.clone()).unwrap();
    app.poll_open_requests(&ctx);
    drain_open(&mut app);
    assert_eq!(app.workspace.tabs.len(), 3);
    assert_eq!(app.workspace.active_tab, 2);
    assert_eq!(app.wb.path.as_ref(), Some(&c));
}


#[test]
fn about_version_shows_build_commit_and_full_version() {
    let _env = crate::test_env::TestEnv::new("about-build-commit");
    let pill = crate::about_version_pill_text();
    let detail = crate::about_version_detail_text();
    assert_eq!(pill, format!("v{}", crate::update::VERSION));
    let numeric = crate::update::FULL_VERSION;
    let head = std::process::Command::new("git")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["rev-parse", "--verify", "HEAD"])
        .output().ok().filter(|o| o.status.success())
        .map(|o| String::from_utf8(o.stdout).unwrap().trim().to_owned());
    if let Some(rev) = head {
        assert_eq!(option_env!("CELLAN_BUILD_COMMIT"), Some(rev.as_str()));
        assert_eq!(detail, format!("版本 {numeric} · Git {}", &rev[..12]));
    } else if option_env!("CELLAN_BUILD_COMMIT").is_none() {
        assert_eq!(detail, format!("版本 {numeric}"));
    }
    assert!(
        crate::update::is_valid_version_str(numeric),
        "about version detail must be numeric dotted version, got: {detail}"
    );
    assert!(
        numeric == crate::update::VERSION
            || numeric.starts_with(&format!("{}.", crate::update::VERSION)),
        "about full version ({numeric}) must align with update::VERSION ({})",
        crate::update::VERSION
    );
}

#[test]
fn append_crash_log_writes_version_and_diagnostic_to_app_dir() {
    let _env = crate::test_env::TestEnv::new("crash_log");
    let path = crate::append_crash_log("STARTUP_ERROR", "mock gl error")
        .expect("crash.log path");
    assert!(path.is_file());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(crate::update::APP_NAME));
    assert!(text.contains(crate::update::VERSION));
    assert!(text.contains("STARTUP_ERROR"));
    assert!(text.contains("mock gl error"));
}

#[test]
fn legacy_restart_avoids_stale_port_and_demotes_without_losing_edits_or_leaving_cards() {
    let env = crate::test_env::TestEnv::new("legacy-restart");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("ledger.xlsx");
    sheetcore::xlsx::save(&path, &book(10.0)).unwrap();
    let legacy = env.path(".~sheetflow-ledger.xlsx.lock");
    let old_port = (net::DEFAULT_PORT..=net::DEFAULT_PORT + 20)
        .find(|port| std::net::TcpListener::bind(("0.0.0.0", *port)).is_ok())
        .unwrap();
    std::fs::write(&legacy, format!("host=127.0.0.1:{old_port}\nsession=crashed\nbeat=1\n")).unwrap();

    let mut new_host = app();
    new_host.wb = sheetcore::xlsx::load(&path).unwrap();
    new_host.start_host();
    let net = new_host.net.as_ref().expect("旧版已退出，新版应能开房");
    assert!(net.hosting);
    assert_ne!(net.port, old_port);
    assert_eq!(session_lock::read(&path).unwrap().session, net.session_id);
    assert!(SheetApp::check_save_host(&path, Some(&net.session_id)).is_none());

    // 模拟在新版之后开表的旧版。主动触发一次同步心跳，检查真实降级路径。
    let listener = std::net::TcpListener::bind(("127.0.0.1", old_port)).unwrap();
    let body = format!("host={}\nsession=legacy\nuser=旧版\nbeat={}\n",
        listener.local_addr().unwrap(), session_lock::now_secs());
    std::fs::write(&legacy, &body).unwrap();
    put(&mut new_host.wb, 25.0);
    new_host.doc.collab.lock_beat = None;
    new_host.beat_lock();
    session_lock::flush_io_queue();
    assert!(new_host.net.is_none());
    assert!(new_host.wb.dirty);
    assert_eq!(new_host.wb.sheet(0).value(0, 0), Value::Number(25.0));
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(10.0));
    assert!(!session_lock::lock_path(&path).exists());
    assert!(!session_lock::elect_path(&path).exists());
    assert_eq!(std::fs::read_to_string(legacy).unwrap(), body);
}

#[test]
fn dual_host_guards_block_duplicate_manual_host_resolve_split_brain_and_converge_on_promote() {
    let env = crate::test_env::TestEnv::new("dual-host-guards");
    // The old host must be unreachable after shutdown. A different test process
    // can immediately start a new host on the first free default port.
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_NET_PORT", "0");
    let path = env.path("team-budget.xlsx");
    sheetcore::xlsx::save(&path, &book(10.0)).unwrap();

    // 1. 甲开启共享后，乙在同一文件上手动点「开启共享」不得再起第二个宿主，且不会覆盖甲的占用卡
    let mut host_a = app();
    host_a.app.my_name = "甲".into();
    host_a.wb.path = Some(path.clone());
    host_a.doc.collab.room_password = "room-secret".into();
    host_a.start_host();
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting), "甲应当成功开房");
    let lock_a = session_lock::read(&path).expect("甲应写出占用卡");
    let assigned = host_a.net.as_ref().unwrap().port;
    assert_ne!(assigned, 0);
    assert_eq!(lock_a.host, format!("127.0.0.1:{assigned}"));
    assert!(!lock_a.session.is_empty());

    let mut peer_b = app();
    peer_b.app.my_name = "乙".into();
    peer_b.wb.path = Some(path.clone());
    peer_b.doc.collab.room_password = "room-secret".into();
    peer_b.start_host();
    assert!(peer_b.net.is_none(), "已有活跃宿主时乙手动开启共享必须被阻止");
    assert_eq!(peer_b.dialogs.collab_chart_app.join_addr, lock_a.host, "应自动为乙填入现有宿主地址");
    assert_eq!(
        session_lock::read(&path).unwrap().session,
        lock_a.session,
        "甲的占用卡不得被乙改写或删除"
    );

    // 乙与丙正常加入甲的房间
    peer_b.join_shared();
    let mut peer_c = app();
    peer_c.app.my_name = "丙".into();
    peer_c.wb.path = Some(path.clone());
    peer_c.doc.collab.room_password = "room-secret".into();
    peer_c.dialogs.collab_chart_app.join_addr = lock_a.host.clone();
    peer_c.join_shared();
    for _ in 0..40 {
        host_a.poll_net();
        peer_b.poll_net();
        peer_c.poll_net();
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(peer_b.doc.collab.joined_doc && peer_c.doc.collab.joined_doc, "乙和丙应完成入房同步");

    // 接任请求不能打断当前单元格输入，也不能清掉访客的协作上下文。
    peer_c.begin_edit(Some("尚未提交".into()));
    assert!(peer_c.editing.is_some() || peer_c.doc.collab.pending_edit.is_some());
    peer_c.promote_to_host();
    assert_eq!(
        peer_c.editing.as_ref().map(|ed| ed.buf.as_str()).or(peer_c.doc.collab.pending_edit.as_deref()),
        Some("尚未提交"),
    );
    assert_eq!(peer_c.net.as_ref().unwrap().connected_room_id(), lock_a.session);
    peer_c.cancel_edit();

    // 2. 模拟甲突然崩溃（监听端口立即关闭，但磁盘上的占用卡仍在 20s 新鲜期内）：
    //    乙和丙先后触发 promote_to_host，乙接任新宿主，丙探测到乙已接任后自动转连乙而非双开宿主！
    let dead_net = host_a.net.take().unwrap();
    dead_net.shutdown();
    drop(dead_net);
    std::thread::sleep(Duration::from_millis(80));

    peer_b.promote_to_host();
    assert!(peer_b.net.as_ref().is_some_and(|n| n.hosting), "乙应成功接任新宿主: {}", peer_b.status);
    let lock_b = session_lock::read(&path).expect("乙应写出新占用卡");
    assert_ne!(lock_b.session, lock_a.session);

    peer_c.promote_to_host();
    assert!(
        peer_c.net.as_ref().is_some_and(|n| !n.hosting),
        "丙在乙已接任后调用 promote_to_host 应自动加入乙，不能形成双宿主"
    );
    assert_eq!(peer_c.dialogs.collab_chart_app.join_addr, lock_b.host);
    review_183_poll_until(&mut [&mut peer_b, &mut peer_c], 8000, "丙完成与接任房主乙的同步", |ps| {
        ps[1].doc.collab.joined_doc && ps[1].net.as_ref().is_some_and(|n| n.connected_room_id() == lock_b.session)
    });

    // 3. 模拟网络分区恢复后的双宿主脑裂：强制构造一个晚启动的冲突宿主丁，验证心跳裁决与覆盖保存拦截
    let listener_d = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let rogue_session = session_lock::new_session_id();
    let rogue_started = lock_b.started_ms.saturating_add(5_000);
    let rogue_net = crate::net::host_on_with_session(
        listener_d,
        77,
        "丁".into(),
        "team-budget.xlsx".into(),
        "room-secret".into(),
        rogue_session,
        rogue_started,
    )
    .unwrap();
    let mut rogue_d = app();
    rogue_d.app.my_name = "丁".into();
    rogue_d.wb = book(999.0);
    rogue_d.wb.path = Some(path.clone());
    rogue_d.wb.dirty = true;
    rogue_d.net = Some(rogue_net);
    rogue_d.doc.collab.lock_beat = None;

    rogue_d.beat_lock();
    assert!(rogue_d.net.is_none(), "晚启动的冲突宿主丁在心跳巡检时必须自动降级退出");
    assert_eq!(
        rogue_d.wb.sheets[0].value(0, 0),
        Value::Number(999.0),
        "降级后丁的本地未保存修改必须完好保留在内存中"
    );
    assert_eq!(
        session_lock::read(&path).unwrap().session,
        lock_b.session,
        "丁降级或销毁时绝不能覆盖或删除主宿主乙的占用卡"
    );

    // 丁在未加入乙会话的情况下直接点保存，必须被拦截以免覆盖乙正在主持的原文件
    rogue_d.save(false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while rogue_d.has_pending_save() && Instant::now() < deadline {
        rogue_d.poll_save();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(rogue_d.wb.dirty, "拒绝覆盖后应保留所有未保存的编辑");
    assert!(rogue_d.tasks.saving.is_none(), "离线/已降级实例不得直接覆盖活跃宿主的共享原文件");
    assert!(rogue_d.status.contains("另存为"), "状态栏应提示另存为或先加入会话：{}", rogue_d.status);

    peer_c.leave_session();
    peer_b.leave_session();
}

#[test]
fn large_workbook_syncs_editable_immediately_and_rapid_back_to_back_edits_propagate_live() {
    let env = crate::test_env::TestEnv::new("large-wb-realtime-edits");
    unsafe {
        std::env::set_var("SC_HOST_ADDR", "127.0.0.1");
    }
    let dir = env.path("shared-large");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("large.xlsx");

    let mut wb = Workbook::new_blank();
    for r in 0..1_000u32 {
        for c in 0..10u32 {
            wb.sheets[0].set(
                r,
                c,
                Cell {
                    value: Value::Number((r * 10 + c) as f64),
                    formula: None,
                },
            );
        }
    }
    wb.dirty = false;
    sheetcore::xlsx::save(&path, &wb).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();

    let mut host_a = app();
    host_a.app.my_name = "甲".into();
    host_a.wb = wb.clone();
    host_a.wb.path = Some(path.clone());
    host_a.try_auto_join();
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));

    let mut peer_b = app();
    peer_b.app.my_name = "乙".into();
    peer_b.wb = Workbook::new_blank();
    peer_b.wb.path = Some(path.clone());
    peer_b.try_auto_join();

    for _ in 0..60 {
        host_a.poll_net();
        peer_b.poll_net();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(peer_b.doc.collab.joined_doc, "10,000 格大表应完成入房快照同步");
    assert!(
        !peer_b.doc.calc.deps_pending && !host_a.doc.calc.deps_pending,
        "两台机器均不得被 deps_pending 锁死编辑"
    );

    // 乙在同一帧内连续编辑 A1、回车跳到 A2 立即编辑、再回车跳到 A3 写公式 =A1+A2（0 网络等待延迟）
    peer_b.sel = (0, 0);
    peer_b.sel_end = (0, 0);
    peer_b.begin_edit(Some("120".into()));
    assert!(peer_b.editing.is_some(), "第 1 格应零延迟进入编辑态");
    assert!(peer_b.commit_edit(Some((1, 0))));
    assert_eq!(peer_b.sel, (1, 0));

    peer_b.begin_edit(Some("80".into()));
    assert!(peer_b.editing.is_some(), "编辑完上一格后下一格应无需等待直接进入编辑态");
    assert!(peer_b.commit_edit(Some((1, 0))));
    assert_eq!(peer_b.sel, (2, 0));

    peer_b.begin_edit(Some("=A1+A2".into()));
    assert!(peer_b.editing.is_some(), "第 3 格公式也应零延迟进入编辑态");
    assert!(peer_b.commit_edit(Some((1, 0))));
    assert_eq!(peer_b.wb.sheets[0].value(2, 0), Value::Number(200.0));

    for _ in 0..40 {
        host_a.poll_net();
        peer_b.poll_net();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(host_a.wb.sheets[0].value(0, 0), Value::Number(120.0));
    assert_eq!(host_a.wb.sheets[0].value(1, 0), Value::Number(80.0));
    assert_eq!(
        host_a.wb.sheets[0].value(2, 0),
        Value::Number(200.0),
        "甲应实时看到乙连续编辑的数值与公式计算结果"
    );

    // 甲反过来连续编辑 B1、B2，乙也应实时收到
    host_a.sel = (0, 1);
    host_a.sel_end = (0, 1);
    host_a.begin_edit(Some("555".into()));
    assert!(host_a.editing.is_some());
    assert!(host_a.commit_edit(Some((1, 0))));
    host_a.begin_edit(Some("666".into()));
    assert!(host_a.editing.is_some());
    assert!(host_a.commit_edit(Some((1, 0))));

    for _ in 0..40 {
        host_a.poll_net();
        peer_b.poll_net();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(peer_b.wb.sheets[0].value(0, 1), Value::Number(555.0));
    assert_eq!(peer_b.wb.sheets[0].value(1, 1), Value::Number(666.0));

    peer_b.leave_session();
    host_a.leave_session();
    unsafe {
        std::env::remove_var("SC_HOST_ADDR");
    }
}

#[test]
fn real_world_heavy_cf_and_formulas_delta_sync_and_sub_15ms_live_edits() {
    let env = crate::test_env::TestEnv::new("heavy-cf-formula-delta");
    unsafe {
        std::env::set_var("SC_HOST_ADDR", "127.0.0.1");
    }
    let dir = env.path("lan-heavy");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("heavy_ledger.xlsx");

    let mut wb = Workbook::new_blank();
    wb.names.push(("TAX_RATE".into(), None, "0.13".into()));
    {
        let sh = wb.sheet_mut(0);
        for r in 0..3_000u32 {
            sh.set(
                r,
                0,
                Cell {
                    value: Value::Text(format!("DEPT-{}", r % 40).into()),
                    formula: None,
                },
            );
            sh.set(
                r,
                1,
                Cell {
                    value: Value::Number((r + 1) as f64 * 10.0),
                    formula: None,
                },
            );
            sh.set(
                r,
                2,
                Cell {
                    value: Value::Number((r + 1) as f64 * 1.3),
                    formula: Some(format!("=B{}*TAX_RATE", r + 1).into()),
                },
            );
            sh.set(
                r,
                3,
                Cell {
                    value: Value::Number((r + 1) as f64 * 11.3),
                    formula: Some(format!("=B{}+C{}", r + 1, r + 1).into()),
                },
            );
        }
        // 整列百万行条件格式（重复值高亮 + 三色阶）：复现真实财务表最重卡顿源
        sh.cf.dxfs.push(sheetcore::cf::Dxf {
            fill: Some([255, 199, 206]),
            color: Some([156, 0, 6]),
            ..Default::default()
        });
        sh.cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 0, 1_048_575, 0)],
            rules: vec![sheetcore::cf::CfRule {
                kind: sheetcore::cf::CfKind::Dup {
                    unique: false,
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        sh.cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 1, 1_048_575, 3)],
            rules: vec![sheetcore::cf::CfRule {
                kind: sheetcore::cf::CfKind::Scale {
                    points: vec![
                        (sheetcore::cf::Cfvo::min(), [248, 105, 107]),
                        (sheetcore::cf::Cfvo::max(), [99, 190, 123]),
                    ],
                },
                stop: false,
                priority: 2,
            }],
            pivot: false,
        });
        sh.cf_dirty = true;
    }
    wb.dirty = false;
    sheetcore::xlsx::save(&path, &wb).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();

    // 1. 甲通过真实 open_path 打开大表：Loaded 一到达即解除 busy 遮罩，无需等待后台全表重算
    let mut host_a = app();
    host_a.app.my_name = "甲".into();
    host_a.open_path(path.clone());
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    while host_a.wb.sheet(0).len() == 0 && std::time::Instant::now() < deadline {
        host_a.poll_open();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(host_a.wb.sheet(0).len(), 12_000);
    assert!(
        !host_a.tasks.busy && host_a.tasks.open_label.is_none(),
        "Loaded 到达后必须立即解除正在打开遮罩"
    );
    assert!(!host_a.doc.collab.wb_base_hash.is_empty(), "应记录磁盘基准文件指纹");
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));

    // 2. 乙同样通过真实 open_path 打开同一共享文件：应命中同文件 0 冗余增量握手，不清空已读 12,000 格
    let mut peer_b = app();
    peer_b.app.my_name = "乙".into();
    peer_b.open_path(path.clone());
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    while peer_b.wb.sheet(0).len() == 0 && std::time::Instant::now() < deadline {
        peer_b.poll_open();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(peer_b.wb.sheet(0).len(), 12_000);
    assert!(!peer_b.tasks.busy && peer_b.tasks.open_label.is_none());

    let t_sync = std::time::Instant::now();
    while !peer_b.doc.collab.joined_doc && t_sync.elapsed() < Duration::from_secs(2) {
        host_a.poll_net();
        peer_b.poll_net();
        assert_eq!(
            peer_b.wb.sheet(0).len(),
            12_000,
            "同文件增量握手期间不得把乙的工作表清空闪白"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(peer_b.doc.collab.joined_doc && peer_b.doc.collab.snapshot_is_delta, "应通过增量握手极速入房");

    // 3. 验证百万行整列条件格式 compute_stats + 视口 600 格 overlay_at 耗时远低于单帧阈值
    let t_cf = std::time::Instant::now();
    let mut st = sheetcore::cf::CfStats::default();
    {
        let sh = host_a.wb.sheet(0);
        sheetcore::cf::compute_stats(&sh.cf, sh, &mut st);
        for rr in 0..50u32 {
            for cc in 0..12u32 {
                let _ = sheetcore::cf::overlay_at(&sh.cf, &st, sh, rr, cc, |_, _, _| false);
            }
        }
    }
    let cf_ms = t_cf.elapsed().as_millis();
    assert!(
        cf_ms < 80,
        "整列百万行条件格式统计+视口叠加必须在毫秒级完成，实际耗时 {cf_ms}ms"
    );

    // 4. 连续快速编辑多格（含定义名称工作簿）：本地单次 commit 必须极速完成且不置 tasks.busy，对端实时可见且无孤儿锁残留
    peer_b.sel = (0, 1);
    peer_b.sel_end = (0, 1);
    for step in 0..5u32 {
        let t_edit = std::time::Instant::now();
        peer_b.begin_edit(Some(format!("{}", (step + 1) * 1000)));
        assert_eq!(
            peer_b.editing.as_ref().and_then(|e| e.caret_override),
            Some(4),
            "新开启编辑框必须将光标定位于末尾"
        );
        assert!(peer_b.commit_edit(Some((1, 0))));
        let edit_ms = t_edit.elapsed().as_millis();
        assert!(
            edit_ms < 50,
            "含全局名称与 6000 公式工作簿上的单格提交必须毫秒级返回，第 {step} 步耗时 {edit_ms}ms"
        );
        assert!(!peer_b.tasks.busy, "连续编辑绝不能触发模态重算遮罩");
    }

    let t_prop = std::time::Instant::now();
    while host_a.wb.sheet(0).value(4, 1) != Value::Number(5000.0)
        && t_prop.elapsed() < Duration::from_millis(500)
    {
        host_a.poll_net();
        peer_b.poll_net();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host_a.wb.sheet(0).value(0, 1), Value::Number(1000.0));
    assert_eq!(host_a.wb.sheet(0).value(4, 1), Value::Number(5000.0));
    // 确保迟到 LockOk 被立即自动退还，甲的锁表里不得残留乙已经离开的旧单元格锁
    for _ in 0..10 {
        host_a.poll_net();
        peer_b.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        host_a.doc.collab.locks.is_empty() && peer_b.doc.collab.my_lock.is_none(),
        "快速连续回车切格后不得残留任何孤儿单元格编辑锁"
    );

    peer_b.leave_session();
    host_a.leave_session();
    unsafe {
        std::env::remove_var("SC_HOST_ADDR");
    }
}

#[test]
fn collaborative_edits_save_promptly_to_original_file_with_zero_sidecar_pollution() {
    let env = crate::test_env::TestEnv::new("collab-prompt-save-no-sidecar");
    unsafe {
        std::env::set_var("SC_HOST_ADDR", "127.0.0.1");
    }
    let shared_dir = env.path("shared-folder");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let shared_path = shared_dir.join("愉悦定金确认明细表-20261120.xlsx");
    sheetcore::xlsx::save_atomic(&shared_path, &book(100.0)).unwrap();
    session_lock::set_dir_marked_shared(&shared_path, true).unwrap();

    let mut host_a = app();
    host_a.app.my_name = "甲".into();
    host_a.wb = sheetcore::xlsx::load(&shared_path).unwrap();
    host_a.try_auto_join();
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));

    let mut peer_b = app();
    peer_b.app.my_name = "乙".into();
    peer_b.wb = sheetcore::xlsx::load(&shared_path).unwrap();
    peer_b.try_auto_join();

    for _ in 0..50 {
        host_a.poll_net();
        peer_b.poll_net();
        if peer_b.doc.collab.joined_doc {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(peer_b.doc.collab.joined_doc);

    // 1. 协作者乙编辑 A1 并按 Ctrl+S（save(false)），委托宿主甲立即落盘原文件并同步清除双方 dirty
    peer_b.sel = (0, 0);
    peer_b.sel_end = (0, 0);
    peer_b.begin_edit(Some("520".into()));
    assert!(peer_b.commit_edit(None));
    assert!(peer_b.wb.dirty);
    peer_b.save(false);
    assert!(
        peer_b.tasks.saving.is_none(),
        "客户端不应直接并发抢写共享原文件，而应委托宿主统一保存"
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    while (host_a.wb.dirty || peer_b.wb.dirty || host_a.tasks.saving.is_some())
        && Instant::now() < deadline
    {
        host_a.poll_net();
        host_a.poll_save();
        peer_b.poll_net();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(!host_a.wb.dirty && !peer_b.wb.dirty, "宿主落盘广播后双方 dirty 均应归零");
    assert_eq!(
        sheetcore::xlsx::load(&shared_path).unwrap().sheets[0].value(0, 0),
        Value::Number(520.0)
    );

    // 2. 协作者乙继续编辑 A2 且双方均不按 Ctrl+S：宿主自动将新值写回原文件
    peer_b.sel = (1, 0);
    peer_b.sel_end = (1, 0);
    peer_b.begin_edit(Some("880".into()));
    assert!(peer_b.commit_edit(None));
    for _ in 0..30 {
        host_a.poll_net();
        peer_b.poll_net();
        if host_a.wb.sheets[0].value(1, 0) == Value::Number(880.0) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(host_a.wb.dirty && peer_b.wb.dirty);
    host_a.tasks.last_edit = Some(Instant::now() - Duration::from_secs(4));
    host_a.tasks.shared_autosave = Some(false);
    assert!(host_a.net.as_ref().unwrap().set_room_autosave(false));
    host_a.tick_autosave(None);
    assert!(host_a.tasks.saving.is_none() && host_a.wb.dirty);
    assert_eq!(sheetcore::xlsx::load(&shared_path).unwrap().sheet(0).value(1, 0), Value::Empty);
    host_a.app.autosave = false;
    host_a.tasks.shared_autosave = None;
    host_a.tick_autosave(None);
    assert!(host_a.tasks.saving.is_none(), "joining peers must respect the host preference");
    host_a.tasks.shared_autosave = Some(true);
    assert!(host_a.net.as_ref().unwrap().set_room_autosave(true));
    // Use measured-save inputs explicitly. A busy runner may legitimately select the
    // slow-disk policy, whose minimum delay exceeds the four seconds simulated above.
    host_a.tasks.last_save_ms = Some(1_000);
    host_a.tick_autosave(None);
    assert!(host_a.tasks.saving.is_none(), "慢盘应等待自适应退避期");
    host_a.tasks.last_save_ms = Some(20);
    host_a.tick_autosave(None);
    assert!(host_a.tasks.saving.is_some(), "协作宿主停手后应自动启动后台保存");

    let deadline = Instant::now() + Duration::from_secs(10);
    while (host_a.wb.dirty || peer_b.wb.dirty || host_a.tasks.saving.is_some())
        && Instant::now() < deadline
    {
        host_a.poll_net();
        host_a.poll_save();
        peer_b.poll_net();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(!host_a.wb.dirty && !peer_b.wb.dirty);
    let reloaded = sheetcore::xlsx::load(&shared_path).unwrap();
    assert_eq!(reloaded.sheets[0].value(0, 0), Value::Number(520.0));
    assert_eq!(reloaded.sheets[0].value(1, 0), Value::Number(880.0));

    // A host receipt can acknowledge committed cells while the next input is still a draft.
    peer_b.sel = (2, 0);
    peer_b.sel_end = (2, 0);
    peer_b.begin_edit(Some("42".into()));
    assert!(peer_b.commit_edit(None));
    peer_b.sel = (3, 0);
    peer_b.sel_end = (3, 0);
    peer_b.begin_edit(Some("73".into()));
    peer_b.receive_host_save(peer_b.doc.collab.peer.as_ref().unwrap().clock);
    assert!(!peer_b.wb.dirty && peer_b.editing.as_ref().unwrap().buf == "73");
    assert_eq!(peer_b.wb.sheet(0).value(3, 0), Value::Empty);
    peer_b.cancel_edit();

    // The room never transmits page headers. A cell clock cannot acknowledge a header,
    // even when the same workbook also has a later cell which the room did transmit.
    peer_b.wb.sheets[0].page.header = "本地页眉".into();
    peer_b.wb.sheets[0].page_dirty = true;
    peer_b.wb.dirty = true;
    peer_b.receive_host_save(u64::MAX);
    assert!(peer_b.wb.dirty);
    peer_b.save(false);
    assert!(peer_b.doc.collab.delegated_save_pending.is_none() && !peer_b.has_pending_save());
    assert!(peer_b.status.contains("另存为"));
    peer_b.begin_edit(Some("73".into()));
    assert!(peer_b.commit_edit(None));
    peer_b.receive_host_save(u64::MAX);
    peer_b.request_close_tab(0);
    assert!(peer_b.wb.dirty && peer_b.workspace.has_open_workbook);
    assert_eq!(peer_b.workspace.tab_close_confirm, Some(peer_b.doc_uid));
    assert!(peer_b.workspace.close_save_error.as_ref().unwrap().contains("另存"));

    // The rescue copy now owns its own path. Future receipts for the room must leave it alone.
    let copy = env.path("client-copy.xlsx");
    env.sc("SC_SAVE_AS", copy.to_str().unwrap());
    peer_b.save_closing_document(0, true);
    let deadline = Instant::now() + Duration::from_secs(10);
    while peer_b.has_pending_save() && Instant::now() < deadline {
        peer_b.poll_save();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(peer_b.wb.path.as_ref(), Some(&copy));
    assert_eq!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).page.header, "本地页眉");
    assert!(!peer_b.is_delegated_collab_client());
    peer_b.wb.dirty = true;
    peer_b.receive_host_save(u64::MAX);
    assert!(peer_b.wb.dirty);

    // A guest's parked copy never writes the original after its host leaves,
    // even if the owner card is gone and local autosave is enabled.
    let mut parked_guest = app();
    parked_guest.app.autosave = true;
    parked_guest.workspace.has_open_workbook = true;
    parked_guest.wb = sheetcore::xlsx::load(&shared_path).unwrap();
    parked_guest.try_auto_join();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !parked_guest.doc.collab.joined_doc && Instant::now() < deadline {
        host_a.poll_net();
        parked_guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(parked_guest.is_delegated_collab_client());
    put(&mut parked_guest.wb, 777.0);
    parked_guest.tasks.last_edit = Some(Instant::now() - Duration::from_secs(1));
    parked_guest.open_in_new_tab(PathBuf::new());

    let host_copy = env.path("host-copy.xlsx");
    env.sc("SC_SAVE_AS", host_copy.to_str().unwrap());
    put(&mut host_a.wb, 444.0);
    host_a.tasks.shared_autosave = Some(false);
    assert!(host_a.net.as_ref().unwrap().set_room_autosave(false));
    host_a.save(true);
    wait_for_background_saves(&mut host_a);
    assert_ne!(host_a.tasks.autosave_after_detach, Some(false));
    assert!(host_a.tasks.shared_autosave.is_none(), "leaving this room restores local autosave policy");
    assert!(host_a.net.is_none(), "a different file cannot confirm saves for the original room");
    assert_eq!(sheetcore::xlsx::load(&host_copy).unwrap().sheet(0).value(0, 0), Value::Number(444.0));
    assert!(!session_lock::lock_path(&shared_path).exists());
    parked_guest.tick_autosave(None);
    assert!(parked(&parked_guest, 0).core.wb.dirty && !parked_guest.has_pending_save());
    assert_eq!(sheetcore::xlsx::load(&shared_path).unwrap().sheet(0).value(0, 0), Value::Number(520.0));

    // 3. 原文件目录下绝不能残留 .~sheetflow-history、.saving-*、.lock 等副文件
    let names: Vec<String> = std::fs::read_dir(&shared_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n == ".~sheetflow-history"), "unexpected history dir: {names:?}");
    assert!(!names.iter().any(|n| n.contains(".saving-")), "unexpected saving file: {names:?}");
    assert!(!names.iter().any(|n| n.starts_with(".~")), "unexpected sidecar file: {names:?}");

    unsafe {
        std::env::remove_var("SC_HOST_ADDR");
    }
}

#[test]
fn edits_made_while_disconnected_survive_the_rejoin_snapshot_and_reach_the_host() {
    let _env = crate::test_env::TestEnv::new("collab-rejoin-outbox");
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let host = crate::net::host_on(listener, 1, "甲".into(), "doc".into(), "room-pw".into()).unwrap();

    let mut b = app();
    b.app.my_name = "乙".into();
    b.doc.collab.room_password = "room-pw".into();
    b.dialogs.collab_chart_app.join_addr = format!("127.0.0.1:{port}");
    b.join_shared();
    let t = Instant::now();
    while !b.doc.collab.joined_doc && t.elapsed() < Duration::from_secs(5) {
        b.poll_net();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(b.doc.collab.joined_doc, "乙应完成入房");
    while host.events.try_recv().is_ok() {}

    // 断线期间的编辑：本地副本与表格里有，但报文没送到宿主（等同于断线时被丢弃的帧）
    let cell = Cell { value: Value::Number(77.0), formula: None };
    let offline = b.doc.collab.peer.as_mut().unwrap().local_set(0, 5, 5, &cell);
    b.wb.sheet_mut(0).set(5, 5, cell);

    // 重连成功：宿主发来新的 Welcome 与完整快照（快照里没有这格）
    let net = b.net.as_ref().unwrap();
    net.inject_event_for_test(crate::net::NetEvent::Welcome {
        room_id: net.connected_room_id(),
        peers: vec![(1, "甲".into(), 1)],
        delta_sync: false,
        clock: 0,
    });
    net.inject_event_for_test(crate::net::NetEvent::SnapshotDone);
    b.poll_net();

    assert_eq!(
        b.wb.sheet(0).value(5, 5),
        Value::Number(77.0),
        "重连快照不得静默抹掉断线期间的编辑"
    );
    assert!(b.doc.collab.rejoin_outbox.is_none(), "补发后暂存应清空");

    // 宿主必须收到补发的这条编辑
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got = false;
    while Instant::now() < deadline && !got {
        if let Ok(crate::net::NetEvent::Ops(ops)) = host.events.recv_timeout(Duration::from_millis(50)) {
            got = ops.iter().any(|o| {
                o.row == 5 && o.col == 5 && o.ts == offline.ts && o.value == sheetcore::sync::ValueWire::Number(77.0)
            });
        }
    }
    assert!(got, "断线期间的编辑应在重连后补发给宿主");

    // 宿主上更新的版本（别人断线期间改过同一格）必须胜出，不能被补发覆盖
    let stale = sheetcore::sync::Op {
        sheet: 0,
        row: 6,
        col: 6,
        value: sheetcore::sync::ValueWire::Number(1.0),
        formula: None,
        ts: 2,
        site: b.doc.collab.peer.as_ref().unwrap().site,
    };
    b.doc.collab.rejoin_outbox = Some((b.doc_uid, vec![stale]));
    b.doc.collab.peer.as_mut().unwrap().apply(sheetcore::sync::Op {
        sheet: 0,
        row: 6,
        col: 6,
        value: sheetcore::sync::ValueWire::Number(2.0),
        formula: None,
        ts: 1_000,
        site: 1,
    });
    b.wb.sheet_mut(0).set(6, 6, Cell { value: Value::Number(2.0), formula: None });
    b.replay_rejoin_outbox();
    assert_eq!(b.wb.sheet(0).value(6, 6), Value::Number(2.0), "宿主上更新的版本应胜出");

    b.leave_session();
    host.shutdown();
}

fn review_183_start_host(name: &str, pw: &str) -> (Box<SheetApp>, u16) {
    let mut h = app();
    h.app.my_name = name.into();
    h.doc.collab.room_password = pw.into();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let net = crate::net::host_on(listener, 1, name.into(), h.wb.title(), pw.into()).unwrap();
    let mut peer = sheetcore::sync::Peer::new(1);
    peer.seed_workbook(&h.wb);
    net.seed_snapshot(
        &peer,
        &h.wb,
        sheetcore::sync::Cursor {
            site: 1,
            name: name.into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    h.doc.collab.peer = Some(peer);
    h.net = Some(net);
    h.doc.collab.joined_doc = true;
    (h, port)
}

fn review_183_join_guest(site: u32, name: &str, port: u16, pw: &str, host: &mut SheetApp) -> Box<SheetApp> {
    let mut g = app();
    g.app.my_name = name.into();
    g.doc.collab.room_password = pw.into();
    let addr = format!("127.0.0.1:{port}");
    g.dialogs.collab_chart_app.join_addr = addr.clone();
    let net = crate::net::join_with_base(
        site,
        name.into(),
        g.wb.title(),
        &addr,
        pw.into(),
        String::new(),
    )
    .unwrap();
    g.doc.collab.peer = Some(sheetcore::sync::Peer::new(site));
    g.doc.collab.peers_list = vec![(site, name.into(), (site % 7) as u8)];
    net.enable_fast_snapshot_handoff_with_styles(&g.wb.styles);
    g.net = Some(net);
    g.undo.set_site(site);
    let deadline = Instant::now() + Duration::from_secs(6);
    while !g.doc.collab.joined_doc && Instant::now() < deadline {
        host.poll_net();
        g.poll_net();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(g.doc.collab.joined_doc, "guest {name}#{site} failed to join");
    g
}

pub(super) fn review_183_poll_until(
    peers: &mut [&mut SheetApp],
    timeout_ms: u64,
    label: &str,
    mut pred: impl FnMut(&[&mut SheetApp]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        for p in peers.iter_mut() {
            p.poll_net();
        }
        if pred(peers) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    for p in peers.iter_mut() {
        p.poll_net();
    }
    assert!(pred(peers), "timed out waiting for: {label}");
}

#[test]
fn review_183_issue_01_rejoin_outbox_drops_acked_ops_and_shifts_offline_ops_across_structural() {
    let _env = crate::test_env::TestEnv::new("review183-issue01-rejoin");
    let (mut host, port) = review_183_start_host("Host", "pw183");
    let mut guest = review_183_join_guest(2, "Guest", port, "pw183", &mut host);

    // 1) 在线正常提交：访客写入 A4=(3,0)=100，并等待宿主确认提交（acked_op_ts 推进）
    let acked_cell = Cell { value: Value::Number(100.0), formula: None };
    let acked_op = guest.doc.collab.peer.as_mut().unwrap().local_set(0, 3, 0, &acked_cell);
    guest.wb.sheet_mut(0).set(3, 0, acked_cell);
    guest.net.as_ref().unwrap().broadcast_op(acked_op.clone());
    review_183_poll_until(&mut [&mut host, &mut guest], 5000, "host commits & acks guest edit at (3,0)", |ps| {
        ps[0].wb.sheet(0).value(3, 0) == Value::Number(100.0)
            && ps[1].net.as_ref().unwrap().acked_op_ts() >= acked_op.ts
    });

    // 2) 访客闪断，宿主在断线期间执行插行（at=1, n=2），原 (3,0)=100 移至 (5,0)
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    review_183_poll_until(&mut [&mut host, &mut guest], 5000, "guest notices disconnect", |ps| {
        ps[1].doc.collab.room_lost
    });

    guest.sel = (16, 0);
    guest.sel_end = (16, sheetcore::sync::MAX_COLS - 1);
    assert!(!guest.apply_style_xy(|style, _, _| style.bold = true));
    assert!(guest.status.contains("重连后设置"));
    assert!(guest.wb.sheet(0).row_styles.get(&16).is_none());
    assert!(guest.wb.sheet(0).explicit_style_of(16, 1).is_none());

    let ins = sheetcore::structural::Structural::InsertRows { at: 1, n: 2 };
    sheetcore::structural::apply_structural_wb(&mut host.wb, 0, &ins);
    host.shift_collab_coordinates(0, &ins);
    host.net.as_ref().unwrap().broadcast_structural(0, &ins).unwrap();
    assert_eq!(host.wb.sheet(0).value(5, 0), Value::Number(100.0));
    assert_eq!(host.wb.sheet(0).value(3, 0), Value::Empty);

    // 3) 访客自动水位增量重连：已确认的旧 (3,0)=100 绝不能被错位重放回 (3,0)
    review_183_poll_until(&mut [&mut host, &mut guest], 8000, "guest delta reconnects after insert", |ps| {
        ps[1].doc.collab.joined_doc && !ps[1].doc.collab.room_lost && !ps[1].doc.collab.in_snapshot
    });
    // 再多轮询 150ms 确认没有滞后重放帧把 (3,0) 污染
    for _ in 0..15 {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(guest.wb.sheet(0).value(5, 0), Value::Number(100.0), "访客 (5,0) 应保留平移后的 100");
    assert_eq!(guest.wb.sheet(0).value(3, 0), Value::Empty, "已确认旧 op 绝不能被重放回旧坐标 (3,0)");
    assert_eq!(host.wb.sheet(0).value(5, 0), Value::Number(100.0), "宿主 (5,0) 应保持 100");
    assert_eq!(host.wb.sheet(0).value(3, 0), Value::Empty, "宿主 (3,0) 绝不能被访客旧 op 污染");

    // 4) 删行防复活测试：访客在线写 (2,0)=200 并确认；宿主写 (3,0)=999；访客断线；宿主删第 2 行
    let del_target = Cell { value: Value::Number(200.0), formula: None };
    let op_del = guest.doc.collab.peer.as_mut().unwrap().local_set(0, 2, 0, &del_target);
    guest.wb.sheet_mut(0).set(2, 0, del_target);
    guest.net.as_ref().unwrap().broadcast_op(op_del.clone());
    let below_cell = Cell { value: Value::Number(999.0), formula: None };
    let op_below = host.doc.collab.peer.as_mut().unwrap().local_set(0, 3, 0, &below_cell);
    host.wb.sheet_mut(0).set(3, 0, below_cell);
    host.net.as_ref().unwrap().broadcast_op(op_below);
    review_183_poll_until(&mut [&mut host, &mut guest], 5000, "both (2,0)=200 and (3,0)=999 synced", |ps| {
        ps[0].wb.sheet(0).value(2, 0) == Value::Number(200.0)
            && ps[1].wb.sheet(0).value(3, 0) == Value::Number(999.0)
            && ps[1].net.as_ref().unwrap().acked_op_ts() >= op_del.ts
    });

    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    review_183_poll_until(&mut [&mut host, &mut guest], 5000, "guest disconnects before delete", |ps| {
        ps[1].doc.collab.room_lost
    });

    // 同时测试真正的断线未确认编辑：
    // - (1,0)=666 将被宿主删除（应丢弃，不得复活）
    // - (4,0)=555 将随插行/删行平移
    // - (6,0)= "=A5+1"（引用 (4,0)）将随结构改动同步平移并改写公式
    let off_del = Cell { value: Value::Number(666.0), formula: None };
    let _ = guest.doc.collab.peer.as_mut().unwrap().local_set(0, 1, 0, &off_del);
    guest.wb.sheet_mut(0).set(1, 0, off_del);

    let off_keep = Cell { value: Value::Number(555.0), formula: None };
    let _ = guest.doc.collab.peer.as_mut().unwrap().local_set(0, 4, 0, &off_keep);
    guest.wb.sheet_mut(0).set(4, 0, off_keep);

    let off_formula = Cell { value: Value::Number(556.0), formula: Some("=A5+1".into()) };
    let _ = guest.doc.collab.peer.as_mut().unwrap().local_set(0, 6, 0, &off_formula);
    guest.wb.sheet_mut(0).set(6, 0, off_formula);

    // 宿主删掉第 1 行和第 2 行（删除 (1,0)=666 和 (2,0)=200，原 (3,0)=999 上移至 (1,0)，原 (4,0) 上移至 (2,0)，原 (6,0) 上移至 (4,0)）
    let del2 = sheetcore::structural::Structural::DeleteRows { at: 1, n: 2 };
    sheetcore::structural::apply_structural_wb(&mut host.wb, 0, &del2);
    host.shift_collab_coordinates(0, &del2);
    host.net.as_ref().unwrap().broadcast_structural(0, &del2).unwrap();

    // 访客重连并收敛
    review_183_poll_until(&mut [&mut host, &mut guest], 8000, "guest reconnects & replays shifted offline edits", |ps| {
        ps[1].doc.collab.joined_doc
            && !ps[1].doc.collab.room_lost
            && !ps[1].doc.collab.in_snapshot
            && ps[0].wb.sheet(0).value(2, 0) == Value::Number(555.0)
            && ps[0].wb.sheet(0).formula_of(4, 0) == Some("=A3+1")
    });
    assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(999.0), "被删行上的 200/666 绝不能复活覆盖上移的 999");
    assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(999.0), "访客 (1,0) 必须是上移的 999");
    assert_eq!(guest.wb.sheet(0).value(2, 0), Value::Number(555.0), "访客离线编辑 (4,0) 应平移至 (2,0)");
    assert_eq!(guest.wb.sheet(0).formula_of(4, 0), Some("=A3+1"), "访客离线公式应平移并改写引用为 =A3+1");
    assert_eq!(host.wb.sheet(0).value(4, 0), Value::Number(556.0), "宿主应正确重算平移后的离线公式");
    assert_eq!(host.wb.sheet(0).value(4, 0), guest.wb.sheet(0).value(4, 0));

    guest.leave_session();
    host.leave_session();
}

#[test]
fn review_183_issue_04_axis_style_lease_preflight_and_inflight_rollback() {
    let _env = crate::test_env::TestEnv::new("review183-issue04-axis-rollback");
    let (mut host, port) = review_183_start_host("Host", "pw183");
    let mut guest_a = review_183_join_guest(2, "GuestA", port, "pw183", &mut host);
    let mut guest_b = review_183_join_guest(3, "GuestB", port, "pw183", &mut host);

    // 先由 GuestA 给整列 C（col=2）设置底色为黄色并收敛到全员（作为后续回滚的权威旧样式）
    guest_a.sel = (0, 2);
    guest_a.sel_end = (1_048_575, 2);
    assert!(guest_a.apply_style_xy(|st, _, _| st.fill = Some([255, 255, 0])));
    review_183_poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], 5000, "initial yellow col 2 axis style", |ps| {
        let host_col = ps[0].wb.sheet(0).col_styles.get(&2).copied().unwrap_or(0);
        let b_col = ps[2].wb.sheet(0).col_styles.get(&2).copied().unwrap_or(0);
        host_col != 0
            && ps[0].wb.styles.get(host_col).fill == Some([255, 255, 0])
            && b_col != 0
            && ps[2].wb.styles.get(b_col).fill == Some([255, 255, 0])
    });

    // GuestB 正常进入单元格 (5, 2) 的编辑状态并持有编辑租约（该格是默认样式格，不在 sh.styles 显式表中！）
    guest_b.sel = (5, 2);
    guest_b.sel_end = (5, 2);
    guest_b.doc.collab.requested_lock = Some((0, 5, 2));
    guest_b.doc.collab.pending_edit = Some(String::new());
    guest_b.net.as_ref().unwrap().request_lock(0, 5, 2, "GuestB");
    review_183_poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], 5000, "GuestB holds lock on (5,2)", |ps| {
        ps[1].doc.collab.locks.is_locked_by_other(0, 5, 2, 2) && ps[2].doc.collab.my_lock == Some((0, 5, 2)) && ps[2].editing.is_some()
    });

    // 1) 本地预检：GuestA 已知 GuestB 持锁 (5,2)，对整列 C 或整行 5 刷格式必须在本地直接拦截
    guest_a.sel = (0, 2);
    guest_a.sel_end = (1_048_575, 2);
    assert!(
        !guest_a.apply_style_xy(|st, _, _| st.fill = Some([0, 0, 255])),
        "整列选区与已知编辑租约 (5,2) 冲突时，本地预检必须直接拒绝"
    );
    let col2_id = guest_a.wb.sheet(0).col_styles.get(&2).copied().unwrap_or(0);
    assert_eq!(guest_a.wb.styles.get(col2_id).fill, Some([255, 255, 0]));

    guest_a.sel = (5, 0);
    guest_a.sel_end = (5, 16_383);
    assert!(
        !guest_a.apply_style_xy(|st, _, _| st.bold = true),
        "整行选区与已知编辑租约 (5,2) 冲突时，本地预检必须直接拒绝"
    );
    assert_eq!(guest_a.wb.sheet(0).row_styles.get(&5).copied().unwrap_or(0), 0);

    // 2) 在途竞态回滚：清空 GuestA 本地 locks 模拟 LockOk 尚未到达前的并发 AxisStyleOp
    guest_a.doc.collab.locks = sheetcore::sync::LockTable::default();
    guest_a.sel = (0, 2);
    guest_a.sel_end = (1_048_575, 2);
    assert!(guest_a.apply_style_xy(|st, _, _| st.fill = Some([0, 0, 255])));
    // 乐观写入瞬间本地为蓝色
    let optimistic_id = guest_a.wb.sheet(0).col_styles.get(&2).copied().unwrap_or(0);
    assert_eq!(guest_a.wb.styles.get(optimistic_id).fill, Some([0, 0, 255]));
    // 宿主驳回并返回权威 revert_axis_styles -> GuestA 必须真正回滚为黄色！
    review_183_poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], 5000, "GuestA col_styles rolls back to yellow", |ps| {
        let id = ps[1].wb.sheet(0).col_styles.get(&2).copied().unwrap_or(0);
        id != 0
            && ps[1].wb.styles.get(id).fill == Some([255, 255, 0])
            && ps[1].status.contains("驳回并回滚")
    });
    let host_col2 = host.wb.sheet(0).col_styles.get(&2).copied().unwrap_or(0);
    assert_eq!(host.wb.styles.get(host_col2).fill, Some([255, 255, 0]));

    // 同样测试原本无样式的整行 5 在途竞态回滚为 0（默认样式）
    guest_a.doc.collab.locks = sheetcore::sync::LockTable::default();
    guest_a.sel = (5, 0);
    guest_a.sel_end = (5, 16_383);
    assert!(guest_a.apply_style_xy(|st, _, _| st.bold = true));
    assert_ne!(guest_a.wb.sheet(0).row_styles.get(&5).copied().unwrap_or(0), 0);
    review_183_poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], 5000, "GuestA row_styles rolls back to default", |ps| {
        ps[1].wb.sheet(0).row_styles.get(&5).copied().unwrap_or(0) == 0
    });
    assert_eq!(host.wb.sheet(0).row_styles.get(&5).copied().unwrap_or(0), 0);

    // 3) 宿主侧同样检查本地预检：宿主对包含 GuestB 持锁格 (5,2) 的整列 C 刷格式必须被拦截
    host.sel = (0, 2);
    host.sel_end = (1_048_575, 2);
    assert!(
        !host.apply_style_xy(|st, _, _| st.fill = Some([0, 255, 0])),
        "宿主对他人持锁列刷轴样式必须在预检阶段直接拦截"
    );
    let host_col2_after = host.wb.sheet(0).col_styles.get(&2).copied().unwrap_or(0);
    assert_eq!(host.wb.styles.get(host_col2_after).fill, Some([255, 255, 0]));

    // 4) 宿主侧直接调用 broadcast_axis_styles 触发 WriteRejected 时也必须带回权威 revert_axis_styles 并回滚
    let green_id = host.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([0, 255, 0]),
        ..Default::default()
    });
    host.wb.sheet_mut(0).set_col_style(2, green_id);
    host.net.as_ref().unwrap().broadcast_axis_styles(
        0,
        sheetcore::sync::AxisStylePatch {
            rows: Vec::new(),
            cols: vec![(2, Some(host.wb.styles.get(green_id).clone()))],
        },
    );
    review_183_poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], 5000, "Host broadcast_axis_styles rollback", |ps| {
        let id = ps[0].wb.sheet(0).col_styles.get(&2).copied().unwrap_or(0);
        id != 0 && ps[0].wb.styles.get(id).fill == Some([255, 255, 0])
    });

    guest_a.leave_session();
    guest_b.leave_session();
    host.leave_session();
}

#[test]
fn review_183_issue_11_html_truncated_paste_aborts_without_mutating_sheet() {
    let _env = crate::test_env::TestEnv::new("review183-issue11-html-limit");
    let mut a = app();
    let ctx = egui::Context::default();
    a.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("keep".into()), formula: None });
    a.sel = (0, 0);
    a.sel_end = (0, 0);

    a.paste_special_apply_rich(
        &ctx,
        None,
        Some(crate::office_clipboard::RichClipboard::HtmlTruncated(
            crate::office_clipboard::HtmlLimitKind::CellCount {
                limit: crate::office_clipboard::MAX_HTML_CELLS,
            },
        )),
    );
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Text("keep".into()), "超限 HTML 粘贴不得改写任何单元格");
    assert!(a.status.contains("中止粘贴"), "应明确提示已中止粘贴: {}", a.status);
    assert!(
        a.doc.load.notice.as_ref().is_some_and(|n| n.level == NoticeLevel::Warn && n.tag == Some("clipboard_html_limit")),
        "应弹出告警横幅提醒用户避免静默截断"
    );

    a.doc.load.notice = None;
    a.status.clear();
    a.apply_wps_paste_variant_rich(
        crate::wps_menus::PasteMode::All,
        None,
        Some(crate::office_clipboard::RichClipboard::HtmlTruncated(
            crate::office_clipboard::HtmlLimitKind::InputBytes {
                actual: crate::office_clipboard::MAX_HTML_INPUT_BYTES + 1024,
                limit: crate::office_clipboard::MAX_HTML_INPUT_BYTES,
            },
        )),
    );
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Text("keep".into()));
    assert!(a.status.contains("中止粘贴"), "字节超限时应提示已中止粘贴: {}", a.status);
}

#[test]
fn review_183_issue_12_concurrent_comment_thread_replies_preserve_all_and_converge() {
    let _env = crate::test_env::TestEnv::new("review183-issue12-concurrent-threads");
    let (mut host, port) = review_183_start_host("Host", "pw183");
    let mut guest_a = review_183_join_guest(2, "GuestA", port, "pw183", &mut host);
    let mut guest_b = review_183_join_guest(3, "GuestB", port, "pw183", &mut host);

    // 1) 宿主创建根批注线程并同步到两位访客
    assert!(host.set_comment_cell(0, 1, 1, "初始问题", Some("Host"), true).unwrap());
    let key = sheetcore::CellRef::new(1, 1);
    review_183_poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], 5000, "root thread synced to A and B", |ps| {
        ps.iter().all(|p| p.wb.sheet(0).threads.get(&key).is_some_and(|tc| tc.entries.len() == 1))
    });

    // 2) GuestA 与 GuestB 在彼此消息到达前同时追加回复（真实并发竞态）
    assert_eq!(guest_a.reply_comment_cell(0, 1, 1, "来自 A 的回复", Some("GuestA")).unwrap(), 2);
    assert_eq!(guest_b.reply_comment_cell(0, 1, 1, "来自 B 的回复", Some("GuestB")).unwrap(), 2);

    // 3) 轮询收敛后：宿主、GuestA、GuestB 三端必须全部保留 3 条发言且顺序与摘要完全一致！
    review_183_poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], 5000, "all 3 replicas converge with both replies", |ps| {
        let Some(ht) = ps[0].wb.sheet(0).threads.get(&key) else { return false };
        let Some(at) = ps[1].wb.sheet(0).threads.get(&key) else { return false };
        let Some(bt) = ps[2].wb.sheet(0).threads.get(&key) else { return false };
        ht.entries.len() == 3 && ht == at && ht == bt
    });
    let final_tc = host.wb.sheet(0).threads.get(&key).unwrap();
    let texts: Vec<&str> = final_tc.entries.iter().map(|e| e.text.as_str()).collect();
    assert!(texts.contains(&"初始问题"));
    assert!(texts.contains(&"来自 A 的回复"));
    assert!(texts.contains(&"来自 B 的回复"));
    assert_eq!(host.wb.sheet(0).notes.get(&key), guest_a.wb.sheet(0).notes.get(&key));
    assert_eq!(host.wb.sheet(0).notes.get(&key), guest_b.wb.sheet(0).notes.get(&key));

    // 4) 并发回复 + 并发标记已解决也必须全部保留且三端完全收敛
    assert_eq!(guest_a.reply_comment_cell(0, 1, 1, "A 补充结论", Some("GuestA")).unwrap(), 4);
    assert!(guest_b.set_comment_resolved(0, 1, 1, true).unwrap());
    review_183_poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], 5000, "concurrent reply + resolve converge", |ps| {
        let Some(ht) = ps[0].wb.sheet(0).threads.get(&key) else { return false };
        let Some(at) = ps[1].wb.sheet(0).threads.get(&key) else { return false };
        let Some(bt) = ps[2].wb.sheet(0).threads.get(&key) else { return false };
        ht.entries.len() == 4 && ht.resolved && ht == at && ht == bt
    });

    guest_a.leave_session();
    guest_b.leave_session();
    host.leave_session();
}

#[test]
fn review_183_issue_15_comment_thread_257th_entry_rejected_without_local_divergence() {
    let _env = crate::test_env::TestEnv::new("review183-issue15-thread-cap");
    let (mut host, port) = review_183_start_host("Host", "pw183");
    let mut guest_a = review_183_join_guest(2, "GuestA", port, "pw183", &mut host);
    let mut guest_b = review_183_join_guest(3, "GuestB", port, "pw183", &mut host);

    let key = sheetcore::CellRef::new(0, 0);
    // 构造 255 条发言的线程并同步至全员
    let mut entries = Vec::with_capacity(255);
    for i in 0..255 {
        entries.push(sheetcore::notes::ThreadEntry {
            id: sheetcore::notes::new_ooxml_guid(),
            author: "Host".into(),
            timestamp: "2026-11-26T00:00:00Z".into(),
            text: format!("entry-{i}"),
        });
    }
    let tc255 = sheetcore::notes::ThreadedComment {
        r: 0,
        c: 0,
        resolved: false,
        entries,
    };
    host.wb.sheet_mut(0).threads.insert(key, tc255.clone());
    host.wb.sheet_mut(0).notes.insert(
        key,
        sheetcore::notes::Note {
            r: 0,
            c: 0,
            text: tc255.summary_text(),
            author: tc255.root_author().to_string(),
        },
    );
    assert!(host.broadcast_thread_meta(0, 0, 0, Some(&tc255)));
    review_183_poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], 5000, "255-entry thread synced", |ps| {
        ps.iter().all(|p| p.wb.sheet(0).threads.get(&key).is_some_and(|t| t.entries.len() == 255))
    });

    // 1) 并发到达上限边界：A 和 B 同时发送第 256 条回复 -> 宿主接收 1 条、拒掉第 257 条并全员收敛回相同的 256 条
    assert_eq!(guest_a.reply_comment_cell(0, 0, 0, "race-A", Some("GuestA")).unwrap(), 256);
    assert_eq!(guest_b.reply_comment_cell(0, 0, 0, "race-B", Some("GuestB")).unwrap(), 256);
    review_183_poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], 5000, "256-entry cap converges identically", |ps| {
        let Some(ht) = ps[0].wb.sheet(0).threads.get(&key) else { return false };
        let Some(at) = ps[1].wb.sheet(0).threads.get(&key) else { return false };
        let Some(bt) = ps[2].wb.sheet(0).threads.get(&key) else { return false };
        ht.entries.len() == 256 && ht == at && ht == bt
    });

    // 2) 已达 256 条上限时再添加第 257 条：本地必须直接返回 Err 且不改写本地线程/批注/撤销栈
    let before_thread = guest_a.wb.sheet(0).threads.get(&key).cloned();
    let before_note = guest_a.wb.sheet(0).notes.get(&key).cloned();
    let err = guest_a
        .reply_comment_cell(0, 0, 0, "overflow-257", Some("GuestA"))
        .expect_err("257th reply must fail instead of silently diverging");
    assert!(err.contains("256"), "错误提示应说明 256 条上限: {err}");
    assert_eq!(guest_a.wb.sheet(0).threads.get(&key), before_thread.as_ref());
    assert_eq!(guest_a.wb.sheet(0).notes.get(&key), before_note.as_ref());
    assert_eq!(host.wb.sheet(0).threads.get(&key), before_thread.as_ref());

    guest_a.leave_session();
    guest_b.leave_session();
    host.leave_session();
}

#[test]
fn review_183_issue_17_comment_edits_undo_and_redo_preserve_later_replies() {
    let _env = crate::test_env::TestEnv::new("review183-issue17-thread-undo");
    let (mut host, port) = review_183_start_host("Host", "pw183");
    let mut a = review_183_join_guest(2, "A", port, "pw183", &mut host);
    let mut b = review_183_join_guest(3, "B", port, "pw183", &mut host);
    let key = sheetcore::CellRef::new(1, 1);
    let wait = |h: &mut SheetApp, a: &mut SheetApp, b: &mut SheetApp, texts: &[&str]| {
        review_183_poll_until(&mut [h, a, b], 5000, "all comment replicas and summaries converge", |peers| {
            peers.iter().all(|app| {
                let sh = app.wb.sheet(0);
                sh.threads.get(&key).is_some_and(|tc| {
                    tc.entries.iter().map(|e| e.text.as_str()).eq(texts.iter().copied())
                        && sh.notes.get(&key).is_some_and(|n| n.text == tc.summary_text())
                })
            })
        });
    };
    host.set_comment_cell(0, 1, 1, "R", Some("Host"), true).unwrap();
    wait(&mut host, &mut a, &mut b, &["R"]);
    a.reply_comment_cell(0, 1, 1, "A1", Some("A")).unwrap();
    wait(&mut host, &mut a, &mut b, &["R", "A1"]);
    b.reply_comment_cell(0, 1, 1, "B1", Some("B")).unwrap();
    wait(&mut host, &mut a, &mut b, &["R", "A1", "B1"]);
    a.do_undo(false);
    wait(&mut host, &mut a, &mut b, &["R", "B1"]);
    a.do_undo(true);
    wait(&mut host, &mut a, &mut b, &["R", "A1", "B1"]);

    // Host accepts this reply before A polls it. A edits the root against its older view.
    host.reply_comment_cell(0, 1, 1, "H1", Some("Host")).unwrap();
    assert_eq!(a.wb.sheet(0).threads[&key].entries.len(), 3);
    a.set_comment_cell(0, 1, 1, "R edited", None, true).unwrap();
    wait(&mut host, &mut a, &mut b, &["R edited", "A1", "B1", "H1"]);
    a.do_undo(false);
    wait(&mut host, &mut a, &mut b, &["R", "A1", "B1", "H1"]);
}

#[test]
fn local_single_file_share_invite_joins_in_new_tab_with_remote_title_and_works_for_unsaved_book() {
    let env = crate::test_env::TestEnv::new("single-file-share-invite");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // 1. 普通本地文件夹中的单个文件（未标记协作目录、未手动填口令）直接一键开启单文件共享
    let local_dir = env.path("private_local");
    std::fs::create_dir_all(&local_dir).unwrap();
    let quote_path = local_dir.join("报价表.xlsx");
    sheetcore::xlsx::save_atomic(&quote_path, &book(123.0)).unwrap();
    assert!(!session_lock::is_dir_marked_shared(&quote_path));

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = sheetcore::xlsx::load(&quote_path).unwrap();
    host.start_host();
    let (host_addr, share_secret) = host.active_share_addr_and_secret();
    let host_addr = host_addr.expect("host should have active share address");
    assert_eq!(share_secret.len(), 12, "manual single-file host should auto-generate 12-char invite code");
    assert!(!session_lock::is_dir_marked_shared(&quote_path), "single-file share must NOT mark folder shared");

    let invite_msg = session_lock::format_share_invite_message("报价表.xlsx", &host_addr, &share_secret);

    // 2. 同事手头已打开自己的一份独立表格，直接粘贴整段邀请消息加入 → 自动新建标签页，不覆盖自己的原表
    let other_path = env.path("我的报销.xlsx");
    sheetcore::xlsx::save_atomic(&other_path, &book(42.0)).unwrap();
    let mut guest = app();
    guest.workspace.has_open_workbook = true;
    guest.wb = sheetcore::xlsx::load(&other_path).unwrap();
    guest.dialogs.collab_chart_app.join_addr = invite_msg;
    guest.join_shared();

    assert_eq!(guest.workspace.tabs.len(), 2, "joining via invite link should open a fresh tab to protect active workbook");
    assert_eq!(guest.workspace.active_tab, 1);
    assert_eq!(guest.tab_title(0), "我的报销.xlsx");

    let deadline = Instant::now() + Duration::from_secs(6);
    while (!guest.doc.collab.joined_doc || guest.wb.sheet(0).value(0, 0) != Value::Number(123.0))
        && Instant::now() < deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc, "guest should authenticate and join using invite code");
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(123.0));
    assert_eq!(guest.tab_title(1), "报价表.xlsx（共享）");

    // 3. 实时协作编辑双向同步，且同事原本的 tab 0 毫发无损
    guest.begin_edit(Some("888".into()));
    assert!(guest.commit_edit(None));
    let sync_deadline = Instant::now() + Duration::from_secs(5);
    while host.wb.sheet(0).value(0, 0) != Value::Number(888.0) && Instant::now() < sync_deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(888.0));

    guest.switch_tab(0);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(42.0));
    guest.switch_tab(1);
    guest.leave_session();
    host.leave_session();

    // 4. 未保存的空白工作簿也能直接一键开启共享，自动生成邀请码
    let mut blank_host = app();
    blank_host.workspace.has_open_workbook = true;
    blank_host.start_host();
    let (blank_addr, blank_secret) = blank_host.active_share_addr_and_secret();
    assert!(blank_addr.is_some() && blank_secret.len() == 12);
    blank_host.leave_session();
}

#[test]
fn home_page_collab_join_does_not_create_blank_workbook_until_joining() {
    let env = crate::test_env::TestEnv::new("home-collab-join");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // 1. 宿主在本地目录单文件共享「报价表.xlsx」
    let local_dir = env.path("host_local");
    std::fs::create_dir_all(&local_dir).unwrap();
    let quote_path = local_dir.join("报价表.xlsx");
    sheetcore::xlsx::save_atomic(&quote_path, &book(512.0)).unwrap();

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = sheetcore::xlsx::load(&quote_path).unwrap();
    host.start_host();
    let (host_addr, share_secret) = host.active_share_addr_and_secret();
    let host_addr = host_addr.expect("host should have active share address");
    let invite_msg =
        session_lock::format_share_invite_message("报价表.xlsx", &host_addr, &share_secret);
    assert!(
        !invite_msg.contains("同事"),
        "user-facing invite copy should not contain '同事'"
    );
    assert!(invite_msg.contains("局域网协作"));

    // 2. 访客处于首页冷启动状态（尚未打开任何工作簿）：点首页「局域网协作」仅开弹窗，不新建空白表
    let mut guest = app();
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.dialogs.collab_chart_app.members_open = true;
    assert!(guest.workspace.show_start && !guest.workspace.has_open_workbook);

    // 粘贴无效内容时也不会误建空白表
    guest.dialogs.collab_chart_app.join_addr = "不是合法邀请".into();
    guest.join_shared();
    assert!(guest.workspace.show_start, "invalid invite on home must stay on home");
    assert!(
        !guest.workspace.has_open_workbook,
        "invalid invite on home must not create blank workbook"
    );
    assert!(guest.dialogs.collab_chart_app.members_open, "invalid invite should keep join modal open");

    // 2.5 粘贴错误口令时：鉴权失败后必须继续停留在首页与加入弹窗并提示错误，绝不把用户丢在空白工作簿
    guest.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("报价表.xlsx", &host_addr, "WRONG-CODE");
    guest.join_shared();
    assert!(guest.workspace.show_start, "while authenticating from home must stay on home");
    assert!(guest.dialogs.collab_chart_app.members_open, "while authenticating from home must keep modal open");
    let deny_deadline = Instant::now() + Duration::from_secs(6);
    while guest.net.is_some() && Instant::now() < deny_deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.net.is_none(), "wrong invite code must be denied by host");
    assert!(guest.workspace.show_start, "denied join from home must stay on home");
    assert!(
        !guest.workspace.has_open_workbook,
        "denied join from home must not strand user on a blank workbook"
    );
    assert!(guest.dialogs.collab_chart_app.members_open, "denied join from home must keep join modal open");
    assert!(
        guest.dialogs.collab_chart_app.members_join_error.as_deref().is_some_and(|e| e.contains("加入失败")),
        "denied join should expose inline error, got: {:?}",
        guest.dialogs.collab_chart_app.members_join_error
    );

    // 3. 粘贴有效邀请消息后：在收到宿主 Welcome 鉴权成功前保留首页与弹窗，鉴权通过后自动进入表格并关闭弹窗
    guest.dialogs.collab_chart_app.join_addr = invite_msg;
    guest.join_shared();
    assert!(guest.workspace.show_start, "before Welcome arrives, home screen should remain visible");
    assert!(guest.dialogs.collab_chart_app.members_open, "before Welcome arrives, join modal should remain open");

    let deadline = Instant::now() + Duration::from_secs(6);
    while (!guest.doc.collab.joined_doc || guest.wb.sheet(0).value(0, 0) != Value::Number(512.0))
        && Instant::now() < deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);
    assert!(
        !guest.workspace.show_start,
        "authenticated join from home should leave start screen"
    );
    assert!(
        guest.workspace.has_open_workbook,
        "authenticated join from home should open workbook"
    );
    assert!(
        !guest.dialogs.collab_chart_app.members_open,
        "authenticated join from home should auto-close join modal"
    );
    assert_eq!(guest.workspace.tabs.len(), 1, "should not leave an extra blank tab behind");
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(512.0));
    assert_eq!(guest.tab_title(0), "报价表.xlsx（共享）");

    // 4. 已有打开标签页时切回首页加入失败：不应残留下多余空白标签，原标签保持完好
    guest.leave_session();
    let own_path = env.path("个人台账.xlsx");
    sheetcore::xlsx::save_atomic(&own_path, &book(77.0)).unwrap();
    let mut guest2 = app();
    guest2.workspace.has_open_workbook = true;
    guest2.wb = sheetcore::xlsx::load(&own_path).unwrap();
    guest2.workspace.show_start = true;
    guest2.dialogs.collab_chart_app.members_open = true;
    guest2.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("报价表.xlsx", &host_addr, "BAD-PASS");
    guest2.join_shared();
    let deny2_deadline = Instant::now() + Duration::from_secs(6);
    while guest2.net.is_some() && Instant::now() < deny2_deadline {
        host.poll_net();
        guest2.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest2.workspace.show_start && guest2.dialogs.collab_chart_app.members_open);
    assert_eq!(guest2.workspace.tabs.len(), 1, "failed home join must clean up temporary tab");
    assert_eq!(guest2.wb.path.as_ref(), Some(&own_path));
    assert_eq!(guest2.wb.sheet(0).value(0, 0), Value::Number(77.0));

    host.leave_session();
}

#[test]
fn local_single_file_share_preserves_non_default_sheets_merges_layout_and_stays_connected() {
    let env = crate::test_env::TestEnv::new("single-file-share-complex-layout");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // 构造贴近真实企业表单的复杂工作簿：
    // - 非默认中文工作表名（"差旅报销单"、"填表说明"），共 2 个工作表
    // - 自定义行高、列宽、合并单元格、冻结窗格、隐藏行/列、标签色、关闭网格线、自定义缩放
    // - 同时注入真实导入 Excel 中常见的脏元数据（失效名称作用域 + 倒置图片矩形），验证不会导致 wire_valid 断开
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "差旅报销单".into();
    wb.sheets[0].set(0, 0, Cell { value: Value::Text("Travel Claim Form".into()), formula: None });
    wb.sheets[0].set(2, 4, Cell { value: Value::Text("姓名".into()), formula: None });
    wb.sheets[0].set(2, 6, Cell { value: Value::Text("张三".into()), formula: None });
    wb.sheets[0].set(7, 0, Cell { value: Value::Text("项目".into()), formula: None });
    wb.sheets[0].set(8, 2, Cell { value: Value::Number(1200.0), formula: None });
    wb.sheets[0].set(9, 2, Cell { value: Value::Number(1200.0), formula: Some("=C9".into()) });
    wb.sheets[0].rows.set(0, 48.0);
    wb.sheets[0].rows.set(7, 36.0);
    wb.sheets[0].cols.set(0, 140.0);
    wb.sheets[0].cols.set(2, 220.0);
    wb.sheets[0].merges = vec![(0, 0, 1, 3), (2, 4, 2, 5)].into();
    wb.sheets[0].freeze = Some((2, 1));
    wb.sheets[0].hidden_rows_user.insert(15);
    wb.sheets[0].hidden_cols.insert(12);
    wb.sheets[0].show_gridlines = false;
    wb.sheets[0].tab_color = Some([0x1F, 0x6F, 0x50]);
    wb.sheets[0].zoom_scale = 90;
    wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (5, 2, 1, 0), // 故意倒置的锚点矩形
        part: "xl/media/logo.png".into(),
        ext: "png".into(),
        data: Some(std::sync::Arc::new(crate::perf_blindspot_tests::make_distinct_test_png(1, 24, 16))),
        ..Default::default()
    });
    let mut sheet2 = sheetcore::Sheet::new("填表说明");
    sheet2.set(0, 0, Cell { value: Value::Text("请在 5 个工作日内提交".into()), formula: None });
    sheet2.cols.set(0, 260.0);
    wb.sheets.push(sheet2);
    wb.names.push(("StaleRef".into(), Some(99), "Sheet1!$A$1".into()));

    let local_dir = env.path("host_private");
    std::fs::create_dir_all(&local_dir).unwrap();
    let form_path = local_dir.join("差旅报销单.xlsx");
    sheetcore::xlsx::save_atomic(&form_path, &wb).unwrap();

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = wb;
    host.wb.path = Some(form_path);
    host.wb.dirty = false;
    host.start_host();
    // 模拟真实 UI 宿主：首帧 poll_net 启用 CellShift 权威（CaptureCellShiftOverlay 路径）
    host.poll_net();

    let (host_addr, share_secret) = host.active_share_addr_and_secret();
    let host_addr = host_addr.expect("host should have active share address");
    let invite_msg =
        session_lock::format_share_invite_message("差旅报销单.xlsx", &host_addr, &share_secret);

    // 访客从首页直接粘贴加入（无本地 .xlsx 文件，起点是空白 Sheet1）
    let mut guest = app();
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.dialogs.collab_chart_app.members_open = true;
    guest.dialogs.collab_chart_app.join_addr = invite_msg;
    guest.join_shared();

    let deadline = Instant::now() + Duration::from_secs(8);
    while (!guest.doc.collab.joined_doc || host.doc.collab.peers_list.len() < 2) && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc, "guest must complete initial snapshot join");
    assert!(!guest.doc.collab.room_lost, "guest must NOT disconnect after receiving non-Sheet1 overlay");
    assert!(
        guest.net.as_ref().is_some_and(|n| n.is_live()),
        "guest connection must stay live"
    );
    assert_eq!(host.doc.collab.peers_list.len(), 2, "host must see guest online in peers_list");

    // 持续轮询一小段时间确认不会出现延迟闪断/重连死循环
    let hold_until = Instant::now() + Duration::from_millis(250);
    while Instant::now() < hold_until {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!guest.doc.collab.room_lost, "guest must remain connected without disconnect loop");
    assert_eq!(host.doc.collab.peers_list.len(), 2, "host must continue seeing guest online");

    // 核对所有工作表名、合并格、行高列宽、冻结、隐藏、视图属性完整还原
    assert_eq!(guest.wb.sheets.len(), 2);
    assert_eq!(guest.wb.sheets[0].name, "差旅报销单");
    assert_eq!(guest.wb.sheets[1].name, "填表说明");
    assert_eq!(guest.wb.sheets[0].rows.size(0), 48.0);
    assert_eq!(guest.wb.sheets[0].rows.size(7), 36.0);
    assert_eq!(guest.wb.sheets[0].cols.size(0), 140.0);
    assert_eq!(guest.wb.sheets[0].cols.size(2), 220.0);
    assert_eq!(guest.wb.sheets[1].cols.size(0), 260.0);
    assert!(guest.wb.sheets[0].merges.iter().any(|&m| m == (0, 0, 1, 3)));
    assert!(guest.wb.sheets[0].merges.iter().any(|&m| m == (2, 4, 2, 5)));
    assert_eq!(guest.wb.sheets[0].freeze, Some((2, 1)));
    assert!(guest.wb.sheets[0].hidden_rows_user.contains(&15));
    assert!(guest.wb.sheets[0].hidden_cols.contains(&12));
    assert!(!guest.wb.sheets[0].show_gridlines);
    assert!(!guest.doc.view.show_gridlines);
    assert_eq!(guest.wb.sheets[0].tab_color, Some([0x1F, 0x6F, 0x50]));
    assert_eq!(guest.wb.sheets[0].zoom_scale, 90);
    assert!(!guest.wb.dirty, "untouched freshly-joined single-file share should not be marked dirty");

    // 双向实时编辑仍正常同步
    guest.sel = (2, 6);
    guest.sel_end = (2, 6);
    guest.begin_edit(Some("李四".into()));
    assert!(guest.commit_edit(None));
    let sync_deadline = Instant::now() + Duration::from_secs(5);
    while host.wb.sheet(0).value(2, 6) != Value::Text("李四".into())
        && Instant::now() < sync_deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.wb.sheet(0).value(2, 6), Value::Text("李四".into()));

    guest.leave_session();
    host.leave_session();
}

#[test]
fn cold_start_without_file_enters_home_without_creating_blank_workbook() {
    let env = crate::test_env::TestEnv::new("cold-start-home");

    // 1. 普通冷启动（无传入文件、无更新重启恢复会话）：直接进入首页且不创建空白工作簿
    let mut cold = app();
    cold.workspace.has_open_workbook = false;
    cold.workspace.show_start = false;
    cold.apply_cold_start_mode(None, false, false);
    assert!(cold.workspace.show_start, "cold start without initial file must show Home page");
    assert!(!cold.workspace.has_open_workbook, "cold start without initial file must not create blank workbook");

    // 2. 更新重启恢复已有标签页后，不得被首页遮挡
    let saved = env.path("已打开报表.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &book(7.0)).unwrap();
    let sess_path = crate::debug_flags::app_dir().join("restart-session.txt");
    std::fs::create_dir_all(sess_path.parent().unwrap()).unwrap();
    std::fs::write(&sess_path, format!("active=0\ntab={}\n", saved.display())).unwrap();
    let mut restored = app();
    restored.workspace.has_open_workbook = false;
    restored.workspace.show_start = false;
    assert!(restored.restore_restart_session());
    restored.apply_cold_start_mode(None, false, false);
    assert!(restored.workspace.has_open_workbook && !restored.workspace.show_start, "restored session must stay on workbook");

    // 3. CLI --host 无文件启动时应进入空白工作簿以承载共享
    let mut cli_host = app();
    cli_host.workspace.has_open_workbook = false;
    cli_host.workspace.show_start = false;
    cli_host.apply_cold_start_mode(None, true, false);
    assert!(cli_host.workspace.has_open_workbook && !cli_host.workspace.show_start);
}

#[test]
fn plain_ip_port_join_opens_new_tab_without_overwriting_active_workbook() {
    let env = crate::test_env::TestEnv::new("plain-ip-join-new-tab");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let host_path = env.path("共享报价.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &book(321.0)).unwrap();
    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = sheetcore::xlsx::load(&host_path).unwrap();
    host.doc.collab.room_password = "pw-plain-ip".into();
    host.start_host();
    host.poll_net();
    let (host_addr, _) = host.active_share_addr_and_secret();
    let host_addr = host_addr.expect("host must expose plain IP:port");

    // 访客编辑界面里正打开着一份有未保存修改的本地账本，直接填普通 IP:端口 加入
    let mine_path = env.path("我的财务草稿.xlsx");
    sheetcore::xlsx::save_atomic(&mine_path, &book(42.0)).unwrap();
    let mut guest = app();
    guest.workspace.has_open_workbook = true;
    guest.workspace.show_start = false;
    guest.wb = sheetcore::xlsx::load(&mine_path).unwrap();
    guest.wb.sheets[0].set(1, 0, Cell { value: Value::Number(99.0), formula: None });
    guest.wb.dirty = true;
    guest.doc.collab.room_password = "pw-plain-ip".into();
    guest.dialogs.collab_chart_app.join_addr = host_addr; // 纯 IP:端口，不带 cellan://
    guest.join_shared();

    assert_eq!(guest.workspace.tabs.len(), 2, "plain IP:port join must open a new tab instead of overwriting active workbook");
    assert_eq!(guest.workspace.active_tab, 1);

    let deadline = Instant::now() + Duration::from_secs(6);
    while (!guest.doc.collab.joined_doc || guest.wb.sheet(0).value(0, 0) != Value::Number(321.0))
        && Instant::now() < deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(321.0));
    assert!(guest.wb.path.is_none(), "shared tab must not hijack original local file path");

    // 切回原标签，未保存的本地草稿和路径毫发无损
    guest.switch_tab(0);
    assert_eq!(guest.wb.path.as_ref(), Some(&mine_path));
    assert!(guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(42.0));
    assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(99.0));

    guest.switch_tab(1);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn single_file_guest_inherits_sheet_protection_and_host_rejects_remote_locked_edits() {
    let env = crate::test_env::TestEnv::new("single-file-sheet-protection");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // 构造受保护报表模板：A1 锁定公式 (=100)，B1 显式解锁可编辑 (50)，C1 在免密允许编辑区域内
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: Some("=100".into()) });
    wb.sheets[0].set(0, 1, Cell { value: Value::Number(50.0), formula: None });
    wb.sheets[0].set(0, 2, Cell { value: Value::Number(10.0), formula: None });
    let mut unlocked = sheetcore::style::CellStyle::default();
    unlocked.locked = false;
    let unlocked_id = wb.styles.intern(unlocked);
    wb.sheets[0].set_style(0, 1, unlocked_id);
    wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection::new_with_password("sec-123"));
    wb.sheets[0].protect_dirty = true;
    wb.sheets[0].protected_ranges.push(sheetcore::protection::ProtectedRange {
        title: "可填区".into(),
        security_descriptor: String::new(),
        sqref: vec![(0, 2, 0, 2)],
        algorithm: String::new(),
        hash: String::new(),
        salt: String::new(),
        spin: 0,
        legacy: None,
    });
    wb.sheets[0].protected_ranges_dirty = true;

    let tpl_path = env.path("受保护模板.xlsx");
    sheetcore::xlsx::save_atomic(&tpl_path, &wb).unwrap();

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = sheetcore::xlsx::load(&tpl_path).unwrap();
    assert!(host.wb.sheet(0).protection.is_some());
    host.start_host();
    host.poll_net();
    let (host_addr, share_secret) = host.active_share_addr_and_secret();
    let invite = session_lock::format_share_invite_message("受保护模板.xlsx", &host_addr.unwrap(), &share_secret);

    let mut guest = app();
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.dialogs.collab_chart_app.join_addr = invite;
    guest.join_shared();

    let deadline = Instant::now() + Duration::from_secs(6);
    while (!guest.doc.collab.joined_doc || guest.wb.sheet(0).protection.is_none()) && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);
    let gprot = guest.wb.sheet(0).protection.as_ref().expect("guest must receive SheetProtection");
    assert!(gprot.sheet);
    assert!(gprot.verify("sec-123"));
    assert!(!gprot.verify("wrong"));
    assert!(guest.cell_locked_on(0, 0, 0), "A1 must stay locked on guest");
    assert!(!guest.cell_locked_on(0, 0, 1), "B1 must stay unlocked on guest");
    assert!(!guest.cell_locked_on(0, 0, 2), "C1 inside passwordless ProtectedRange must be editable");

    // 1. 访客本地尝试编辑受保护的锁定单元格 A1 → 被本地保护拦截
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.begin_edit(Some("999".into()));
    assert!(guest.editing.is_none(), "guest UI must refuse editing locked A1");

    // 2. 访客编辑未锁定单元格 B1 → 正常同步给房主
    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("88".into()));
    assert!(guest.commit_edit(None));
    let sync_b1 = Instant::now() + Duration::from_secs(5);
    while host.wb.sheet(0).value(0, 1) != Value::Number(88.0) && Instant::now() < sync_b1 {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.wb.sheet(0).value(0, 1), Value::Number(88.0));

    // 3. 模拟旧版/绕过客户端直接通过网络发 Op 强改锁定单元格 A1 → 房主拒绝并广播回滚
    let forged_cell = Cell { value: Value::Number(999.0), formula: None };
    let forged_op = guest.doc.collab.peer.as_mut().unwrap().local_set(0, 0, 0, &forged_cell);
    guest.wb.sheet_mut(0).set(0, 0, forged_cell);
    guest.net.as_ref().unwrap().broadcast_op(forged_op);
    let rollback_deadline = Instant::now() + Duration::from_secs(5);
    while guest.wb.sheet(0).value(0, 0) != Value::Number(100.0) && Instant::now() < rollback_deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(100.0), "host must reject remote edit to locked A1");
    assert_eq!(host.wb.sheet(0).formula_of(0, 0), Some("=100"));
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0), "guest must receive authoritative rollback");

    // 4. 访客另存的副本应保留工作表保护
    let copy_path = env.path("访客副本_受保护.xlsx");
    sheetcore::xlsx::save_atomic(&copy_path, &guest.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&copy_path).unwrap();
    assert!(reopened.sheet(0).protection.as_ref().is_some_and(|p| p.sheet && p.verify("sec-123")));

    guest.leave_session();
    host.leave_session();
}

#[test]
fn single_file_guest_syncs_manual_calc_mode_and_matches_host_cached_formula_value() {
    let env = crate::test_env::TestEnv::new("single-file-manual-calc");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // 房主处于手动计算模式：A1=20，但 B1==A1 仍保留上次计算的缓存值 10
    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.doc.calc.manual_calc = true;
    host.wb.calc_manual = true;
    host.wb.sheets[0].set(0, 0, Cell { value: Value::Number(20.0), formula: None });
    host.wb.sheets[0].set(0, 1, Cell { value: Value::Number(10.0), formula: Some("=A1".into()) });
    host.start_host();
    host.poll_net();
    let (host_addr, share_secret) = host.active_share_addr_and_secret();
    let invite = session_lock::format_share_invite_message("手动重算报表.xlsx", &host_addr.unwrap(), &share_secret);

    let mut guest = app();
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.dialogs.collab_chart_app.join_addr = invite;
    guest.join_shared();

    let deadline = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.joined_doc && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);
    assert!(guest.doc.calc.manual_calc, "guest must adopt host's manual_calc UI mode");
    assert!(guest.wb.calc_manual, "guest must adopt host's workbook calc_manual flag");
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(20.0));
    assert_eq!(
        guest.wb.sheet(0).value(0, 1),
        Value::Number(10.0),
        "guest must display host's cached formula result (10) instead of auto-recalculating to 20"
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn encrypted_workbook_manual_share_generates_ephemeral_invite_code_each_session() {
    let env = crate::test_env::TestEnv::new("encrypted-ephemeral-invite");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let p1 = env.path("密件A.xlsx");
    let p2 = env.path("密件B.xlsx");
    sheetcore::xlsx::save_atomic(&p1, &book(11.0)).unwrap();
    sheetcore::xlsx::save_atomic(&p2, &book(22.0)).unwrap();

    let enc = sheetcore::crypto::EncryptionSettings::new("same-open-password");

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = sheetcore::xlsx::load(&p1).unwrap();
    host.wb.encryption = Some(enc.clone());
    host.wb.source_encryption = Some(enc.clone());
    let deterministic_open_hash = host.workbook_open_password_secret();
    assert!(!deterministic_open_hash.is_empty());

    // 第 1 次手动共享（未另设口令）→ 必须生成独立 12 位随机码，且绝不使用打开密码固定哈希、不写入占用卡
    host.start_host();
    let (addr1, code1) = host.active_share_addr_and_secret();
    assert!(addr1.is_some());
    assert_eq!(code1.len(), 12);
    assert_ne!(code1, deterministic_open_hash, "manual share must NOT expose open-password derived hash");
    if let Some(lock) = session_lock::read(&p1) {
        assert!(lock.secret.is_empty(), "encrypted workbook lock card must not expose invite secret");
    }

    // 停止共享后重新共享 → 必须生成全新随机码，旧码自动失效
    host.leave_session();
    host.start_host();
    let (addr2, code2) = host.active_share_addr_and_secret();
    let addr2 = addr2.expect("restarted host must expose address");
    assert_eq!(code2.len(), 12);
    assert_ne!(code2, code1, "re-sharing must generate a fresh ephemeral invite code");
    assert_ne!(code2, deterministic_open_hash);

    // 旧邀请码必须被新会话拒绝
    let mut bad_guest = app();
    bad_guest.workspace.show_start = true;
    bad_guest.workspace.has_open_workbook = false;
    bad_guest.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("密件A.xlsx", &addr2, &code1);
    bad_guest.join_shared();
    let deny_deadline = Instant::now() + Duration::from_secs(5);
    while bad_guest.net.is_some() && Instant::now() < deny_deadline {
        host.poll_net();
        bad_guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!bad_guest.doc.collab.joined_doc && bad_guest.net.is_none(), "previous session invite code must fail");

    // 另一份使用相同打开密码的文件手动共享 → 生成不同随机码
    let mut host_b = app();
    host_b.workspace.has_open_workbook = true;
    host_b.wb = sheetcore::xlsx::load(&p2).unwrap();
    host_b.wb.encryption = Some(enc.clone());
    host_b.wb.source_encryption = Some(enc);
    host_b.start_host();
    let (_, code_b) = host_b.active_share_addr_and_secret();
    assert_eq!(code_b.len(), 12);
    assert_ne!(code_b, code2);
    assert_ne!(code_b, deterministic_open_hash);

    host_b.leave_session();
    host.leave_session();
}

#[test]
fn single_file_guest_save_as_preserves_long_chinese_table_columns_and_pictures() {
    let env = crate::test_env::TestEnv::new("single-file-table-pic-saveas");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // 最小合法 1x1 PNG 图片
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
        0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60, 0x00, 0x00, 0x00,
        0x02, 0x00, 0x01, 0xE2, 0x21, 0xBC, 0x33, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
        0x42, 0x60, 0x82,
    ];

    // 90 个汉字列名 = 270 UTF-8 字节（超过旧 256 字节限制）
    let long_zh_col: String = "财".repeat(90);
    assert_eq!(long_zh_col.chars().count(), 90);
    assert_eq!(long_zh_col.len(), 270);

    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Text(long_zh_col.clone().into()), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Number(100.0), formula: None });
    wb.sheets[0].tables.push(sheetcore::table::Table {
        name: "TableLongZh".into(),
        display: "TableLongZh".into(),
        range: (0, 0, 1, 0),
        columns: vec![long_zh_col.clone()],
        column_ids: vec![1],
        header_row: true,
        totals_row: false,
        style_name: "TableStyleMedium2".into(),
        totals_fns: Vec::new(),
        calculated_columns: Default::default(),
        filter: None,
    });
    wb.sheets[0].tables_dirty = true;
    wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (0, 2, 3, 4),
        off: [0; 4],
        part: "xl/media/image1.png".into(),
        data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "公司徽标".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;

    // 先保存再从磁盘重新打开，模拟真实场景（重开后 pic.data 为 None，需从宿主 zip 读取）
    let host_sample = env.path("host_sample.xlsx");
    sheetcore::xlsx::save_atomic(&host_sample, &wb).unwrap();
    let loaded_host = sheetcore::xlsx::load(&host_sample).unwrap();
    assert_eq!(loaded_host.sheet(0).tables.len(), 1);
    assert_eq!(loaded_host.sheet(0).pictures.len(), 1);
    assert!(loaded_host.sheet(0).pictures[0].data.is_none());

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = loaded_host;
    host.start_host();
    host.poll_net();
    let (host_addr, share_secret) = host.active_share_addr_and_secret();
    let invite = session_lock::format_share_invite_message("host_sample.xlsx", &host_addr.unwrap(), &share_secret);

    let mut guest = app();
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.dialogs.collab_chart_app.join_addr = invite;
    guest.join_shared();

    let deadline = Instant::now() + Duration::from_secs(6);
    while (!guest.doc.collab.joined_doc
        || guest.wb.sheet(0).tables.is_empty()
        || guest.doc.collab.media.has_pending()
        || guest
            .wb
            .sheet(0)
            .pictures
            .first()
            .is_none_or(|p| p.data.is_none()))
        && Instant::now() < deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);
    assert_eq!(guest.wb.sheet(0).tables.len(), 1, "table with 90-Chinese-char column must survive snapshot");
    assert_eq!(guest.wb.sheet(0).tables[0].columns, vec![long_zh_col.clone()]);
    assert_eq!(guest.wb.sheet(0).pictures.len(), 1, "embedded picture must survive single-file snapshot");

    // 访客另存为 guest_copy.xlsx 再重新打开，表格对象和图片都应完整保留
    let guest_copy = env.path("guest_copy.xlsx");
    sheetcore::xlsx::save_atomic(&guest_copy, &guest.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&guest_copy).unwrap();
    assert_eq!(reopened.sheet(0).value(1, 0), Value::Number(100.0));
    assert_eq!(reopened.sheet(0).tables.len(), 1, "long-column Table must survive guest Save As");
    assert_eq!(reopened.sheet(0).tables[0].columns, vec![long_zh_col]);
    assert_eq!(reopened.sheet(0).pictures.len(), 1, "Picture must survive guest Save As");
    let pic_bytes = sheetcore::pic::read_part(&guest_copy, &reopened.sheet(0).pictures[0].part)
        .expect("saved guest copy must contain actual PNG image bytes");
    assert_eq!(pic_bytes.as_slice(), PNG_1X1);

    guest.leave_session();
    host.leave_session();
}

#[test]
fn single_file_guest_blocks_unsynced_table_creation() {
    let env = crate::test_env::TestEnv::new("single-file-guest-block-table");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Text("项目".into()), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Text("差旅".into()), formula: None });
    wb.sheets[0].set(1, 1, Cell { value: Value::Number(200.0), formula: None });

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = wb;
    host.start_host();
    host.poll_net();
    let (host_addr, share_secret) = host.active_share_addr_and_secret();
    let invite = session_lock::format_share_invite_message("费用表.xlsx", &host_addr.unwrap(), &share_secret);

    let mut guest = app();
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.dialogs.collab_chart_app.join_addr = invite;
    guest.join_shared();

    let deadline = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.joined_doc && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc && guest.wb.path.is_none());

    // Gen 6 全对等协作：单文件邀请访客执行「创建表格」不再产生本地孤立对象，
    // 而是经主持人仲裁后双端同步创建一致的 Table 对象。
    guest.sel = (0, 0);
    guest.sel_end = (1, 1);
    guest.make_table();
    assert!(
        guest.wb.sheet(0).tables.is_empty(),
        "single-file guest must not mutate tables locally before host confirmation"
    );
    let sync_deadline = Instant::now() + Duration::from_secs(6);
    while (host.wb.sheet(0).tables.is_empty() || guest.wb.sheet(0).tables.is_empty())
        && Instant::now() < sync_deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.wb.sheet(0).tables.len(), 1, "host must confirm guest table");
    assert_eq!(
        guest.wb.sheet(0).tables,
        host.wb.sheet(0).tables,
        "guest and host tables must match after RoomTxPatch::Table commit"
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn guest_invite_forwarding_uses_active_tab_addr_and_auto_join_secret() {
    let env = crate::test_env::TestEnv::new("guest-forward-invite");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // 1. 双标签访客场景：依次加入房间 A 和房间 B，切回 A 复制邀请必须得到 A 的地址与 A 的口令
    let mut host_a = app();
    host_a.workspace.has_open_workbook = true;
    host_a.wb = book(111.0);
    host_a.start_host();
    host_a.poll_net();
    let (addr_a, sec_a) = host_a.active_share_addr_and_secret();
    let addr_a = addr_a.unwrap();

    let mut host_b = app();
    host_b.workspace.has_open_workbook = true;
    host_b.wb = book(222.0);
    host_b.start_host();
    host_b.poll_net();
    let (addr_b, sec_b) = host_b.active_share_addr_and_secret();
    let addr_b = addr_b.unwrap();
    assert_ne!(addr_a, addr_b);
    assert_ne!(sec_a, sec_b);

    let mut guest = app();
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("表A.xlsx", &addr_a, &sec_a);
    guest.join_shared();
    let t1 = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.joined_doc && Instant::now() < t1 {
        host_a.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);

    guest.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("表B.xlsx", &addr_b, &sec_b);
    guest.join_shared();
    assert_eq!(guest.workspace.tabs.len(), 2);
    let t2 = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.joined_doc && Instant::now() < t2 {
        host_b.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);

    // 切回标签 0（房间 A），转发邀请的地址和口令必须严格属于房间 A
    guest.switch_tab(0);
    let (fwd_addr_a, fwd_sec_a) = guest.active_share_addr_and_secret();
    assert_eq!(fwd_addr_a.as_deref(), Some(addr_a.as_str()));
    assert_eq!(fwd_sec_a, sec_a);

    guest.switch_tab(1);
    let (fwd_addr_b, fwd_sec_b) = guest.active_share_addr_and_secret();
    assert_eq!(fwd_addr_b.as_deref(), Some(addr_b.as_str()));
    assert_eq!(fwd_sec_b, sec_b);

    guest.leave_session();
    guest.switch_tab(0);
    guest.leave_session();
    host_a.leave_session();
    host_b.leave_session();

    // 2. 共享目录自动加入的访客（未手动填 room_password）：转发邀请也必须带出真实房间密钥
    let shared_dir = env.path("shared_team");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let shared_file = shared_dir.join("团队预算.xlsx");
    sheetcore::xlsx::save_atomic(&shared_file, &book(333.0)).unwrap();
    session_lock::set_dir_marked_shared(&shared_file, true).unwrap();

    let mut auto_host = app();
    auto_host.workspace.has_open_workbook = true;
    auto_host.wb = sheetcore::xlsx::load(&shared_file).unwrap();
    auto_host.start_host_auto(&shared_file);
    auto_host.poll_net();
    let (auto_host_addr, auto_host_secret) = auto_host.active_share_addr_and_secret();
    let auto_host_addr = auto_host_addr.unwrap();
    assert!(!auto_host_secret.is_empty());

    let mut auto_guest = app();
    auto_guest.workspace.has_open_workbook = true;
    auto_guest.doc.collab.auto_share = true;
    auto_guest.wb = sheetcore::xlsx::load(&shared_file).unwrap();
    auto_guest.try_auto_join();
    let t3 = Instant::now() + Duration::from_secs(6);
    while !auto_guest.doc.collab.joined_doc && Instant::now() < t3 {
        auto_host.poll_net();
        auto_guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(auto_guest.doc.collab.joined_doc);
    assert!(auto_guest.doc.collab.room_password.is_empty());

    let (fwd_addr, fwd_sec) = auto_guest.active_share_addr_and_secret();
    assert_eq!(fwd_addr.as_deref(), Some(auto_host_addr.as_str()));
    assert_eq!(fwd_sec, auto_host_secret, "auto-joined guest must forward actual auth secret");

    // 第三位用户用转发出的邀请可直接鉴权入房
    let mut third = app();
    third.workspace.show_start = true;
    third.workspace.has_open_workbook = false;
    third.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("团队预算.xlsx", &fwd_addr.unwrap(), &fwd_sec);
    third.join_shared();
    let t4 = Instant::now() + Duration::from_secs(6);
    while !third.doc.collab.joined_doc && Instant::now() < t4 {
        auto_host.poll_net();
        third.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(third.doc.collab.joined_doc);
    assert_eq!(third.wb.sheet(0).value(0, 0), Value::Number(333.0));

    third.leave_session();
    auto_guest.leave_session();
    auto_host.leave_session();
}

#[test]
fn custom_password_with_space_and_punctuation_joins_end_to_end() {
    let env = crate::test_env::TestEnv::new("custom-pw-space-punct");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    for pw in ["财务 二组", "财务。", "财务部", "%41"] {
        let mut host = app();
        host.workspace.has_open_workbook = true;
        host.wb = book(666.0);
        host.doc.collab.room_password = pw.into();
        host.start_host();
        host.poll_net();
        let (addr, sec) = host.active_share_addr_and_secret();
        assert_eq!(sec, pw);
        let msg = session_lock::format_share_invite_message("核算表.xlsx", &addr.unwrap(), &sec);

        let mut guest = app();
        guest.workspace.show_start = true;
        guest.workspace.has_open_workbook = false;
        guest.dialogs.collab_chart_app.join_addr = msg;
        guest.join_shared();
        let deadline = Instant::now() + Duration::from_secs(6);
        while (!guest.doc.collab.joined_doc || guest.wb.sheet(0).value(0, 0) != Value::Number(666.0))
            && Instant::now() < deadline
        {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(guest.doc.collab.joined_doc, "guest must authenticate with custom password {pw:?}");
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(666.0));

        guest.leave_session();
        host.leave_session();
    }
}

#[test]
fn home_join_failure_from_blank_second_tab_preserves_dirty_first_tab_and_has_open_workbook() {
    let env = crate::test_env::TestEnv::new("home-join-fail-blank-b-preserves-a");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = book(900.0);
    host.start_host();
    host.poll_net();
    let (host_addr, _) = host.active_share_addr_and_secret();
    let host_addr = host_addr.unwrap();

    // 标签 A 有未保存修改，标签 B 是干净的空白标签
    let mut guest = app();
    guest.workspace.has_open_workbook = true;
    guest.workspace.show_start = false;
    guest.wb = book(777.0);
    guest.wb.dirty = true;
    guest.open_in_new_tab(PathBuf::new());
    assert_eq!(guest.workspace.tabs.len(), 2);
    assert_eq!(guest.workspace.active_tab, 1);
    assert!(!guest.wb.dirty);

    // 从干净空白标签 B 返回首页加入协作并输入错误口令（鉴权失败）
    guest.workspace.show_start = true;
    guest.dialogs.collab_chart_app.members_open = true;
    guest.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("表.xlsx", &host_addr, "WRONG-PW");
    guest.join_shared();
    let deadline = Instant::now() + Duration::from_secs(6);
    while guest.net.is_some() && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.workspace.show_start && guest.dialogs.collab_chart_app.members_open);
    assert!(
        guest.workspace.has_open_workbook,
        "failed home join from blank second tab must keep has_open_workbook=true so Tab A is not wiped"
    );
    assert_eq!(guest.workspace.tabs.len(), 2);

    // 随后在首页点击「新建」绝不可重置全部标签、丢弃标签 A 的未保存内容
    guest.new_document();
    assert_eq!(guest.workspace.tabs.len(), 3, "new_document after failed home join must open a 3rd tab, not reset tabs");
    guest.switch_tab(0);
    assert!(guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(777.0));

    host.leave_session();
}

#[test]
fn port_reuse_by_another_document_cannot_overwrite_existing_workbook_tab() {
    let env = crate::test_env::TestEnv::new("port-reuse-protect-doc-a");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let dir_a = env.path("dir_a");
    let dir_b = env.path("dir_b");
    let dir_b_same_name = env.path("dir_b_same_name");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::create_dir_all(&dir_b_same_name).unwrap();

    let path_a = dir_a.join("账本A.xlsx");
    let path_b = dir_b.join("账本B.xlsx");
    let path_b_same = dir_b_same_name.join("账本A.xlsx");
    sheetcore::xlsx::save_atomic(&path_a, &book(111.0)).unwrap();
    sheetcore::xlsx::save_atomic(&path_b, &book(888.0)).unwrap();
    sheetcore::xlsx::save_atomic(&path_b_same, &book(999.0)).unwrap();

    // 房主在某端口共享 账本B.xlsx
    let mut host_b = app();
    host_b.workspace.has_open_workbook = true;
    host_b.wb = sheetcore::xlsx::load(&path_b).unwrap();
    host_b.doc.collab.room_password = "pw-b".into();
    host_b.start_host();
    host_b.poll_net();
    let (addr_b, sec_b) = host_b.active_share_addr_and_secret();
    let addr_b = addr_b.unwrap();

    // 账本A.xlsx 旁残留着指向同一 IP:端口 的新鲜旧占用卡（但 session 属于旧会话）
    session_lock::write_session(
        &path_a,
        &addr_b,
        "旧房主",
        "stale-session-A",
        session_lock::now_ms(),
    )
    .unwrap();

    // 1. 粘贴 账本B 的 cellan:// 邀请链接 → 必须在新标签打开 B，绝不覆盖 A
    let mut guest1 = app();
    guest1.workspace.has_open_workbook = true;
    guest1.wb = sheetcore::xlsx::load(&path_a).unwrap();
    guest1.wb.sheets[0].set(1, 0, Cell { value: Value::Number(222.0), formula: None });
    guest1.wb.dirty = true;
    guest1.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("账本B.xlsx", &addr_b, &sec_b);
    guest1.join_shared();
    assert_eq!(guest1.workspace.tabs.len(), 2, "pasting B's invite must open a new tab even if A's lock points to same port");
    let d1 = Instant::now() + Duration::from_secs(6);
    while (!guest1.doc.collab.joined_doc || guest1.wb.sheet(0).value(0, 0) != Value::Number(888.0))
        && Instant::now() < d1
    {
        host_b.poll_net();
        guest1.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest1.doc.collab.joined_doc);
    guest1.switch_tab(0);
    assert_eq!(guest1.wb.path.as_ref(), Some(&path_a));
    assert!(guest1.wb.dirty);
    assert_eq!(guest1.wb.sheet(0).value(0, 0), Value::Number(111.0));
    assert_eq!(guest1.wb.sheet(0).value(1, 0), Value::Number(222.0));
    guest1.switch_tab(1);
    guest1.leave_session();

    // 2. 用普通 IP:端口 加入：A 的占用卡新鲜且地址碰巧相同，但那里的房间不是卡上的会话 → 在新标签打开 B，A 不动
    let mut guest2 = app();
    guest2.workspace.has_open_workbook = true;
    guest2.wb = sheetcore::xlsx::load(&path_a).unwrap();
    guest2.doc.collab.room_password = "pw-b".into();
    guest2.dialogs.collab_chart_app.join_addr = addr_b.clone();
    guest2.join_shared();
    assert_eq!(guest2.workspace.tabs.len(), 2);
    let d2 = Instant::now() + Duration::from_secs(6);
    while (!guest2.doc.collab.joined_doc || guest2.wb.sheet(0).value(0, 0) != Value::Number(888.0))
        && Instant::now() < d2
    {
        host_b.poll_net();
        guest2.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(guest2.wb.sheet(0).value(0, 0), Value::Number(888.0));
    guest2.leave_session();
    guest2.switch_tab(0);
    assert_eq!(guest2.wb.path.as_ref(), Some(&path_a));
    assert_eq!(guest2.wb.sheet(0).value(0, 0), Value::Number(111.0));

    //    按占用卡自动就地接入时（卡片读取后端口才换了房间）→ 必须在清空 A 前被拒
    let mut guest2 = app();
    guest2.workspace.has_open_workbook = true;
    guest2.wb = sheetcore::xlsx::load(&path_a).unwrap();
    guest2.doc.collab.room_password = "pw-b".into();
    guest2.join_lock(&session_lock::read(&path_a).unwrap());
    assert!(guest2.net.is_some());
    assert_eq!(guest2.workspace.tabs.len(), 1);
    let d2 = Instant::now() + Duration::from_secs(6);
    while guest2.net.is_some() && Instant::now() < d2 {
        host_b.poll_net();
        guest2.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!guest2.doc.collab.joined_doc && guest2.net.is_none(), "mismatched doc on reused port must be denied before Welcome");
    assert_eq!(guest2.wb.sheet(0).value(0, 0), Value::Number(111.0));

    host_b.leave_session();

    // 3. 即使新房主共享的另一目录文件与干净的 A 同名（也叫 账本A.xlsx），会话号不同同样必须被拦截
    let mut host_same_name = app();
    host_same_name.workspace.has_open_workbook = true;
    host_same_name.wb = sheetcore::xlsx::load(&path_b_same).unwrap();
    host_same_name.doc.collab.room_password = "pw-same".into();
    host_same_name.start_host();
    host_same_name.poll_net();
    let (addr_same, _) = host_same_name.active_share_addr_and_secret();
    let addr_same = addr_same.unwrap();
    session_lock::write_session(
        &path_a,
        &addr_same,
        "旧房主",
        "stale-session-A-2",
        session_lock::now_ms(),
    )
    .unwrap();

    let mut guest3 = app();
    guest3.workspace.has_open_workbook = true;
    guest3.wb = sheetcore::xlsx::load(&path_a).unwrap();
    guest3.doc.collab.room_password = "pw-same".into();
    guest3.join_lock(&session_lock::read(&path_a).unwrap());
    assert!(guest3.net.is_some());
    assert_eq!(guest3.workspace.tabs.len(), 1);
    let d3 = Instant::now() + Duration::from_secs(6);
    while guest3.net.is_some() && Instant::now() < d3 {
        host_same_name.poll_net();
        guest3.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !guest3.doc.collab.joined_doc && guest3.net.is_none(),
        "same filename but different session on reused port must still be denied before Welcome"
    );
    assert_eq!(guest3.wb.sheet(0).value(0, 0), Value::Number(111.0));

    host_same_name.leave_session();
}

#[test]
fn legacy_v190_overlay_without_new_fields_preserves_local_protection_and_manual_calc() {
    // 1. 构造与 1.90 宿主完全一致的 format_version=1 旧版 JSON 快照（不含新增的 calc_* / has_protection_state / protection 字段）
    let mut host_wb = Workbook::new_blank();
    host_wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    let captured = sheetcore::cell_shift_patch::CellShiftOverlay::capture(&host_wb);
    let mut v: serde_json::Value = serde_json::to_value(&captured).unwrap();
    let obj = v.as_object_mut().unwrap();
    obj.remove("calc_manual");
    obj.remove("calc_iterate");
    obj.remove("calc_max_iterations");
    obj.remove("calc_max_change");
    obj.remove("has_protection_state");
    obj.remove("skipped_pictures");
    for sh in obj.get_mut("sheets").unwrap().as_array_mut().unwrap() {
        sh.as_object_mut().unwrap().remove("protection");
        sh.as_object_mut().unwrap().remove("picture_assets");
    }
    let legacy_overlay: sheetcore::cell_shift_patch::CellShiftOverlay =
        serde_json::from_value(v).unwrap();
    assert!(legacy_overlay.is_full_state());

    // 本地工作簿开启了手动计算、迭代计算与工作表保护
    let mut local_wb = Workbook::new_blank();
    local_wb.calc_manual = true;
    local_wb.calc_iterate = true;
    local_wb.calc_max_iterations = 50;
    local_wb.calc_max_change = 0.01;
    local_wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection::new_with_password("keep-me"));

    assert!(legacy_overlay.apply_to(&mut local_wb));
    assert!(local_wb.calc_manual, "legacy 1.90 overlay must NOT clear local calc_manual");
    assert!(local_wb.calc_iterate, "legacy 1.90 overlay must NOT clear local calc_iterate");
    assert_eq!(local_wb.calc_max_iterations, 50);
    assert!((local_wb.calc_max_change - 0.01).abs() < 1e-9);
    assert!(
        local_wb.sheets[0]
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet && p.verify("keep-me")),
        "legacy 1.90 overlay must NOT clear local sheet protection"
    );

    // 2. 对比：新版宿主显式关闭手动计算与工作表保护时，新版快照应权威同步关闭
    assert!(captured.apply_to(&mut local_wb));
    assert!(!local_wb.calc_manual, "new host overlay must authoritatively sync calc_manual=false");
    assert!(!local_wb.calc_iterate);
    assert!(local_wb.sheets[0].protection.is_none(), "new host overlay must authoritatively clear protection when unprotected");
}

#[test]
fn host_preserves_locked_and_hidden_flags_on_remote_axis_styles_when_protected() {
    let env = crate::test_env::TestEnv::new("host-axis-style-protection");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // 房主工作表受保护，但允许设置行格式与列格式（FormatRows + FormatColumns）
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(2, 1, Cell { value: Value::Number(500.0), formula: Some("=500".into()) });
    let mut prot = sheetcore::protection::SheetProtection::new_with_password("axis-lock");
    prot.perms.format_rows = true;
    prot.perms.format_columns = true;
    wb.sheets[0].protection = Some(prot);
    wb.sheets[0].protect_dirty = true;

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = wb;
    host.start_host();
    host.poll_net();
    let (host_addr, share_secret) = host.active_share_addr_and_secret();
    let invite = session_lock::format_share_invite_message("轴样式保护.xlsx", &host_addr.unwrap(), &share_secret);

    let mut guest = app();
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.dialogs.collab_chart_app.join_addr = invite;
    guest.join_shared();
    let deadline = Instant::now() + Duration::from_secs(6);
    while (!guest.doc.collab.joined_doc || guest.wb.sheet(0).protection.is_none()) && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);

    // 访客试图通过整行/整列格式把 locked 改成 false、hidden 改成 true，同时加粗
    let mut forged = sheetcore::style::CellStyle::default();
    forged.bold = true;
    forged.locked = false;
    forged.hidden = true;
    guest.net.as_ref().unwrap().broadcast_axis_styles(
        0,
        sheetcore::sync::AxisStylePatch {
            rows: vec![(2, Some(forged.clone()))],
            cols: vec![(1, Some(forged))],
        },
    );

    let sync_deadline = Instant::now() + Duration::from_secs(5);
    while (!host
        .wb
        .sheet(0)
        .row_styles
        .get(&2)
        .is_some_and(|&sid| sid != 0 && host.wb.styles.get(sid).bold)
        || !host
            .wb
            .sheet(0)
            .col_styles
            .get(&1)
            .is_some_and(|&sid| sid != 0 && host.wb.styles.get(sid).bold))
        && Instant::now() < sync_deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }

    // 房主应保留加粗，但强制还原 locked=true 与 hidden=false，单元格 (2, 1) 仍被锁定
    let host_r_sid = host
        .wb
        .sheet(0)
        .row_styles
        .get(&2)
        .copied()
        .expect("host row 2 must have explicit axis style id");
    let host_c_sid = host
        .wb
        .sheet(0)
        .col_styles
        .get(&1)
        .copied()
        .expect("host col 1 must have explicit axis style id");
    assert_ne!(host_r_sid, 0, "host row 2 axis style id must be non-default");
    assert_ne!(host_c_sid, 0, "host col 1 axis style id must be non-default");
    let r_st = host.wb.styles.get(host_r_sid).clone();
    let c_st = host.wb.styles.get(host_c_sid).clone();
    assert!(r_st.bold && r_st.locked && !r_st.hidden, "row axis style must preserve locked/hidden: {r_st:?}");
    assert!(c_st.bold && c_st.locked && !c_st.hidden, "col axis style must preserve locked/hidden: {c_st:?}");
    assert!(host.cell_locked_on(0, 2, 1), "cell (2,1) must stay locked after remote axis style");

    // 访客端必须实际收到回滚的权威轴样式（显式非零 style_id，且全部属性与房主有效样式一致）
    let rev_deadline = Instant::now() + Duration::from_secs(5);
    while (!guest
        .wb
        .sheet(0)
        .row_styles
        .get(&2)
        .is_some_and(|&sid| sid != 0 && guest.wb.styles.get(sid) == &r_st)
        || !guest
            .wb
            .sheet(0)
            .col_styles
            .get(&1)
            .is_some_and(|&sid| sid != 0 && guest.wb.styles.get(sid) == &c_st))
        && Instant::now() < rev_deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    let guest_r_sid = guest
        .wb
        .sheet(0)
        .row_styles
        .get(&2)
        .copied()
        .expect("guest row 2 must receive explicit authoritative axis style id");
    let guest_c_sid = guest
        .wb
        .sheet(0)
        .col_styles
        .get(&1)
        .copied()
        .expect("guest col 1 must receive explicit authoritative axis style id");
    assert_ne!(guest_r_sid, 0, "guest row 2 axis style id must be non-default");
    assert_ne!(guest_c_sid, 0, "guest col 1 axis style id must be non-default");
    let guest_r_st = guest.wb.styles.get(guest_r_sid);
    let guest_c_st = guest.wb.styles.get(guest_c_sid);
    assert!(
        guest_r_st.bold && guest_r_st.locked && !guest_r_st.hidden,
        "guest row axis style must preserve bold/locked/hidden: {guest_r_st:?}"
    );
    assert!(
        guest_c_st.bold && guest_c_st.locked && !guest_c_st.hidden,
        "guest col axis style must preserve bold/locked/hidden: {guest_c_st:?}"
    );
    assert_eq!(guest_r_st, &r_st, "guest row axis style must match host effective style");
    assert_eq!(guest_c_st, &c_st, "guest col axis style must match host effective style");
    assert!(guest.cell_locked_on(0, 2, 1));

    guest.leave_session();
    host.leave_session();
}

#[test]
fn encrypted_workbook_and_large_picture_sync_and_oversize_warns_guest() {
    let env = crate::test_env::TestEnv::new("encrypted-and-large-picture-sync");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
        0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60, 0x00, 0x00, 0x00,
        0x02, 0x00, 0x01, 0xE2, 0x21, 0xBC, 0x33, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
        0x42, 0x60, 0x82,
    ];

    // 1. 加密工作簿中的图片：加密保存 → 用密码重开（pic.data==None）→ 单文件共享 → 访客另存仍 1->1
    let mut enc_wb = Workbook::new_blank();
    enc_wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new("enc-pic-pw"));
    enc_wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
    enc_wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (0, 2, 2, 4),
        off: [0; 4],
        part: "xl/media/image1.png".into(),
        data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "加密图".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });
    enc_wb.sheets[0].pictures_dirty = true;
    let enc_path = env.path("encrypted_pic.xlsx");
    sheetcore::xlsx::save_atomic(&enc_path, &enc_wb).unwrap();
    let loaded_enc = sheetcore::xlsx::load_with_password(&enc_path, "enc-pic-pw").unwrap();
    assert_eq!(loaded_enc.sheet(0).pictures.len(), 1);
    assert!(loaded_enc.sheet(0).pictures[0].data.is_none());

    let mut host1 = app();
    host1.workspace.has_open_workbook = true;
    host1.wb = loaded_enc;
    host1.start_host();
    host1.poll_net();
    let (a1, s1) = host1.active_share_addr_and_secret();
    let mut guest1 = app();
    guest1.workspace.show_start = true;
    guest1.workspace.has_open_workbook = false;
    guest1.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("encrypted_pic.xlsx", &a1.unwrap(), &s1);
    guest1.join_shared();
    let d1 = Instant::now() + Duration::from_secs(6);
    while (!guest1.doc.collab.joined_doc
        || guest1.wb.sheet(0).pictures.is_empty()
        || guest1.doc.collab.media.has_pending()
        || guest1
            .wb
            .sheet(0)
            .pictures
            .first()
            .is_none_or(|p| p.data.is_none()))
        && Instant::now() < d1
    {
        host1.poll_net();
        guest1.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(guest1.wb.sheet(0).pictures.len(), 1, "encrypted workbook picture must sync to guest");
    let copy1 = env.path("guest_from_enc.xlsx");
    sheetcore::xlsx::save_atomic(&copy1, &guest1.wb).unwrap();
    let reopened1 = sheetcore::xlsx::load(&copy1).unwrap();
    assert_eq!(reopened1.sheet(0).pictures.len(), 1);
    assert_eq!(
        sheetcore::pic::read_part(&copy1, &reopened1.sheet(0).pictures[0].part).unwrap().as_slice(),
        PNG_1X1
    );
    guest1.leave_session();
    host1.leave_session();

    // 2. 2.25 MiB 图片（大于旧 2 MiB 限制，在新 8 MiB 限额内）完整同步并可另存
    let mut big_bytes = PNG_1X1.to_vec();
    big_bytes.resize(2_359_296, 0xAA); // 2.25 MiB
    let mut big_wb = Workbook::new_blank();
    big_wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (0, 1, 4, 5),
        off: [0; 4],
        part: "xl/media/image1.png".into(),
        data: Some(std::sync::Arc::new(big_bytes.clone())),
        ext: "png".into(),
        name: "大图225".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });
    big_wb.sheets[0].pictures_dirty = true;
    let big_path = env.path("big_pic_225.xlsx");
    sheetcore::xlsx::save_atomic(&big_path, &big_wb).unwrap();
    let mut host2 = app();
    host2.workspace.has_open_workbook = true;
    host2.wb = sheetcore::xlsx::load(&big_path).unwrap();
    host2.start_host();
    host2.poll_net();
    let (a2, s2) = host2.active_share_addr_and_secret();
    let mut guest2 = app();
    guest2.workspace.show_start = true;
    guest2.workspace.has_open_workbook = false;
    guest2.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("big_pic_225.xlsx", &a2.unwrap(), &s2);
    guest2.join_shared();
    let d2 = Instant::now() + Duration::from_secs(8);
    while (!guest2.doc.collab.joined_doc
        || guest2.wb.sheet(0).pictures.is_empty()
        || guest2.doc.collab.media.has_pending()
        || guest2
            .wb
            .sheet(0)
            .pictures
            .first()
            .is_none_or(|p| p.data.is_none()))
        && Instant::now() < d2
    {
        host2.poll_net();
        guest2.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(guest2.wb.sheet(0).pictures.len(), 1, "2.25 MiB picture must sync cleanly");
    let copy2 = env.path("guest_big_225.xlsx");
    sheetcore::xlsx::save_atomic(&copy2, &guest2.wb).unwrap();
    let reopened2 = sheetcore::xlsx::load(&copy2).unwrap();
    assert_eq!(reopened2.sheet(0).pictures.len(), 1);
    assert_eq!(
        sheetcore::pic::read_part(&copy2, &reopened2.sheet(0).pictures[0].part).unwrap().len(),
        big_bytes.len()
    );
    guest2.leave_session();
    host2.leave_session();

    // 3. 旧内联通道 8 MiB 与 Gen 9 媒体通道 64 MiB 硬上限：超限图片不再静默丢失，记录 skipped_pictures 并向访客弹出显式警告横幅
    let mut huge_wb = Workbook::new_blank();
    huge_wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (0, 0, 2, 2),
        off: [0; 4],
        part: "xl/media/huge.png".into(),
        data: Some(std::sync::Arc::new(vec![0u8; 9 * 1024 * 1024])),
        ext: "png".into(),
        name: "超大原图".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });
    let huge_overlay = sheetcore::cell_shift_patch::CellShiftOverlay::capture(&huge_wb);
    assert_eq!(huge_overlay.skipped_pictures(), 1);
    huge_wb.sheets[0].pictures[0].data = Some(std::sync::Arc::new(vec![
        0u8;
        sheetcore::sync::MAX_MEDIA_ASSET_BYTES
            as usize
            + 1
    ]));

    let mut host3 = app();
    host3.workspace.has_open_workbook = true;
    host3.wb = huge_wb;
    host3.start_host();
    host3.poll_net();
    let (a3, s3) = host3.active_share_addr_and_secret();
    let mut guest3 = app();
    guest3.workspace.show_start = true;
    guest3.workspace.has_open_workbook = false;
    guest3.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("huge.xlsx", &a3.unwrap(), &s3);
    guest3.join_shared();
    let d3 = Instant::now() + Duration::from_secs(6);
    while !guest3.doc.collab.joined_doc && Instant::now() < d3 {
        host3.poll_net();
        guest3.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest3.doc.collab.joined_doc);
    assert!(
        guest3
            .doc.load.notice
            .as_ref()
            .is_some_and(|n| n.tag == Some("collab_skipped_pictures")),
        "oversized skipped picture must surface explicit guest warning banner, got: {:?}",
        guest3.doc.load.notice.as_ref().map(|n| (&n.title, &n.detail))
    );
    guest3.leave_session();
    host3.leave_session();
}

#[test]
fn disconnected_guest_still_blocks_unsynced_table_creation() {
    let env = crate::test_env::TestEnv::new("disconnected-guest-block-table");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Text("科目".into()), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Text("租金".into()), formula: None });
    wb.sheets[0].set(1, 1, Cell { value: Value::Number(3000.0), formula: None });

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = wb;
    host.start_host();
    host.poll_net();
    let (addr, sec) = host.active_share_addr_and_secret();

    let mut guest = app();
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("预算.xlsx", &addr.unwrap(), &sec);
    guest.join_shared();
    let deadline = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.joined_doc && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);

    // 1. 模拟收到 Welcome 正在下载快照期间（in_snapshot == true, joined_doc == false, room_lost == false）
    guest.net
        .as_ref()
        .unwrap()
        .inject_event_for_test(crate::net::NetEvent::Welcome {
            room_id: guest.net.as_ref().unwrap().connected_room_id(),
            peers: vec![(1, "宿主".into(), 0)],
            delta_sync: false,
            clock: 1,
        });
    guest.poll_net();
    assert!(guest.doc.collab.in_snapshot && !guest.doc.collab.joined_doc && !guest.doc.collab.room_lost);
    guest.sel = (0, 0);
    guest.sel_end = (1, 1);
    guest.make_table();
    assert!(
        guest.wb.sheet(0).tables.is_empty(),
        "guest downloading snapshot (in_snapshot) must still block unsynced table creation"
    );
    guest.net
        .as_ref()
        .unwrap()
        .inject_event_for_test(crate::net::NetEvent::SnapshotDone);
    guest.poll_net();
    assert!(guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot);

    // 2. 模拟断线重连态（room_lost == true，仍在协作访客会话中）
    guest.net
        .as_ref()
        .unwrap()
        .inject_event_for_test(crate::net::NetEvent::Disconnected("网络闪断".into()));
    guest.poll_net();
    assert!(guest.doc.collab.room_lost && guest.net.is_some());

    guest.sel = (0, 0);
    guest.sel_end = (1, 1);
    guest.make_table();
    assert!(
        guest.wb.sheet(0).tables.is_empty(),
        "disconnected collab guest must still block unsynced table creation before leaving session"
    );

    // 主动断开协作会话后，允许作为本地副本创建表格
    guest.leave_session();
    assert!(guest.net.is_none());
    guest.make_table();
    assert_eq!(guest.wb.sheet(0).tables.len(), 1);

    host.leave_session();
}

#[test]
fn dirty_shared_workbook_joining_same_room_opens_new_tab_without_losing_local_edits() {
    let env = crate::test_env::TestEnv::new("dirty-shared-join-new-tab");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let shared_dir = env.path("shared_team");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let shared_path = shared_dir.join("部门预算.xlsx");
    sheetcore::xlsx::save_atomic(&shared_path, &book(100.0)).unwrap();
    session_lock::set_dir_marked_shared(&shared_path, true).unwrap();

    // 房主正在共享这份文件
    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = sheetcore::xlsx::load(&shared_path).unwrap();
    host.doc.collab.room_password = "same-room-pw".into();
    host.start_host();
    host.poll_net();
    let (host_addr, _) = host.active_share_addr_and_secret();
    let host_addr = host_addr.unwrap();

    // 访客先本地打开同一份共享文件并在 A2 写入未保存的 6789，再用普通 IP:端口 加入房主房间
    let mut guest = app();
    guest.workspace.has_open_workbook = true;
    guest.workspace.show_start = false;
    guest.wb = sheetcore::xlsx::load(&shared_path).unwrap();
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.begin_edit(Some("6789".into()));
    assert!(guest.commit_edit(None));
    assert!(guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(6789.0));

    guest.doc.collab.room_password = "same-room-pw".into();
    guest.dialogs.collab_chart_app.join_addr = host_addr;
    guest.join_shared();

    // 有独立未保存本地修改时必须保留原标签并在新标签接收快照，绝不可清空 A2
    assert_eq!(
        guest.workspace.tabs.len(),
        2,
        "joining same shared file with unsaved local edits must open a new tab to protect local edits"
    );
    assert_eq!(guest.workspace.active_tab, 1);

    let deadline = Instant::now() + Duration::from_secs(6);
    while (!guest.doc.collab.joined_doc || guest.wb.sheet(0).value(0, 0) != Value::Number(100.0))
        && Instant::now() < deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(100.0));

    // 切回标签 0，访客加入前在 A2 输入的 6789 毫发无损
    guest.switch_tab(0);
    assert!(guest.wb.dirty);
    assert_eq!(guest.wb.path.as_ref(), Some(&shared_path));
    assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(6789.0));

    guest.switch_tab(1);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn auto_reconnect_rejects_different_session_on_reused_port_unless_verified_by_lock_card() {
    let env = crate::test_env::TestEnv::new("reconnect-verify-session-id");

    // 1. 同一端口被另一目录同名文件以相同口令复用：断线自动重连必须拒绝新会话，不覆盖原标签数据
    let listener1 = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener1.local_addr().unwrap().port();
    let addr = format!("127.0.0.1:{port}");
    let host1 = crate::net::host_on_with_session(
        listener1,
        1,
        "房主1".into(),
        "report.xlsx".into(),
        "same-pw".into(),
        "sess-host-1".into(),
        1000,
    )
    .unwrap();
    let mut wb1 = book(100.0);
    let mut peer1 = Peer::new(1);
    peer1.seed_workbook(&wb1);
    host1.seed_snapshot(
        &peer1,
        &wb1,
        sheetcore::sync::Cursor {
            sheet: 0,
            site: 1,
            name: "房主1".into(),
            color: 1,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );

    let mut guest = app();
    guest.workspace.has_open_workbook = true;
    guest.doc.collab.room_password = "same-pw".into();
    guest.dialogs.collab_chart_app.join_addr = addr.clone();
    guest.join_shared();
    let d1 = Instant::now() + Duration::from_secs(6);
    while (!guest.doc.collab.joined_doc || guest.wb.sheet(0).value(0, 0) != Value::Number(100.0))
        && Instant::now() < d1
    {
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);
    assert_eq!(guest.net.as_ref().unwrap().connected_room_id(), "sess-host-1");

    // 关闭房主 1，并在完全相同的端口、文件名和口令下启动新会话 sess-host-2（内容 999）
    host1.shutdown();
    drop(host1);
    std::thread::sleep(Duration::from_millis(120));
    let listener2 = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let host2 = crate::net::host_on_with_session(
        listener2,
        10,
        "房主2".into(),
        "report.xlsx".into(),
        "same-pw".into(),
        "sess-host-2".into(),
        2000,
    )
    .unwrap();
    wb1.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
    let mut peer2 = Peer::new(10);
    peer2.seed_workbook(&wb1);
    host2.seed_snapshot(
        &peer2,
        &wb1,
        sheetcore::sync::Cursor {
            sheet: 0,
            site: 10,
            name: "房主2".into(),
            color: 2,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );

    // 后台重连探测到 sess-host-2 != sess-host-1 且无共享文件占用卡背书 → 拒绝并保留原表 100
    let d2 = Instant::now() + Duration::from_secs(8);
    while guest.net.is_some() && Instant::now() < d2 {
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        guest.net.is_none(),
        "auto-reconnect must reject a different room_id on reused port"
    );
    assert_eq!(
        guest.wb.sheet(0).value(0, 0),
        Value::Number(100.0),
        "original tab data must NOT be overwritten by new room snapshot"
    );
    host2.shutdown();
    drop(host2);

    // 2. 合法房主接任：同一共享文件旁的新鲜占用卡确认了新宿主会话号 → 自动重连应正常放行
    let shared_path = env.path("shared_failover.xlsx");
    sheetcore::xlsx::save_atomic(&shared_path, &book(100.0)).unwrap();
    let l_a = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let fport = l_a.local_addr().unwrap().port();
    let faddr = format!("127.0.0.1:{fport}");
    session_lock::write_session(&shared_path, &faddr, "旧宿主", "failover-s1", session_lock::now_ms())
        .unwrap();
    let host_a = crate::net::host_on_with_session(
        l_a,
        1,
        "旧宿主".into(),
        "shared_failover.xlsx".into(),
        "fpw".into(),
        "failover-s1".into(),
        1000,
    )
    .unwrap();
    let mut fwb = book(100.0);
    let mut fp1 = Peer::new(1);
    fp1.seed_workbook(&fwb);
    host_a.seed_snapshot(
        &fp1,
        &fwb,
        sheetcore::sync::Cursor {
            sheet: 0,
            site: 1,
            name: "旧宿主".into(),
            color: 1,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );

    let mut fguest = app();
    fguest.workspace.has_open_workbook = true;
    fguest.wb = sheetcore::xlsx::load(&shared_path).unwrap();
    fguest.doc.collab.room_password = "fpw".into();
    fguest.dialogs.collab_chart_app.join_addr = faddr.clone();
    fguest.join_shared();
    let df1 = Instant::now() + Duration::from_secs(6);
    while !fguest.doc.collab.joined_doc && Instant::now() < df1 {
        fguest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(fguest.doc.collab.joined_doc);

    // The new host can start below this room's final metadata sequence.
    assert!(host_a.broadcast_sheet_meta(0, sheetcore::sync::SheetMetaKind::Freeze(Some((1, 0)))));
    let old_seq = host_a.current_watermark_cursor().unwrap().0;
    let deadline = Instant::now() + Duration::from_secs(5);
    while fguest.net.as_ref().unwrap().received_watermark_for_test() < old_seq {
        assert!(Instant::now() < deadline, "old room watermark did not arrive");
        fguest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }

    // 新宿主接任并更新同一文件旁的新鲜占用卡为 failover-s2
    host_a.shutdown();
    drop(host_a);
    std::thread::sleep(Duration::from_millis(120));
    session_lock::write_session(&shared_path, &faddr, "新宿主", "failover-s2", session_lock::now_ms())
        .unwrap();
    let l_b = std::net::TcpListener::bind(("127.0.0.1", fport)).unwrap();
    let host_b = crate::net::host_on_with_session(
        l_b,
        2,
        "新宿主".into(),
        "shared_failover.xlsx".into(),
        "fpw".into(),
        "failover-s2".into(),
        2000,
    )
    .unwrap();
    fwb.sheets[0].set(0, 0, Cell { value: Value::Number(250.0), formula: None });
    let mut fp2 = Peer::new(2);
    fp2.seed_workbook(&fwb);
    host_b.seed_snapshot(
        &fp2,
        &fwb,
        sheetcore::sync::Cursor {
            sheet: 0,
            site: 2,
            name: "新宿主".into(),
            color: 2,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );

    let df2 = Instant::now() + Duration::from_secs(8);
    while (fguest.net.as_ref().map(|n| n.connected_room_id()).as_deref() != Some("failover-s2")
        || fguest.wb.sheet(0).value(0, 0) != Value::Number(250.0))
        && Instant::now() < df2
    {
        fguest.poll_net();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        fguest.net.as_ref().unwrap().connected_room_id(),
        "failover-s2",
        "verified host failover via fresh lock card must reconnect smoothly"
    );
    assert_eq!(fguest.wb.sheet(0).value(0, 0), Value::Number(250.0));
    let new_seq = host_b.current_watermark_cursor().unwrap().0;
    assert!(old_seq > new_seq);
    assert!(fguest.net.as_ref().unwrap().save_watermark_satisfied(Some(new_seq)));
    fguest.leave_session();
    host_b.shutdown();
}

#[test]
fn row_axis_style_on_protected_sheet_preserves_column_intersection_protection_both_ways() {
    const INPUT_COLS: u32 = 300;
    let env = crate::test_env::TestEnv::new("row-col-intersection-protection");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // 模板：工作表受保护但允许设置行格式（FormatRows）；
    // - 整列 B（col 1，实报金额）显式设为未锁定（locked=false）
    // - 第 5 行无行样式 → (5, 0) 锁定，(5, 1) 可填
    // - 第 6 行有显式锁定行样式 → (6, 0) 锁定，(6, 1) 也因行样式优先而锁定
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(5, 0, Cell { value: Value::Text("项目".into()), formula: None });
    wb.sheets[0].set(5, 1, Cell { value: Value::Number(100.0), formula: None });
    wb.sheets[0].set(6, 1, Cell { value: Value::Number(999.0), formula: Some("=999".into()) });
    let mut col_unlocked = sheetcore::style::CellStyle::default();
    col_unlocked.locked = false;
    col_unlocked.hidden = true;
    let col_unlocked_id = wb.styles.intern(col_unlocked);
    for col in 1..=INPUT_COLS {
        wb.sheets[0].set_col_style(col, col_unlocked_id);
    }

    let mut row6_locked = sheetcore::style::CellStyle::default();
    row6_locked.locked = true;
    row6_locked.italic = true;
    let row6_locked_id = wb.styles.intern(row6_locked);
    wb.sheets[0].set_row_style(6, row6_locked_id);

    let mut prot = sheetcore::protection::SheetProtection::new_with_password("tpl-lock");
    prot.perms.format_rows = true;
    prot.perms.format_cells = true;
    wb.sheets[0].protection = Some(prot);
    wb.sheets[0].protect_dirty = true;

    let mut host = app();
    host.workspace.has_open_workbook = true;
    host.wb = wb;
    assert!(host.cell_locked_on(0, 5, 0));
    assert!(!host.cell_locked_on(0, 5, 1), "(5,1) starts unlocked via col 1");
    assert!(host.cell_locked_on(0, 6, 1), "(6,1) starts locked via row 6");
    host.start_host();
    host.poll_net();
    let (addr, sec) = host.active_share_addr_and_secret();

    let mut guest = app();
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.dialogs.collab_chart_app.join_addr = session_lock::format_share_invite_message("模板.xlsx", &addr.unwrap(), &sec);
    guest.join_shared();
    let d1 = Instant::now() + Duration::from_secs(6);
    while (!guest.doc.collab.joined_doc || guest.wb.sheet(0).protection.is_none()) && Instant::now() < d1 {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);

    // 1. 访客给第 5 行加粗 + 尝试清除第 6 行行样式（企图露出底层未锁定的第 1 列）
    // 发起者可以修改自己持有编辑锁的行，合法的权威保护修正也必须送达。
    guest.net.as_ref().unwrap().request_lock(0, 5, 1, &guest.app.my_name);
    let lock_deadline = Instant::now() + Duration::from_secs(5);
    let host_net = host.net.as_ref().unwrap();
    while host_net.host_lock_conflict_cells(0, &[(5, 1)]).is_none()
        && Instant::now() < lock_deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(host_net.host_lock_conflict_cells(0, &[(5, 1)]).is_some());
    let mut row5_bold = sheetcore::style::CellStyle::default();
    row5_bold.bold = true;
    guest.net.as_ref().unwrap().broadcast_axis_styles(
        0,
        sheetcore::sync::AxisStylePatch {
            rows: vec![(5, Some(row5_bold)), (6, None)],
            cols: Vec::new(),
        },
    );

    let d2 = Instant::now() + Duration::from_secs(5);
    while (!host.wb.styles.get(host.wb.sheet(0).style_of(5, 0)).bold
        || host.wb.sheet(0).explicit_style_of(6, 1).is_none())
        && Instant::now() < d2
    {
        host.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }

    // 房主校验：
    // - (5,0) 加粗且仍锁定；(5,1) 加粗且仍可填写（没有被行默认锁定覆盖！）
    // - (6,1) 即使清除了第 6 行样式，交点仍保持锁定（没有被底层未锁定列绕过保护！）
    assert!(host.wb.styles.get(host.wb.sheet(0).style_of(5, 0)).bold);
    assert!(host.wb.styles.get(host.wb.sheet(0).style_of(5, 1)).bold);
    assert!(host.cell_locked_on(0, 5, 0), "(5,0) must remain locked");
    assert!(!host.cell_locked_on(0, 5, 1), "(5,1) must remain unlocked after bolding row 5");
    assert!(host.cell_locked_on(0, 6, 1), "(6,1) must remain locked after clearing row 6 style");

    // 访客也收到交点回滚样式，两端保护语义完全一致
    let d3 = Instant::now() + Duration::from_secs(5);
    while (guest.wb.sheet(0).explicit_style_of(5, 1).is_none()
        || guest.wb.sheet(0).explicit_style_of(6, 1).is_none()) && Instant::now() < d3 {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!guest.cell_locked_on(0, 5, 1));
    assert!(guest.cell_locked_on(0, 6, 1));
    assert!(guest.wb.styles.get(guest.wb.sheet(0).style_of(5, 1)).bold);

    // 从普通格式入口修改多行。4800 个交点跨越一次调色板广播，空白格也须保留保护位。
    guest.sel = (10, 0);
    guest.sel_end = (25, sheetcore::sync::MAX_COLS - 1);
    assert!(guest.apply_style_xy(|style, _, _| style.italic = true));
    let all_received = |app: &SheetApp| {
        (10..=25).all(|row| {
            (1..=INPUT_COLS).all(|col| app.wb.sheet(0).explicit_style_of(row, col).is_some())
        })
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    while (!all_received(&host) || !all_received(&guest)) && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    for app in [&host, &guest] {
        assert!(all_received(app));
        let sheet = app.wb.sheet(0);
        for row in 10..=25 {
            for col in 1..=INPUT_COLS {
                let style = app.wb.styles.get(sheet.style_of(row, col));
                assert!(style.italic && !style.locked && style.hidden);
            }
            assert!(sheet.explicit_style_of(row, 0).is_none());
            let outside = app.wb.styles.get(sheet.style_of(row, 0));
            assert!(outside.italic && outside.locked && !outside.hidden);
        }
    }

    let saved = env.path("交点样式.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &host.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert!(reopened.sheet(0).protection.as_ref().is_some_and(|p| p.sheet));
    for (r, c, locked, hidden) in [(5, 1, false, true), (6, 1, true, false),
        (25, INPUT_COLS, false, true), (25, INPUT_COLS + 1, true, false)]
    {
        let style = reopened.styles.get(reopened.sheet(0).style_of(r, c));
        assert_eq!((style.locked, style.hidden), (locked, hidden));
    }
    assert!(reopened.styles.get(reopened.sheet(0).style_of(25, INPUT_COLS)).italic);

    host.sel = (50, 0);
    host.sel_end = (50, sheetcore::sync::MAX_COLS - 1);
    assert!(host.apply_style_xy(|s, _, _| s.bold = true));
    let host_edit_deadline = Instant::now() + Duration::from_secs(5);
    while guest.wb.sheet(0).explicit_style_of(50, INPUT_COLS).is_none() && Instant::now() < host_edit_deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    for app in [&host, &guest] {
        let style = app.wb.styles.get(app.wb.sheet(0).style_of(50, INPUT_COLS));
        assert!(style.bold && style.hidden && !style.locked);
    }

    assert_eq!(guest.undo.undo_label(), Some(protected_axis::UNDO_LABEL));
    assert!(!guest.apply_undo(false));
    let previous_rows = guest.wb.sheet(0).row_styles.len();
    guest.sel = (100, 0);
    guest.sel_end = (2099, sheetcore::sync::MAX_COLS - 1);
    assert!(!guest.apply_style_xy(|style, _, _| style.bold = true));
    assert_eq!(guest.status, protected_axis::LIMIT_MESSAGE);
    assert_eq!(guest.wb.sheet(0).row_styles.len(), previous_rows);
    assert!(guest.wb.sheet(0).explicit_style_of(2099, 1).is_none());

    // The host must independently reject the entire patch from an older editor, including its column edit.
    let mut bold = sheetcore::style::CellStyle::default();
    bold.bold = true;
    guest.net.as_ref().unwrap().broadcast_axis_styles(0, sheetcore::sync::AxisStylePatch {
        rows: (100..2100).map(|r| (r, Some(bold.clone()))).collect(),
        cols: vec![(INPUT_COLS + 2, Some(bold))],
    });
    let limit_deadline = Instant::now() + Duration::from_secs(6);
    while host.status != protected_axis::LIMIT_MESSAGE && Instant::now() < limit_deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.status, protected_axis::LIMIT_MESSAGE);
    assert!(host.wb.sheet(0).row_styles.get(&100).is_none());
    assert!(host.wb.sheet(0).col_styles.get(&(INPUT_COLS + 2)).is_none());

    guest.leave_session();
    host.leave_session();
}

#[test]
fn protected_axis_offline_undo_restores_sparse_inheritance_and_normal_style_history() {
    let _env = crate::test_env::TestEnv::new("protected-axis-undo");
    let mut app = app();
    let mut unlocked = sheetcore::style::CellStyle::default();
    unlocked.locked = false;
    let unlocked = app.wb.styles.intern(unlocked);
    app.wb.sheet_mut(0).set_col_style(1, unlocked);
    let mut protection = sheetcore::protection::SheetProtection::new_with_password("tpl");
    protection.perms.format_cells = true;
    protection.perms.format_rows = true;
    app.wb.sheet_mut(0).protection = Some(protection);
    app.sel = (15, 0);
    app.sel_end = (15, sheetcore::sync::MAX_COLS - 1);
    assert!(app.apply_style_xy(|s, _, _| s.bold = true));
    assert_eq!(app.undo.undo_label(), Some(protected_axis::UNDO_LABEL));
    assert!(app.wb.sheet(0).explicit_style_of(15, 1).is_some());
    assert!(!app.cell_locked_on(0, 15, 1));
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).row_styles.get(&15).is_none());
    assert!(app.wb.sheet(0).explicit_style_of(15, 1).is_none());
    assert!(!app.cell_locked_on(0, 15, 1));
    assert!(app.apply_undo(true));
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(15, 1)).bold);
    assert!(!app.cell_locked_on(0, 15, 1));
    // Reformatting the same existing row changes no inheritance boundaries.
    assert!(app.apply_style_xy(|s, _, _| s.italic = true));
    assert_eq!(app.undo.undo_label(), Some("设置格式"));
}

#[test]
fn legacy_v190_overlay_checks_require_an_intact_snapshot() {
    use sheetcore::cell_shift_patch::CellShiftOverlay;

    let mut wb = Workbook::new_blank();
    let long_col = "财".repeat(90);
    wb.sheets[0].tables.push(sheetcore::table::Table {
        name: "ShortTbl".into(),
        display: "ShortTbl".into(),
        range: (0, 0, 2, 0),
        columns: vec!["金额".into()],
        column_ids: vec![1],
        ..Default::default()
    });
    wb.sheets[0].tables.push(sheetcore::table::Table {
        name: "LongTbl".into(),
        display: "LongTbl".into(),
        range: (0, 2, 2, 2),
        columns: vec![long_col.clone()],
        column_ids: vec![1],
        ..Default::default()
    });
    let full_ov = CellShiftOverlay::capture(&wb);
    assert!(full_ov.wire_valid());
    let mut dst_new = Workbook::new_blank();
    assert!(full_ov.apply_to_adopting_sheets(&mut dst_new));
    assert_eq!(dst_new.sheet(0).tables.len(), 2);

    assert!(full_ov.check_legacy_v190_compatibility().unwrap_err().contains("升级"));
    wb.sheets[0].tables.pop();
    assert!(CellShiftOverlay::capture(&wb).check_legacy_v190_compatibility().is_ok());
    wb.sheets[0].protected_ranges.push(sheetcore::protection::ProtectedRange::new(
        long_col, vec![(0, 0, 2, 0)], "",
    ));
    assert!(CellShiftOverlay::capture(&wb).check_legacy_v190_compatibility()
        .unwrap_err().contains("可编辑区域"));
    wb.sheets[0].protected_ranges.clear();
    wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        part: "xl/media/logo.png".into(),
        data: Some(std::sync::Arc::new(vec![42])),
        ..Default::default()
    });
    let pictures = CellShiftOverlay::capture(&wb);
    assert_eq!(pictures.skipped_pictures(), 0);
    assert!(pictures.check_legacy_v190_compatibility().unwrap_err().contains("图片"));
    // An unreadable source still needs the missing-picture warning which older guests cannot show.
    wb.sheets[0].pictures[0].data = None;
    let unreadable = CellShiftOverlay::capture(&wb);
    assert_eq!(unreadable.skipped_pictures(), 1);
    assert!(unreadable.check_legacy_v190_compatibility().is_err());

    // 旧版 1.90 Msg::Hello JSON 不含 overlay_unicode_labels 字段时应默认反序列化为 false
    let old_hello: sheetcore::sync::Msg = serde_json::from_str(
        r#"{"t":"Hello","site":2,"name":"旧客户端","doc":"d","proof":"p","cell_shifts_v2":true,"room_tx":true,"full_tx_overlay":true}"#,
    )
    .unwrap();
    assert!(matches!(
        old_hello,
        sheetcore::sync::Msg::Hello {
            overlay_unicode_labels: false,
            ..
        }
    ));

}

#[test]
fn overlay_picture_b64_quota_matches_wire_valid() {
    // Raw bytes total exactly 24 MiB, but encoding each picture separately exceeds the wire budget.
    let mut pic_wb = Workbook::new_blank();
    let regular = std::sync::Arc::new(vec![0x42u8; 24_577]);
    let last = std::sync::Arc::new(vec![0x42u8; 23_553]);
    for i in 0..1024 {
        pic_wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            rect: (i, 0, i + 1, 1),
            part: format!("xl/media/image{i}.png"),
            data: Some(if i == 1023 { last.clone() } else { regular.clone() }),
            ..Default::default()
        });
    }
    let pic_ov = sheetcore::cell_shift_patch::CellShiftOverlay::capture(&pic_wb);
    assert!(
        pic_ov.wire_valid(),
        "capture() must obey exact same total base64 picture quota as wire_valid()"
    );
    assert_eq!(pic_ov.skipped_pictures(), 1);
}

#[test]
fn workbench_review_save_as_text_uses_selected_sheet_preserves_dirty_workbook() {
    let env = crate::test_env::TestEnv::new("save-as-delimited");
    let mut app = app();
    app.wb.path = Some(env.path("本簿.xlsx"));
    app.workspace.has_open_workbook = true;
    app.wb.sheets.push(sheetcore::Sheet::new("单表"));
    app.sheet_idx = 1;
    app.wb.dirty = true;
    app.wb.sheet_mut(1).set(
        0,
        0,
        Cell {
            formula: None,
            value: Value::Text("税,\"额\"\n合计".into()),
        },
    );
    app.wb.sheet_mut(1).set(
        0,
        1,
        Cell {
            formula: None,
            value: Value::Number(35.),
        },
    );
    for (ext, sep) in [("csv", ","), ("tsv", "\t")] {
        let out = env.path(&format!("导出.{ext}"));
        env.sc("SC_SAVE_AS", out.to_str().unwrap());
        app.save(true);
        assert!(app.tasks.csv_export.is_some(), "{}", app.status);
        wait_for_background_saves(&mut app);
        let bytes = std::fs::read(out).unwrap_or_else(|e| panic!("{}: {e}", app.status));
        assert!(bytes.starts_with(&[0xef, 0xbb, 0xbf]));
        assert_eq!(
            std::str::from_utf8(&bytes[3..]).unwrap().trim_end(),
            "\"税,\"\"额\"\"\n合计\"".to_owned() + sep + "35"
        );
        assert!(app.wb.dirty);
        assert_eq!(app.wb.path, Some(env.path("本簿.xlsx")));
    }
}
#[test]
fn workbench_review_table_growth_and_totals_use_single_undo() {
    let _env = crate::test_env::TestEnv::new("table-tail-entry");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    let sh = app.wb.sheet_mut(0);
    sh.tables.push(sheetcore::table::Table {
        name: "Table1".into(),
        display: "Table1".into(),
        columns: vec!["数量".into(), "金额".into()],
        range: (0, 0, 1, 1),
        ..Default::default()
    });
    sh.set(
        1,
        1,
        Cell {
            formula: Some("=A2*3".into()),
            value: Value::Number(0.),
        },
    );
    app.sel = (2, 0);
    app.begin_edit(Some("4".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).tables[0].range, (0, 0, 2, 1));
    assert_eq!(app.wb.sheet(0).formula_of(2, 1), Some("=A3*3"));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).tables[0].range, (0, 0, 1, 1));
    assert!(app.wb.sheet(0).get(2, 0).is_none());
    assert!(app.wb.sheet(0).get(2, 1).is_none());
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).tables[0].range.2, 2);
    app.toggle_totals_row("Table1");
    app.sel = (3, 1);
    let before = app.wb.sheet(0).tables[0].clone();
    let formula = app.wb.sheet(0).formula_of(3, 1).map(str::to_owned);
    app.set_table_totals_fn("average");
    assert!(app.wb.sheet(0).formula_of(3, 1).unwrap().contains("101"));
    assert!(app.apply_undo(false));
    assert_eq!(&app.wb.sheet(0).tables[0], &before);
    assert_eq!(app.wb.sheet(0).formula_of(3, 1), formula.as_deref());
}
#[test]
fn workbench_review_dropdown_toggles_members_and_undo_restores_previous_selection() {
    let _env = crate::test_env::TestEnv::new("multi-dv-pick");
    let mut app = app();
    app.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
        kind: sheetcore::dv::DvKind::List,
        multi_select: true,
        f1: "\"甲,乙\"".into(),
        ranges: vec![(0, 0, 0, 0)],
        ..Default::default()
    });
    for item in ["甲", "乙", "甲"] {
        assert!(app.dv_pick_apply(0, 0, item));
    }
    assert_eq!(app.wb.sheet(0).value(0, 0).display(), "乙");
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(0, 0).display(), "甲; 乙");
    assert!(app.check_dv_for_cell(0, 0, "甲; 乙", false).is_ok());
    app.wb.sheet_mut(0).dv[0].f1 = "\"乙,丙\"".into();
    assert!(!app.dv_pick_apply(0, 0, "丙"));
    assert!(app.dv_apply_choice(0, 0, "丙", true));
    assert_eq!(app.wb.sheet(0).value(0, 0).display(), "乙; 丙");
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Text("乙; 乙".into()),
            formula: None,
        },
    );
    assert!(!app.dv_pick_apply(0, 0, "丙"));
    assert!(app.dv_apply_choice(0, 0, "丙", true));
    assert_eq!(app.wb.sheet(0).value(0, 0).display(), "乙; 丙");
}

#[test]
fn workbench_review_extending_the_side_preserves_existing_headers_and_undoes_generated_headers() {
    let _env = crate::test_env::TestEnv::new("table-new-column");
    for existing in [None, Some("期末余额")] {
        let mut app = app();
        let sh = app.wb.sheet_mut(0);
        sh.tables.push(sheetcore::table::Table {
            name: "Assets".into(),
            display: "Assets".into(),
            columns: vec!["科目".into()],
            range: (0, 0, 2, 0),
            ..Default::default()
        });
        if let Some(name) = existing {
            sh.set(
                0,
                1,
                Cell {
                    formula: None,
                    value: Value::Text(name.into()),
                },
            );
        }
        app.sel = (1, 1);
        app.begin_edit(Some("10".into()));
        assert!(app.commit_edit(None));
        let expected = existing.unwrap_or("列2");
        assert_eq!(app.wb.sheet(0).tables[0].columns[1], expected);
        assert_eq!(app.wb.sheet(0).value(0, 1).display(), expected);
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).tables[0].range.3, 0);
        assert_eq!(
            app.wb.sheet(0).value(0, 1).display(),
            existing.unwrap_or("")
        );
    }
}

#[test]
fn protected_range_grants_cover_only_the_authorized_open_sheet() {
    let _env = crate::test_env::TestEnv::new("range-verifier");
    let mut app = app();
    let protected =
        sheetcore::protection::ProtectedRange::new("Payroll", vec![(0, 0, 0, 2)], "pwd");
    let public = sheetcore::protection::ProtectedRange::new("Entry", vec![(0, 1, 0, 1)], "");
    let sh = app.wb.sheet_mut(0);
    sh.protection = Some(Default::default());
    sh.protected_ranges = vec![protected.clone(), public];
    let identity = sh.identity;
    assert!(!app.cell_locked_on(0, 0, 1));
    assert!(!app.rects_have_locked(&[(0, 1, 0, 1)]));
    assert!(app.rects_have_locked(&[(0, 0, 0, 2)]));
    assert!(!protected.verify("wrong"));
    assert!(protected.verify("pwd"));
    app.doc.analysis.range_grants.push((app.doc_uid, identity, protected));
    assert!(!app.rects_have_locked(&[(0, 0, 0, 2)]));
    assert!(app.rects_have_locked(&[(0, 0, 1, 2)]));
    app.doc_uid = next_doc_uid();
    assert!(app.rects_have_locked(&[(0, 0, 0, 2)]));
}

#[test]
fn workbench_review_entering_calculated_column_undoes_formula_definition_and_all_values() {
    let _env = crate::test_env::TestEnv::new("table-calc-definition");
    let mut app = app();
    app.wb.sheet_mut(0).tables.push(sheetcore::table::Table {
        name: "Fees".into(),
        display: "Fees".into(),
        range: (0, 0, 3, 1),
        columns: vec!["数量".into(), "金额".into()],
        ..Default::default()
    });
    app.sel = (2, 1);
    app.begin_edit(Some("=A3*2".into()));
    assert!(app.commit_edit(None));
    let sheet = app.wb.sheet(0);
    assert_eq!(sheet.formula_of(1, 1), Some("=A2*2"));
    assert_eq!(sheet.formula_of(3, 1), Some("=A4*2"));
    assert_eq!(sheet.tables[0].calculated_columns["金额"], "A2*2");
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).tables[0].calculated_columns.is_empty());
    assert!(app.wb.sheet(0).get(3, 1).is_none());
}

#[test]
fn native_xlsb_ctrl_s_updates_its_original_and_keeps_conversion_diagnostic() {
    let env = crate::test_env::TestEnv::new("xlsb-ctrl-s");
    let path = env.path("source.xlsb");
    std::fs::write(
        &path,
        include_bytes!("../../core/tests/fixtures/office-compat/real.xlsb"),
    )
    .unwrap();
    let mut app = app();
    app.open_path(path.clone());
    let deadline = Instant::now() + Duration::from_secs(15);
    while app.tasks.open_rx.is_some() && Instant::now() < deadline {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.wb.xlsb_source.is_some(), "{}", app.status);
    for new in ["21.25", "30"] {
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.begin_edit(Some(new.into()));
        assert!(app.commit_edit(None));
        app.save(false);
        wait_for_background_saves(&mut app);
        let check = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(
            check.sheet(0).value(0, 0),
            Value::Number(new.parse().unwrap()),
            "{}",
            app.status
        );
        assert!(app.wb.load_incomplete && app.doc.load.load_diag.is_some());
    }

    // With autosave off, the second explicit save must flush edits made while
    // the first worker was still active. Both saves use the original BIFF12 file.
    app.app.autosave = false;
    for new in ["42", "53"] {
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.begin_edit(Some(new.into()));
        assert!(app.commit_edit(None));
        app.save(false);
    }
    assert!(app.tasks.manual_save_queued);
    wait_for_background_saves(&mut app);
    assert!(app.wb.dirty);
    app.tick_autosave(None);
    wait_for_background_saves(&mut app);
    assert!(!app.tasks.manual_save_queued && !app.wb.dirty, "{}", app.status);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(53.));
}

#[test]
fn workbench_review_changed_source_with_uri_punctuation_resolves_after_reopen() {
    let env = crate::test_env::TestEnv::new("xlink-escaped-source");
    let book = env.path("索引.xlsx");
    let file = env.path("预算 100%20#1.xlsx");
    sheetcore::xlsx::save_atomic(&file,&Workbook::new_blank()).unwrap();
    let (target,absolute) = SheetApp::xlink_file_targets(Some(&book),&file).unwrap();
    assert_eq!(target, "预算%20100%2520%231.xlsx");
    assert!(absolute.ends_with("/预算%20100%2520%231.xlsx"), "{absolute}");
    assert!(!target.contains("%E9%A2%84") && !absolute.contains("%E9%A2%84"));
    let mut wb = Workbook::new_blank();
    wb.links.push(sheetcore::xlinks::ExternalBook{index:1,target,abs:Some(absolute),..Default::default()});
    sheetcore::xlsx::save_atomic(&book,&wb).unwrap();
    let saved=sheetcore::xlsx::load(&book).unwrap();
    assert_eq!(saved.links[0].file_name(),"预算 100%20#1.xlsx");
    assert_eq!(sheetcore::xlinks::resolve_link_path_with_hints(&saved,&saved.links[0],&[]),Some(file));
}

#[cfg(windows)]
#[test]
#[ignore = "uses private Excel automation to save a native XLSB"]
fn native_xlsb_desktop_autosave_then_ctrl_s_preserves_new_formula_after_reopen() {
    let env = crate::test_env::TestEnv::new("xlsb-edit-autosave");
    sheetcore::office_compat::enable();
    let path = env.path("quarterly.xlsb");
    std::fs::write(&path, include_bytes!("../../core/tests/fixtures/office-compat/real.xlsb")).unwrap();
    let mut app = app();
    app.open_path(path.clone());
    let deadline = Instant::now() + Duration::from_secs(100);
    while app.tasks.open_rx.is_some() && Instant::now() < deadline {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(app.wb.office_source.is_some(), "{}",app.status);
    app.app.autosave = true;
    for (index,formula) in ["=8+9","=7*8"].into_iter().enumerate() {
        app.sel = (8,7);
        app.sel_end=app.sel;
        app.begin_edit(Some(formula.into()));
        assert!(app.commit_edit(None),"{}",app.status);
        if index == 0 {
            app.tasks.last_edit=Some(Instant::now()-Duration::from_secs(6));
            app.tick_autosave(None);
        } else {
            app.save(false);
        }
        let deadline = Instant::now() + Duration::from_secs(100);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!app.wb.dirty && !app.has_pending_save(),"{}",app.status);
        let saved=sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(saved.sheet(0).formula_of(8,7),Some(formula));
        assert_eq!(saved.sheet(0).value(8,7),Value::Number(if index==0 {17.} else {56.}));
    }
}

#[test]
fn opaque_biff_ctrl_s_queue_keeps_the_vendor_stream_and_refreshed_source() {
    use std::io::{Read, Write};
    let env = crate::test_env::TestEnv::new("biff-opaque-queue");
    let path = env.path("with-attachment.xls");
    let mut seed = Workbook::new_blank();
    put(&mut seed, 10.);
    sheetcore::xlsx::save_atomic(&path, &seed).unwrap();
    {
        let mut cf = cfb::open_rw(&path).unwrap();
        cf.create_stream("VendorAttachment").unwrap().write_all(b"attachment v1").unwrap();
    }
    let mut app = app();
    app.app.autosave = false;
    app.open_path(path.clone());
    let deadline = Instant::now() + Duration::from_secs(30);
    while app.tasks.open_rx.is_some() && Instant::now() < deadline {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.wb.biff8_source.is_some(), "{}", app.status);
    for new in ["21", "39"] {
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.begin_edit(Some(new.into()));
        assert!(app.commit_edit(None));
        app.save(false);
    }
    assert!(app.tasks.manual_save_queued);
    wait_for_background_saves(&mut app);
    app.tick_autosave(None);
    wait_for_background_saves(&mut app);
    assert!(!app.wb.dirty && app.wb.biff8_source.is_some(), "{}", app.status);
    assert!(app.wb.load_incomplete && app.doc.load.load_diag.is_some());
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(39.));
    let mut cf = cfb::open(&path).unwrap();
    let mut attachment = Vec::new();
    cf.open_stream("VendorAttachment").unwrap().read_to_end(&mut attachment).unwrap();
    assert_eq!(attachment, b"attachment v1");
}

#[test]
fn excel_multiselect_export_reports_the_result_without_switching_the_active_file() {
    let env = crate::test_env::TestEnv::new("portable-multiselect-export");
    let mut app = app();
    app.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
        kind: sheetcore::dv::DvKind::List,
        f1: r#""红,蓝""#.into(),
        ranges: vec![(0, 1, 0, 1)],
        multi_select: true,
        show_dropdown: true,
        ..Default::default()
    });
    app.wb.dirty = true;
    let out = env.path("部门选项.xlsx");
    let ctx = egui::Context::default();
    app.start_excel_multiselect_copy(out.clone());
    let deadline = Instant::now() + Duration::from_secs(30);
    while app.tasks.multiselect_export.is_some() && Instant::now() < deadline {
        app.poll_excel_multiselect_copy(&ctx);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.status.contains("已导出含 1"), "{}", app.status);
    assert!(app.wb.path.is_none() && app.wb.dirty && app.wb.sheets.len() == 1);
    assert!(sheetcore::xlsx::load(&out).unwrap().sheets.iter().any(|s| s.very_hidden));
}


#[test]
fn large_invoice_recalculates_requested_caches_and_saves_every_formula() {
    let env = crate::test_env::TestEnv::new("large-invoice-recalc");
    let path = env.path("large.xlsx");
    std::fs::write(&path, include_bytes!("../../core/tests/fixtures/release-192/large-cache.xlsx")).unwrap();
    let mut app = app();
    app.doc.collab.auto_share = false;
    app.open_path(path.clone());
    let until = Instant::now() + Duration::from_secs(90);
    while app.tasks.open_rx.is_some() && Instant::now() < until {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(app.tasks.open_rx.is_none());
    assert!(!app.tasks.recalc_pending());
    let check = |wb: &Workbook| {
        let sheet = &wb.sheets[0];
        assert_eq!(sheet.formula_count(), 30_001);
        for r in 1..=30_001 {
            let row = r + 1;
            assert_eq!(sheet.value(r, 2), Value::Number(360.0), "C{row}");
            assert_eq!(sheet.formula_of(r, 2).unwrap().trim_start_matches('='),
                format!("A{row}*B{row}"));
        }
    };
    check(&app.wb);
    app.save(false);
    let until = Instant::now() + Duration::from_secs(90);
    while app.has_pending_save() && Instant::now() < until {
        app.poll_save();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.has_pending_save());
    check(&sheetcore::xlsx::load(&path).unwrap());
}

#[test]
fn opening_multiple_files_concurrently_or_during_collab_uses_multiple_tabs() {
    let env = crate::test_env::TestEnv::new("multi-file-tabs");
    let dir = env.path("docs");
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("alpha.xlsx");
    let b = dir.join("beta.xlsx");
    let c = dir.join("gamma.xlsx");
    let d = dir.join("delta.xlsx");
    sheetcore::xlsx::save(&a, &book(11.0)).unwrap();
    sheetcore::xlsx::save(&b, &book(22.0)).unwrap();
    sheetcore::xlsx::save(&c, &book(33.0)).unwrap();
    sheetcore::xlsx::save(&d, &book(44.0)).unwrap();

    let drain_all_tabs = |app: &mut SheetApp| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            app.poll_open();
            let active_loading = app.tasks.busy || app.tasks.open_rx.is_some();
            let parked_loading = app.workspace.tabs.iter().any(|t| {
                matches!(t, TabSlot::Parked(doc) if doc.core.tasks.busy || doc.core.tasks.open_rx.is_some())
            });
            if !active_loading && !parked_loading {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        app.poll_open();
    };

    // 1. 命令行一次传入多个文件：即使首个文件仍在后台加载，后续文件也必须新建独立标签页，绝不覆盖首标签
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context_paths(&ctx, vec![a.clone(), b.clone(), c.clone()]);
    assert_eq!(app.workspace.tabs.len(), 3, "启动打开 3 个文件必须形成 3 个标签页");
    assert_eq!(app.tab_title(0), "alpha.xlsx", "后台加载中的标签也应立即显示真实文件名");
    assert_eq!(app.tab_title(1), "beta.xlsx");
    assert_eq!(app.tab_title(2), "gamma.xlsx");
    drain_all_tabs(&mut app);
    assert_eq!(app.workspace.tabs.len(), 3);
    assert_eq!(app.wb.path.as_ref(), Some(&c));
    app.switch_tab(0);
    assert_eq!(app.wb.path.as_ref(), Some(&a));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.0));
    app.switch_tab(1);
    assert_eq!(app.wb.path.as_ref(), Some(&b));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(22.0));

    // 2. 首个文件还在加载时外部单实例转发第 2 个文件：绝不能把正在加载中的首标签当成空白页覆盖
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    app2.workspace.has_open_workbook = false;
    app2.workspace.show_start = true;
    let (tx, rx) = mpsc::channel();
    app2.app.open_requests = Some(rx);
    tx.send(a.clone()).unwrap();
    tx.send(b.clone()).unwrap();
    app2.poll_open_requests(&ctx);
    assert_eq!(app2.workspace.tabs.len(), 2, "同批外部打开 2 个文件应立即形成 2 个标签页");
    drain_all_tabs(&mut app2);
    assert_eq!(app2.wb.path.as_ref(), Some(&b));
    app2.switch_tab(0);
    assert_eq!(app2.wb.path.as_ref(), Some(&a));

    // 3. 即使当前工作簿开启了共享/自动协作（net.is_some()），常规主窗口仍允许外部双击新文件并入多标签页
    let shared_state = std::sync::Arc::new(std::sync::Mutex::new(
        crate::single_instance::InstanceState::default(),
    ));
    app2.app.shared_instance_state = Some(shared_state.clone());
    app2.net = Some(crate::net::host_for_test(77, "测试员", "alpha.xlsx", "pw").0);
    app2.sync_instance_state(&ctx);
    assert!(
        shared_state.lock().unwrap().accept_new_tab,
        "常规窗口开启协作/自动共享后仍应接受外部文件并入多标签页，避免弹出多个独立窗口"
    );
    if let Some(n) = app2.net.take() {
        n.shutdown();
    }

    // 4. 打开对话框多选（SC_OPEN_PATHS）：一次选择多个文件全部以多标签页打开并自动去重已开文件
    let multi = std::env::join_paths([&c, &d, &a]).unwrap();
    env.sc("SC_OPEN_PATHS", multi.to_str().unwrap());
    app2.open_dialog();
    drain_all_tabs(&mut app2);
    assert_eq!(app2.workspace.tabs.len(), 4, "a/b 已有 + 新增 c/d，总计应为 4 个标签页且不重复开 a");
    assert_eq!(app2.wb.path.as_ref(), Some(&a), "最后一个重复项 a 应切回原标签页");
}

#[test]
fn tab_switch_preserves_and_isolates_extra_sel_and_view_flags() {
    let _env = crate::test_env::TestEnv::new("m2-tab-extra-sel-views");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    app.doc.view.extra_sel = vec![(2, 2, 3, 4)];
    app.doc.view.show_formulas = true;
    app.doc.view.show_pages = true;
    app.doc.view.tab_scroll = 128.0;
    app.doc.analysis.circle_invalid = true;
    app.doc.analysis.views = vec![ui_prefs::SavedView {
        name: "视图A".into(),
        sheet_name: "Sheet1".into(),
        source_part: None,
        sheet_identity: None,
        zoom: 1.2,
        freeze: None,
        sel: (2, 2),
    }];
    app.doc.analysis.view_active = Some(0);

    // 新开标签 B 不得继承标签 A 的多选区、公式视图、分页虚线、圈释无效数据与自定义视图
    app.open_in_new_tab(PathBuf::new());
    assert!(app.doc.view.extra_sel.is_empty());
    assert!(!app.doc.view.show_formulas);
    assert!(!app.doc.view.show_pages);
    assert_eq!(app.doc.view.tab_scroll, 0.0);
    assert!(!app.doc.analysis.circle_invalid);
    assert!(app.doc.analysis.views.is_empty());
    assert_eq!(app.doc.analysis.view_active, None);

    // 给标签 B 写入独立视图态
    app.doc.view.extra_sel = vec![(5, 1, 6, 1)];
    app.doc.view.show_pages = true;
    app.doc.view.tab_scroll = 42.0;
    app.doc.analysis.views = vec![ui_prefs::SavedView {
        name: "视图B".into(),
        sheet_name: "Sheet1".into(),
        source_part: None,
        sheet_identity: None,
        zoom: 0.9,
        freeze: Some((1, 0)),
        sel: (5, 1),
    }];
    app.doc.analysis.view_active = Some(0);

    // 切回标签 A 完整恢复标签 A 自身状态
    app.switch_tab(0);
    assert_eq!(app.doc.view.extra_sel, vec![(2, 2, 3, 4)]);
    assert!(app.doc.view.show_formulas);
    assert!(app.doc.view.show_pages);
    assert_eq!(app.doc.view.tab_scroll, 128.0);
    assert!(app.doc.analysis.circle_invalid);
    assert_eq!(app.doc.analysis.views.len(), 1);
    assert_eq!(app.doc.analysis.views[0].name, "视图A");
    assert_eq!(app.doc.analysis.view_active, Some(0));

    // 再切回标签 B 保持标签 B 自身状态无串扰
    app.switch_tab(1);
    assert_eq!(app.doc.view.extra_sel, vec![(5, 1, 6, 1)]);
    assert!(!app.doc.view.show_formulas);
    assert!(app.doc.view.show_pages);
    assert_eq!(app.doc.view.tab_scroll, 42.0);
    assert!(!app.doc.analysis.circle_invalid);
    assert_eq!(app.doc.analysis.views.len(), 1);
    assert_eq!(app.doc.analysis.views[0].name, "视图B");
}

#[test]
fn tab_switch_closes_doc_bound_dialogs_and_prevents_cross_write() {
    let _env = crate::test_env::TestEnv::new("m2-tab-dialogs");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    app.open_in_new_tab(PathBuf::new());
    app.switch_tab(0);

    let uid_a = app.doc_uid;
    app.dialogs.note.note_edit = Some((0, 0, "A文档批注草稿".into()));
    app.dialogs.note.note_edit_sheet = 0;
    app.dialogs.data.filter_popup = Some(FilterPopup {
        col: 0,
        list: Default::default(),
        loading: None,
        source: (uid_a, 1, 0, (0, 0, 5, 2)),
        effective_range: (0, 0, 5, 2),
        hidden_rows_user_rev: 0,
        selection_touched: false,
        source_table: None,
        column_snapshot: sheetcore::sort_filter::FilterColumn::new(app.wb.sheet(0), (0, 0, 5, 2), 0),
        initial_allows: None,
        changed_choices: Default::default(),
        cancel_load: Default::default(),
        search: "筛选词".into(),
        anchor: egui::Pos2::ZERO,
        crit_dlg: None,
        crit_and: true,
        crit_op2: None,
        crit_val2: String::new(),
        top_dlg: None,
        ops_open: false,
        ops_anchor: egui::Pos2::ZERO,
        focus_search: false,
        meta: None,
        meta_loading: None,
        date_selected: Default::default(),
        date_draft: Default::default(),
        date_mode: false,
        color_open: false,
        use_cascading: false,
    });
    app.dialogs.what_if.goal_preview = Some((
        crate::doc_session::GoalSeekBasis {
            doc_uid: app.doc_uid,
            wb_epoch: app.workspace.wb_epoch,
            doc_gen: app.doc_gen,
            sheet_identity: app.wb.sheet(0).identity,
            si: 0,
            vr: 0,
            vc: 0,
            parameters: app.dialogs.what_if.goal_parameters().map(str::to_owned),
        },
        123.0,
    ));
    app.editor.dv_force_once = true;
    app.dialogs.format.fmt_dlg = true;
    app.dialogs.formula.fn_wizard = Some(FnWizard {
        target: None,
        query: String::new(),
        name: "SUM".into(),
        args: vec![String::new()],
        explicit_end: 0,
        scrolled: true,
        editing: false,
        cat: String::new(),
        orig_doc_uid: uid_a,
        orig_sheet: 0,
        orig_sel: (0, 0),
        picked_books: Default::default(),
        replace_span: None,
    });
    app.editor.wiz_pick = Some(0);

    // 1) 跨工作簿函数向导拾取切标签（preserve_edit=true）：保留 fn_wizard/wiz_pick，同时关闭所有其他单文档弹窗
    app.switch_tab_for_ref(1);
    assert_eq!(app.workspace.active_tab, 1);
    assert!(app.dialogs.formula.fn_wizard.is_some(), "跨工作簿向导拾取期间必须保留 fn_wizard");
    assert_eq!(app.editor.wiz_pick, Some(0), "跨工作簿向导拾取期间必须保留 wiz_pick");
    assert!(app.dialogs.note.note_edit.is_none(), "批注编辑器不得跨标签串写到目标文档");
    assert!(app.dialogs.data.filter_popup.is_none(), "筛选弹窗不得跨标签串改目标文档");
    assert!(app.dialogs.what_if.goal_preview.is_none(), "单变量求解预览不得跨标签残留");
    assert!(!app.editor.dv_force_once, "一次性跳过数据验证标志不得串到目标文档");
    assert!(!app.dialogs.format.fmt_dlg, "单元格格式对话框不得跨标签残留");

    // 2) 普通切标签（preserve_edit=false）：连同 fn_wizard/wiz_pick 一并关闭
    app.editor.wiz_pick = None;
    app.switch_tab(0);
    assert_eq!(app.workspace.active_tab, 0);
    assert!(app.dialogs.formula.fn_wizard.is_none());
    assert!(app.editor.wiz_pick.is_none());

    // 3) 直接 park_current 同样必须清空 dv_alert / dv_force_once，杜绝任何路径串台
    app.editor.dv_alert = Some(DvAlert {
        target: None,
        draft: None,
        r: 0,
        c: 0,
        buf: "99".into(),
        info_only: false,
        fill_selection: false,
        title: "警告".into(),
        msg: "超范围".into(),
    });
    app.editor.dv_force_once = true;
    let _parked = app.park_current();
    assert!(app.editor.dv_alert.is_none());
    assert!(!app.editor.dv_force_once);
}

#[test]
fn tab_switch_resets_object_selection_and_repeat_actions() {
    let _env = crate::test_env::TestEnv::new("m2-tab-obj-repeat");
    let ctx = egui::Context::default();
    let mut app = app();
    app.workspace.has_open_workbook = true;
    put(&mut app.wb, 10.0);
    app.doc_gen = 5;
    app.set_canvas_focus(app_state::CanvasFocus::Chart(0));
    assert_eq!(app.interaction.selected_chart(), Some(0));
    app.set_canvas_focus(app_state::CanvasFocus::Picture(0));
    assert_eq!(app.interaction.selected_picture(), Some(0));
    app.set_canvas_focus(app_state::CanvasFocus::shape_single(0));
    assert_eq!(app.interaction.selected_shape(), Some(0));
    app.clipboard.border_brush = Some(BorderBrush::Outline);
    app.interaction.scroll_target = Some(Vec2::new(100.0, 200.0));
    app.editor.last_fill = Some(LastFillState {
        stamp: crate::wps_tools::drag_flash::DragStamp::capture(
            app.wb.sheet(0), app.doc_uid, app.doc_gen,
        ),
        flash_guard: None,
        src_rect: (0, 0, 0, 0),
        fill_rect: (0, 0, 2, 0),
        target: 2,
        vertical: true,
        mode: fill_seq::FillMode::CopyCells,
        sheet_idx: 0,
        before: Vec::new(),
        before_runs: Default::default(),
        before_declarations: Default::default(),
        before_dv: None,
        expected_dv: None,
        popup_open: true,
    });
    app.editor.last_repeat_action = Some((app.doc_gen, RepeatAction::ToggleBold));

    app.open_in_new_tab(PathBuf::new());
    put(&mut app.wb, 20.0);
    // 即使新标签手工同步到相同 doc_gen，也不能误重放标签 A 的 F4 动作
    app.doc_gen = 5;
    assert_eq!(app.canvas_focus(), &app_state::CanvasFocus::Grid);
    assert_eq!(app.interaction.selected_chart(), None);
    assert_eq!(app.interaction.selected_picture(), None);
    assert_eq!(app.interaction.selected_shape(), None);
    assert!(app.clipboard.border_brush.is_none());
    assert!(app.interaction.scroll_target.is_none());
    assert!(app.editor.last_fill.is_none());
    assert!(app.editor.last_paste.is_none());
    assert!(app.editor.last_flash_fill.is_none());
    assert!(app.editor.last_repeat_action.is_none());

    app.repeat_last_action(&ctx);
    let sid = app.wb.sheet(0).style_of(0, 0);
    assert!(
        !app.wb.styles.get(sid).bold,
        "切到标签 B 后按 F4 不得把标签 A 的加粗动作重放到标签 B"
    );
}

#[test]
fn tab_switch_isolates_deps_pending_and_rejoin_outboxes() {
    let _env = crate::test_env::TestEnv::new("m2-tab-deps-rejoin");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    let uid_a = app.doc_uid;
    app.doc.calc.deps_pending = true;
    app.doc.collab.pending_edit = Some("A待锁编辑".into());
    app.doc.collab.remote_editor = Some("张三".into());
    app.doc.collab.rejoin_outbox = Some((
        uid_a,
        vec![sheetcore::sync::Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: sheetcore::sync::ValueWire::Number(11.0),
            formula: None,
            ts: 1,
            site: 1,
        }],
    ));
    app.doc.collab.rejoin_style_outbox.push(cell_shift::RejoinStyleEntry {
        doc_uid: uid_a,
        coord: cell_shift::OutboxCoord {
            room_id: "room-a".into(),
            epoch: Default::default(),
        },
        sheet: 0,
        items: vec![(
            0,
            0,
            sheetcore::style::CellStyle::default(),
            sheetcore::style::CellStyle::default(),
        )],
    });
    app.doc.collab.rejoin_merge_outbox.push(cell_shift::RejoinMergeEntry {
        doc_uid: uid_a,
        coord: cell_shift::OutboxCoord {
            room_id: "room-a".into(),
            epoch: Default::default(),
        },
        sheet: 0,
        rect: (0, 0, 1, 1),
        before_present: false,
        on: true,
    });

    // 切到新标签 B：A 的 deps_pending / pending_edit / remote_editor / rejoin_outbox 均不得串入 B
    app.open_in_new_tab(PathBuf::new());
    let uid_b = app.doc_uid;
    assert_ne!(uid_a, uid_b);
    assert!(!app.doc.calc.deps_pending, "标签 A 的 deps_pending 不得阻塞标签 B");
    assert!(app.doc.collab.pending_edit.is_none());
    assert!(app.doc.collab.remote_editor.is_none());
    assert!(app.doc.collab.rejoin_outbox.is_none());
    assert!(app.doc.collab.rejoin_style_outbox.is_empty());
    assert!(app.doc.collab.rejoin_merge_outbox.is_empty());

    // 在标签 B 正常编辑且挂上 B 自己的离线补发队列
    app.begin_edit(Some("88".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(88.0));
    app.doc.collab.rejoin_outbox = Some((
        uid_b,
        vec![sheetcore::sync::Op {
            sheet: 0,
            row: 1,
            col: 0,
            value: sheetcore::sync::ValueWire::Number(22.0),
            formula: None,
            ts: 2,
            site: 2,
        }],
    ));

    // 切回标签 A：恢复 A 自己的 deps_pending、remote_editor 与离线补发队列，且 pending_edit 已在停放时安全清空
    app.switch_tab(0);
    assert!(app.doc.calc.deps_pending);
    assert!(app.doc.collab.pending_edit.is_none());
    assert_eq!(app.doc.collab.remote_editor.as_deref(), Some("张三"));
    assert_eq!(app.doc.collab.rejoin_outbox.as_ref().map(|(u, _)| *u), Some(uid_a));
    assert_eq!(app.doc.collab.rejoin_style_outbox.len(), 1);
    assert_eq!(app.doc.collab.rejoin_merge_outbox.len(), 1);

    // 再切回标签 B：B 的离线补发队列毫发无损
    app.switch_tab(1);
    assert!(!app.doc.calc.deps_pending);
    assert_eq!(app.doc.collab.rejoin_outbox.as_ref().map(|(u, _)| *u), Some(uid_b));
    assert!(app.doc.collab.rejoin_style_outbox.is_empty());
    assert!(app.doc.collab.rejoin_merge_outbox.is_empty());
}

#[test]
fn m41_import_receiver_expires_with_target_document() {
    let _env = crate::test_env::TestEnv::new("m41-import-expiry");
    let ctx = egui::Context::default();
    let mut app = app();
    app.workspace.has_open_workbook = true;
    let old_uid = app.doc_uid;
    let (tx, rx) = mpsc::channel();
    app.tasks.import_wb_rx = Some((old_uid, rx));
    app.poll_bg_import_and_macro(&ctx);
    assert!(app.tasks.import_wb_rx.is_some());
    app.open_in_new_tab(PathBuf::new());
    app.force_close_tab(0);
    assert_ne!(app.doc_uid, old_uid);
    assert!(tx.send(Ok(Workbook::new_blank())).is_err());
    assert!(app.tasks.import_wb_rx.is_none());

    // Even a stale result delivered into the active slot cannot import into a new UID.
    let (tx, rx) = mpsc::channel();
    app.tasks.import_wb_rx = Some((old_uid, rx));
    tx.send(Ok(Workbook::new_blank())).unwrap();
    app.poll_bg_import_and_macro(&ctx);
    assert!(app.tasks.import_wb_rx.is_none());
    assert_eq!(app.wb.sheets.len(), 1);
    assert!(!app.wb.dirty);
}

#[test]
fn tab_switch_finishes_replace_broadcast_and_clears_render_caches() {
    let _env = crate::test_env::TestEnv::new("m2-tab-broadcast-caches");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    let mut dummy_peer = Peer::new(1);
    let op1 = dummy_peer.local_set_shared(0, 0, 0, &Cell { value: Value::Number(1.0), formula: None });
    let op2 = dummy_peer.local_set_shared(0, 1, 0, &Cell { value: Value::Number(2.0), formula: None });
    app.doc.collab.outbox.enqueue_cells(app.doc_uid, "test-session", vec![op1, op2]);
    app.caches.error_marks.insert((0, 0));
    app.caches.cycles.push((0, 0));
    app.caches.invalid_cells.insert((0, 0));
    app.caches.invalid_gen = 1;
    app.caches.cf_stats_gen = 1;
    app.doc.analysis.trace_arrows.push(((0, 0, 0, 0), (1, 1)));
    app.doc.analysis.goto_history.push((0, 3, 4));
    app.doc.comments.pinned_comments.insert((1, sheetcore::model::CellRef::new(0, 0)));
    app.doc.comments.comment_card_offsets.insert((1, sheetcore::model::CellRef::new(0, 0)), Vec2::new(12.0, 8.0));

    // 切到新标签 B：替换发件箱必须已排空，渲染/诊断缓存已失效，A 的追踪箭头/跳转栈/固定批注均不串入 B
    app.open_in_new_tab(PathBuf::new());
    assert!(app.doc.collab.outbox.is_empty(), "新标签不得接管旧标签的广播队列");
    assert_eq!(app.drain_collab_outbox_frame().dispatched_ops, 0);
    assert!(app.caches.cf_cache.is_none());
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert!(app.caches.error_marks.is_empty());
    assert!(app.caches.cycles.is_empty());
    assert!(app.caches.invalid_cells.is_empty());
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert!(app.doc.analysis.trace_arrows.is_empty());
    assert!(app.doc.analysis.goto_history.is_empty());
    assert!(app.doc.comments.pinned_comments.is_empty());
    assert!(app.doc.comments.comment_card_offsets.is_empty());

    // 切回标签 A：属于 A 的追踪箭头/跳转栈/固定批注回归，缓存仍保持干净失效态
    app.switch_tab(0);
    assert_eq!(app.doc.analysis.trace_arrows.len(), 1);
    assert_eq!(app.doc.analysis.goto_history, vec![(0, 3, 4)]);
    assert_eq!(app.doc.comments.pinned_comments.len(), 1);
    assert_eq!(app.doc.comments.comment_card_offsets.len(), 1);
    assert!(app.doc.collab.outbox.is_empty());
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
}

#[test]
fn tab_switch_keeps_live_collab_outbox_for_bounded_parked_draining() {
    let _env = crate::test_env::TestEnv::new("track1-parked-outbox-switch");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    let (host_net, _port) = crate::net::host_for_test(1, "Host", "park-outbox", "pw");
    let session_id = host_net.outbox_session_id();
    app.doc.collab.peer = Some(Peer::new(1));
    app.net = Some(host_net);
    let total_ops = 20_000usize;
    let ops: Vec<_> = (0..total_ops as u32)
        .map(|r| {
            app.doc.collab.peer.as_mut().unwrap().local_set_shared(
                0,
                r,
                0,
                &Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            )
        })
        .collect();
    app.doc.collab.outbox.enqueue_cells(app.doc_uid, &session_id, ops);

    // Switching tabs drains at most one bounded frame (8,192 ops) and leaves the tail on the
    // parked `DocSession`, never stalling `switch_tab` on unbounded `drain_collab_outbox_all()`.
    app.open_in_new_tab(PathBuf::new());
    let parked_pending = match &app.workspace.tabs[0] {
        TabSlot::Parked(doc) => doc.state.collab.outbox.pending_ops(),
        TabSlot::Active => panic!("tab 0 must be parked"),
    };
    let expected_after_switch = total_ops - crate::collab_outbox::COLLAB_OUTBOX_FRAME_BUDGET;
    assert_eq!(
        parked_pending, expected_after_switch,
        "switch_tab must drain at most one frame budget and retain remaining ops on parked tab"
    );

    // Bounded frame draining progressively flushes the parked tab's remaining tail within budget.
    let _ = app.drain_collab_outbox_frame();
    let after_one = match &app.workspace.tabs[0] {
        TabSlot::Parked(doc) => doc.state.collab.outbox.pending_ops(),
        TabSlot::Active => panic!("tab 0 must be parked"),
    };
    assert!(
        after_one > 0 && after_one < expected_after_switch,
        "one frame drain must advance parked outbox incrementally without exceeding budget, got {after_one}"
    );
    let _ = app.drain_collab_outbox_frame();
    let after_two = match &app.workspace.tabs[0] {
        TabSlot::Parked(doc) => doc.state.collab.outbox.pending_ops(),
        TabSlot::Active => panic!("tab 0 must be parked"),
    };
    assert_eq!(after_two, 0, "second frame drain must finish remaining ops");

    if let TabSlot::Parked(doc) = &mut app.workspace.tabs[0]
        && let Some(net) = doc.core.net.take()
    {
        net.shutdown();
    }
}

#[test]
fn new_tab_and_template_start_with_clean_doc_state() {
    let _env = crate::test_env::TestEnv::new("m2-new-tab-template-clean");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    put(&mut app.wb, 42.0);
    app.doc.view.zoom = 1.75;
    app.doc.view.view_mode = 2;
    app.doc.view.show_gridlines = false;
    app.doc.view.show_headings = false;
    app.doc.view.show_formulas = true;
    app.doc.view.show_pages = true;
    app.doc.view.split_panes = Some((3, 2));
    app.doc.view.split_scroll = Vec2::new(40.0, 20.0);
    app.doc.view.extra_sel = vec![(1, 1, 2, 2)];
    app.dialogs.note.note_edit = Some((0, 0, "旧草稿".into()));

    // 1) open_in_new_tab 打开空白新标签不得继承旧标签任何视图/拆分/弹窗状态
    app.open_in_new_tab(PathBuf::new());
    assert_eq!(app.doc.view.zoom, 1.0);
    assert_eq!(app.doc.view.view_mode, 0);
    assert!(app.doc.view.show_gridlines);
    assert!(app.doc.view.show_headings);
    assert!(!app.doc.view.show_formulas);
    assert!(!app.doc.view.show_pages);
    assert_eq!(app.doc.view.split_panes, None);
    assert_eq!(app.doc.view.split_scroll, Vec2::ZERO);
    assert!(app.doc.view.extra_sel.is_empty());
    assert!(app.dialogs.note.note_edit.is_none());

    // 2) 从内置模板新建同样零残留，且不破坏原标签 A
    app.doc.view.zoom = 1.5;
    app.doc.view.show_formulas = true;
    put(&mut app.wb, 7.0);
    app.create_from_template(1);
    assert_eq!(app.workspace.tabs.len(), 3);
    assert_eq!(app.doc.view.zoom, 1.0);
    assert!(!app.doc.view.show_formulas);
    assert!(app.doc.view.extra_sel.is_empty());

    // 切回标签 A 仍保留其 1.75 缩放与视图配置
    app.switch_tab(0);
    assert_eq!(app.doc.view.zoom, 1.75);
    assert_eq!(app.doc.view.view_mode, 2);
    assert!(!app.doc.view.show_gridlines);
    assert_eq!(app.doc.view.split_panes, Some((3, 2)));

    // 3) 关到最后一个标签回到首页时彻底清理所有单文档状态与瞬态弹窗
    app.force_close_tab(2);
    app.force_close_tab(1);
    assert_eq!(app.workspace.tabs.len(), 1);
    app.dialogs.note.note_edit = Some((0, 0, "残留".into()));
    app.force_close_tab(0);
    assert!(!app.workspace.has_open_workbook);
    assert!(app.workspace.show_start);
    assert_eq!(app.doc.view.zoom, 1.0);
    assert_eq!(app.doc.view.view_mode, 0);
    assert!(app.doc.view.show_gridlines);
    assert!(!app.doc.view.show_formulas);
    assert_eq!(app.doc.view.split_panes, None);
    assert!(app.doc.view.extra_sel.is_empty());
    assert!(app.dialogs.note.note_edit.is_none());
}

#[test]
fn multitab_p2_parked_host_stays_live_across_edits_structural_join_save_and_autosave() {
    let env = crate::test_env::TestEnv::new("multitab-p2-parked-host-live");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let doc_a = env.path("doc_a.xlsx");
    let doc_b = env.path("doc_b.xlsx");
    sheetcore::xlsx::save_atomic(&doc_a, &book(10.0)).unwrap();
    sheetcore::xlsx::save_atomic(&doc_b, &book(200.0)).unwrap();

    let mut main_win = app();
    main_win.app.my_name = "主窗宿主".into();
    main_win.workspace.has_open_workbook = true;
    main_win.workspace.show_start = false;
    main_win.wb = sheetcore::xlsx::load(&doc_a).unwrap();
    main_win.start_host();
    let (addr_a, secret_a) = main_win.active_share_addr_and_secret();
    let link_a = session_lock::format_share_link(addr_a.as_deref().unwrap(), &secret_a);

    let mut guest_a1 = app();
    guest_a1.app.my_name = "访客A1".into();
    guest_a1.workspace.has_open_workbook = true;
    guest_a1.workspace.show_start = false;
    guest_a1.dialogs.collab_chart_app.join_addr = link_a.clone();
    guest_a1.join_shared();
    review_183_poll_until(
        &mut [&mut main_win, &mut guest_a1],
        8000,
        "guest_a1 joins Tab 0 host",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[0].doc.collab.peers_list.len() == 2
        },
    );

    // 外部宿主 host_b 主持 doc_b.xlsx
    let mut host_b = app();
    host_b.app.my_name = "外部宿主B".into();
    host_b.workspace.has_open_workbook = true;
    host_b.workspace.show_start = false;
    host_b.wb = sheetcore::xlsx::load(&doc_b).unwrap();
    host_b.start_host();
    let (addr_b, secret_b) = host_b.active_share_addr_and_secret();
    let link_b = session_lock::format_share_link(addr_b.as_deref().unwrap(), &secret_b);

    // 同窗口主持 Tab 0 期间，在协作面板触发“在新标签加入”连接 host_b，绝不断开 Tab 0 共享
    main_win.dialogs.collab_chart_app.join_addr = link_b;
    main_win.join_shared_in_new_tab();
    assert_eq!(main_win.workspace.tabs.len(), 2);
    assert_eq!(main_win.workspace.active_tab, 1);
    assert!(
        parked(&main_win, 0).core.net.as_ref().is_some_and(|n| n.hosting),
        "开新标签加入其他共享后，原 Tab 0 宿主会话必须保持在线"
    );

    review_183_poll_until(
        &mut [&mut host_b, &mut main_win, &mut guest_a1],
        8000,
        "Tab 1 joins host_b while Tab 0 stays live",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[1].wb.sheet(0).value(0, 0) == Value::Number(200.0)
        },
    );
    assert_eq!(main_win.tab_title(1), "doc_b.xlsx（共享）");
    assert_eq!(
        crate::collab_session::tab_collab_badge(
            parked(&main_win, 0).core.net.as_ref(),
            parked(&main_win, 0).state.collab.room_lost,
            parked(&main_win, 0).state.collab.peers_list.len(),
        ),
        crate::collab_session::TabCollabBadge::Hosting { peers: 2 }
    );
    assert_eq!(
        crate::collab_session::tab_collab_badge(
            main_win.net.as_ref(),
            main_win.doc.collab.room_lost,
            main_win.doc.collab.peers_list.len(),
        ),
        crate::collab_session::TabCollabBadge::Guest { peers: 2 }
    );

    // 在 Tab 1 上挂起一个未提交编辑草稿与状态栏文本，验证后台 Tab 0 轮询零串扰
    main_win.sel = (3, 0);
    main_win.sel_end = (3, 0);
    main_win.begin_edit(Some("tab-b-draft".into()));
    main_win.status = "tab-b-status".into();

    // 1) 访客 A1 编辑单元格 B1 -> 后台 Tab 0 收到更新，Tab 1 编辑态与内容完全不受影响
    guest_a1.sel = (0, 1);
    guest_a1.sel_end = (0, 1);
    guest_a1.begin_edit(Some("777".into()));
    assert!(guest_a1.commit_edit(None));
    review_183_poll_until(
        &mut [&mut main_win, &mut guest_a1],
        8000,
        "parked Tab 0 receives remote cell edit",
        |p| parked(p[0], 0).core.wb.sheet(0).value(0, 1) == Value::Number(777.0),
    );
    assert!(parked(&main_win, 0).core.wb.dirty);
    assert_eq!(main_win.editing.as_ref().unwrap().buf, "tab-b-draft");
    assert_eq!(main_win.status, "tab-b-status");
    assert_eq!(main_win.wb.sheet(0).value(0, 1), Value::Empty);

    // 2) 访客 A1 执行结构改动（第 0 行前插 1 行） -> 后台 Tab 0 正确同步结构且不破坏 Tab 1
    guest_a1.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    review_183_poll_until(
        &mut [&mut main_win, &mut guest_a1],
        8000,
        "parked Tab 0 applies remote structural insert",
        |p| {
            parked(p[0], 0).core.wb.sheet(0).value(1, 0) == Value::Number(10.0)
                && parked(p[0], 0).core.wb.sheet(0).value(1, 1) == Value::Number(777.0)
        },
    );
    assert_eq!(main_win.wb.sheet(0).value(0, 0), Value::Number(200.0));
    assert_eq!(main_win.editing.as_ref().unwrap().buf, "tab-b-draft");

    // 3) 新访客 A2 在 Tab 0 后台停放期间加入 -> CaptureCellShiftOverlay 正常异步回传并同步最新数据
    let mut guest_a2 = app();
    guest_a2.app.my_name = "访客A2".into();
    guest_a2.workspace.has_open_workbook = true;
    guest_a2.workspace.show_start = false;
    guest_a2.dialogs.collab_chart_app.join_addr = link_a;
    guest_a2.join_shared();
    review_183_poll_until(
        &mut [&mut main_win, &mut guest_a1, &mut guest_a2],
        8000,
        "guest_a2 joins parked Tab 0 host",
        |p| {
            p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
                && p[2].wb.sheet(0).value(1, 1) == Value::Number(777.0)
        },
    );
    assert_eq!(parked(&main_win, 0).state.collab.peers_list.len(), 3);

    // 4) 访客 A1 发送委托保存请求 -> 后台 Tab 0 异步落盘
    guest_a1.net.as_ref().unwrap().request_save();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        main_win.poll_net();
        main_win.poll_save();
        guest_a1.poll_net();
        if !parked(&main_win, 0).core.wb.dirty && !main_win.has_pending_save() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !parked(&main_win, 0).core.wb.dirty,
        "后台 Tab 0 响应 SaveRequested 后应完成落盘并清脏"
    );
    assert_eq!(
        sheetcore::xlsx::load(&doc_a).unwrap().sheet(0).value(1, 1),
        Value::Number(777.0)
    );

    // 5) 访客 A1 再做一笔修改 -> 后台 Tab 0 协同自动保存落盘
    guest_a1.sel = (1, 2);
    guest_a1.sel_end = (1, 2);
    guest_a1.begin_edit(Some("888".into()));
    assert!(guest_a1.commit_edit(None));
    review_183_poll_until(
        &mut [&mut main_win, &mut guest_a1],
        8000,
        "parked Tab 0 receives C2=888",
        |p| parked(p[0], 0).core.wb.sheet(0).value(1, 2) == Value::Number(888.0),
    );
    main_win.cancel_edit();
    main_win.app.autosave = true;
    if let TabSlot::Parked(doc) = &mut main_win.workspace.tabs[0] {
        doc.core.tasks.last_edit = Some(Instant::now() - Duration::from_secs(5));
    }
    main_win.tick_autosave(None);
    wait_for_background_saves(&mut main_win);
    assert_eq!(
        sheetcore::xlsx::load(&doc_a).unwrap().sheet(0).value(1, 2),
        Value::Number(888.0)
    );

    // 6) 关闭后台 Tab 0 不得影响活动 Tab 1 的协作连接，且清理 doc_a 的 .lock
    main_win.force_close_tab(0);
    assert_eq!(main_win.workspace.tabs.len(), 1);
    assert!(!session_lock::lock_path(&doc_a).exists());
    assert!(
        main_win.net.as_ref().is_some_and(|n| !n.hosting),
        "关闭 Tab 0 后，Tab 1 仍须保持与 host_b 的协作连接"
    );
    host_b.sel = (0, 2);
    host_b.sel_end = (0, 2);
    host_b.begin_edit(Some("202".into()));
    assert!(host_b.commit_edit(None));
    review_183_poll_until(
        &mut [&mut host_b, &mut main_win],
        8000,
        "Tab 1 keeps receiving host_b edits after Tab 0 closes",
        |p| p[1].wb.sheet(0).value(0, 2) == Value::Number(202.0),
    );

    guest_a2.leave_session();
    guest_a1.leave_session();
    main_win.leave_session();
    host_b.leave_session();
}

#[test]
fn multitab_p2_connected_guest_joins_second_session_with_isolated_password_and_remote_title() {
    let env = crate::test_env::TestEnv::new("multitab-p2-dual-guest-pw-title");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let first_path = env.path("first_book.xlsx");
    let second_path = env.path("second_book.xlsx");
    sheetcore::xlsx::save_atomic(&first_path, &book(11.0)).unwrap();
    sheetcore::xlsx::save_atomic(&second_path, &book(22.0)).unwrap();

    let mut host1 = app();
    host1.wb = sheetcore::xlsx::load(&first_path).unwrap();
    host1.doc.collab.room_password = "pw1".into();
    host1.start_host();
    let addr1 = host1.active_share_addr_and_secret().0.unwrap();

    let mut host2 = app();
    host2.wb = sheetcore::xlsx::load(&second_path).unwrap();
    host2.doc.collab.room_password = "pw2".into();
    host2.start_host();
    let addr2 = host2.active_share_addr_and_secret().0.unwrap();

    let mut win = app();
    win.workspace.has_open_workbook = true;
    win.workspace.show_start = false;
    win.dialogs.collab_chart_app.join_addr = addr1;
    win.dialogs.collab_chart_app.join_password = "pw1".into();
    win.join_shared();
    review_183_poll_until(
        &mut [&mut host1, &mut win],
        8000,
        "Tab 0 joins host1 via explicit join_password",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert_eq!(win.doc.collab.room_password, "pw1");
    assert_eq!(win.wb.sheet(0).value(0, 0), Value::Number(11.0));
    assert_eq!(win.tab_title(0), "first_book.xlsx（共享）");

    // 在线访客状态下通过 bare addr + 独立 join_password 加入 host2（即使调用 join_shared 也不得挤掉 Tab 0）
    win.dialogs.collab_chart_app.join_addr = addr2;
    win.dialogs.collab_chart_app.join_password = "pw2".into();
    win.join_shared();
    assert_eq!(win.workspace.tabs.len(), 2);
    assert_eq!(win.workspace.active_tab, 1);
    review_183_poll_until(
        &mut [&mut host1, &mut host2, &mut win],
        8000,
        "Tab 1 joins host2 while Tab 0 stays connected",
        |p| {
            p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
                && p[2].wb.sheet(0).value(0, 0) == Value::Number(22.0)
        },
    );
    assert_eq!(win.doc.collab.room_password, "pw2");
    assert_eq!(
        parked(&win, 0).state.collab.room_password,
        "pw1",
        "加入第二个会话不得污染原 Tab 0 的房间口令"
    );
    assert_eq!(
        win.tab_title(0),
        "first_book.xlsx（共享）",
        "无本地路径的远端访客标签停放后仍须保留远端文档标题"
    );
    assert_eq!(win.tab_title(1), "second_book.xlsx（共享）");

    // 两个宿主分别推变更：后台 Tab 0 与活动 Tab 1 同时独立同步
    host1.sel = (0, 0);
    host1.sel_end = (0, 0);
    host1.begin_edit(Some("111".into()));
    assert!(host1.commit_edit(None));
    host2.sel = (0, 0);
    host2.sel_end = (0, 0);
    host2.begin_edit(Some("222".into()));
    assert!(host2.commit_edit(None));
    review_183_poll_until(
        &mut [&mut host1, &mut host2, &mut win],
        8000,
        "both parked Tab 0 and active Tab 1 sync independently",
        |p| {
            parked(p[2], 0).core.wb.sheet(0).value(0, 0) == Value::Number(111.0)
                && p[2].wb.sheet(0).value(0, 0) == Value::Number(222.0)
        },
    );

    win.force_close_tab(0);
    win.leave_session();
    host1.leave_session();
    host2.leave_session();
}

#[test]
fn multitab_p2_closing_parked_dirty_delegated_guest_requests_host_save_without_direct_overwrite() {
    let env = crate::test_env::TestEnv::new("multitab-p2-parked-guest-close");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("shared_dir");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let path = shared_dir.join("ledger.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(50.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();

    let mut host = app();
    host.app.my_name = "宿主".into();
    host.workspace.has_open_workbook = true;
    host.workspace.show_start = false;
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.try_auto_join();
    assert!(host.net.as_ref().is_some_and(|n| n.hosting));

    let mut win = app();
    win.app.my_name = "访客".into();
    win.workspace.has_open_workbook = true;
    win.workspace.show_start = false;
    win.wb = sheetcore::xlsx::load(&path).unwrap();
    win.try_auto_join();
    review_183_poll_until(
        &mut [&mut host, &mut win],
        8000,
        "guest auto-joins shared file",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert!(win.is_delegated_collab_client());

    // 访客改 A1=99 后停放 Tab 0 到后台
    win.sel = (0, 0);
    win.sel_end = (0, 0);
    win.begin_edit(Some("99".into()));
    assert!(win.commit_edit(None));
    review_183_poll_until(
        &mut [&mut host, &mut win],
        8000,
        "host receives A1=99 before Tab 0 parks",
        |p| p[0].wb.sheet(0).value(0, 0) == Value::Number(99.0),
    );
    // Even a queued manual request cannot give a parked guest ownership of the shared file.
    win.tasks.manual_save_queued = true;
    win.open_in_new_tab(PathBuf::new());
    assert_eq!(win.workspace.active_tab, 1);
    win.tick_autosave(None);
    assert!(parked(&win, 0).core.tasks.saving.is_none());
    assert!(parked(&win, 0).core.wb.dirty);

    // 关闭后台脏访客标签：必须委托给宿主保存，绝不直接起本地写盘覆写共享文件
    win.save_closing_document(0, false);
    assert!(
        parked(&win, 0).core.tasks.saving.is_none(),
        "后台委托访客关闭保存不得直接本地写盘覆盖原文件"
    );
    assert!(
        parked(&win, 0).state.collab.delegated_save_pending.is_some(),
        "后台委托访客关闭保存应发送 request_save 并挂起等待回执"
    );
    assert_eq!(
        sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
        Value::Number(50.0),
        "宿主尚未处理 SaveRequested 前，磁盘文件应仍为旧值"
    );

    // 宿主收到 SaveRequested 后落盘并广播 Saved，后台访客收到回执清脏
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        host.poll_net();
        host.poll_save();
        win.poll_net();
        if !parked(&win, 0).core.wb.dirty
            && parked(&win, 0).state.collab.delegated_save_pending.is_none()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!parked(&win, 0).core.wb.dirty);
    assert!(parked(&win, 0).state.collab.delegated_save_pending.is_none());
    assert_eq!(
        sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
        Value::Number(99.0)
    );

    win.force_close_tab(0);
    host.leave_session();
}

#[test]
fn multitab_p2_drop_cleans_locks_and_elections_for_active_and_parked_hosts() {
    let env = crate::test_env::TestEnv::new("multitab-p2-drop-cleanup");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let doc1 = env.path("host_one.xlsx");
    let doc2 = env.path("host_two.xlsx");
    sheetcore::xlsx::save_atomic(&doc1, &book(1.0)).unwrap();
    sheetcore::xlsx::save_atomic(&doc2, &book(2.0)).unwrap();

    {
        let mut win = app();
        win.workspace.has_open_workbook = true;
        win.workspace.show_start = false;
        win.wb = sheetcore::xlsx::load(&doc1).unwrap();
        win.start_host();
        assert!(session_lock::lock_path(&doc1).exists());

        win.open_in_new_tab(PathBuf::new());
        win.wb = sheetcore::xlsx::load(&doc2).unwrap();
        win.start_host();
        assert!(session_lock::lock_path(&doc2).exists());
        assert!(parked(&win, 0).core.net.as_ref().is_some_and(|n| n.hosting));
        assert!(win.net.as_ref().is_some_and(|n| n.hosting));
    }

    assert!(
        !session_lock::lock_path(&doc1).exists(),
        "整窗 Drop 必须清理后台宿主标签的 .lock"
    );
    assert!(
        !session_lock::elect_path(&doc1).exists(),
        "整窗 Drop 必须清理后台宿主标签的 .elect"
    );
    assert!(
        !session_lock::lock_path(&doc2).exists(),
        "整窗 Drop 必须清理活动宿主标签的 .lock"
    );
    assert!(
        !session_lock::elect_path(&doc2).exists(),
        "整窗 Drop 必须清理活动宿主标签的 .elect"
    );
}

#[test]
fn multitab_p2_parked_host_save_broadcasts_saved_receipt_clearing_delegated_guest_dirty() {
    let env = crate::test_env::TestEnv::new("multitab-p2-parked-host-saved-receipt");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("shared_receipt_dir");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let path = shared_dir.join("receipt.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(10.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();

    let mut host = app();
    host.app.my_name = "后台宿主".into();
    host.workspace.has_open_workbook = true;
    host.workspace.show_start = false;
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.try_auto_join();
    assert!(host.net.as_ref().is_some_and(|n| n.hosting));

    let mut guest = app();
    guest.app.my_name = "在线访客".into();
    guest.workspace.has_open_workbook = true;
    guest.workspace.show_start = false;
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.try_auto_join();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest joins shared host",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert!(guest.is_delegated_collab_client());

    // 将宿主标签 0 停放到后台（切到空白标签 1）
    host.open_in_new_tab(PathBuf::new());
    assert_eq!(host.workspace.active_tab, 1);
    assert!(parked(&host, 0).core.net.as_ref().is_some_and(|n| n.hosting));

    // 访客编辑并按 Ctrl+S 委托保存 -> 后台宿主落盘并通过 notify_saved_receipt 回执访客清脏
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.begin_edit(Some("321".into()));
    assert!(guest.commit_edit(None));
    assert!(guest.wb.dirty);
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "parked host receives guest edit",
        |p| parked(p[0], 0).core.wb.sheet(0).value(0, 0) == Value::Number(321.0),
    );
    guest.save(false);
    assert!(guest.doc.collab.delegated_save_pending.is_some());

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        if !guest.wb.dirty && guest.doc.collab.delegated_save_pending.is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !guest.wb.dirty && guest.doc.collab.delegated_save_pending.is_none(),
        "后台宿主保存完成后必须通过 notify_saved_receipt 通知访客清脏，status={}",
        guest.status
    );
    assert_eq!(
        sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
        Value::Number(321.0)
    );

    guest.leave_session();
    host.force_close_tab(0);
}

#[test]
fn failover_p1_shared_drive_graceful_close_multi_guest_fast_seamless_takeover() {
    let env = crate::test_env::TestEnv::new("failover-p1-graceful-multi");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("smb_graceful");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let path = shared_dir.join("report.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(100.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let ctx = egui::Context::default();

    let mut host_a = app();
    host_a.app.my_name = "宿主甲".into();
    host_a.workspace.has_open_workbook = true;
    host_a.workspace.show_start = false;
    host_a.wb = sheetcore::xlsx::load(&path).unwrap();
    host_a.try_auto_join();
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));
    let old_session = host_a.net.as_ref().unwrap().session_id.clone();

    let mut peer_b = app();
    peer_b.app.my_name = "成员乙".into();
    peer_b.workspace.has_open_workbook = true;
    peer_b.workspace.show_start = false;
    peer_b.wb = sheetcore::xlsx::load(&path).unwrap();
    peer_b.try_auto_join();

    let mut peer_c = app();
    peer_c.app.my_name = "成员丙".into();
    peer_c.workspace.has_open_workbook = true;
    peer_c.workspace.show_start = false;
    peer_c.wb = sheetcore::xlsx::load(&path).unwrap();
    peer_c.try_auto_join();

    review_183_poll_until(
        &mut [&mut host_a, &mut peer_b, &mut peer_c],
        8000,
        "both peers join shared host_a",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
        },
    );

    // 宿主正常关闭标签：必须先撤 .lock/.elect 再发 HostClosing
    let t0 = Instant::now();
    host_a.force_close_tab(0);
    assert!(
        !session_lock::lock_path(&path).exists() && !session_lock::elect_path(&path).exists(),
        "宿主正常关闭后必须立刻撤下 .lock 与 .elect"
    );

    // 乙、丙并发顺延：无需干等 3 秒定时器，毫秒级仅选出 1 位新宿主、另一位自动转连
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut failover_converged = false;
    while Instant::now() < deadline {
        peer_b.poll_net();
        peer_c.poll_net();
        peer_b.tick_session_monitor(&ctx);
        peer_c.tick_session_monitor(&ctx);
        let b_host_room = peer_b
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.as_str());
        let c_host_room = peer_c
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.as_str());
        let b_guest_room = (peer_b.net.as_ref().is_some_and(|n| !n.hosting)
            && peer_b.doc.collab.joined_doc
            && !peer_b.doc.collab.room_lost
            && !peer_b.doc.collab.in_snapshot)
            .then(|| peer_b.net.as_ref().map(|n| n.connected_room_id()))
            .flatten();
        let c_guest_room = (peer_c.net.as_ref().is_some_and(|n| !n.hosting)
            && peer_c.doc.collab.joined_doc
            && !peer_c.doc.collab.room_lost
            && !peer_c.doc.collab.in_snapshot)
            .then(|| peer_c.net.as_ref().map(|n| n.connected_room_id()))
            .flatten();
        let b_host_c_joined_new = b_host_room.is_some_and(|new_room| {
            c_host_room.is_none()
                && new_room != old_session.as_str()
                && c_guest_room.as_deref() == Some(new_room)
                && c_guest_room.as_deref() != Some(old_session.as_str())
        });
        let c_host_b_joined_new = c_host_room.is_some_and(|new_room| {
            b_host_room.is_none()
                && new_room != old_session.as_str()
                && b_guest_room.as_deref() == Some(new_room)
                && b_guest_room.as_deref() != Some(old_session.as_str())
        });
        if b_host_c_joined_new || c_host_b_joined_new {
            failover_converged = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let elapsed = t0.elapsed();
    let b_host = peer_b.net.as_ref().is_some_and(|n| n.hosting);
    let c_host = peer_c.net.as_ref().is_some_and(|n| n.hosting);
    assert!(
        b_host ^ c_host,
        "多成员并发顺延必须且仅选出 1 位新宿主 (b_host={b_host}, c_host={c_host}, elapsed={elapsed:?})"
    );
    assert!(
        failover_converged,
        "剩余成员必须在超时前切入新宿主房间而非停留在旧房间 (elapsed={elapsed:?}, old_session={old_session})"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "优雅关闭快速顺延应远快于旧 3s+ 轮询，实际耗时 {elapsed:?}"
    );
    let (new_host, remaining_guest) = if b_host {
        (&mut peer_b, &mut peer_c)
    } else {
        (&mut peer_c, &mut peer_b)
    };
    let new_session = new_host.net.as_ref().unwrap().session_id.clone();
    assert_ne!(new_session, old_session);
    assert_eq!(
        remaining_guest.net.as_ref().unwrap().connected_room_id(),
        new_session
    );
    assert!(
        !new_host
            .doc
            .load
            .notice
            .as_ref()
            .is_some_and(|n| n.tag == Some("collab_lost")),
        "成功接任后应清除断线提示横幅"
    );

    // 验证接任后双向实时协作立即生效
    new_host.sel = (0, 1);
    new_host.sel_end = (0, 1);
    new_host.begin_edit(Some("555".into()));
    assert!(new_host.commit_edit(None));
    review_183_poll_until(
        &mut [new_host, remaining_guest],
        6000,
        "new host edit syncs to remaining guest",
        |p| p[1].wb.sheet(0).value(0, 1) == Value::Number(555.0),
    );

    remaining_guest.leave_session();
    new_host.leave_session();
}

#[test]
fn failover_p1_shared_drive_parked_background_guest_takes_over_when_host_closes() {
    let env = crate::test_env::TestEnv::new("failover-p1-parked-guest");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("smb_parked");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let path = shared_dir.join("parked_failover.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(77.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let ctx = egui::Context::default();

    let mut host_a = app();
    host_a.app.my_name = "原宿主".into();
    host_a.workspace.has_open_workbook = true;
    host_a.workspace.show_start = false;
    host_a.wb = sheetcore::xlsx::load(&path).unwrap();
    host_a.try_auto_join();
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));
    let old_session = host_a.net.as_ref().unwrap().session_id.clone();

    let mut win_b = app();
    win_b.app.my_name = "后台接任者".into();
    win_b.workspace.has_open_workbook = true;
    win_b.workspace.show_start = false;
    win_b.wb = sheetcore::xlsx::load(&path).unwrap();
    win_b.try_auto_join();
    review_183_poll_until(
        &mut [&mut host_a, &mut win_b],
        8000,
        "win_b Tab 0 joins host_a",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );

    // 切到 Tab 1 并在 Tab 1 保持编辑态草稿，让协作标签 0 处于后台停放态
    win_b.open_in_new_tab(PathBuf::new());
    assert_eq!(win_b.workspace.active_tab, 1);
    win_b.begin_edit(Some("stay-safe".into()));

    // 原宿主正常退出 -> 后台停放的 Tab 0 自动无感顺延接任宿主，且不打断 Tab 1 编辑态
    host_a.leave_session();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        win_b.poll_net();
        win_b.tick_session_monitor(&ctx);
        if parked(&win_b, 0).core.net.as_ref().is_some_and(|n| n.hosting) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        parked(&win_b, 0).core.net.as_ref().is_some_and(|n| n.hosting),
        "后台停放标签页在宿主关闭后应自动接任新宿主"
    );
    assert_eq!(
        win_b.editing.as_ref().map(|e| e.buf.as_str()),
        Some("stay-safe"),
        "后台标签接任宿主不得打断当前活动标签的编辑态"
    );
    let new_lock = session_lock::read(&path).expect("后台接任宿主应写出新 .lock");
    assert_ne!(new_lock.session, old_session);

    // 新同事打开同一文件能直接加入后台 Tab 0 接任的新宿主
    let mut peer_c = app();
    peer_c.app.my_name = "新同事丙".into();
    peer_c.workspace.has_open_workbook = true;
    peer_c.workspace.show_start = false;
    peer_c.wb = sheetcore::xlsx::load(&path).unwrap();
    peer_c.try_auto_join();
    review_183_poll_until(
        &mut [&mut win_b, &mut peer_c],
        8000,
        "peer_c joins promoted parked host",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[1].wb.sheet(0).value(0, 0) == Value::Number(77.0)
        },
    );

    peer_c.leave_session();
    win_b.force_close_tab(0);
}

#[test]
fn failover_p1_shared_drive_host_crash_fresh_lock_fast_rst_takeover_without_20s_wait() {
    let env = crate::test_env::TestEnv::new("failover-p1-crash-rst");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("smb_crash");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let path = shared_dir.join("crash_fast.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(42.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let ctx = egui::Context::default();

    let mut host_a = app();
    host_a.app.my_name = "崩溃宿主".into();
    host_a.workspace.has_open_workbook = true;
    host_a.workspace.show_start = false;
    host_a.wb = sheetcore::xlsx::load(&path).unwrap();
    host_a.try_auto_join();
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));
    let old_session = host_a.net.as_ref().unwrap().session_id.clone();

    let mut guest_b = app();
    guest_b.app.my_name = "存活成员".into();
    guest_b.workspace.has_open_workbook = true;
    guest_b.workspace.show_start = false;
    guest_b.wb = sheetcore::xlsx::load(&path).unwrap();
    guest_b.try_auto_join();
    review_183_poll_until(
        &mut [&mut host_a, &mut guest_b],
        8000,
        "guest_b joins host_a",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );

    // 模拟宿主进程异常崩溃（TerminateProcess）：停掉测试宿主线程并关闭监听端口（产生 RST），
    // 同时保留崩溃瞬间仍在 20s 新鲜期内的 `.lock` 与 `.elect`（未发 HostClosing、未撤卡）
    let saved_lock_bytes = std::fs::read(session_lock::lock_path(&path)).unwrap();
    let saved_elect_bytes = std::fs::read(session_lock::elect_path(&path)).ok();
    host_a.stop_host_heartbeat();
    let dead_net = host_a.net.take().unwrap();
    dead_net.shutdown();
    drop(dead_net);
    session_lock::ensure_sidecar_dir(&path).unwrap();
    std::fs::write(session_lock::lock_path(&path), &saved_lock_bytes).unwrap();
    if let Some(bytes) = saved_elect_bytes {
        std::fs::write(session_lock::elect_path(&path), &bytes).unwrap();
    }
    let stale_lock = session_lock::read(&path).expect("崩溃后旧 .lock 应仍残留");
    assert_eq!(stale_lock.session, old_session);
    assert!(
        session_lock::is_fresh(&stale_lock),
        "前置条件：旧 .lock 仍处于 20s 新鲜期内"
    );

    // 存活成员通过快速 TCP RST 探活识别 Dead 并毫秒级原子抢主接任，绝不傻等 20s！
    let t0 = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        guest_b.poll_net();
        guest_b.tick_session_monitor(&ctx);
        if guest_b.net.as_ref().is_some_and(|n| n.hosting) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let elapsed = t0.elapsed();
    assert!(
        guest_b.net.as_ref().is_some_and(|n| n.hosting),
        "宿主异常崩溃后存活成员应快速接任，status={}",
        guest_b.status
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "崩溃接任应通过 RST 快速判死而非等待 20s，实际耗时 {elapsed:?}"
    );
    let new_lock = session_lock::read(&path).expect("接任宿主应写出新 .lock");
    assert_ne!(new_lock.session, old_session);
    assert_eq!(guest_b.wb.sheet(0).value(0, 0), Value::Number(42.0));

    guest_b.leave_session();
}

#[test]
fn failover_p1_local_non_shared_file_host_close_does_not_auto_promote() {
    let env = crate::test_env::TestEnv::new("failover-p1-local-no-promote");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let local_dir = env.path("private_local_dir");
    std::fs::create_dir_all(&local_dir).unwrap();
    let local_path = local_dir.join("private_local.xlsx");
    sheetcore::xlsx::save_atomic(&local_path, &book(12.0)).unwrap();
    assert!(!session_lock::is_network_path(&local_path));
    let ctx = egui::Context::default();

    let mut host_a = app();
    host_a.app.my_name = "本机宿主".into();
    host_a.workspace.has_open_workbook = true;
    host_a.workspace.show_start = false;
    host_a.wb = sheetcore::xlsx::load(&local_path).unwrap();
    host_a.start_host();
    let (addr, secret) = host_a.active_share_addr_and_secret();
    let link = session_lock::format_share_link(addr.as_deref().unwrap(), &secret);

    // 访客 1：通过邀请链接加入（无本地路径）
    let mut guest_invite = app();
    guest_invite.workspace.has_open_workbook = true;
    guest_invite.workspace.show_start = false;
    guest_invite.dialogs.collab_chart_app.join_addr = link;
    guest_invite.join_shared();

    // 访客 2：同机本地非共享目录打开文件并加入
    let mut guest_local_path = app();
    guest_local_path.workspace.has_open_workbook = true;
    guest_local_path.workspace.show_start = false;
    guest_local_path.wb = sheetcore::xlsx::load(&local_path).unwrap();
    guest_local_path.try_auto_join();

    review_183_poll_until(
        &mut [&mut host_a, &mut guest_invite, &mut guest_local_path],
        8000,
        "both guests join local host",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
        },
    );

    // 本机宿主关闭共享：两个访客都收到 HostClosing 进入 room_lost，但绝不自动接任宿主！
    host_a.leave_session();
    let deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < deadline {
        guest_invite.poll_net();
        guest_local_path.poll_net();
        guest_invite.tick_session_monitor(&ctx);
        guest_local_path.tick_session_monitor(&ctx);
        std::thread::sleep(Duration::from_millis(15));
    }

    for (label, g) in [
        ("invite guest", &guest_invite),
        ("local-path guest", &guest_local_path),
    ] {
        assert!(g.doc.collab.room_lost, "{label} 应进入 room_lost");
        assert!(
            g.doc.collab.host_closed_gracefully,
            "{label} 应记录 host_closed_gracefully"
        );
        assert!(
            !g.net.as_ref().is_some_and(|n| n.hosting),
            "{label} 本机非共享目录文件关闭后绝不得自动接任宿主"
        );
        assert_eq!(g.wb.sheet(0).value(0, 0), Value::Number(12.0));
        assert_eq!(
            g.doc.load.notice.as_ref().map(|n| n.title.as_str()),
            Some("主持人已关闭共享")
        );
    }
    assert!(
        !session_lock::lock_path(&local_path).exists(),
        "本机非共享文件宿主关闭后磁盘不应出现新的 .lock"
    );

    guest_invite.leave_session();
    guest_local_path.leave_session();
}

#[test]
fn failover_p1_firewalled_timeout_fresh_host_does_not_split_brain() {
    let env = crate::test_env::TestEnv::new("failover-p1-fw-no-split");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_dir = env.path("smb_fw_failover");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let path = shared_dir.join("fw_no_split.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book(88.0)).unwrap();
    session_lock::set_dir_marked_shared(&path, true).unwrap();
    let ctx = egui::Context::default();

    let mut host_a = app();
    host_a.workspace.has_open_workbook = true;
    host_a.workspace.show_start = false;
    host_a.wb = sheetcore::xlsx::load(&path).unwrap();
    host_a.try_auto_join();
    let old_session = host_a.net.as_ref().unwrap().session_id.clone();

    let mut guest_b = app();
    guest_b.workspace.has_open_workbook = true;
    guest_b.workspace.show_start = false;
    guest_b.wb = sheetcore::xlsx::load(&path).unwrap();
    guest_b.try_auto_join();
    review_183_poll_until(
        &mut [&mut host_a, &mut guest_b],
        8000,
        "guest_b joins host_a before firewall partition",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );

    // 模拟防火墙/网络分区：旧宿主连接瞬断（无 HostClosing），而磁盘 .lock 仍是新鲜的不可达超时地址（240.0.0.1，无 RST）
    host_a.stop_host_heartbeat();
    let now_s = session_lock::now_secs();
    let now_m = session_lock::now_ms();
    let fw_lock = format!(
        "version=2\nfile=fw_no_split.xlsx\nhost=240.0.0.1:7878\nhosts=240.0.0.1:7878\nuser=防火墙宿主\nmachine=FW-HOST\npid=9999\nbeat={now_s}\nsession={old_session}\nstarted_ms={now_m}\nsecret=fwsec\npeers=2\n"
    );
    let fw_elect = format!(
        "machine=FW-HOST\npid=9999\nbeat={now_s}\nsession={old_session}\n"
    );
    // 心跳恰好在撤卡时停止，最后一份卡片和空目录可能都已经被清理。
    session_lock::ensure_sidecar_dir(&path).unwrap();
    std::fs::write(session_lock::lock_path(&path), fw_lock).unwrap();
    std::fs::write(session_lock::elect_path(&path), fw_elect).unwrap();

    // 访客侧仅发生底层 TCP 断线（Disconnected，非 HostClosing）
    guest_b.net.as_ref().unwrap().disconnect_socket_for_test();
    review_183_poll_until(
        &mut [&mut guest_b],
        4000,
        "guest_b enters room_lost on partition",
        |p| p[0].doc.collab.room_lost,
    );
    assert!(!guest_b.doc.collab.host_closed_gracefully);

    // 驱动 SessionMonitor 探测：面对 UnreachableButFresh（无 RST、无 HostClosing），严禁脑裂抢主！
    let deadline = Instant::now() + Duration::from_millis(1800);
    while Instant::now() < deadline {
        guest_b.poll_net();
        guest_b.tick_session_monitor(&ctx);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !guest_b.net.as_ref().is_some_and(|n| n.hosting),
        "防火墙超时新鲜卡片（无 RST、无 HostClosing）下绝不得抢主脑裂"
    );
    assert_eq!(
        session_lock::read(&path).unwrap().session,
        old_session,
        "原防火墙宿主的 .lock 不得被覆盖"
    );

    guest_b.leave_session();
    host_a.leave_session();
}

#[test]
fn multitab_p2_parked_pending_home_join_denied_or_disconnected_never_panics_or_hijacks_active_tab() {
    let env = crate::test_env::TestEnv::new("multitab-p2-parked-home-join-guard");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let doc_a = env.path("active_doc.xlsx");
    sheetcore::xlsx::save_atomic(&doc_a, &book(123.0)).unwrap();

    let mut win = app();
    win.workspace.has_open_workbook = true;
    win.workspace.show_start = false;
    win.wb = sheetcore::xlsx::load(&doc_a).unwrap();
    let uid_a = win.doc_uid;

    // 1) 从首页发起新标签加入后在握手前切回标签 A：park_current_inner 必须清掉归属标签 B 的 pending_home_join_doc
    win.open_in_new_tab(PathBuf::new());
    let uid_b = win.doc_uid;
    assert_ne!(uid_a, uid_b);
    win.workspace.pending_home_join_doc = Some((uid_b, true, true));
    win.switch_tab(0);
    assert_eq!(win.doc_uid, uid_a);
    assert!(
        win.workspace.pending_home_join_doc.is_none(),
        "切走停放首页加入标签后，park_current_inner 必须清理其 pending_home_join_doc"
    );

    // 2) 纵深防御：即使后台停放标签 B 在 pending_home_join_doc 仍指向自身时收到 Denied / Disconnected / Welcome，
    //    后台轮询绝不得越界 panic、不得误关活动标签 A，也不得将前台拉回首页或改写 has_open_workbook
    for case in ["denied", "disconnected", "welcome"] {
        let (fake_net, _addr) = net::host_for_test(9, "占位", "remote.xlsx", "pw");
        match case {
            "denied" => fake_net.inject_event_for_test(net::NetEvent::Denied("口令错误".into())),
            "disconnected" => {
                fake_net.inject_event_for_test(net::NetEvent::Disconnected("连接中断".into()))
            }
            "welcome" => fake_net.inject_event_for_test(net::NetEvent::Welcome {
                room_id: fake_net.connected_room_id(),
                peers: vec![(9, "占位".into(), 0)],
                delta_sync: false,
                clock: 1,
            }),
            _ => unreachable!(),
        }
        if let TabSlot::Parked(doc_b) = &mut win.workspace.tabs[1] {
            doc_b.core.net = Some(fake_net);
            doc_b.state.collab.joined_doc = false;
        }
        win.workspace.pending_home_join_doc = Some((uid_b, true, true));
        win.workspace.show_start = false;
        win.workspace.has_open_workbook = true;
        win.dialogs.collab_chart_app.members_open = false;

        win.poll_net();

        assert_eq!(
            win.workspace.tabs.len(),
            2,
            "case={case}: 后台标签事件不得误关活动标签或改变 tabs 数量"
        );
        assert_eq!(win.workspace.active_tab, 0);
        assert_eq!(win.doc_uid, uid_a);
        assert_eq!(win.wb.sheet(0).value(0, 0), Value::Number(123.0));
        assert!(
            !win.workspace.show_start && win.workspace.has_open_workbook,
            "case={case}: 后台标签事件不得篡改前台 show_start/has_open_workbook"
        );
        assert!(
            !win.dialogs.collab_chart_app.members_open,
            "case={case}: 后台标签事件不得强行打开前台协作面板"
        );
        assert!(
            win.workspace.pending_home_join_doc.is_none(),
            "case={case}: 后台轮询后应清理陈旧 pending_home_join_doc"
        );
    }

    win.force_close_tab(1);
}

#[test]
fn multitab_p2_parked_coord_epoch_and_snapshot_shield_active_pivot_sidebar_caches_and_drags() {
    let env = crate::test_env::TestEnv::new("multitab-p2-parked-ui-shield");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let doc_a = env.path("parked_host_shield.xlsx");
    let doc_b = env.path("active_pivot_doc.xlsx");
    let mut wb_a = book(10.0);
    wb_a.sheets.push(sheetcore::Sheet::new("Sheet2"));
    sheetcore::xlsx::save_atomic(&doc_a, &wb_a).unwrap();
    sheetcore::xlsx::save_atomic(&doc_b, &book(200.0)).unwrap();

    let mut win = app();
    win.workspace.has_open_workbook = true;
    win.workspace.show_start = false;
    win.wb = sheetcore::xlsx::load(&doc_a).unwrap();
    win.start_host();
    let (addr_a, secret_a) = win.active_share_addr_and_secret();
    let link_a = session_lock::format_share_link(addr_a.as_deref().unwrap(), &secret_a);

    let mut guest_a = app();
    guest_a.workspace.has_open_workbook = true;
    guest_a.workspace.show_start = false;
    guest_a.dialogs.collab_chart_app.join_addr = link_a;
    guest_a.join_shared();
    review_183_poll_until(
        &mut [&mut win, &mut guest_a],
        8000,
        "guest_a joins Tab 0",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );

    // 切到活动标签 B，并布置透视表侧边栏、渲染缓存、DV/导航弹层与正在进行的列宽拖拽
    win.open_in_new_tab(PathBuf::new());
    win.wb = sheetcore::xlsx::load(&doc_b).unwrap();
    assert_eq!(win.workspace.active_tab, 1);

    win.open_non_ai_sidebar(app_state::RightSidebarSlot::PivotFields);
    win.pivot_ui.active_pivot_id = Some(42);
    win.pivot_ui.field_search = "销售额".into();
    win.caches.cf_stats_gen = 7;
    win.caches.invalid_gen = 7;
    win.caches.cf_cache = Some((
        (0, 0, 0, 0, None, 0, None, 0, 0, (0, None), (0, None)),
        std::sync::Arc::new(HashMap::new()),
        std::collections::HashSet::new(),
    ));
    win.interaction.dv_open = Some((2, 3));
    win.interaction.nav_rect = Some((1, 1, 4, 4));
    win.interaction.col_drag = Some(crate::AxisDrag {
        targets: std::sync::Arc::from([(0u32, 80.0f32)]),
        anchor: 0,
        start_pos: 0.0,
        start_size: 80.0,
        preview: None,
        unhiding: false,
    });

    // 1) 远端结构改动推高后台 Tab 0 的 coord_epoch -> 触发 sync_coord_epoch_side_effects / invalidate_render_and_layout_caches / clear_transient_pivot_popups
    let before_epoch = parked(&win, 0).core.wb.coord_epoch();
    guest_a.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    review_183_poll_until(
        &mut [&mut win, &mut guest_a],
        8000,
        "parked Tab 0 applies structural row insert advancing coord_epoch",
        |p| parked(p[0], 0).core.wb.sheet(0).value(1, 0) == Value::Number(10.0),
    );
    // 同步推进后台 Tab 0 的 coord_epoch 副作用并模拟后台 SnapshotDone/SheetTabSync::Visibility 调用 load_sheet_view(1)
    let parked_epoch_after = parked(&win, 0).core.wb.coord_epoch();
    assert!(parked_epoch_after > before_epoch);
    let _ = win.with_parked_doc_shielded(0, |app| {
        app.sync_coord_epoch_side_effects();
        app.invalidate_render_and_layout_caches();
        app.clear_transient_pivot_popups();
        app.load_sheet_view(1);
    });

    // 校验后台 Tab 0 自身已同步 coord_epoch 且切到了 Sheet2
    assert_eq!(
        parked(&win, 0).state.calc.last_seen_coord_epoch,
        parked_epoch_after
    );
    assert_eq!(parked(&win, 0).core.sheet_idx, 1);

    // 校验活动 Tab 1 的透视表侧边栏、渲染缓存、DV/导航弹层与列宽拖拽毫发无损
    assert!(
        win.is_non_ai_sidebar_open(app_state::RightSidebarSlot::PivotFields),
        "后台轮询不得关闭活动标签透视表侧边栏"
    );
    assert_eq!(
        win.pivot_ui.active_pivot_id,
        Some(42),
        "后台轮询不得清空活动标签 active_pivot_id"
    );
    assert_eq!(win.pivot_ui.field_search, "销售额");
    assert_eq!(win.caches.cf_stats_gen, 7);
    assert_eq!(win.caches.invalid_gen, 7);
    assert!(
        win.caches.cf_cache.is_some(),
        "后台轮询不得清空活动标签 cf_cache"
    );
    assert_eq!(
        win.interaction.dv_open,
        Some((2, 3)),
        "后台 load_sheet_view 不得清空活动标签 dv_open"
    );
    assert_eq!(
        win.interaction.nav_rect,
        Some((1, 1, 4, 4)),
        "后台 load_sheet_view 不得清空活动标签 nav_rect"
    );
    assert!(
        win.interaction.col_drag.is_some(),
        "后台 load_sheet_view 不得中断活动标签进行中的列宽拖拽"
    );

    guest_a.leave_session();
    win.force_close_tab(0);
}

#[test]
fn closing_tab_with_studio_pending_undo_does_not_contaminate_new_blank_workbook() {
    use crate::app_state::{CanvasFocus, RightSidebarSlot};

    let _env = crate::test_env::TestEnv::new("close-tab-studio-pending-undo");

    // 1) 文档 A 处于 ChartStudio 滑块拖动中（持有 chart_studio.pending_undo），
    //    关闭唯一标签替换为空白工作簿 B 时不得把旧图表快照误提交进 B 的撤销栈或置脏 B。
    let mut app_chart = app();
    app_chart.workspace.has_open_workbook = true;
    app_chart.workspace.show_start = false;
    let mut ch = sheetcore::charts::Chart::default();
    ch.title = "旧文档利润趋势".into();
    app_chart.wb.sheet_mut(0).charts.push(ch);
    let before_charts = app_chart.wb.sheet(0).charts.clone();
    app_chart.set_canvas_focus(CanvasFocus::Chart(0));
    app_chart.open_non_ai_sidebar(RightSidebarSlot::ChartStudio);
    app_chart.chart_studio.pending_undo =
        Some((0, "调整图表样式".into(), before_charts));

    app_chart.force_close_tab(0);
    assert!(
        !app_chart.wb.dirty,
        "关闭含 ChartStudio pending_undo 的唯一标签后，新空白工作簿绝不能被置脏"
    );
    assert_eq!(
        app_chart.undo.depth(),
        (0, 0),
        "关闭含 ChartStudio pending_undo 的唯一标签后，新空白工作簿撤销栈必须为空"
    );
    assert_eq!(app_chart.active_non_ai_sidebar(), None);
    assert_eq!(app_chart.canvas_focus(), &CanvasFocus::Grid);
    assert!(app_chart.chart_studio.pending_undo.is_none());
    assert!(app_chart.wb.sheet(0).charts.is_empty());
    assert!(
        !app_chart.apply_undo(false),
        "在新空白工作簿按 Ctrl+Z 不得恢复已关闭旧文档的图表"
    );
    assert!(app_chart.wb.sheet(0).charts.is_empty());

    // 2) 文档 A 处于 ShapeStudio 滑块拖动中（持有 shape_studio_pending_undo），
    //    执行 close_tab 与 new_from_template 均不得污染新工作簿的撤销栈与对象列表。
    let mut app_shape = app();
    app_shape.workspace.has_open_workbook = true;
    app_shape.workspace.show_start = false;
    app_shape.tb_create_kind(40.0, 40.0, 120.0, 48.0, sheetcore::textbox::ShapeKind::Rect);
    let before_shapes = app_shape.wb.sheet(0).textboxes.clone();
    app_shape.set_canvas_focus(CanvasFocus::shape_single(0));
    app_shape.open_non_ai_sidebar(RightSidebarSlot::ShapeStudio);
    app_shape.dialogs.collab_chart_app.shape_studio_pending_undo =
        Some((0, "调整形状圆角".into(), before_shapes));

    app_shape.force_close_tab(0);
    assert!(
        !app_shape.wb.dirty,
        "关闭含 ShapeStudio pending_undo 的唯一标签后，新空白工作簿绝不能被置脏"
    );
    assert_eq!(
        app_shape.undo.depth(),
        (0, 0),
        "关闭含 ShapeStudio pending_undo 的唯一标签后，新空白工作簿撤销栈必须为空"
    );
    assert_eq!(app_shape.active_non_ai_sidebar(), None);
    assert_eq!(app_shape.canvas_focus(), &CanvasFocus::Grid);
    assert!(app_shape.dialogs.collab_chart_app.shape_studio_pending_undo.is_none());
    assert!(app_shape.wb.sheet(0).textboxes.is_empty());
    assert!(
        !app_shape.apply_undo(false),
        "在新空白工作簿按 Ctrl+Z 不得恢复已关闭旧文档的形状"
    );
    assert!(app_shape.wb.sheet(0).textboxes.is_empty());

    // 3) 通过 new_from_template(0) 替换工作簿也同样必须零污染
    app_shape.workspace.has_open_workbook = true;
    app_shape.workspace.show_start = false;
    app_shape.tb_create_kind(20.0, 20.0, 90.0, 36.0, sheetcore::textbox::ShapeKind::Ellipse);
    let before_shapes2 = app_shape.wb.sheet(0).textboxes.clone();
    app_shape.set_canvas_focus(CanvasFocus::shape_single(0));
    app_shape.open_non_ai_sidebar(RightSidebarSlot::ShapeStudio);
    app_shape.dialogs.collab_chart_app.shape_studio_pending_undo =
        Some((0, "调整形状边框".into(), before_shapes2));

    app_shape.create_from_template(0);
    assert!(!app_shape.wb.dirty);
    assert_eq!(app_shape.undo.depth(), (0, 0));
    assert_eq!(app_shape.active_non_ai_sidebar(), None);
    assert_eq!(app_shape.canvas_focus(), &CanvasFocus::Grid);
    assert!(app_shape.dialogs.collab_chart_app.shape_studio_pending_undo.is_none());
    assert!(app_shape.wb.sheet(0).textboxes.is_empty());
}

#[test]
fn parked_calculation_survives_unrelated_switch_but_not_replacement() {
    let _env = crate::test_env::TestEnv::new("parked-calculation-epoch");
    let mut app = app();
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    put(&mut app.wb, 41.0);
    app.wb.sheets[0].set(0, 1, Cell {
        value: Value::Empty, formula: Some("=A1+1".into()),
    });
    let uid = app.doc_uid;
    app.open_in_new_tab(PathBuf::new());
    let ctx = egui::Context::default();
    let _ = app.with_parked_doc_shielded(0, |owner| {
        owner.tasks.needs_full = true;
        owner.start_silent_recalc(&ctx);
        assert!(owner.doc.calc.bg_recalc_rx.is_some());
    });
    put(&mut app.wb, 7.0);
    app.open_in_new_tab(PathBuf::new());
    app.switch_tab(0);
    assert_eq!(app.doc_uid, uid);
    let drain = |app: &mut SheetApp| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.doc.calc.bg_recalc_rx.is_some() && Instant::now() < deadline {
            app.poll_silent_recalc();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.doc.calc.bg_recalc_rx.is_none());
    };
    drain(&mut app);
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(42.0));
    assert!(!app.tasks.recalc_pending());

    // The same tab's actual reload still changes its calculation epoch.
    put(&mut app.wb, 99.0);
    app.tasks.needs_full = true;
    crate::recalc_sched::spawn_silent_recalc_worker(&mut *app, Some(ctx));
    assert!(app.doc.calc.bg_recalc_rx.is_some());
    app.workspace.wb_epoch += 1;
    drain(&mut app);
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(42.0));
}

#[test]
fn close_tab_and_window_with_nan_chart_converge_in_single_save() {
    let env = crate::test_env::TestEnv::new("close-nan-chart-single-save");
    let path = env.path("nan-chart.xlsx");

    // Seed an OOXML workbook containing text + blank + numeric columns (causes f64::NAN in Series.vals).
    let mut seed = Workbook::new_blank();
    seed.sheets[0].name = "检查点".into();
    for (col, hdr) in ["序号", "检查说明", "数值A", "数值B", "判定"].iter().enumerate() {
        seed.sheets[0].set(0, col as u32, Cell { value: Value::Text((*hdr).into()), formula: None });
    }
    for row in 1..=6u32 {
        seed.sheets[0].set(row, 0, Cell { value: Value::Number(f64::from(row)), formula: None });
        seed.sheets[0].set(row, 1, Cell { value: Value::Text(format!("条目{row}").into()), formula: None });
        seed.sheets[0].set(row, 2, Cell { value: Value::Number(f64::from(row) * 12.0), formula: None });
        if row % 2 == 0 {
            seed.sheets[0].set(row, 3, Cell { value: Value::Number(f64::from(row) * 3.5), formula: None });
        }
        seed.sheets[0].set(row, 4, Cell { value: Value::Text("通过".into()), formula: None });
    }
    sheetcore::xlsx::save_atomic(&path, &seed).unwrap();

    // Case A: Tab close with a newly inserted NaN-bearing Combo chart converges in exactly 1 save.
    let initial = document_tasks::save_dispatches_for_test();
    let save_starts = || document_tasks::save_dispatches_for_test() - initial;
    let mut app_tab = app();
    app_tab.app.autosave = false;
    app_tab.wb = sheetcore::xlsx::load(&path).unwrap();
    app_tab.workspace.has_open_workbook = true;
    let mut chart_a = sheetcore::chart_write::chart_from_selection(
        &app_tab.wb.sheets[0],
        &app_tab.wb.sheets[0].name,
        (0, 0, 6, 4),
        "双轴组合图A",
        sheetcore::charts::ChartKind::Combo,
    );
    sheetcore::charts::refresh_chart_from_sheets(
        &mut chart_a,
        &app_tab.wb.sheets,
        0,
        Some(&app_tab.wb.styles),
        app_tab.wb.date_system,
    );
    assert!(
        chart_a.series.iter().any(|s| s.vals.iter().any(|v| v.is_nan())),
        "chart created from mixed text/blank range must contain f64::NAN slots"
    );
    app_tab.wb.sheets[0].charts.push(chart_a);
    app_tab.wb.sheets[0].charts_dirty = true;
    app_tab.wb.dirty = true;

    app_tab.request_close_tab(0);
    assert_eq!(app_tab.workspace.tab_close_confirm, Some(app_tab.doc_uid));
    let ctx = egui::Context::default();
    let enter = egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    };
    let _ = ctx.run(enter, |ctx| app_tab.tab_close_confirm_dialog(ctx));
    assert!(app_tab.has_pending_save(), "confirming Save should start background save");

    let deadline = Instant::now() + Duration::from_secs(15);
    while app_tab.workspace.has_open_workbook && Instant::now() < deadline {
        app_tab.poll_save();
        app_tab.advance_save_and_exit(&ctx);
        assert!(save_starts() <= 2, "tab close must not enter an infinite save loop");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app_tab.workspace.has_open_workbook, "tab must close cleanly after saving NaN chart");
    assert_eq!(save_starts(), 1, "NaN chart tab close must converge in exactly 1 save");
    assert!(app_tab.workspace.close_save_error.is_none());
    let reloaded_a = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reloaded_a.sheets[0].charts.len(), 1);

    // Case B: Window close with a second NaN-bearing chart converges in 1 save and emits ViewportCommand::Close.
    let initial = document_tasks::save_dispatches_for_test();
    let win_save_starts = || document_tasks::save_dispatches_for_test() - initial;
    let mut app_win = app();
    app_win.app.autosave = false;
    app_win.wb = reloaded_a;
    app_win.workspace.has_open_workbook = true;
    let mut chart_b = sheetcore::chart_write::chart_from_selection(
        &app_win.wb.sheets[0],
        &app_win.wb.sheets[0].name,
        (0, 0, 6, 4),
        "双轴组合图B",
        sheetcore::charts::ChartKind::Combo,
    );
    sheetcore::charts::refresh_chart_from_sheets(
        &mut chart_b,
        &app_win.wb.sheets,
        0,
        Some(&app_win.wb.styles),
        app_win.wb.date_system,
    );
    app_win.wb.sheets[0].charts.push(chart_b);
    app_win.wb.sheets[0].charts_dirty = true;
    app_win.wb.dirty = true;

    let mut close_raw = egui::RawInput::default();
    close_raw
        .viewports
        .get_mut(&egui::ViewportId::ROOT)
        .unwrap()
        .events
        .push(egui::ViewportEvent::Close);
    let _ = ctx.run(close_raw, |ctx| {
        app_win.commit_edit_before_close(ctx);
        app_win.advance_save_and_exit(ctx);
    });
    assert_eq!(app_win.workspace.tab_close_confirm, Some(app_win.doc_uid));
    let enter_win = egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    };
    let _ = ctx.run(enter_win, |ctx| app_win.tab_close_confirm_dialog(ctx));
    assert!(app_win.has_pending_save());

    let mut closed = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !closed && Instant::now() < deadline {
        app_win.poll_save();
        let frame = ctx.run(Default::default(), |ctx| app_win.advance_save_and_exit(ctx));
        closed = frame.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::Close);
        assert!(win_save_starts() <= 2, "window close must not enter an infinite save loop");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(closed, "window close must emit ViewportCommand::Close after saving NaN chart");
    assert_eq!(win_save_starts(), 1, "NaN chart window close must converge in exactly 1 save");
    assert!(!app_win.wb.dirty);
    assert!(!app_win.wb.sheets[0].charts_dirty);
    assert!(app_win.workspace.close_save_error.is_none());
    let reloaded_b = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reloaded_b.sheets[0].charts.len(), 2);
}

#[test]
fn close_save_non_convergence_circuit_breaker_halts_active_and_parked_loops() {
    let env = crate::test_env::TestEnv::new("close-save-circuit-breaker");
    let ctx = egui::Context::default();

    // Case A: Active tab close with zero edits and unchanged doc_gen -> trips immediately on 1st save.
    let path_a = env.path("active-stall.xlsx");
    let mut app_a = app();
    app_a.app.autosave = false;
    app_a.wb = book(10.0);
    app_a.wb.path = Some(path_a.clone());
    app_a.workspace.has_open_workbook = true;
    let stale_receipt_a = sheetcore::xlsx::save_atomic_with_receipt(&path_a, &app_a.wb).unwrap();
    let uid_a = app_a.doc_uid;
    assert!(!app_a.pivot_auto_refresh_blocked());
    // Inject live chart mismatch against `stale_receipt_a`, while simulating clean in-flight save.
    app_a.wb.sheets[0].charts.push(sheetcore::charts::Chart::default());
    app_a.wb.sheets[0].charts_dirty = true;
    let tx_a = delayed_save(&mut app_a, path_a.to_str().unwrap());
    app_a.tasks.set_save_start_generation_for_test(Some(app_a.doc_gen));
    app_a.request_close_tab(0);
    assert!(app_a.workspace.pending_tab_closes.contains(&uid_a));
    assert!(app_a.pivot_auto_refresh_blocked(), "closing tab must block automatic pivot refresh");

    tx_a.send(Ok((stale_receipt_a, None, Duration::ZERO))).unwrap();
    app_a.poll_save();
    app_a.advance_save_and_exit(&ctx);

    assert_eq!(app_a.workspace.tab_close_confirm, Some(uid_a), "circuit breaker must pause close on 1st stall");
    let err_a = app_a.workspace.close_save_error.as_deref().unwrap_or("");
    assert!(err_a.contains("未能消除未保存标记") && err_a.contains("charts"), "unexpected diagnostic: {err_a}");
    assert!(app_a.workspace.pending_tab_closes.is_empty());
    assert!(!app_a.has_pending_save(), "must not start a 2nd save after tripping circuit breaker");
    assert!(
        app_a.doc.load.notice.as_ref().is_some_and(|n| n.tag == Some("save_converge_err")),
        "must surface save_converge_err notice banner"
    );

    // Case B: Window close where doc_gen advanced during 1st save (simulating clean bg_recalc adoption)
    // allows 1 legitimate retry, then trips on the 2nd non-converging save.
    let path_b = env.path("win-stall.xlsx");
    let mut app_b = app();
    app_b.app.autosave = false;
    app_b.wb = book(10.0);
    app_b.wb.path = Some(path_b.clone());
    app_b.workspace.has_open_workbook = true;
    let stale_receipt_b1 = sheetcore::xlsx::save_atomic_with_receipt(&path_b, &app_b.wb).unwrap();
    let stale_receipt_b2 = sheetcore::xlsx::save_atomic_with_receipt(&path_b, &app_b.wb).unwrap();
    let uid_b = app_b.doc_uid;
    app_b.wb.sheets[0].charts.push(sheetcore::charts::Chart::default());
    app_b.wb.sheets[0].charts_dirty = true;
    app_b.workspace.save_all_before_exit = true;
    assert!(app_b.pivot_auto_refresh_blocked(), "exiting window must block automatic pivot refresh");

    let tx_b1 = delayed_save(&mut app_b, path_b.to_str().unwrap());
    app_b.tasks.set_save_start_generation_for_test(Some(app_b.doc_gen));
    app_b.doc_gen = app_b.doc_gen.wrapping_add(1); // clean gen advance during save 1
    tx_b1.send(Ok((stale_receipt_b1, None, Duration::ZERO))).unwrap();
    app_b.poll_save();
    assert_eq!(app_b.tasks.close_save_stall_count, 1, "1st stall after gen bump allows 1 retry");
    assert!(app_b.workspace.tab_close_confirm.is_none());
    assert!(app_b.workspace.save_all_before_exit);

    let tx_b2 = delayed_save(&mut app_b, path_b.to_str().unwrap());
    app_b.tasks.set_save_start_generation_for_test(Some(app_b.doc_gen));
    app_b.doc_gen = app_b.doc_gen.wrapping_add(1); // even with another clean gen bump, 2nd stall trips
    tx_b2.send(Ok((stale_receipt_b2, None, Duration::ZERO))).unwrap();
    app_b.poll_save();
    app_b.advance_save_and_exit(&ctx);
    assert_eq!(app_b.workspace.tab_close_confirm, Some(uid_b), "2nd consecutive stall must trip circuit breaker");
    assert!(!app_b.workspace.save_all_before_exit);
    assert!(!app_b.has_pending_save());
    assert_eq!(app_b.tasks.close_save_stall_count, 0);

    // Case C: Parked tab non-convergence during window close pauses close on the parked tab.
    let path_c = env.path("parked-stall.xlsx");
    let mut app_c = app();
    app_c.app.autosave = false;
    app_c.wb = book(10.0);
    app_c.wb.path = Some(path_c.clone());
    app_c.workspace.has_open_workbook = true;
    let stale_receipt_c = sheetcore::xlsx::save_atomic_with_receipt(&path_c, &app_c.wb).unwrap();
    let parked_uid = app_c.doc_uid;
    app_c.wb.sheets[0].charts.push(sheetcore::charts::Chart::default());
    app_c.wb.sheets[0].charts_dirty = true;
    let tx_parked = delayed_save(&mut app_c, path_c.to_str().unwrap());
    app_c.tasks.set_save_start_generation_for_test(Some(app_c.doc_gen));
    // Park tab 0 by opening a clean tab 1.
    app_c.open_in_new_tab(PathBuf::new());
    assert_ne!(app_c.doc_uid, parked_uid);
    app_c.workspace.save_all_before_exit = true;

    tx_parked.send(Ok((stale_receipt_c, None, Duration::ZERO))).unwrap();
    app_c.poll_save();
    app_c.advance_save_and_exit(&ctx);

    assert_eq!(app_c.workspace.tab_close_confirm, Some(parked_uid), "parked tab stall must pause close on parked uid");
    assert!(!app_c.workspace.save_all_before_exit);
    assert!(!app_c.has_pending_save());
    assert!(
        app_c.workspace.close_save_error.as_deref().is_some_and(|s| s.contains("未能消除未保存标记") && s.contains("charts")),
        "parked close_save_error={:?}",
        app_c.workspace.close_save_error
    );
}

#[test]
fn ocr_c1_open_base_hash_matches_bound_digest_plain_encrypted_and_xls() {
    let env = crate::test_env::TestEnv::new("ocr-c1-open-base-hash");

    // 1. Plain OOXML open derives `wb_base_hash` from the workbook's bound digest.
    let plain_path = env.path("plain.xlsx");
    sheetcore::xlsx::save_atomic(&plain_path, &book(11.0)).unwrap();
    let expected_plain = session_lock::file_base_hash(&plain_path);
    let mut app_plain = app();
    app_plain.open_path(plain_path.clone());
    let deadline = Instant::now() + Duration::from_secs(10);
    while app_plain.tasks.open_rx.is_some() && Instant::now() < deadline {
        app_plain.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app_plain.wb.load_incomplete);
    assert_eq!(app_plain.doc.collab.wb_base_hash, expected_plain);
    assert_eq!(
        app_plain
            .wb
            .shared_disk_digest_for_current_path()
            .map(hex::encode)
            .as_deref(),
        Some(expected_plain.as_str())
    );
    assert!(app_plain.tasks.base_hash_rx.is_none());

    // 2. Password-encrypted open derives `wb_base_hash` from `wb`'s bound encrypted digest
    //    without issuing a second independent disk read.
    let enc_path = env.path("encrypted.xlsx");
    let mut enc_wb = book(22.0);
    enc_wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new("secret123"));
    sheetcore::xlsx::save_atomic(&enc_path, &enc_wb).unwrap();
    let expected_enc = session_lock::file_base_hash(&enc_path);
    let mut app_enc = app();
    doc_io::open::open_path_with_password_inner(
        &mut *app_enc,
        enc_path.clone(),
        "secret123".into(),
        false,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while app_enc.tasks.open_rx.is_some() && Instant::now() < deadline {
        app_enc.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app_enc.wb.load_incomplete);
    assert_eq!(app_enc.wb.sheet(0).value(0, 0), Value::Number(22.0));
    assert_eq!(app_enc.doc.collab.wb_base_hash, expected_enc);
    assert_eq!(
        app_enc
            .wb
            .shared_disk_digest_for_current_path()
            .map(hex::encode)
            .as_deref(),
        Some(expected_enc.as_str())
    );
    assert!(app_enc.tasks.base_hash_rx.is_none());

    // 3. Plain `.xls` open binds `wb_base_hash` to `shared_disk_digest_for_current_path()`.
    let xls_path = env.path("plain.xls");
    sheetcore::xlsx::save_atomic(&xls_path, &book(33.0)).unwrap();
    let expected_xls = session_lock::file_base_hash(&xls_path);
    let mut app_xls = app();
    app_xls.open_path(xls_path.clone());
    let deadline = Instant::now() + Duration::from_secs(10);
    while app_xls.tasks.open_rx.is_some() && Instant::now() < deadline {
        app_xls.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app_xls.wb.load_incomplete);
    assert_eq!(app_xls.doc.collab.wb_base_hash, expected_xls);
    assert_eq!(
        app_xls
            .wb
            .shared_disk_digest_for_current_path()
            .map(hex::encode)
            .as_deref(),
        Some(expected_xls.as_str())
    );

    // 4. An async-retained package exposes `Pending(waiter)` without re-reading disk, and
    //    fails closed (`None`) if retain aborts even when the disk file was replaced.
    let mut pending_wb = book(44.0);
    pending_wb.path = Some(plain_path.clone());
    let gate = pending_wb.attach_blocked_package_retain_for_test(
        plain_path.clone(),
        env.path("retained-base.xlsx"),
    );
    let state = pending_wb
        .shared_disk_digest_state_for_current_path()
        .expect("blocked retain must expose Pending digest state");
    let sheetcore::model::SharedDiskDigestState::Pending(waiter) = state else {
        panic!("expected Pending state for blocked open retain");
    };
    sheetcore::xlsx::save_atomic(&plain_path, &book(999.0)).unwrap();
    gate.finish(false);
    assert!(
        waiter.wait().is_none(),
        "failed open retain waiter must return None instead of re-reading modified disk file"
    );
}

#[test]
fn ocr_c2_backup_worker_blocks_restore_for_foreign_host_fresh_election_and_external_edit() {
    let env = crate::test_env::TestEnv::new("ocr-c2-backup-restore");
    let version = crate::backup_center::RestoreVersion { doc_uid: 501, wb_epoch: 1, doc_gen: 0 };
    let ctx = egui::Context::default();
    let prefs = ui_prefs::UiPrefs::default();
    let shared = env.path("shared_backup.xlsx");
    sheetcore::xlsx::save_atomic(&shared, &book(10.0)).unwrap();
    let wb_v1 = sheetcore::xlsx::load(&shared).unwrap();

    let mut state = crate::backup_center::BackupCenterState::default();
    let poll_idle = |st: &mut crate::backup_center::BackupCenterState,
                     doc_id: Option<String>|
     -> Vec<crate::backup_center::BackupHostEffect> {
        let mut all = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            for effect in st.poll_worker(Some(&ctx), doc_id.clone(), Some(shared.clone()), &prefs) {
                if let crate::backup_center::BackupHostEffect::CheckRestoreWrite {
                    version: requested, path, approve,
                } = effect {
                    assert_eq!(requested, version);
                    assert_eq!(path, shared);
                    approve.send(()).unwrap();
                } else {
                    all.push(effect);
                }
            }
            if !st.is_busy() {
                break;
            }
            assert!(Instant::now() < deadline, "backup worker did not finish in time");
            std::thread::sleep(Duration::from_millis(5));
        }
        all
    };

    assert!(state.trigger_manual_backup(
        Some(&ctx),
        501,
        "shared_backup.xlsx".into(),
        &wb_v1,
        "v1".into(),
        &prefs,
    ));
    let _ = poll_idle(&mut state, None);
    let doc_id = sheetcore::backup::vault::doc_id_for_path(&shared);
    let vault =
        sheetcore::backup::vault::Vault::open(crate::backup_center::storage_root().unwrap())
            .unwrap();
    let snaps = vault.list_snapshots(&doc_id).unwrap();
    assert_eq!(snaps.len(), 1);
    let v1_snap_id = snaps[0].snap_id.clone();

    sheetcore::xlsx::save_atomic(&shared, &book(20.0)).unwrap();
    let wb_v2 = sheetcore::xlsx::load(&shared).unwrap();

    // Case A: Live foreign host `.lock` blocks RestoreToCurrentDoc while keeping PreRestore snapshot.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    session_lock::write_session(&shared, &addr, "host-a", "sess-foreign-c2", 100).unwrap();
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version,
        "shared_backup.xlsx".into(),
        &wb_v2,
        doc_id.clone(),
        v1_snap_id.clone(),
        None,
    ));
    let effects_a = poll_idle(&mut state, Some(doc_id.clone()));
    let msgs_a: Vec<&str> = effects_a
        .iter()
        .filter_map(|e| match e {
            crate::backup_center::BackupHostEffect::StatusMessage(m) => Some(m.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !effects_a
            .iter()
            .any(|e| matches!(e, crate::backup_center::BackupHostEffect::RestoreReloadOnDisk { .. })),
        "foreign host must block Backup Center RestoreToCurrentDoc: {msgs_a:?}"
    );
    assert!(
        msgs_a
            .iter()
            .any(|m| m.contains("已阻止") && m.contains("已保留恢复前保护快照")),
        "expected clear blocked error with pre-restore notice, got {msgs_a:?}"
    );
    assert_eq!(
        sheetcore::xlsx::load(&shared).unwrap().sheet(0).value(0, 0),
        Value::Number(20.0)
    );
    drop(listener);
    session_lock::remove(&shared);

    // Case B: Fresh `.elect` (without `.lock`) blocks RestoreToCurrentDoc.
    assert!(session_lock::claim_election_for(&shared, "sess-elect-c2"));
    assert!(session_lock::has_fresh_election(&shared));
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version,
        "shared_backup.xlsx".into(),
        &wb_v2,
        doc_id.clone(),
        v1_snap_id.clone(),
        None,
    ));
    let effects_b = poll_idle(&mut state, Some(doc_id.clone()));
    let msgs_b: Vec<&str> = effects_b
        .iter()
        .filter_map(|e| match e {
            crate::backup_center::BackupHostEffect::StatusMessage(m) => Some(m.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !effects_b
            .iter()
            .any(|e| matches!(e, crate::backup_center::BackupHostEffect::RestoreReloadOnDisk { .. })),
        "fresh .elect must block Backup Center RestoreToCurrentDoc: {msgs_b:?}"
    );
    assert!(
        msgs_b
            .iter()
            .any(|m| m.contains("已阻止") && m.contains("已保留恢复前保护快照")),
        "expected fresh election blocked error, got {msgs_b:?}"
    );
    assert_eq!(
        sheetcore::xlsx::load(&shared).unwrap().sheet(0).value(0, 0),
        Value::Number(20.0)
    );
    session_lock::release_election_for(&shared, "sess-elect-c2");

    // Case C: Concurrent external modification to `shared` (without any lock) is never
    //         silently clobbered because RestoreToCurrentDoc verifies `SaveTarget::for_workbook`.
    sheetcore::xlsx::save_atomic(&shared, &book(777.0)).unwrap();
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version,
        "shared_backup.xlsx".into(),
        &wb_v2,
        doc_id.clone(),
        v1_snap_id.clone(),
        None,
    ));
    let effects_c = poll_idle(&mut state, Some(doc_id.clone()));
    let msgs_c: Vec<&str> = effects_c
        .iter()
        .filter_map(|e| match e {
            crate::backup_center::BackupHostEffect::StatusMessage(m) => Some(m.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !effects_c
            .iter()
            .any(|e| matches!(e, crate::backup_center::BackupHostEffect::RestoreReloadOnDisk { .. })),
        "external modification must prevent RestoreToCurrentDoc overwrite: {msgs_c:?}"
    );
    assert_eq!(
        sheetcore::xlsx::load(&shared).unwrap().sheet(0).value(0, 0),
        Value::Number(777.0)
    );
}

#[test]
fn ocr_h2_host_save_as_same_path_binds_host_and_emits_saved_receipt() {
    let env = crate::test_env::TestEnv::new("ocr-h2-host-save-as");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared = env.path("SharedCase.xlsx");
    sheetcore::xlsx::save_atomic(&shared, &book(10.0)).unwrap();

    let mut host = app();
    host.wb = sheetcore::xlsx::load(&shared).unwrap();
    host.doc.collab.wb_base_hash = host
        .wb
        .shared_disk_digest_for_current_path()
        .map(hex::encode)
        .unwrap();
    host.start_host();
    let lock = session_lock::read(&shared).expect("host lock card");

    let mut guest = app();
    guest.wb = sheetcore::xlsx::load(&shared).unwrap();
    guest.doc.collab.wb_base_hash = guest
        .wb
        .shared_disk_digest_for_current_path()
        .map(hex::encode)
        .unwrap();
    guest.join_lock(&lock);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !guest.doc.collab.joined_doc && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc && guest.is_shared_client_source());

    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("55".into()));
    assert!(host.commit_edit(None));
    let deadline = Instant::now() + Duration::from_secs(5);
    while guest.wb.sheet(0).value(0, 0) != Value::Number(55.0) && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(55.0));
    assert!(guest.wb.dirty);
    host.poll_net();

    let before_digest = host.wb.shared_disk_digest_for_current_path().unwrap();
    // Save As selecting the exact same shared file with different Windows casing.
    let same_diff_case = env.path("sharedcase.xlsx");
    env.sc("SC_SAVE_AS", same_diff_case.to_str().unwrap());
    host.save(true);
    assert!(
        host.tasks
            .saving
            .as_ref()
            .is_some_and(|s| s.host.is_some()),
        "Host Save As targeting same shared path must bind pending.host, status={}",
        host.status
    );
    wait_for_background_saves(&mut host);
    assert!(
        host.net.as_ref().is_some_and(|n| n.hosting),
        "Host Save As to same path (case difference) must keep hosting without leaving room"
    );
    let after_digest = host.wb.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(after_digest, before_digest);
    assert_eq!(host.doc.collab.wb_base_hash, hex::encode(after_digest));

    let deadline = Instant::now() + Duration::from_secs(5);
    while guest.wb.dirty && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!guest.wb.dirty, "guest must receive Msg::Saved after host Save As same path");
    assert_eq!(
        guest.wb.shared_disk_digest_for_current_path(),
        Some(after_digest)
    );
    assert_eq!(guest.doc.collab.wb_base_hash, hex::encode(after_digest));

    guest.leave_session();
    host.leave_session();
}

#[test]
fn ocr_h5_inplace_save_blocked_during_initial_discovery_allows_save_as_other_path() {
    let env = crate::test_env::TestEnv::new("ocr-h5-discovery-save");
    let orig = env.path("discovering.xlsx");
    let copy = env.path("discovering_copy.xlsx");
    sheetcore::xlsx::save_atomic(&orig, &book(1.0)).unwrap();

    let mut a = app();
    a.app.autosave = true;
    a.workspace.has_open_workbook = true;
    a.wb = sheetcore::xlsx::load(&orig).unwrap();
    put(&mut a.wb, 99.0);
    a.doc.collab.awaiting_initial_discovery = true;
    a.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));

    // 1. Direct Ctrl+S blocked.
    a.save(false);
    assert!(a.tasks.saving.is_none());
    assert!(a.status.contains("正在检测共享协作状态"), "status={}", a.status);

    // 2. Autosave blocked.
    a.tick_autosave(None);
    assert!(a.tasks.saving.is_none());

    // 3. Save All blocked from in-place overwrite.
    doc_io::save::save_all_open_tabs(&mut *a);
    assert!(a.tasks.saving.is_none());
    assert!(a.status.contains("正在检测共享协作状态"), "status={}", a.status);

    // 4. Close-save pauses instead of overwriting.
    doc_io::save::save_closing_document(&mut *a, 0, false);
    assert!(a.tasks.saving.is_none());
    assert_eq!(a.workspace.tab_close_confirm, Some(a.doc_uid));
    assert!(
        a.workspace
            .close_save_error
            .as_deref()
            .is_some_and(|m| m.contains("正在检测共享协作状态")),
        "close_save_error={:?}",
        a.workspace.close_save_error
    );
    a.workspace.tab_close_confirm = None;
    a.workspace.close_save_error = None;

    // 5. Explicit Save As targeting the SAME path is blocked.
    env.sc("SC_SAVE_AS", orig.to_str().unwrap());
    a.save(true);
    assert!(a.tasks.saving.is_none());
    assert_eq!(
        sheetcore::xlsx::load(&orig).unwrap().sheet(0).value(0, 0),
        Value::Number(1.0)
    );

    // 6. Explicit Save As targeting a DIFFERENT path succeeds without touching original.
    env.sc("SC_SAVE_AS", copy.to_str().unwrap());
    a.save(true);
    wait_for_background_saves(&mut a);
    assert_eq!(a.wb.path.as_ref(), Some(&copy));
    assert_eq!(
        sheetcore::xlsx::load(&copy).unwrap().sheet(0).value(0, 0),
        Value::Number(99.0)
    );
    assert_eq!(
        sheetcore::xlsx::load(&orig).unwrap().sheet(0).value(0, 0),
        Value::Number(1.0)
    );

    // 7. Once discovery completes (`awaiting_initial_discovery == false`), in-place save works.
    let mut b = app();
    b.wb = sheetcore::xlsx::load(&orig).unwrap();
    put(&mut b.wb, 123.0);
    assert!(!b.doc.collab.awaiting_initial_discovery);
    b.save(false);
    wait_for_background_saves(&mut b);
    assert_eq!(
        sheetcore::xlsx::load(&orig).unwrap().sheet(0).value(0, 0),
        Value::Number(123.0)
    );
}

#[test]
fn ocr_h6_save_committed_and_save_after_media_reject_overwriting_shared_original() {
    let env = crate::test_env::TestEnv::new("ocr-h6-save-after-media");
    let shared = env.path("shared_media.xlsx");
    let copy = env.path("shared_media_copy.xlsx");
    sheetcore::xlsx::save_atomic(&shared, &book(10.0)).unwrap();

    let mut a = app();
    a.wb = sheetcore::xlsx::load(&shared).unwrap();
    a.doc.collab.shared_client_source = Some((a.doc_uid, shared.clone()));
    put(&mut a.wb, 88.0);
    assert!(a.shared_source_requires_host());

    // 1. `save_committed` rejects choosing the shared original BEFORE queueing deferred save.
    env.sc("SC_SAVE_AS", shared.to_str().unwrap());
    a.save(true);
    assert!(a.tasks.saving.is_none());
    assert!(!a.doc.collab.media.has_deferred_save());
    assert!(a.status.contains("协作主持人"), "status={}", a.status);
    assert_eq!(
        sheetcore::xlsx::load(&shared).unwrap().sheet(0).value(0, 0),
        Value::Number(10.0)
    );

    // 2. `save_after_media` rejects overwriting shared original with `force_dialog = true`.
    let target_shared = sheetcore::xlsx::SaveTarget::capture(&shared).unwrap();
    doc_io::save::resume_deferred_media_save(&mut *a, true, Some(target_shared));
    assert!(a.tasks.saving.is_none());
    assert!(a.status.contains("协作主持人"), "status={}", a.status);

    // 3. `save_after_media` rejects in-place save (`force_dialog = false`).
    doc_io::save::resume_deferred_media_save(&mut *a, false, None);
    assert!(a.tasks.saving.is_none());
    assert!(a.status.contains("协作主持人"), "status={}", a.status);
    assert_eq!(
        sheetcore::xlsx::load(&shared).unwrap().sheet(0).value(0, 0),
        Value::Number(10.0)
    );

    // 4. `save_after_media` allows saving to a different copy path.
    let target_copy = sheetcore::xlsx::SaveTarget::capture(&copy).unwrap();
    doc_io::save::resume_deferred_media_save(&mut *a, true, Some(target_copy));
    wait_for_background_saves(&mut a);
    assert_eq!(
        sheetcore::xlsx::load(&copy).unwrap().sheet(0).value(0, 0),
        Value::Number(88.0)
    );
    assert_eq!(
        sheetcore::xlsx::load(&shared).unwrap().sheet(0).value(0, 0),
        Value::Number(10.0)
    );
}

#[test]
fn ocr_h7_export_clean_copy_blocks_open_tab_shared_source_foreign_host_and_election() {
    let env = crate::test_env::TestEnv::new("ocr-h7-clean-copy");
    let shared_tab = env.path("tab_shared.xlsx");
    let foreign_file = env.path("foreign_hosted.xlsx");
    let elect_file = env.path("electing.xlsx");
    let safe_dest = env.path("clean_out.xlsx");
    sheetcore::xlsx::save_atomic(&shared_tab, &book(10.0)).unwrap();
    sheetcore::xlsx::save_atomic(&foreign_file, &book(20.0)).unwrap();
    sheetcore::xlsx::save_atomic(&elect_file, &book(30.0)).unwrap();

    // Active tab is blank (like an invited guest), while tab 0 holds `shared_tab`.
    let mut a = app();
    a.workspace.has_open_workbook = true;
    a.wb = sheetcore::xlsx::load(&shared_tab).unwrap();
    a.open_in_new_tab(PathBuf::new());
    put(&mut a.wb, 999.0);
    assert!(a.wb.path.is_none());

    // 1. Blocked when destination matches parked tab's `wb.path`.
    a.export_clean_copy_to_path(shared_tab.clone(), true);
    assert!(
        matches!(a.dialogs.review.audit_archive_msg, Some((false, _))),
        "expected rejection for parked open tab path, got {:?}",
        a.dialogs.review.audit_archive_msg
    );
    assert_eq!(
        sheetcore::xlsx::load(&shared_tab).unwrap().sheet(0).value(0, 0),
        Value::Number(10.0)
    );

    // 2. Blocked when destination matches active tab's `shared_client_source` (even with `wb.path == None`).
    a.force_close_tab(0);
    a.doc.collab.shared_client_source = Some((a.doc_uid, shared_tab.clone()));
    a.export_clean_copy_to_path(shared_tab.clone(), true);
    assert!(
        matches!(a.dialogs.review.audit_archive_msg, Some((false, _))),
        "expected rejection for shared_client_source, got {:?}",
        a.dialogs.review.audit_archive_msg
    );
    assert_eq!(
        sheetcore::xlsx::load(&shared_tab).unwrap().sheet(0).value(0, 0),
        Value::Number(10.0)
    );
    a.doc.collab.shared_client_source = None;

    // 3. Blocked when destination has a live foreign host `.lock`.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    session_lock::write_session(&foreign_file, &addr, "host-b", "sess-h7", 100).unwrap();
    a.export_clean_copy_to_path(foreign_file.clone(), true);
    assert!(
        matches!(&a.dialogs.review.audit_archive_msg, Some((false, m)) if m.contains("已阻止")),
        "expected foreign host rejection, got {:?}",
        a.dialogs.review.audit_archive_msg
    );
    assert_eq!(
        sheetcore::xlsx::load(&foreign_file).unwrap().sheet(0).value(0, 0),
        Value::Number(20.0)
    );
    drop(listener);
    session_lock::remove(&foreign_file);

    // 4. Blocked when destination has a fresh `.elect` (without `.lock`).
    assert!(session_lock::claim_election_for(&elect_file, "sess-h7-elect"));
    a.export_clean_copy_to_path(elect_file.clone(), true);
    assert!(
        matches!(&a.dialogs.review.audit_archive_msg, Some((false, m)) if m.contains("已阻止")),
        "expected fresh election rejection, got {:?}",
        a.dialogs.review.audit_archive_msg
    );
    assert_eq!(
        sheetcore::xlsx::load(&elect_file).unwrap().sheet(0).value(0, 0),
        Value::Number(30.0)
    );
    session_lock::release_election_for(&elect_file, "sess-h7-elect");

    // 5. Unshared clean destination succeeds.
    a.export_clean_copy_to_path(safe_dest.clone(), true);
    assert!(
        matches!(a.dialogs.review.audit_archive_msg, Some((true, _))),
        "expected clean copy export success, got {:?}",
        a.dialogs.review.audit_archive_msg
    );
    assert_eq!(
        sheetcore::xlsx::load(&safe_dest).unwrap().sheet(0).value(0, 0),
        Value::Number(999.0)
    );
}

#[test]
fn ocr_m2_tab_rename_blocks_shared_guest_discovery_foreign_host_and_election() {
    let env = crate::test_env::TestEnv::new("ocr-m2-tab-rename");
    let shared = env.path("m2_shared.xlsx");
    let elect_target = env.path("target_elect.xlsx");
    sheetcore::xlsx::save_atomic(&shared, &book(1.0)).unwrap();

    let mut a = app();
    a.workspace.has_open_workbook = true;
    a.wb = sheetcore::xlsx::load(&shared).unwrap();
    let uid = a.doc_uid;

    // 1. Offline shared guest (`shared_client_source` set, `net = None, room_lost = false`) is blocked.
    a.doc.collab.shared_client_source = Some((uid, shared.clone()));
    assert!(doc_io::tabs::can_rename_tab(&*a, uid).is_err());
    assert!(doc_io::tabs::rename_tab_by_uid(&mut *a, uid, "guest_renamed").is_err());
    assert!(shared.exists());
    a.doc.collab.shared_client_source = None;

    // 2. `awaiting_initial_discovery` is blocked.
    a.doc.collab.awaiting_initial_discovery = true;
    let err = doc_io::tabs::can_rename_tab(&*a, uid).unwrap_err();
    assert!(err.contains("正在检测共享协作状态"), "err={err}");
    assert!(doc_io::tabs::rename_tab_by_uid(&mut *a, uid, "disc_renamed").is_err());
    a.doc.collab.awaiting_initial_discovery = false;

    // 3. Fresh `.elect` on source file blocks rename.
    assert!(session_lock::claim_election_for(&shared, "sess-m2-src"));
    assert!(doc_io::tabs::rename_tab_by_uid(&mut *a, uid, "src_elect_renamed").is_err());
    assert!(shared.exists());
    session_lock::release_election_for(&shared, "sess-m2-src");

    // 4. Fresh `.elect` on destination path blocks rename.
    assert!(session_lock::claim_election_for(&elect_target, "sess-m2-dst"));
    assert!(doc_io::tabs::rename_tab_by_uid(&mut *a, uid, "target_elect").is_err());
    assert!(shared.exists());
    session_lock::release_election_for(&elect_target, "sess-m2-dst");

    // 5. Foreign active host `.lock` on source file blocks rename.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    session_lock::write_session(&shared, &addr, "host-c", "sess-m2-lock", 100).unwrap();
    assert!(doc_io::tabs::rename_tab_by_uid(&mut *a, uid, "lock_renamed").is_err());
    assert!(shared.exists());
    drop(listener);
    session_lock::remove(&shared);

    // 6. Clean unshared file renames normally.
    let res = doc_io::tabs::rename_tab_by_uid(&mut *a, uid, "clean_renamed");
    assert!(res.is_ok(), "clean rename failed: {res:?}");
    assert!(env.path("clean_renamed.xlsx").exists());
    assert!(!shared.exists());
}

#[test]
fn ocr_m3_tab_switch_preserves_queued_collab_notice_and_parked_open_aux_preserves_fw_banner() {
    let _env = crate::test_env::TestEnv::new("ocr-m3-notices");
    let mut a = app();
    a.workspace.has_open_workbook = true;
    let uid0 = a.doc_uid;

    // 1. Push doc-scoped `collab_fw_blocked` (Warn), then push a global Error banner so
    //    `collab_fw_blocked` moves into `notice_queue`.
    a.set_notice(NoticeBanner {
        level: NoticeLevel::Warn,
        title: "无法连接协作主持人".into(),
        detail: "请检查防火墙".into(),
        actions: vec![("另存为".into(), NoticeAction::SaveAs)],
        tag: Some("collab_fw_blocked"),
        target_doc_uid: Some(uid0),
    });
    a.set_notice(NoticeBanner {
        level: NoticeLevel::Error,
        title: "全局错误提示".into(),
        detail: "跨标签显示".into(),
        actions: Vec::new(),
        tag: Some("global_err"),
        target_doc_uid: None,
    });
    assert_eq!(a.doc.load.notice.as_ref().and_then(|n| n.tag), Some("global_err"));
    assert_eq!(a.doc.load.notice_queue.len(), 1);

    // 2. Switching to a new tab parks tab 0: `park_current_inner` must immediately promote
    //    `collab_fw_blocked` into parked tab 0's `notice`, while carrying `global_err` to tab 1.
    a.open_in_new_tab(PathBuf::new());
    assert_eq!(a.doc.load.notice.as_ref().and_then(|n| n.tag), Some("global_err"));
    assert_eq!(
        parked(&a, 0).state.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_fw_blocked")
    );

    // Dismiss global notice on tab 1 and switch back to tab 0 -> `collab_fw_blocked` is visible!
    a.doc.load.dismiss_notice();
    assert!(a.doc.load.notice.is_none());
    a.switch_tab(0);
    assert_eq!(
        a.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_fw_blocked")
    );

    // 3. Switching back while tab 1 holds a lower-priority global Info notice must merge it via
    //    `push_notice` instead of dropping it or clobbering `collab_fw_blocked`.
    a.switch_tab(1);
    a.set_notice(NoticeBanner {
        level: NoticeLevel::Info,
        title: "全局提示".into(),
        detail: "不丢失".into(),
        actions: Vec::new(),
        tag: Some("global_info"),
        target_doc_uid: None,
    });
    a.switch_tab(0);
    assert_eq!(
        a.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_fw_blocked")
    );
    assert!(
        a.doc
            .load
            .notice_queue
            .iter()
            .any(|n| n.tag == Some("global_info")),
        "global notice must be merged into notice_queue rather than dropped"
    );
    a.doc.load.clear_notice_tag("global_info");

    // 4. Parked tab receiving async `open_aux_rx` audit warning must NOT overwrite
    //    `collab_fw_blocked` via `doc.state.load.notice = Some(b)`.
    a.switch_tab(1);
    let (aux_tx, aux_rx) = mpsc::channel();
    if let TabSlot::Parked(doc) = &mut a.workspace.tabs[0] {
        doc.core.tasks.open_label = None;
        doc.core.tasks.open_aux_pending = true;
        doc.core.tasks.open_aux_rx = Some(aux_rx);
    }
    aux_tx
        .send(OpenAuxData {
            audit_verification: Some(sheetcore::audit::AuditVerification {
                severity: sheetcore::audit::AuditSeverity::Warning,
                doc_id: Some("doc-m3".into()),
                head_seq: 1,
                head_hash: "abc".into(),
                current_state_hash: "def".into(),
                expected_state_hash: None,
                embedded_bytes: 0,
                detailed_commit_count: 0,
                rolled_up_commit_count: 0,
                blame_count: 0,
                strict_tamper_alert: false,
                issues: vec![sheetcore::audit::AuditIssue {
                    severity: sheetcore::audit::AuditSeverity::Warning,
                    kind: sheetcore::audit::AuditIssueKind::IdentityKeyChanged,
                    seq: Some(1),
                    message: "作者公钥变化".into(),
                }],
            }),
            revisions: Vec::new(),
            views: Vec::new(),
            recent_paths: None,
            device_pubkey: None,
        })
        .unwrap();
    a.poll_open();
    let p0 = parked(&a, 0);
    let mut tags: Vec<Option<&str>> = Vec::new();
    if let Some(n) = &p0.state.load.notice {
        tags.push(n.tag);
    }
    for q in &p0.state.load.notice_queue {
        tags.push(q.tag);
    }
    assert!(
        tags.contains(&Some("collab_fw_blocked")),
        "parked open_aux must preserve collab_fw_blocked in notice/queue, got {tags:?}"
    );
    assert!(
        tags.contains(&Some("audit_warn")),
        "parked open_aux must also record audit_warn, got {tags:?}"
    );
}

#[test]
fn save_to_another_busy_path_must_not_pause_the_original_document() {
    let env = crate::test_env::TestEnv::new("qv-save-other");
    let source = env.path("a.xlsx");
    let target = env.path("b.xlsx");
    sheetcore::xlsx::save_atomic(&source, &book(11.)).unwrap();
    sheetcore::xlsx::save_atomic(&target, &book(22.)).unwrap();
    let msg = "检测到 Simulated（127.0.0.1:7878）正在主持此文件的实时协作，已阻止直接覆盖原文件；请先加入会话或使用「另存为」保存副本";
    for other in [true, false] {
        for background in [true, false] {
            let mut a = app();
            a.workspace.has_open_workbook = true;
            a.workspace.show_start = false;
            a.doc.collab.auto_share = false;
            a.wb = sheetcore::xlsx::load(&source).unwrap();
            let tx = delayed_save(
                &mut a,
                if other { &target } else { &source }.to_str().unwrap(),
            );
            if background {
                a.open_in_new_tab(PathBuf::new());
            }
            tx.send(Err(msg.to_string())).unwrap();
            a.poll_save();
            let (wb, tasks, collab) = if background {
                let d = parked(&a, 0);
                (&d.core.wb, d.core.tasks.as_ref(), &d.state.collab)
            } else {
                (&a.wb, a.tasks.as_ref(), &a.doc.collab)
            };
            let blocked = crate::collab_session::doc_foreign_host_blocks_direct_save(
                wb.path.as_ref(),
                None,
                tasks,
                collab,
            );
            assert_eq!(wb.path.as_ref(), Some(&source));
            assert_eq!(
                tasks.foreign_host_autosave_paused_for(Some(&source)),
                !other
            );
            assert_eq!(tasks.foreign_host_autosave_paused_for(Some(&target)), other);
            assert_eq!(
                collab.foreign_host_for_path(Some(&source)).is_some(),
                !other
            );
            assert_eq!(blocked, !other);
            assert_eq!(
                sheetcore::xlsx::load(&source).unwrap().sheet(0).value(0, 0),
                sheetcore::Value::Number(11.)
            );
            assert_eq!(
                sheetcore::xlsx::load(&target).unwrap().sheet(0).value(0, 0),
                sheetcore::Value::Number(22.)
            );
        }
    }
}

/// One frame of the real window that also delivers a close request.
fn close_frame(app: &mut SheetApp, ctx: &egui::Context, close: bool) -> Vec<egui::ViewportCommand> {
    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280., 800.))),
        ..Default::default()
    };
    if close {
        raw.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().events.push(egui::ViewportEvent::Close);
    }
    let mut frame = eframe::Frame::_new_kittest();
    let mut out = ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame));
    out.viewport_output.remove(&egui::ViewportId::ROOT).map(|v| v.commands).unwrap_or_default()
}

#[test]
fn m314x_window_close_waits_for_every_background_export_and_stops_when_one_fails() {
    let env = crate::test_env::TestEnv::new("m314x-close-exports");
    env.sc("SC_AUTO_SHARE", "0");
    for (kind, parked, fails) in [
        ("pdf", false, false),
        ("pdf", true, true),
        ("png", false, false),
        ("png", true, false),
        ("png", true, true),
        ("copy", false, true),
        ("copy", true, false),
        ("copy", true, true),
        ("svg", false, false),
        ("svg", false, true),
    ] {
        let name = format!("{kind} parked={parked} fails={fails}");
        let mut app = app();
        app.app.autosave = false;
        app.app.prefs.name_onboarded = true;
        app.doc.collab.auto_share = false;
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let out = env.path("out.bin");
        let failed = || Err::<(), _>("磁盘已满".to_string());
        let deliver: Box<dyn FnOnce()> = match kind {
            "pdf" => {
                let (tx, rx) = std::sync::mpsc::channel();
                app.app.outputs.register_pdf(app.doc_uid, &app.wb, out.clone(), rx).unwrap();
                Box::new(move || tx.send(if fails { failed().map(|_| unreachable!()) } else { Ok((out, 1)) }).unwrap())
            }
            "png" => {
                let (tx, rx) = std::sync::mpsc::channel();
                app.tasks.png_export = Some(rx);
                Box::new(move || tx.send(if fails { failed().map(|_| unreachable!()) } else { Ok((out, 300)) }).unwrap())
            }
            "copy" => {
                let (tx, rx) = std::sync::mpsc::channel();
                app.tasks.multiselect_export = Some(rx);
                Box::new(move || tx.send(if fails { failed().map(|_| unreachable!()) } else { Ok((out, 1)) }).unwrap())
            }
            _ => {
                let (tx, rx) = std::sync::mpsc::channel();
                app.chart_studio.bg_svg_export_rx = Some(rx);
                Box::new(move || tx.send(if fails { failed().map(|_| unreachable!()) } else { Ok(out) }).unwrap())
            }
        };
        if parked {
            // An untouched blank tab would be reused instead of parked.
            put(&mut app.wb, 1.0);
            app.wb.dirty = false;
            crate::doc_io::tabs::open_detached_workbook_in_new_tab(
                &mut *app,
                sheetcore::Workbook::new_blank(),
                String::new(),
                None,
            );
        }
        app.wb.dirty = false;
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let cancelled = close_frame(&mut app, &ctx, true);
        assert!(cancelled.contains(&egui::ViewportCommand::CancelClose), "{name}: closed at once");
        assert!(app.workspace.save_all_before_exit, "{name}");
        for _ in 0..4 {
            let commands = close_frame(&mut app, &ctx, false);
            assert!(!commands.contains(&egui::ViewportCommand::Close), "{name}: closed before the receipt");
        }
        deliver();
        let commands: Vec<_> = (0..4).flat_map(|_| close_frame(&mut app, &ctx, false)).collect();
        assert_eq!(commands.contains(&egui::ViewportCommand::Close), !fails, "{name}: {}", app.status);
        assert!(!app.workspace.save_all_before_exit, "{name}");
        if fails {
            assert!(app.status.contains("磁盘已满"), "{name}: {}", app.status);
            // Nothing is pending any more, so the next request closes normally.
            let commands = close_frame(&mut app, &ctx, true);
            assert!(!commands.contains(&egui::ViewportCommand::CancelClose), "{name}");
        }
    }
}

#[test]
fn m314x_tab_rename_refuses_a_file_that_took_the_original_place() {
    use crate::doc_io::tabs::{RenameSource, rename_bound_tab};
    let env = crate::test_env::TestEnv::new("m314x-tab-rename");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    // replaced: another workbook moved onto the path. autosave: this workbook saved itself.
    // edited: someone else saved a new version over it.
    for mode in ["untouched", "replaced", "autosave", "edited"] {
        let mut app = app();
        app.app.prefs.backup_enabled = false;
        put(&mut app.wb, 11.0);
        let old = env.path(&format!("{mode}.xlsx"));
        let new = env.path(&format!("{mode}-renamed.xlsx"));
        sheetcore::xlsx::save_atomic(&old, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&old).unwrap();
        app.workspace.has_open_workbook = true;
        let uid = app.doc_uid;
        let source = RenameSource::bind(&*app, &ctx, uid);
        assert!(source.is_some());
        match mode {
            "replaced" | "edited" => {
                let mut other = sheetcore::Workbook::new_blank();
                put(&mut other, 22.0);
                if mode == "replaced" {
                    std::fs::rename(&old, env.path("moved-away.xlsx")).unwrap();
                }
                sheetcore::xlsx::save_atomic(&old, &other).unwrap();
            }
            "autosave" => {
                put(&mut app.wb, 33.0);
                app.wb.dirty = true;
                app.save(false);
                wait_for_background_saves(&mut app);
            }
            _ => {}
        }
        let before = std::fs::read(&old).unwrap();
        let result = rename_bound_tab(&mut *app, uid, &format!("{mode}-renamed"), source.as_ref());
        if matches!(mode, "replaced" | "edited") {
            assert!(result.unwrap_err().contains("已变化"), "{mode}");
            assert_eq!(std::fs::read(&old).unwrap(), before, "{mode}");
            assert!(!new.exists(), "{mode}");
            assert_eq!(app.wb.path.as_deref(), Some(old.as_path()), "{mode}");
        } else {
            result.unwrap_or_else(|e| panic!("{mode}: {e}"));
            assert_eq!(std::fs::read(&new).unwrap(), before, "{mode}");
            assert!(!old.exists() && app.wb.path.as_deref() == Some(new.as_path()), "{mode}");
        }
    }
}

#[test]
fn o15_queued_history_uses_real_save_order_without_deduping_a_deliberate_revert() {
    use crate::audit_history_tests::{open, save, type_in};
    let env = crate::test_env::TestEnv::new("o15-history");
    env.sc("SC_AUTO_SHARE", "0");
    for (idx, backlog, edits) in [
        (3, false, &[1, 2, 3][..]),
        (4, true, &[1, 2, 3][..]),
        (0, false, &[1, 2, 3, 4, 5, 6, 7, 8][..]),
        (1, true, &[1, 2, 3, 4, 5, 6, 7, 8][..]),
        (2, true, &[1, 2, 1][..]),
    ] {
        let path = env.path(&format!("timeline-{idx}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &book(0.)).unwrap();
        let root = crate::version_history::storage_root().unwrap();
        let mut a = open(&path, "测试甲");
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.local_history = true;
        let hold = backlog.then(crate::document_tasks::hold_async_legacy_timeline_for_test);
        for &n in edits {
            type_in(&mut a, 0, 0, &n.to_string());
            save(&mut a);
            assert!(!a.wb.dirty, "{}", a.status);
            assert_eq!(
                sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
                Value::Number(f64::from(n))
            );
            if !backlog {
                crate::document_tasks::flush_async_legacy_timeline_for_test();
            }
        }
        let before_release = sheetcore::backup::timeline::list(&root, &path).unwrap();
        if backlog {
            // A blocked post-capture cannot delay Ctrl+S or pre-capture.
            assert_eq!(before_release.len(), edits.len());
            let expected = Value::Number(f64::from(edits[edits.len() - 2]));
            assert_eq!(
                before_release[0]
                    .preview(&path, |x| Ok(sheetcore::xlsx::load(x)?.sheet(0).value(0, 0)))
                    .unwrap(),
                expected
            );
        }
        drop(hold);
        crate::document_tasks::flush_async_legacy_timeline_for_test();
        let list = sheetcore::backup::timeline::list(&root, &path).unwrap();
        let values = list
            .iter()
            .map(|v| {
                v.preview(&path, |x| Ok(sheetcore::xlsx::load(x)?.sheet(0).value(0, 0)))
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let expected = edits
            .iter()
            .copied()
            .rev()
            .chain(std::iter::once(0))
            .map(|n| Value::Number(f64::from(n)))
            .collect::<Vec<_>>();
        assert_eq!(values, expected, "case {idx}");
    }
}

fn o14_settle_background(app: &mut SheetApp, ctx: &egui::Context) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let prefs = app.app.prefs.clone();
    while !app.app.recovery_inflight_gen.is_empty() || app.app.backup_center.is_busy() {
        assert!(Instant::now() < deadline, "checkpoint or history still pending");
        app.tick_recovery(ctx);
        let _ = app.app.backup_center.poll_worker(Some(ctx), None, None, &prefs);
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn o14_renamed_checkpoint(saved: bool, in_flight: bool, parked: bool) {
    let env = crate::test_env::TestEnv::new("o14-title");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = app();
    let ctx = egui::Context::default();
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.app.prefs.autorecover = true;
    a.app.prefs.autorecover_secs = 10;
    a.app.prefs.backup_enabled = false;
    let before = env.path("old-title.xlsx");
    if saved {
        sheetcore::xlsx::save_atomic(&before, &book(11.)).unwrap();
        a.wb = sheetcore::xlsx::load(&before).unwrap();
    } else {
        a.wb = book(11.);
        a.wb.draft_title = Some("old-title".into());
    }
    crate::audit_history_tests::type_in(&mut a, 0, 0, "77");
    a.tasks.last_edit = Some(Instant::now() - Duration::from_secs(90));
    a.tasks.autosave_dirty_since = a.tasks.last_edit;
    let uid = a.doc_uid;
    let entry = crate::recovery::build_entry(uid, "probe", None, false);
    a.app.recovery_last_tick = Instant::now() - Duration::from_secs(120);
    a.tick_recovery(&ctx);
    assert!(a.app.recovery_inflight_gen.contains_key(&uid));
    if !in_flight {
        o14_settle_background(&mut a, &ctx);
        let original = std::fs::read_to_string(entry.meta_path()).unwrap();
        assert!(
            original
                .lines()
                .any(|l| l.starts_with("title=") && l.contains("old-title"))
        );
    }
    if parked {
        a.open_in_new_tab(std::path::PathBuf::new());
    }
    assert_eq!(a.doc_uid != uid, parked);
    let current = a.doc_uid;
    assert_eq!(a.app.recovery_inflight_gen.contains_key(&uid), in_flight);
    crate::doc_io::tabs::rename_tab_by_uid(&mut *a, uid, "new-title").unwrap();
    o14_settle_background(&mut a, &ctx);
    assert_eq!(a.doc_uid, current);
    if in_flight {
        assert!(
            !a.app.recovery_saved_gen.contains_key(&uid),
            "stale receipt marked the new title"
        );
    }
    a.app.recovery_last_tick = Instant::now() - Duration::from_secs(120);
    a.tick_recovery(&ctx);
    o14_settle_background(&mut a, &ctx);
    let text = std::fs::read_to_string(entry.meta_path()).unwrap();
    let field = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).unwrap();
    assert!(
        field("title=").contains("new-title"),
        "{saved}/{in_flight}/{parked}"
    );
    if saved {
        let target = env.path("new-title.xlsx");
        assert!(!before.try_exists().unwrap() && target.is_file());
        assert_eq!(std::path::Path::new(field("original_path=")), target.as_path());
        assert_eq!(
            sheetcore::xlsx::load(&target).unwrap().sheet(0).value(0, 0),
            Value::Number(11.)
        );
    } else {
        assert_eq!(field("original_path="), "");
        assert!(!field("backup_draft_id=").is_empty());
    }
    let crate::recovery::LoadRecoveryOutcome::Ready(recovered) =
        crate::recovery::load_recovery_workbook(&entry, None).unwrap()
    else {
        panic!()
    };
    assert_eq!(recovered.sheet(0).value(0, 0), Value::Number(77.));
    assert!(a.app.recovery_saved_gen.contains_key(&uid));
}

#[test]
fn o14_path_rename_cannot_accept_an_old_recovery_receipt() {
    for (flight, parked) in [(false, false), (true, false), (true, true)] {
        o14_renamed_checkpoint(true, flight, parked);
    }
}

#[test]
fn o14_ordinary_untitled_rename_after_durable_checkpoint_keeps_the_new_title() {
    for flight in [false, true] {
        o14_renamed_checkpoint(false, flight, false);
    }
}

#[test]
fn o14_tab_rename_moves_persisted_views_without_requiring_a_dirty_save() {
    let env = crate::test_env::TestEnv::new("o14-view");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = app();
    let ctx = egui::Context::default();
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    let old = env.path("alpha.xlsx");
    let new = env.path("beta.xlsx");
    sheetcore::xlsx::save_atomic(&old, &book(11.)).unwrap();
    a.wb = sheetcore::xlsx::load(&old).unwrap();
    let v = a.view_capture("V1");
    a.doc.analysis.views = vec![v];
    crate::ui_prefs::save_views(&old.to_string_lossy(), &a.doc.analysis.views);
    assert_eq!(crate::ui_prefs::load_views(&old.to_string_lossy()).len(), 1);
    let uid = a.doc_uid;
    let occupied = env.path("conflict.xlsx");
    sheetcore::xlsx::save_atomic(&occupied, &book(33.)).unwrap();
    assert!(a.rename_doc_tab_by_uid(uid, "conflict.xlsx").is_err());
    assert_eq!(a.wb.path.as_ref(), Some(&old));
    assert_eq!(crate::ui_prefs::load_views(&old.to_string_lossy()).len(), 1);
    assert_eq!(
        sheetcore::xlsx::load(&occupied).unwrap().sheet(0).value(0, 0),
        Value::Number(33.)
    );
    a.rename_doc_tab_by_uid(uid, "beta.xlsx").unwrap();
    o14_settle_background(&mut a, &ctx);
    assert!(new.is_file() && !old.try_exists().unwrap());
    assert!(!a.wb.dirty);
    let reopened = sheetcore::xlsx::load(&new).unwrap();
    let stored = crate::ui_prefs::bind_views(&reopened, crate::ui_prefs::load_views(&new.to_string_lossy()));
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].name, "V1");
    assert_eq!(stored[0].target(&reopened), Some(0));
    assert!(crate::ui_prefs::load_views(&old.to_string_lossy()).is_empty());
}

#[cfg(windows)]
#[test]
fn o14_parked_case_only_rename_keeps_the_active_book_and_the_parked_view() {
    let env = crate::test_env::TestEnv::new("o14-view-case");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let old = env.path("StateA.xlsx");
    let new = env.path("statea.xlsx");
    sheetcore::xlsx::save_atomic(&old, &book(77.)).unwrap();
    let bytes = std::fs::read(&old).unwrap();
    let mut a = app();
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.wb = sheetcore::xlsx::load(&old).unwrap();
    a.sel = (5, 6);
    a.doc.analysis.views = vec![a.view_capture("Rotation")];
    crate::ui_prefs::save_views(&old.to_string_lossy(), &a.doc.analysis.views);
    let uid = a.doc_uid;
    a.open_in_new_tab(std::path::PathBuf::new());
    assert_ne!(uid, a.doc_uid);
    let active = a.doc_uid;
    a.rename_doc_tab_by_uid(uid, "statea.xlsx").unwrap();
    o14_settle_background(&mut a, &ctx);
    assert_eq!(a.doc_uid, active);
    assert_eq!(std::fs::read(&new).unwrap(), bytes);
    let wb = sheetcore::xlsx::load(&new).unwrap();
    let stored = crate::ui_prefs::bind_views(&wb, crate::ui_prefs::load_views(&new.to_string_lossy()));
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].sel, (5, 6));
    assert_eq!(stored[0].target(&wb), Some(0));
    assert!(crate::ui_prefs::load_views(&old.to_string_lossy()).is_empty());
}

#[test]
fn o14_rename_preserves_view_bytes_including_unknown_lines_and_never_claims_old_keys() {
    let env = crate::test_env::TestEnv::new("o14-opaque-view");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = app();
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    let src = env.path("state.xlsx");
    let target = env.path("next.xlsx");
    sheetcore::xlsx::save_atomic(&src, &book(42.)).unwrap();
    a.wb = sheetcore::xlsx::load(&src).unwrap();
    let old = crate::ui_prefs::views_path(&src.to_string_lossy()).unwrap();
    let new = crate::ui_prefs::views_path(&target.to_string_lossy()).unwrap();
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::write(&old, b"opaque\r\n").unwrap();
    std::fs::write(&new, b"previous\r\n").unwrap();
    let uid = a.doc_uid;
    assert!(a.rename_doc_tab_by_uid(uid, "next.xlsx").is_err());
    assert_eq!(std::fs::read(&old).unwrap(), b"opaque\r\n");
    assert_eq!(std::fs::read(&new).unwrap(), b"previous\r\n");
    assert!(src.exists() && !target.exists());
    let next = env.path("next-safe.xlsx");
    a.rename_doc_tab_by_uid(uid, "next-safe.xlsx").unwrap();
    let ctx = egui::Context::default();
    o14_settle_background(&mut a, &ctx);
    let next_ini = crate::ui_prefs::views_path(&next.to_string_lossy()).unwrap();
    assert_eq!(std::fs::read(next_ini).unwrap(), b"opaque\r\n");
    assert_eq!(std::fs::read(&new).unwrap(), b"previous\r\n");
    assert!(!old.exists());
}
