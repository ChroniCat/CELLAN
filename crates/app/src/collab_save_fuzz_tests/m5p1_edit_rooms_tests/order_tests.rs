use super::*;
use eframe::egui;
use std::path::PathBuf;

const SOURCE: &str = "源表";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Write {
    Merge,
    Column,
}

fn source(wb: &Workbook) -> usize {
    wb.sheets.iter().position(|s| s.name == SOURCE).unwrap()
}

/// Merges F:G in one row, or fills forty rows of F with one paste.
fn write(app: &mut SheetApp, row: u32, what: Write) {
    let si = source(&app.wb);
    app.activate_sheet_tab(si);
    app.sel = (row, 5);
    app.sel_end = (row, 5);
    match what {
        Write::Merge => {
            app.sel_end = (row, 6);
            app.toggle_merge(true);
        }
        Write::Column => {
            app.paste_values_visible_ext(Some(["789"; 40].join("\n")), None);
        }
    }
}

fn holds(sheet: &Sheet, row: u32, what: Write) -> bool {
    match what {
        Write::Merge => sheet.merges.contains(&(row, 5, row, 6)),
        Write::Column => sheet.value(row + 39, 5) == Value::Number(789.0),
    }
}

fn copy_source(app: &mut SheetApp) {
    let si = source(&app.wb);
    app.duplicate_sheet(si);
}

fn assert_same(apps: &mut [Box<SheetApp>], what: &str) {
    settle(apps, what);
    let wait = Instant::now() + Duration::from_secs(4);
    loop {
        let views: Vec<_> = apps.iter().map(|a| describe(&a.wb)).collect();
        let Some(other) = views.iter().position(|v| *v != views[0]) else { return };
        assert!(
            Instant::now() < wait,
            "{what}：主持人与{} {}\n{:?}",
            apps[other].app.my_name,
            diff(&views[0], &views[other]),
            apps.iter().map(|a| a.status.clone()).collect::<Vec<_>>()
        );
        for _ in 0..10 {
            pump(apps);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn copy_room(path: &Path) -> Vec<Box<SheetApp>> {
    let mut wb = book(10.0);
    let mut sheet = Sheet::new(SOURCE);
    sheet.set(0, 0, number(1.0));
    wb.sheets.push(sheet);
    room(path, &wb, &["甲", "乙"])
}

/// The new sheet stands right after its source.
fn newest_copy(wb: &Workbook, before: &[String]) -> usize {
    wb.sheets.iter().position(|s| !before.contains(&s.name)).expect("副本已建立")
}

fn names(wb: &Workbook) -> Vec<String> {
    wb.sheets.iter().map(|s| s.name.clone()).collect()
}

#[test]
fn m5p1_710_a_copy_follows_the_writes_accepted_before_it_and_only_those() {
    let env = environment("m5p1-710-order");
    let path = env.path("order.xlsx");
    let mut apps = copy_room(&path);
    let mut row = 2;
    for what in [Write::Merge, Write::Column] {
        for (writer, copier) in [(0, 1), (2, 1), (1, 0), (1, 1)] {
            let step = format!("{what:?} 写 {writer} 复制 {copier}");
            let before = names(&apps[0].wb);
            write(&mut apps[writer], row, what);
            assert_same(&mut apps, &step);
            copy_source(&mut apps[copier]);
            assert_same(&mut apps, &step);
            for a in &apps {
                let copy = newest_copy(&a.wb, &before);
                assert!(holds(a.wb.sheet(copy), row, what), "{step}：先写后复制，{}", a.app.my_name);
            }
            // The source goes on changing. The copy does not.
            write(&mut apps[writer], row + 50, what);
            assert_same(&mut apps, &step);
            for a in &apps {
                let copy = newest_copy(&a.wb, &before);
                assert!(!holds(a.wb.sheet(copy), row + 50, what), "{step}：先复制后写，{}", a.app.my_name);
                assert!(holds(a.wb.sheet(source(&a.wb)), row + 50, what), "{step}：原表保留后来的改动");
            }
            row += 100;
        }
    }
    assert_one_result(&path, &mut apps, "先后两组保存");
    close(apps);
}

#[test]
fn m5p1_710_interleaved_writes_leave_one_copy_for_the_whole_room() {
    let env = environment("m5p1-710-race");
    let path = env.path("race.xlsx");
    let mut apps = copy_room(&path);
    let mut row = 2;
    for what in [Write::Merge, Write::Column] {
        for (writer, copier) in [(0, 1), (2, 1), (1, 0), (1, 1)] {
            for polls in 0..4 {
                for write_first in [false, true] {
                    let step = format!("{what:?} 写 {writer} 复制 {copier} 间隔 {polls} 先写 {write_first}");
                    let before = names(&apps[0].wb);
                    if write_first {
                        write(&mut apps[writer], row, what);
                    } else {
                        copy_source(&mut apps[copier]);
                    }
                    for _ in 0..polls {
                        for a in &mut apps {
                            a.poll_net();
                        }
                        std::thread::sleep(Duration::from_millis(3));
                    }
                    if write_first {
                        copy_source(&mut apps[copier]);
                    } else {
                        write(&mut apps[writer], row, what);
                    }
                    let write_status = apps[writer].status.clone();
                    let held_before = holds(apps[writer].wb.sheet(source(&apps[writer].wb)), row, what);
                    assert_same(&mut apps, &step);
                    assert_eq!(apps[0].wb.sheets.len(), before.len() + 1, "{step}：{}", apps[copier].status);
                    for a in &apps {
                        assert!(holds(a.wb.sheet(source(&a.wb)), row, what), "{step}：原表的写入仍在，写入后 {held_before} {write_status}，最终 {} {}", a.app.my_name, a.status);
                    }
                    // Keep the workbook small.
                    let copy = newest_copy(&apps[0].wb, &before);
                    apps[0].delete_sheet(copy);
                    if apps[0].dialogs.collab_chart_app.delete_sheet_confirm.is_some() {
                        apps[0].confirm_delete_sheet();
                    }
                    assert_same(&mut apps, &step);
                    row += 50;
                }
            }
        }
    }
    copy_source(&mut apps[1]);
    write(&mut apps[0], row, Write::Column);
    assert_same(&mut apps, "保存前的交错");
    assert_one_result(&path, &mut apps, "交错后保存");
    close(apps);
}

#[test]
fn m5p1_710_known_seeds_save_the_same_copy() {
    for (seed, autosave, handover) in [(63, false, false), (242, true, true)] {
        run_seed(seed, autosave, handover).unwrap_or_else(|e| panic!("编号 {seed}：{e}"));
    }
}

fn c2(app: &SheetApp) -> Value {
    app.wb.sheet(0).value(1, 2)
}

fn budget_room(env: &TestEnv, name: &str, members: &[&str]) -> (PathBuf, Vec<Box<SheetApp>>) {
    let mut wb = book(10.0);
    wb.sheet_mut(0).set(1, 2, number(100.0));
    let path = env.path(name);
    let mut apps = room(&path, &wb, members);
    settle(&mut apps, "开始");
    (path, apps)
}

fn confirmed(app: &SheetApp) -> u64 {
    app.net.as_ref().unwrap().acked_op_ts()
}

/// The member's 7654 is confirmed and reaches the third member while the host has yet to draw it.
fn confirm_before_the_host_draws(apps: &mut [Box<SheetApp>]) {
    let before = confirmed(&apps[1]);
    edit(&mut apps[1], 1, 2, "7654");
    apps[1].drain_collab_outbox_all();
    let deadline = Instant::now() + Duration::from_secs(8);
    while confirmed(&apps[1]) == before || c2(&apps[2]) != Value::Number(7654.0) {
        for member in &mut apps[1..] {
            member.poll_net();
        }
        assert!(Instant::now() < deadline, "成员的改动没有得到确认");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!((c2(&apps[0]), apps[0].wb.dirty), (Value::Number(100.0), false));
}

fn save_alone(app: &mut SheetApp) {
    app.save(false);
    let deadline = Instant::now() + Duration::from_secs(8);
    while app.tasks.saving.is_some() {
        app.poll_save();
        assert!(Instant::now() < deadline, "{}", app.status);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.wb.dirty, "{}", app.status);
}

#[test]
fn m5p1_667_stopping_takes_in_the_edits_the_room_already_confirmed() {
    let env = environment("m5p1-667-stop");
    let (path, mut apps) = budget_room(&env, "stop.xlsx", &["甲", "乙"]);
    confirm_before_the_host_draws(&mut apps);
    apps[0].leave_session_when_saved();
    assert!(apps[0].net.is_none());
    assert_eq!((c2(&apps[0]), apps[0].wb.dirty), (Value::Number(7654.0), true), "已确认的值进入主持人的工作簿");
    save_alone(&mut apps[0]);
    assert_eq!(reopened(&path).sheet(0).value(1, 2), Value::Number(7654.0));
    close(apps);
}

fn wait_for_lost_room(app: &mut SheetApp) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !app.doc.collab.room_lost {
        app.poll_net();
        assert!(Instant::now() < deadline, "{}", app.status);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn m5p1_667_an_edit_after_the_stop_stays_with_its_author() {
    let env = environment("m5p1-667-late");
    let (path, mut apps) = budget_room(&env, "late.xlsx", &["甲"]);
    let before = confirmed(&apps[1]);
    apps[0].leave_session_when_saved();
    edit(&mut apps[1], 1, 2, "7654");
    apps[1].drain_collab_outbox_all();
    wait_for_lost_room(&mut apps[1]);
    assert_eq!(confirmed(&apps[1]), before, "停止后不再确认");
    assert_eq!((c2(&apps[1]), apps[1].wb.dirty), (Value::Number(7654.0), true));
    assert_eq!((c2(&apps[0]), apps[0].wb.dirty), (Value::Number(100.0), false));
    // The author takes the room over and saves the edit.
    apps.remove(0);
    apps[0].promote_to_host();
    assert!(apps[0].net.as_ref().is_some_and(|n| n.hosting), "{}", apps[0].status);
    save_alone(&mut apps[0]);
    assert_eq!(reopened(&path).sheet(0).value(1, 2), Value::Number(7654.0));
    close(apps);
}

fn close_window(app: &mut SheetApp) -> bool {
    let mut input = egui::RawInput::default();
    input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().events.push(egui::ViewportEvent::Close);
    let output = egui::Context::default().run(input, |ctx| app.commit_edit_before_close(ctx));
    !output.viewport_output[&egui::ViewportId::ROOT].commands.contains(&egui::ViewportCommand::CancelClose)
}

#[test]
fn m5p1_667_closing_the_window_or_tab_never_drops_a_confirmed_edit() {
    let env = environment("m5p1-667-close");
    // An edit waits for the host: neither the window nor the tab may go.
    for tab in [false, true] {
        let (path, mut apps) = budget_room(&env, &format!("waiting-{tab}.xlsx"), &["甲", "乙"]);
        confirm_before_the_host_draws(&mut apps);
        let host = &mut *apps[0];
        let (uid, active) = (host.doc_uid, host.workspace.active_tab);
        if tab {
            // The last check before this step found nothing to save.
            crate::doc_io::tabs::force_close_tab(host, active);
        } else {
            assert!(!close_window(host));
        }
        assert_eq!(host.doc_uid, uid, "工作簿仍然打开");
        settle(&mut apps, "处理已确认的改动");
        assert_eq!((c2(&apps[0]), apps[0].wb.dirty), (Value::Number(7654.0), true));
        apps[0].workspace.tab_close_confirm = None;
        apps[0].save(false);
        settle(&mut apps, "保存");
        assert_eq!(reopened(&path).sheet(0).value(1, 2), Value::Number(7654.0));
        close(apps);
    }
    // Nothing waits: from the moment the window may close, the room confirms nothing more.
    let (_, mut apps) = budget_room(&env, "idle.xlsx", &["甲"]);
    let before = confirmed(&apps[1]);
    assert!(close_window(&mut apps[0]), "{}", apps[0].status);
    edit(&mut apps[1], 1, 2, "7654");
    apps[1].drain_collab_outbox_all();
    for _ in 0..60 {
        apps[1].poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(confirmed(&apps[1]), before, "窗口开始关闭后不再确认");
    apps[0].exit_collab_session(crate::collab_outbox::SessionExitReason::CloseWindow);
    wait_for_lost_room(&mut apps[1]);
    assert_eq!((c2(&apps[1]), apps[1].wb.dirty), (Value::Number(7654.0), true));
    apps.remove(0);
    close(apps);
}

#[test]
fn m5p1_667_a_close_that_is_called_off_goes_on_accepting() {
    let env = environment("m5p1-667-resume");
    let (_, mut apps) = budget_room(&env, "resume.xlsx", &["甲"]);
    assert!(close_window(&mut apps[0]));
    // The window stays after all, for example because another document asks first.
    edit(&mut apps[1], 1, 2, "7654");
    apps[1].drain_collab_outbox_all();
    edit(&mut apps[0], 5, 0, "1");
    assert!(!close_window(&mut apps[0]), "主持人又有了未保存的改动");
    settle(&mut apps, "继续共享");
    assert_same(&mut apps, "继续共享");
    assert_eq!(c2(&apps[0]), Value::Number(7654.0));
    close(apps);
}
