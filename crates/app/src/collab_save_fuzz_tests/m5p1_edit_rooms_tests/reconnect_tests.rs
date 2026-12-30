use super::*;
use std::path::PathBuf;

const X1: (u32, u32) = (0, 23);
const Y1: (u32, u32) = (0, 24);

/// Clears `cleared` rows of B and saves, saves five more edits, and only then receives what a
/// member typed before hearing of either save.
fn typed_during_two_saves(env: &TestEnv, cleared: u32) {
    let mut wb = book(10.0);
    for r in 0..cleared {
        wb.sheet_mut(0).set(r, 1, number(2.0));
    }
    wb.sheet_mut(0).set(X1.0, X1.1, number(44.0));
    let path = env.path(&format!("fold-{cleared}.xlsx"));
    let mut apps = room(&path, &wb, &["旁观", "输入"]);
    apps[0].sel = (0, 1);
    apps[0].sel_end = (cleared - 1, 1);
    apps[0].clear_values();
    settle(&mut apps, "清空");
    apps[0].save(false);
    settle(&mut apps, "第一次保存");
    for c in 3..8 {
        edit(&mut apps[0], 0, c, &format!("{}", c + 120));
    }
    settle(&mut apps[..2], "五处编辑");
    apps[0].save(false);
    settle(&mut apps[..2], "第二次保存");

    edit(&mut apps[2], X1.0, X1.1, "81");
    edit(&mut apps[2], Y1.0, Y1.1, "82");
    settle(&mut apps, "迟到的输入");
    assert_one_result(&path, &mut apps, &format!("清空 {cleared} 格"));
    for a in &apps {
        let sheet = a.wb.sheet(0);
        let typed = [X1, Y1].map(|(r, c)| sheet.value(r, c));
        assert_eq!(typed, [81.0, 82.0].map(Value::Number), "清空 {cleared} 格：{}", a.app.my_name);
        assert!((0..cleared).all(|r| sheet.value(r, 1) == Value::Empty), "已清空的区域仍为空：{}", a.app.my_name);
    }
    close(apps);
}

#[test]
fn m5p1_629_an_edit_typed_before_a_large_save_reaches_every_member() {
    let env = environment("m5p1-629");
    for cleared in [100, 16_405] {
        typed_during_two_saves(&env, cleared);
    }
}

const ROWS: u32 = 60_000;

fn content(wb: &Workbook) -> (usize, Value, Value) {
    let sheet = wb.sheet(0);
    (sheet.len(), sheet.value(0, 0), sheet.value(ROWS - 1, 1))
}

fn long_room(env: &TestEnv, name: &str) -> (PathBuf, Vec<Box<SheetApp>>) {
    let mut wb = book(10.0);
    for r in 0..ROWS {
        wb.sheet_mut(0).set(r, 1, number(f64::from(1000 + r)));
    }
    let path = env.path(name);
    let mut apps = room(&path, &wb, &["甲"]);
    edit(&mut apps[1], 0, 0, "729");
    settle(&mut apps, "A1 改为 729");
    (path, apps)
}

fn full() -> (usize, Value, Value) {
    (ROWS as usize + 1, Value::Number(729.0), Value::Number(f64::from(1000 + ROWS - 1)))
}

fn save_copy(env: &TestEnv, app: &mut SheetApp, name: &str) -> Workbook {
    let copy = env.path(name);
    env.sc("SC_SAVE_AS", copy.to_str().unwrap());
    app.save(true);
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.tasks.saving.is_some() {
        app.poll_save();
        assert!(Instant::now() < deadline, "{}", app.status);
        std::thread::sleep(Duration::from_millis(5));
    }
    sheetcore::xlsx::load(&copy).unwrap_or_else(|e| panic!("{e:#} {}", app.status))
}

/// Polls until the member has begun to receive the whole workbook again.
fn begin_full_snapshot(apps: &mut [Box<SheetApp>]) {
    let ctx = eframe::egui::Context::default();
    apps[1].net.as_ref().unwrap().request_snapshot_resync();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !apps[1].doc.collab.in_snapshot {
        apps[0].poll_net();
        apps[1].poll_net_frame(&ctx);
        assert!(Instant::now() < deadline, "{}", apps[1].status);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn m5p1_729_losing_the_room_during_a_full_snapshot_keeps_the_previous_copy() {
    let env = environment("m5p1-729");
    let ctx = eframe::egui::Context::default();
    for leave in [false, true] {
        let (path, mut apps) = long_room(&env, &format!("lost-{leave}.xlsx"));
        begin_full_snapshot(&mut apps);
        if leave {
            apps[1].leave_session();
        } else {
            apps[1].net.as_ref().unwrap().disconnect_socket_for_test();
            // The room is gone for good, so the member cannot finish the snapshot either.
            let mut host = apps.remove(0);
            host.leave_session();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !apps[0].doc.collab.room_lost && apps[0].net.is_some() {
                apps[0].poll_net_frame(&ctx);
                assert!(Instant::now() < deadline, "{}", apps[0].status);
                std::thread::sleep(Duration::from_millis(2));
            }
            apps.insert(0, host);
        }
        assert_eq!(content(&apps[1].wb), full(), "主动离开={leave}：{}", apps[1].status);
        apps[1].leave_session();
        let copy = save_copy(&env, &mut apps[1], &format!("copy-{leave}.xlsx"));
        assert_eq!(content(&copy), full(), "主动离开={leave}：另存的副本");
        assert_eq!(content(&sheetcore::xlsx::load(&path).unwrap()).0, ROWS as usize + 1);
        close(apps);
    }
}

#[test]
fn m5p1_729_finished_full_and_delta_reconnects_hold_the_whole_workbook() {
    let env = environment("m5p1-729-finish");
    let (path, mut apps) = long_room(&env, "finish.xlsx");
    begin_full_snapshot(&mut apps);
    settle(&mut apps, "完整重连");
    assert_eq!(content(&apps[1].wb), full(), "{}", apps[1].status);

    apps[1].net.as_ref().unwrap().disconnect_socket_for_test();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut lost = false;
    while !lost || apps[1].doc.collab.room_lost || apps[1].doc.collab.in_snapshot {
        pump(&mut apps);
        lost |= apps[1].doc.collab.room_lost;
        assert!(Instant::now() < deadline, "{}", apps[1].status);
        std::thread::sleep(Duration::from_millis(3));
    }
    settle(&mut apps, "增量重连");
    assert_eq!(content(&apps[1].wb), full(), "{}", apps[1].status);
    edit(&mut apps[0], 0, 0, "730");
    settle(&mut apps, "重连后继续编辑");
    assert_eq!(apps[1].wb.sheet(0).value(0, 0), Value::Number(730.0));
    apps[0].save(false);
    settle(&mut apps, "保存");
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(730.0));
    close(apps);
}
