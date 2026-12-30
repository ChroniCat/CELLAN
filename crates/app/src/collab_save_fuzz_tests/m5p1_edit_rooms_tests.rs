//! Loopback rooms on a shared file, compared on the host, the first members, a member who joins
//! afterwards and the reopened file.
use super::*;
use crate::test_env::TestEnv;
use sheetcore::model::{CellRef, Sheet};
use std::path::Path;

#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod order_tests;
#[cfg(test)]
mod reconnect_tests;

fn number(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

fn text(s: &str) -> Cell {
    Cell { value: Value::text(s), formula: None }
}

fn formula(f: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(f.into()) }
}

fn environment(tag: &str) -> TestEnv {
    let env = TestEnv::new(tag);
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env
}

fn manual_saves(app: &mut SheetApp) {
    app.app.autosave = false;
    app.app.prefs.backup_enabled = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.local_history = false;
}

/// Writes `wb` to `path` and shares it with one member per name.
fn room(path: &Path, wb: &Workbook, members: &[&str]) -> Vec<Box<SheetApp>> {
    sheetcore::xlsx::save_atomic(path, wb).unwrap();
    let mut host = app();
    host.workspace.show_start = false;
    host.workspace.has_open_workbook = true;
    host.app.my_name = "H".into();
    host.wb = sheetcore::xlsx::load(path).unwrap();
    manual_saves(&mut host);
    host.start_host_auto(path);
    let mut apps = vec![host];
    for name in members {
        add_member(path, &mut apps, name);
    }
    apps
}

fn add_member(path: &Path, apps: &mut Vec<Box<SheetApp>>, name: &str) {
    let mut member = open_and_join(path, &mut apps[0], name);
    manual_saves(&mut member);
    apps.push(member);
}

fn settle(apps: &mut [Box<SheetApp>], what: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut quiet = 0;
    while quiet < 30 {
        pump(apps);
        let done = apps.iter().all(|a| {
            a.doc.collab.outbox.is_empty()
                && a.tasks.saving.is_none()
                && !a.doc.collab.in_snapshot
                && !a.net.as_ref().is_some_and(|n| n.pending_structure())
        });
        quiet = if done { quiet + 1 } else { 0 };
        assert!(
            Instant::now() < deadline,
            "{what} 未完成：{:?}",
            apps.iter().map(|a| a.status.clone()).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn reopened(path: &Path) -> Workbook {
    let mut disk = sheetcore::xlsx::load(path).unwrap();
    sheetcore::formula::recalc_all_force(&mut disk);
    disk
}

/// Saves the room, lets one more member in, and compares every copy with the host's.
fn assert_one_result(path: &Path, apps: &mut Vec<Box<SheetApp>>, what: &str) {
    apps[0].save(false);
    settle(apps, what);
    let name = format!("后加入{}", apps.len());
    add_member(path, apps, &name);
    settle(apps, what);
    let view_after_calculation = |wb: &Workbook| {
        // The file reader normalizes the OOXML function prefix. Compare identical expressions
        // and fresh calculated values, including the image caption, on all copies.
        if wb.cell_images.is_empty() {
            return describe(wb);
        }
        let mut computed = wb.clone();
        sheetcore::formula::recalc_all_force(&mut computed);
        describe(&computed).into_iter().map(|s| s.replace("_xlfn.DISPIMG(", "=DISPIMG(")).collect()
    };
    let expected = view_after_calculation(&apps[0].wb);
    for member in &apps[1..] {
        let view = view_after_calculation(&member.wb);
        assert!(view == expected, "{what}：主持人与{} {}", member.app.my_name, diff(&expected, &view));
    }
    let disk = view_after_calculation(&reopened(path));
    assert!(disk == expected, "{what}：主持人与重开的文件 {}", diff(&expected, &disk));
}

fn close(apps: Vec<Box<SheetApp>>) {
    for mut member in apps.into_iter().rev() {
        member.leave_session();
    }
}
