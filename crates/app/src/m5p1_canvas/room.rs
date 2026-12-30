#![cfg(test)]
//! 共享工作簿：成员、主持人、磁盘文件和后加入者看到的单元格内容是否一致。

use super::native::{BLUE, GREEN, RED, picture_color, save_with_pictures};
use super::*;
use crate::ai_agent::ToolCallSpec;
use crate::ai_sandbox::{HostRequest, HostResponse, SandboxHost, host_ops::WorkbookBridge};
use crate::session_lock;
use sheetcore::cell_shift_patch::ConditionalPastePatch;
use sheetcore::richtext::RichRun;
use sheetcore::structural::Structural;
use sheetcore::sync::CellShiftPhase;
use sheetcore::tx::RoomTxPatch;
use sheetcore::xlinks::{ExternalBook, break_link};

struct Room {
    path: PathBuf,
    peers: Vec<Box<SheetApp>>,
    ctx: Context,
}

impl Room {
    /// 两个客户端打开同一份共享文件，第一个是主持人。
    fn open(env: &TestEnv, tag: &str, build: impl FnOnce(&Path)) -> Self {
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let path = env.path(&format!("room/{tag}.xlsx"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        build(&path);
        session_lock::set_dir_marked_shared(&path, true).unwrap();
        let mut room = Self { path, peers: Vec::new(), ctx: Context::default() };
        room.join();
        room.join();
        assert!(room.peers[0].net.as_ref().unwrap().hosting);
        room
    }

    /// 再来一位成员，等到他拿到完整内容。
    fn join(&mut self) {
        let mut a = SheetApp::new_with_context(&self.ctx, None);
        a.app.my_name = format!("editor-{}", self.peers.len());
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.local_history = false;
        a.wb = xlsx::load(&self.path).unwrap();
        a.doc.calc.deps = sheetcore::formula::deps::Deps::build(&a.wb).into();
        a.doc.calc.deps_built = true;
        a.try_auto_join();
        self.peers.push(a);
        self.wait("everyone in the room", |ps| Self::joined(ps));
    }

    fn joined(peers: &[Box<SheetApp>]) -> bool {
        let room = peers[0].net.as_ref().map(|n| n.session_id.clone());
        peers.iter().enumerate().all(|(i, p)| {
            p.net.as_ref().is_some_and(|n| {
                if i == 0 {
                    n.hosting && n.host_peer_count() == Some(peers.len() as u32)
                } else {
                    n.is_live()
                        && Some(n.connected_room_id().to_string()) == room
                        && p.doc.collab.joined_doc
                        && !p.doc.collab.room_lost
                        && !p.doc.collab.in_snapshot
                }
            })
        })
    }

    fn poll(&mut self) {
        for p in &mut self.peers {
            p.poll_net();
            p.drain_collab_outbox_frame();
            p.sync_history();
            p.sync_coord_epoch_side_effects();
            p.poll_audit_async();
            p.poll_silent_recalc();
            p.start_silent_recalc(&self.ctx);
            p.poll_save();
        }
    }

    fn wait(&mut self, what: &str, done: impl Fn(&[Box<SheetApp>]) -> bool) {
        let start = Instant::now();
        loop {
            self.poll();
            if done(&self.peers) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "waiting for {what}: {:?}",
                self.peers.iter().map(|p| p.status.clone()).collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    /// 让已经发出的消息都走完。
    fn rest(&mut self) {
        for _ in 0..60 {
            self.poll();
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    fn reconnect(&mut self, who: usize) {
        let net = self.peers[who].net.as_ref().unwrap();
        let old = net.outbox_session_id();
        net.disconnect_socket_for_test();
        self.wait("the member to come back", |ps| {
            Self::joined(ps) && ps[who].net.as_ref().unwrap().outbox_session_id() != old
        });
        self.rest();
    }

    fn save(&mut self) -> Workbook {
        self.peers[0].save(false);
        self.wait("the host to save", |ps| !ps[0].has_pending_save() && !ps[0].wb.dirty);
        xlsx::load(&self.path).unwrap()
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        for p in self.peers.iter_mut().rev() {
            p.leave_session();
        }
    }
}

fn picture_room(env: &TestEnv, tag: &str) -> Room {
    Room::open(env, tag, |path| {
        let mut wb = Workbook::new_blank();
        for (r, v) in [20.0, 10.0, 30.0].into_iter().enumerate() {
            wb.sheet_mut(0).set(r as u32, 1, num(v));
        }
        save_with_pictures(path, &mut wb, &[((0, 0), RED), ((1, 0), GREEN), ((2, 0), BLUE)]);
    })
}

/// A 列前四格的图片颜色和 B 列前四格的数。
type Rows = [(Option<[u8; 3]>, String); 4];

fn rows(path: &Path) -> Rows {
    let wb = xlsx::load(path).unwrap();
    [0, 1, 2, 3].map(|r| (picture_color(path, (r, 0)), wb.sheet(0).value(r, 1).display()))
}

const AT_TOP: fn() -> Rows = || {
    [
        (Some(RED), "20".into()),
        (Some(GREEN), "10".into()),
        (Some(BLUE), "30".into()),
        (None, String::new()),
    ]
};

const ONE_DOWN: fn() -> Rows = || {
    [
        (None, String::new()),
        (Some(RED), "20".into()),
        (Some(GREEN), "10".into()),
        (Some(BLUE), "30".into()),
    ]
};

fn check_copies(env: &TestEnv, room: &Room, want: Rows, case: &str) {
    for (i, p) in room.peers.iter().enumerate() {
        let copy = env.path(&format!("copy-{i}.xlsx"));
        xlsx::save_atomic(&copy, &p.wb).unwrap();
        assert_eq!(rows(&copy), want, "{case}: copy saved by member {i}");
    }
}

#[test]
fn m5p1_631_in_cell_pictures_follow_their_rows_after_a_full_sync() {
    let env = TestEnv::new("m5p1-631");
    for (actor, again) in [(1, false), (0, false), (1, true), (0, true)] {
        let case = format!("row inserted by {actor}, reconnected {again}");
        let mut room = picture_room(&env, &format!("pictures-{actor}-{again}"));
        if again {
            room.reconnect(1);
        }
        let bound = room.peers[0].wb.sheet(0).rich_vm.clone();
        assert_eq!(bound.len(), 3);
        assert_eq!(room.peers[1].wb.sheet(0).rich_vm, bound, "{case}");
        check_copies(&env, &room, AT_TOP(), &case);
        room.peers[actor].structural(Structural::InsertRows { at: 0, n: 1 });
        room.wait("the new row", |ps| {
            ps.iter().all(|p| {
                p.wb.sheet(0).value(3, 1) == Value::Number(30.0)
                    && !p.net.as_ref().unwrap().pending_structure()
            })
        });
        room.rest();
        check_copies(&env, &room, ONE_DOWN(), &case);
        room.peers[actor].do_undo(false);
        room.wait("the row to go", |ps| ps.iter().all(|p| p.wb.sheet(0).value(0, 1) == Value::Number(20.0)));
        room.rest();
        check_copies(&env, &room, AT_TOP(), &case);
        room.peers[actor].do_undo(true);
        room.wait("the row again", |ps| ps.iter().all(|p| p.wb.sheet(0).value(3, 1) == Value::Number(30.0)));
        room.rest();
        // 后加入的人既看到主持人尚未保存的行，也看到各行自己的图。
        room.join();
        room.rest();
        check_copies(&env, &room, ONE_DOWN(), &format!("{case}, late member"));
        room.save();
        assert_eq!(rows(&room.path), ONE_DOWN(), "{case}");
    }
}

/// A1 的文字，以及每段的文字和是否加粗。
fn runs(wb: &Workbook) -> (String, Vec<(String, bool)>) {
    let sh = wb.sheet(0);
    let runs = sh.rich.get(&(0, 0)).into_iter().flatten().map(|r| (r.text.to_string(), r.bold)).collect();
    (sh.value(0, 0).display(), runs)
}

fn overwrite(a: &mut SheetApp, way: &str) {
    a.sel = (0, 0);
    a.sel_end = (0, 0);
    match way {
        "replace" | "replace all" => {
            a.find.find = "ABCD".into();
            a.find.replace = "EFGH".into();
            a.find.whole_cell = true;
            if way == "replace" { a.replace_current() } else { a.replace_all() }
        }
        "set_cells" => {
            let sheet = a.wb.sheet(0).name.clone();
            let call = ToolCallSpec {
                name: "set_cells".into(),
                arguments: serde_json::json!({"sheet": sheet, "edits": [{"cell": "A1", "value": "EFGH"}]}),
            };
            a.apply_ai_write_tool_for_test(&call, false).unwrap();
        }
        "wb_set_cells" => {
            let mut bridge = WorkbookBridge::from_app(a, &[], None).unwrap();
            let call = HostRequest {
                name: "wb_set_cells".into(),
                args: vec![serde_json::json!([{"cell": "A1", "value": "EFGH"}])],
                kwargs: Default::default(),
            };
            assert!(matches!(bridge.handle_call(call), HostResponse::Ok { .. }));
            bridge.into_patch().commit_to_app(a).unwrap();
        }
        _ => {
            a.begin_edit(Some("EFGH".into()));
            assert!(a.commit_edit(None));
        }
    }
}

fn check_overwrite(env: &TestEnv, way: &str, actor: usize, save_between: bool) {
    let case = format!("{way} by {actor}, saved between: {save_between}");
    let mut room = Room::open(env, &format!("{way}-{actor}-{save_between}"), |path| {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, text("ABCD"));
        let bold = RichRun { bold: true, ..RichRun::plain("CD") };
        wb.sheet_mut(0).rich.insert((0, 0), vec![RichRun::plain("AB"), bold]);
        xlsx::save_atomic(path, &wb).unwrap();
    });
    let old = ("ABCD".to_string(), vec![("AB".to_string(), false), ("CD".to_string(), true)]);
    let new = ("EFGH".to_string(), Vec::new());
    let everyone = |room: &mut Room, want: &(String, Vec<(String, bool)>), step: &str| {
        room.wait(step, |ps| ps.iter().all(|p| p.wb.sheet(0).value(0, 0).display() == want.0));
        room.rest();
        for (i, p) in room.peers.iter().enumerate() {
            assert_eq!(&runs(&p.wb), want, "{case}: {step} on member {i}");
        }
    };
    everyone(&mut room, &old, "joining");
    overwrite(&mut room.peers[actor], way);
    everyone(&mut room, &new, "writing");
    if save_between {
        assert_eq!(runs(&room.save()), new, "{case}");
        room.rest();
    }
    if way == "replace" && save_between {
        // A room without a format-bearing edit cannot restore only the text and lose the runs.
        let depth = room.peers[actor].undo.depth();
        room.peers[actor].net.as_ref().unwrap().set_conditional_paste_for_test(false);
        assert!(!room.peers[actor].apply_undo(false));
        assert_eq!(room.peers[actor].undo.depth(), depth);
        assert!(room.peers[actor].status.contains("升级"));
        room.peers[actor].net.as_ref().unwrap().set_conditional_paste_for_test(true);
        everyone(&mut room, &new, "refused");
    }
    room.peers[actor].do_undo(false);
    everyone(&mut room, &old, "undo");
    assert_eq!(runs(&room.save()), old, "{case}: saved file");
    room.join();
    everyone(&mut room, &old, "a late member");
    room.peers[actor].do_undo(true);
    everyone(&mut room, &new, "redo");
    assert_eq!(runs(&room.save()), new, "{case}: saved file after redo");
}

#[test]
fn m5p1_1709_a_members_undo_returns_the_character_formats_to_everyone() {
    let env = TestEnv::new("m5p1-1709");
    for way in ["replace", "replace all", "set_cells", "wb_set_cells"] {
        check_overwrite(&env, way, 1, true);
    }
    check_overwrite(&env, "replace", 1, false);
    check_overwrite(&env, "set_cells", 1, false);
}

#[test]
fn m5p1_1709_the_hosts_undo_returns_the_character_formats_to_everyone() {
    let env = TestEnv::new("m5p1-1709-host");
    for way in ["replace", "replace all", "set_cells", "wb_set_cells", "typed"] {
        check_overwrite(&env, way, 0, true);
    }
    check_overwrite(&env, "typed", 1, false);
}

/// A、B 两条外链，A1 引用 A（3 × 2），A2 引用 B。
fn linked(env: &TestEnv) -> Ui {
    let path = env.path("host.xlsx");
    let mut t = Ui::with(|wb| {
        for (i, target) in ["A.xlsx", "B.xlsx"].into_iter().enumerate() {
            let mut link = ExternalBook {
                index: i + 1,
                target: target.into(),
                part: format!("xl/externalLinks/externalLink{}.xml", i + 1),
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            };
            link.cache.insert((0, 0, 0), Value::Number(3.0 + i as f64));
            wb.links.push(link);
        }
        wb.names.push(("RateA".into(), None, "=[1]Sheet1!$A$1".into()));
        wb.sheet_mut(0).set(0, 0, formula("=[1]Sheet1!A1*2"));
        wb.sheet_mut(0).set(1, 0, formula("=[2]Sheet1!A1*2"));
    });
    t.a.wb.path = Some(path);
    t
}

fn ask_to_break_first(wb: &Workbook) -> std::sync::Arc<RoomTxPatch> {
    let mut after = wb.clone();
    break_link(&mut after, 0);
    let patch = ConditionalPastePatch::between_broken_link(wb, &after, 0, 0).unwrap();
    std::sync::Arc::new(RoomTxPatch::ConditionalPaste(patch))
}

fn run_request(a: &mut SheetApp, patch: std::sync::Arc<RoomTxPatch>) -> bool {
    a.validate_room_tx_request(2, CellShiftPhase::Forward, patch)
        .is_ok_and(|p| a.commit_room_tx(2, 101, CellShiftPhase::Forward, p, 1, 0, 0, 1))
}

#[test]
fn m5p1_443_breaking_a_link_is_refused_once_its_source_was_changed() {
    let env = TestEnv::new("m5p1-443");
    // 换了来源：同一部件改指 C，算过或没算过都一样。
    for recalc in [false, true] {
        let mut t = linked(&env);
        let request = ask_to_break_first(&t.a.wb);
        t.a.change_external_link_source(0, env.path("C.xlsx")).unwrap();
        if recalc {
            sheetcore::formula::recalc_all_force(&mut t.a.wb);
        }
        let before = t.a.wb.clone();
        assert!(!run_request(&mut t.a, request), "recalc={recalc}");
        assert_eq!(t.a.wb.links, before.links);
        assert!(t.a.wb.links[0].target.ends_with("C.xlsx"));
        assert_eq!(cell(&t.a.wb, 0, 0, 0), cell(&before, 0, 0, 0));
        assert_eq!(t.a.wb.sheet(0).formula_of(0, 0), Some("=[1]Sheet1!A1*2"));
        assert_eq!(t.a.wb.names, before.names);
        // 按现在的来源重新断开则可以。
        let fresh = ask_to_break_first(&t.a.wb);
        assert!(run_request(&mut t.a, fresh), "{}", t.a.status);
        assert_eq!(t.a.wb.links.len(), 1);
    }
    // 来源没换，但已经重新读到别的数，旧请求不能把旧数写死。
    let mut t = linked(&env);
    let request = ask_to_break_first(&t.a.wb);
    t.a.wb.links[0].cache.insert((0, 0, 0), Value::Number(50.0));
    sheetcore::formula::recalc_all_force(&mut t.a.wb);
    assert!(!run_request(&mut t.a, request));
    assert_eq!(cell(&t.a.wb, 0, 0, 0), (Some("=[1]Sheet1!A1*2".into()), "100".into()));
}

#[test]
fn m5p1_443_refreshing_or_moving_another_link_does_not_stop_the_break() {
    let env = TestEnv::new("m5p1-443-other");
    for refreshed in [false, true] {
        let mut t = linked(&env);
        let request = ask_to_break_first(&t.a.wb);
        if refreshed {
            t.a.wb.links[1].cache.insert((0, 0, 0), Value::Number(99.0));
            t.a.wb.links[1].refreshed = true;
            sheetcore::formula::recalc_all_force(&mut t.a.wb);
        }
        assert!(run_request(&mut t.a, request), "{}", t.a.status);
        sheetcore::formula::recalc_all_force(&mut t.a.wb);
        assert_eq!(t.a.wb.links.len(), 1);
        assert_eq!(t.a.wb.links[0].target, "B.xlsx");
        assert_eq!(cell(&t.a.wb, 0, 0, 0), (None, "6".into()));
        let b = if refreshed { "198" } else { "8" };
        assert_eq!(cell(&t.a.wb, 0, 1, 0), (Some("=[1]Sheet1!A1*2".into()), b.into()));
    }
}
