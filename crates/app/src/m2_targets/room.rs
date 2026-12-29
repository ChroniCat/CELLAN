//! 本机回环控制组。每例在 TestEnv 内创建一份全新文件，主持人及成员由现有夹具加入同一基线。
//! 写入侧调用真实命令。只在接收侧轮询应用，禁止把发送侧工作簿或历史拷给接收侧。
use super::*;
use crate::document_tests::sharing_fixes_tests::connect_shared_drive_delegated_pair;
use std::time::{Duration, Instant};

#[cfg(test)]
fn connected(
    env: &TestEnv,
    seed: impl FnOnce(&mut Workbook),
) -> (egui::Context, Box<SheetApp>, Box<SheetApp>) {
    let ctx = egui::Context::default();
    let mut w = Workbook::new_blank();
    w.sheets.truncate(1);
    w.sheet_mut(0).name = "Data".into();
    w.sheets.push(Sheet::new("Report"));
    seed(&mut w);
    let (_, mut h, mut g) = connect_shared_drive_delegated_pair(env, "pair.xlsx", w);
    for app in [&mut *h, &mut *g] {
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.app.autosave = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.backup_enabled = false;
        assert_eq!(app.sheet_idx, 0);
        assert_eq!(app.wb.sheet(0).name, "Data");
        assert_eq!(app.wb.sheet(1).name, "Report");
    }
    (ctx, h, g)
}

#[track_caller]
#[cfg(test)]
fn settle(h: &mut SheetApp, g: &mut SheetApp, stage: &str, ready: impl Fn(&Workbook) -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        for app in [&mut *h, &mut *g] {
            app.drain_collab_outbox_frame();
            app.poll_net();
            app.sync_history();
        }
        assert!(
            h.net.is_some() && g.net.is_some(),
            "disconnected during {stage}"
        );
        if !g.doc.collab.in_snapshot
            && h.doc.collab.outbox.is_empty()
            && g.doc.collab.outbox.is_empty()
            && ready(&g.wb)
        {
            break;
        }
        assert!(
            Instant::now() < until,
            "{stage}, host={}, guest={}",
            h.status,
            g.status
        );
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[cfg(test)]
fn request_room_shift(h: &mut SheetApp, g: &mut SheetApp, insert: bool) {
    let depth = h.undo.depth().0;
    let seq = h.doc.collab.shift_intro.applied_seq;
    internal_refresh::request_shift(h, false, insert, 1);
    let until = Instant::now() + Duration::from_secs(10);
    while h.doc.collab.shift_intro.applied_seq == seq
        || g.doc.collab.shift_intro.applied_seq != h.doc.collab.shift_intro.applied_seq
    {
        for app in [&mut *h, &mut *g] {
            app.drain_collab_outbox_frame();
            app.poll_net();
            app.sync_history();
        }
        assert!(
            Instant::now() < until,
            "shift, host={}, guest={}",
            h.status,
            g.status
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    assert_eq!(h.undo.depth(), (depth + 1, 0), "{}", h.status);
    assert!(h.switch_sheet_view(0));
}

#[cfg(test)]
fn linked(env: &TestEnv) -> (egui::Context, Box<SheetApp>, Box<SheetApp>) {
    let (ctx, mut h, mut g) = connected(env, |w| {
        for r in 0..3 {
            w.sheet_mut(1).set(r, 0, number(f64::from(11 * (r + 1))));
        }
        w.sheet_mut(0).set(3, 0, number(999.));
        w.sheet_mut(0).set(4, 0, number(777.));
    });
    internal_refresh::link(&mut h, &ctx, "Report!A1:A3");
    let expected = h.wb.sources.clone();
    settle(&mut h, &mut g, "link A1:A3", |w| {
        w.sources == expected && w.sheet(0).formula_of(2, 0) == Some("=Report!A3")
    });
    assert_eq!(
        internal_refresh::line(&h.wb, false),
        internal_refresh::line(&g.wb, false)
    );
    (ctx, h, g)
}

#[test]
fn link_room_shrink_publishes_retirement_and_size_then_one_undo_restores_both() {
    let env = TestEnv::new("m2-room-shrink");
    let (ctx, mut h, mut g) = linked(&env);
    request_room_shift(&mut h, &mut g, false);
    let old = h.wb.sources.clone();
    assert_eq!((old[0].rows, old[0].cols), (3, 1));
    let before = internal_refresh::line(&h.wb, false);
    assert_eq!(before[2].1.as_deref(), Some("=Report!A2"));
    settle(&mut h, &mut g, "source deletion", |w| {
        w.sources == old
            && w.sheet(1).value(1, 0) == Value::Number(33.)
            && w.sheet(0).formula_of(2, 0) == Some("=Report!A2")
    });
    assert_eq!(internal_refresh::line(&g.wb, false), before);
    let depth = h.undo.depth().0;
    h.ribbon_action("RefreshImport", &ctx);
    h.finish_csv_probe();
    assert_eq!(h.undo.depth(), (depth + 1, 0), "{}", h.status);
    internal_refresh::expect_line(&h.wb, false, &[11., 33.]);
    let refreshed = h.wb.sources.clone();
    let matches = |w: &Workbook| {
        w.sources == refreshed
            && w.sheet(0).formula_of(1, 0) == Some("=Report!A2")
            && w.sheet(0).formula_of(2, 0).is_none()
            && w.sheet(0).value(2, 0) == Value::Empty
    };
    settle(&mut h, &mut g, "retire A3 and resize", matches);
    internal_refresh::expect_line(&g.wb, false, &[11., 33.]);
    h.do_undo(false);
    assert_eq!(h.undo.depth(), (depth, 1));
    settle(&mut h, &mut g, "undo tail and size", |w| {
        w.sources == old
            && w.sheet(0).formula_of(1, 0) == before[1].1.as_deref()
            && w.sheet(0).formula_of(2, 0) == before[2].1.as_deref()
    });
    assert_eq!(h.wb.sources, old);
    assert_eq!(internal_refresh::line(&g.wb, false), before);
    assert_eq!(internal_refresh::line(&h.wb, false), before);
    h.do_undo(true);
    settle(&mut h, &mut g, "redo tail and size", matches);
    internal_refresh::expect_line(&g.wb, false, &[11., 33.]);
    internal_refresh::expect_line(&reopen(&env, "host-shrink.xlsx", &h.wb), false, &[11., 33.]);
    g.leave_session();
    h.leave_session();
}

#[test]
fn link_room_rejected_growth_never_overwrites_either_members_999() {
    let env = TestEnv::new("m2-room-grow");
    let _lang = env.chinese_controls();
    let (ctx, mut h, mut g) = linked(&env);
    request_room_shift(&mut h, &mut g, true);
    let old = h.wb.sources.clone();
    let prior = internal_refresh::line(&h.wb, false);
    assert_eq!(prior[3], (Value::Number(999.), None));
    settle(&mut h, &mut g, "source insertion", |w| {
        w.sources == old
            && w.sheet(1).value(3, 0) == Value::Number(33.)
            && w.sheet(0).formula_of(2, 0) == Some("=Report!A4")
    });
    assert_eq!(internal_refresh::line(&g.wb, false), prior);
    let stamp = (h.doc_gen, h.wb.dirty, h.undo.depth());
    h.ribbon_action("RefreshImport", &ctx);
    h.finish_csv_probe();
    assert!(h.status.contains("A4"), "{}", h.status);
    assert_eq!((h.doc_gen, h.wb.dirty, h.undo.depth()), stamp);
    h.sel = (4, 2);
    h.sel_end = h.sel;
    h.begin_edit(Some("77".into()));
    assert!(h.commit_edit(None), "{}", h.status);
    settle(&mut h, &mut g, "C5 marker", |w| {
        w.sheet(0).value(4, 2) == Value::Number(77.)
    });
    for w in [&h.wb, &g.wb] {
        assert_eq!(w.sources, old);
        assert_eq!(internal_refresh::line(w, false), prior);
    }
    g.leave_session();
    h.leave_session();
}
