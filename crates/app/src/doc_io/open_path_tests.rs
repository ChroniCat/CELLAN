use super::open::{open_any, poll_open};
#[cfg(test)]
mod m5p2a_k;
use super::tabs;
use crate::{SheetApp, document_tasks, single_instance};
use crate::doc_session::TabSlot;
use crate::test_env::TestEnv;
use eframe::egui;
use sheetcore::{Cell, Value, Workbook};
use std::path::{Path, PathBuf};

fn write_book(path: &Path, value: f64) {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(value), formula: None });
    sheetcore::xlsx::save_atomic(path, &wb).unwrap();
}

fn alias(env: &TestEnv, name: &str, original: &Path) -> PathBuf {
    let directory = env.path(name);
    std::fs::create_dir_all(&directory).unwrap();
    let link = directory.join("alias.xlsx");
    #[cfg(windows)]
    if std::os::windows::fs::symlink_file(original, &link).is_ok() { return link; }
    #[cfg(unix)]
    if std::os::unix::fs::symlink(original, &link).is_ok() { return link; }
    // Windows accounts without symlink creation privileges still exercise
    // filesystem resolution of a non-identical spelling.
    directory.join("..").join(original.file_name().unwrap())
}

fn drain(app: &mut SheetApp) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        poll_open(app);
        if app.tasks.open_rx.is_none() && !app.workspace.tabs.iter().any(|t| {
            matches!(t, TabSlot::Parked(doc) if doc.core.tasks.open_rx.is_some())
        }) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{}", app.status);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[test]
fn shared_path_command_line_aliases_collapse_and_exact_loading_tab_focuses_immediately() {
    let env = TestEnv::new("shared-path-command-line");
    let first = env.path("first.xlsx");
    let last = env.path("last.xlsx");
    write_book(&first, 11.0);
    write_book(&last, 22.0);
    let a = alias(&env, "one", &first);
    let b = alias(&env, "two", &first);
    single_instance::PATH_LOOKUPS.with(|n| n.set(0));
    let mut app = SheetApp::new_with_context_paths(
        &egui::Context::default(), vec![first.clone(), a, b, last.clone(), first.clone()],
    );
    assert_eq!(app.workspace.active_tab, 0);
    assert_eq!(app.tasks.open_path.as_ref(), Some(&first));
    assert_eq!(single_instance::PATH_LOOKUPS.with(|n| n.get()), 0);
    // Loading placeholders have unique owners, even before Loaded assigns the final uid.
    let mut ids = std::collections::HashSet::new();
    for i in 0..app.workspace.tabs.len() {
        assert!(ids.insert(tabs::tab_uid(&*app, i).unwrap()));
    }
    drain(&mut app);
    assert_eq!(app.workspace.tabs.len(), 2);
    assert_eq!(app.wb.path.as_ref(), Some(&first));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.0));
    let TabSlot::Parked(other) = &app.workspace.tabs[1] else { panic!("missing second workbook") };
    assert_eq!(other.core.wb.path.as_ref(), Some(&last));
    assert_eq!(other.core.wb.sheet(0).value(0, 0), Value::Number(22.0));
}

#[test]
fn shared_path_alias_keeps_dirty_owner_and_avoids_ui_filesystem_lookups() {
    let env = TestEnv::new("shared-path-dirty-alias");
    let path = env.path("book.xlsx");
    write_book(&path, 3.0);
    let alias_path = alias(&env, "alias", &path);
    let mut app = SheetApp::new_with_context(&egui::Context::default(), Some(path.clone()));
    drain(&mut app);
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(91.0), formula: None });
    app.wb.dirty = true;
    let owner = app.doc_uid;
    app.open_in_new_tab(PathBuf::new());
    single_instance::PATH_LOOKUPS.with(|n| n.set(0));
    open_any(&mut *app, alias_path);
    assert_eq!(single_instance::PATH_LOOKUPS.with(|n| n.get()), 0);
    drain(&mut app);
    assert_eq!(app.workspace.tabs.len(), 2);
    assert_eq!(app.doc_uid, owner);
    assert_eq!(app.wb.path.as_ref(), Some(&path));
    assert!(app.wb.dirty);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(91.0));
}

fn active_book(path: &Path) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.wb.path = Some(path.to_owned());
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(91.0), formula: None });
    app
}

fn wait_for_deferred_alias(app: &mut SheetApp) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.tasks.pending_duplicate_owner.is_none() {
        poll_open(app);
        assert!(app.tasks.open_rx.is_some(), "{}", app.status);
        assert!(std::time::Instant::now() < deadline, "{}", app.status);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[test]
fn shared_path_parked_alias_retries_after_owner_moves() {
    let env = TestEnv::new("shared-path-parked-retry");
    let original = env.path("original.xlsx");
    write_book(&original, 7.0);
    for close in [false, true] {
        let mut app = active_book(&original);
        let request = alias(&env, if close { "close" } else { "rename" }, &original);
        open_any(&mut *app, request.clone());
        app.open_in_new_tab(PathBuf::new());
        let active_uid = app.doc_uid;
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        app.wb.dirty = true;
        if close {
            app.force_close_tab(0);
        } else {
            let TabSlot::Parked(owner) = &mut app.workspace.tabs[0] else { panic!("expected owner") };
            owner.core.wb.path = Some(env.path("moved.xlsx"));
        }
        drain(&mut app);
        assert_eq!(app.doc_uid, active_uid);
        assert!(app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.0));
        assert_eq!(app.workspace.tabs.len(), if close { 2 } else { 3 });
        let index = usize::from(!close);
        let TabSlot::Parked(retried) = &app.workspace.tabs[index] else { panic!("missing retried tab") };
        assert!(single_instance::same_file_path(retried.core.wb.path.as_deref().unwrap(), &request));
        assert_eq!(retried.core.wb.sheet(0).value(0, 0), Value::Number(7.0));
    }
}

#[test]
fn shared_path_modal_defer_and_cancel() {
    let env = TestEnv::new("shared-path-modal");
    let path = env.path("book.xlsx");
    write_book(&path, 8.0);
    let mut app = active_book(&path);
    let request = alias(&env, "first", &path);
    open_any(&mut *app, request.clone());
    app.force_close_tab(0);
    app.chrome.dialog_modal = true;
    wait_for_deferred_alias(&mut app);
    assert_eq!(app.tasks.open_path.as_ref(), Some(&request));
    app.chrome.dialog_modal = false;
    drain(&mut app);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(8.0));
    assert!(app.tasks.pending_duplicate_owner.is_none());

    open_any(&mut *app, alias(&env, "cancel", &path));
    app.chrome.dialog_modal = true;
    wait_for_deferred_alias(&mut app);
    app.tasks.open_ctrl.as_ref().unwrap().cancel();
    poll_open(&mut *app);
    assert!(app.tasks.pending_duplicate_owner.is_none());
    assert!(app.tasks.open_rx.is_none() && app.tasks.open_path.is_none());
    app.chrome.dialog_modal = false;
    let replacement = env.path("replacement.xlsx");
    write_book(&replacement, 9.0);
    open_any(&mut *app, replacement);
    drain(&mut app);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(9.0));
}

#[test]
fn shared_path_pending_save_and_export_block_old_reads() {
    let env = TestEnv::new("shared-path-pending-write");
    let target = env.path("target.xlsx");
    write_book(&target, 13.0);
    let mut app = active_book(&env.path("source.xlsx"));
    let owner_uid = app.doc_uid;
    let (_save_tx, rx) = std::sync::mpsc::channel();
    app.tasks.saving = Some(document_tasks::PendingSave {
        target: target.clone(), used_dirty_graph: false, rx, quiet: false, host: None,
        original: None, adopted_encryption: None,
    });
    open_any(&mut *app, alias(&env, "save", &target));
    wait_for_deferred_alias(&mut app);
    let TabSlot::Parked(owner) = &mut app.workspace.tabs[0] else { panic!("missing save owner") };
    owner.core.tasks.saving = None;
    owner.core.wb.path = Some(target);
    drain(&mut app);
    assert_eq!(app.doc_uid, owner_uid);
    assert_eq!(app.workspace.tabs.len(), 1);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(91.0));

    let text = env.path("export.csv");
    std::fs::write(&text, "old contents").unwrap();
    let (_csv_tx, rx) = std::sync::mpsc::channel();
    app.tasks.csv_export = Some(document_tasks::PendingCsvExport { target: text, rx });
    open_any(&mut *app, env.path("save").join("..").join("export.csv"));
    assert_eq!(app.doc_uid, owner_uid);
    assert_eq!(app.workspace.tabs.len(), 1);
    assert!(app.dialogs.data.csv_dlg.is_none());
    assert!(app.tasks.csv_export.is_some());
}
