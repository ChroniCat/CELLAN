//! 本机回环控制组。每例在 TestEnv 内创建一份全新文件，主持人及成员由现有夹具加入同一基线。
//! 写入侧调用真实命令。只在接收侧轮询应用，禁止把发送侧工作簿或历史拷给接收侧。
use super::*;
mod receipt;
use crate::border_brush::{BorderBrush, BorderHit};
use super::grouped::styles::{axis_result, borders, line_style, percent, seed_edges};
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
    w.fixture_sheet_mut(0).name = "Data".into();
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

#[test]
fn grouped_enters_obey_the_other_sheets_stop_and_undo_on_both_room_members() {
    let env = TestEnv::new("m2-room-enter");
    let _lang = env.chinese_controls();
    let (ctx, mut h, mut g) = connected(&env, |w| {
        for si in 0..2 {
            w.fixture_sheet_mut(si).set(1, 0, number(1.));
            w.fixture_sheet_mut(si).set(2, 0, number(2.));
        }
        grouped::limit(w.fixture_sheet_mut(1), sheetcore::dv::DvStyle::Stop);
    });
    assert_eq!(h.wb.sheet(1).dv.len(), 1);
    assert_eq!(g.wb.sheet(1).dv.len(), 1);
    select_all_sheets(&mut h, &ctx);
    h.sel = (1, 0);
    h.sel_end = h.sel;
    let stamp = (h.doc_gen, h.wb.dirty, h.undo.depth());
    assert!(!grouped::input(&mut h, "88"));
    assert!(
        h.status.contains("Report") && h.status.contains("A2"),
        "{}",
        h.status
    );
    assert_eq!(h.editing.as_ref().map(|ed| ed.buf.as_str()), Some("88"));
    assert_eq!((h.doc_gen, h.wb.dirty, h.undo.depth()), stamp);
    grouped::check_amounts(&h.wb, 1., 1.);
    h.cancel_edit();
    // 用不相交的同组命令证明链路畅通，然后才检查对端没有收到无效的 A2。
    h.sel = (4, 2);
    h.sel_end = h.sel;
    assert!(grouped::input(&mut h, "77"));
    settle(&mut h, &mut g, "both C5", |w| {
        (0..2).all(|si| w.sheet(si).value(4, 2) == Value::Number(77.))
    });
    grouped::check_amounts(&g.wb, 1., 1.);
    h.sel = (1, 0);
    h.sel_end = h.sel;
    let depth = h.undo.depth().0;
    assert!(grouped::input(&mut h, "4"), "{}", h.status);
    settle(&mut h, &mut g, "both A2", |w| {
        (0..2).all(|si| w.sheet(si).value(1, 0) == Value::Number(4.))
    });
    assert_eq!(h.undo.depth(), (depth + 1, 0));
    grouped::check_amounts(&h.wb, 4., 4.);
    grouped::check_amounts(&g.wb, 4., 4.);
    h.do_undo(false);
    settle(&mut h, &mut g, "undo A2", |w| {
        (0..2).all(|si| w.sheet(si).value(1, 0) == Value::Number(1.))
    });
    grouped::check_amounts(&h.wb, 1., 1.);
    grouped::check_amounts(&g.wb, 1., 1.);
    for si in 0..2 {
        assert_eq!(g.wb.sheet(si).value(4, 2), Value::Number(77.));
    }
    g.leave_session();
    h.leave_session();
}

#[test]
fn grouped_room_budget_combines_primary_and_extra_and_a_small_control_syncs_both() {
    let env = TestEnv::new("m2-room-size");
    let _lang = env.chinese_controls();
    let (ctx, mut h, mut g) = connected(&env, |w| {
        for si in 0..2 {
            w.fixture_sheet_mut(si).set(0, 0, number(0.5));
            w.fixture_sheet_mut(si).set(100_000, 0, number(0.5));
            w.fixture_sheet_mut(si).set(2, 2, number(0.5));
        }
    });
    select_all_sheets(&mut h, &ctx);
    h.sel = (0, 0);
    h.sel_end = (100_000, 0);
    let stamp = (h.doc_gen, h.wb.dirty, h.undo.depth());
    h.ribbon_action("PercentStyle", &ctx);
    // 每张表单算均小于 20 万。房间中累计 200002，应在第一个写入动作之前拒绝。
    assert!(h.status.contains("20 万"), "{}", h.status);
    assert_eq!((h.doc_gen, h.wb.dirty, h.undo.depth()), stamp);
    h.sel = (2, 2);
    h.sel_end = h.sel;
    h.ribbon_action("PercentStyle", &ctx);
    settle(&mut h, &mut g, "small C3", |w| {
        (0..2).all(|si| percent(w, si, 2, 2))
    });
    assert_eq!(h.undo.depth(), (stamp.2.0 + 1, 0));
    for w in [&h.wb, &g.wb] {
        for si in 0..2 {
            assert!(percent(w, si, 2, 2));
            assert!(!percent(w, si, 0, 0));
            assert!(!percent(w, si, 100_000, 0));
            assert_eq!(w.sheet(si).value(0, 0), Value::Number(0.5));
        }
    }
    h.do_undo(false);
    settle(&mut h, &mut g, "undo C3", |w| {
        (0..2).all(|si| !percent(w, si, 2, 2))
    });
    assert_eq!(h.undo.depth(), (stamp.2.0, 1));
    for si in 0..2 {
        assert!(!percent(&h.wb, si, 2, 2));
    }
    g.leave_session();
    h.leave_session();
}

#[test]
fn grouped_full_column_requires_an_atomic_room_action_and_single_sheet_still_syncs() {
    let env = TestEnv::new("m2-room-axis");
    let _lang = env.chinese_controls();
    let (ctx, mut h, mut g) = connected(&env, |w| {
        for si in 0..2 {
            w.fixture_sheet_mut(si).set(7, 3, number(0.5));
        }
    });
    for app in [&mut h, &mut g] {
        select_all_sheets(app, &ctx);
        app.sel = (0, 3);
        app.sel_end = (1_048_575, 3);
        let stamp = (
            app.doc_gen,
            app.wb.dirty,
            app.undo.depth(),
            app.wb.styles.len(),
        );
        axis_result(&app.wb, "col", false);
        app.ribbon_action("PercentStyle", &ctx);
        assert!(app.status.contains("逐张"), "{}", app.status);
        assert_eq!(
            (
                app.doc_gen,
                app.wb.dirty,
                app.undo.depth(),
                app.wb.styles.len()
            ),
            stamp
        );
        axis_result(&app.wb, "col", false);
        app.interaction.selected_sheets.clear();
    }
    // A succeeding single-sheet change is also an ordered marker after both refusals.
    h.ribbon_action("PercentStyle", &ctx);
    settle(&mut h, &mut g, "single column", |w| {
        [7, 500_000].into_iter().all(|r| percent(w, 0, r, 3))
    });
    for w in [&h.wb, &g.wb, &reopen(&env, "host-axis.xlsx", &h.wb)] {
        for r in [7, 500_000] {
            assert!(percent(w, 0, r, 3));
            assert!(!percent(w, 1, r, 3));
        }
    }
    g.leave_session();
    h.leave_session();
}

#[test]
fn grouped_room_eraser_clears_the_extra_sheets_opposing_border_and_restores_it() {
    let env = TestEnv::new("m2-room-border");
    let (ctx, mut h, mut g) = connected(&env, |w| seed_edges(w, false));
    select_all_sheets(&mut h, &ctx);
    borders(&h.wb, false, false);
    borders(&g.wb, false, false);
    let depth = h.undo.depth().0;
    let hit = BorderHit {
        row: 0,
        col: 0,
        side: Some(1),
    };
    h.paint_border_drag(hit, hit, BorderBrush::Erase);
    let shared = |w: &Workbook, style: u8| {
        line_style(w, 0, 0, 1) == style
            && line_style(w, 1, 0, 1) == style
            && line_style(w, 1, 1, 0) == style
    };
    settle(&mut h, &mut g, "erase both sides", |w| shared(w, 0));
    borders(&h.wb, false, true);
    assert_eq!(h.undo.depth(), (depth + 1, 0));
    borders(&g.wb, false, true);
    h.do_undo(false);
    settle(&mut h, &mut g, "restore both sides", |w| shared(w, 2));
    borders(&h.wb, false, false);
    borders(&g.wb, false, false);
    g.leave_session();
    h.leave_session();
}

#[cfg(test)]
fn linked(env: &TestEnv) -> (egui::Context, Box<SheetApp>, Box<SheetApp>) {
    let (ctx, mut h, mut g) = connected(env, |w| {
        for r in 0..3 {
            w.fixture_sheet_mut(1).set(r, 0, number(f64::from(11 * (r + 1))));
        }
        w.fixture_sheet_mut(0).set(3, 0, number(999.));
        w.fixture_sheet_mut(0).set(4, 0, number(777.));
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

#[cfg(test)]
fn precision_room_replay(with_dependants: bool, manual: bool) {
    let env = TestEnv::new("m2-room-precision-history");
    let (ctx, mut h, mut g) = connected(&env, |w| {
        w.precision_as_displayed = true;
        for (si, n) in [(0, 0.126), (1, 0.2356)] {
            let sh = w.fixture_sheet_mut(si);
            sh.set(7, 3, number(n));
            sh.set(6, 2, number(0.1444));
            if with_dependants {
                sh.set(
                    3,
                    4,
                    Cell {
                        formula: Some("=D8*100".into()),
                        value: Value::Empty,
                    },
                );
            }
        }
        sheetcore::formula::recalc_all_force(w);
        w.calc_manual = manual;
    });
    let verify = |w: &Workbook, styled: bool| {
        assert!(w.precision_as_displayed);
        for (si, raw, rounded) in [(0, 0.126, 0.13), (1, 0.2356, 0.24)] {
            assert_eq!(percent(w, si, 7, 3), styled);
            let expected = if styled { rounded } else { raw };
            let sh = w.sheet(si);
            assert_eq!(
                sh.value(7, 3),
                Value::Number(expected),
                "{si} {styled} {manual} {with_dependants}"
            );
            assert_eq!(sh.value(6, 2), Value::Number(0.1444));
            if with_dependants {
                assert!(sh.formula_of(3, 4).is_some());
                if !manual {
                    let Value::Number(v) = sh.value(3, 4) else {
                        panic!("E4 is not numeric")
                    };
                    assert!((v - expected * 100.).abs() < 1e-10, "sheet={si} {v}");
                }
                let mut copy = w.clone();
                sheetcore::formula::recalc_all_force(&mut copy);
                let Value::Number(v) = copy.sheet(si).value(3, 4) else {
                    panic!("F9 copy E4")
                };
                assert!(
                    (v - expected * 100.).abs() < 1e-10,
                    "after recalculation sheet={si} {v}"
                );
            }
        }
    };
    for a in [&mut *h, &mut *g] {
        // Pin the calculation option on both application documents, as in the core control.
        a.doc.calc.manual_calc = manual;
        a.wb.calc_manual = manual;
        verify(&a.wb, false);
    }
    select_all_sheets(&mut h, &ctx);
    h.sel = (7, 3);
    h.sel_end = h.sel;
    let depth = h.undo.depth().0;
    h.ribbon_action("PercentStyle", &ctx);
    for (step, title) in ["forward D8", "undo D8", "redo D8"].into_iter().enumerate() {
        let styled = step != 1;
        if step > 0 {
            h.do_undo(styled);
        }
        settle(&mut h, &mut g, title, |w| {
            (0..2).all(|si| percent(w, si, 7, 3) == styled)
        });
        assert_eq!(
            h.undo.depth(),
            if styled { (depth + 1, 0) } else { (depth, 1) }
        );
        verify(&h.wb, styled);
        verify(&g.wb, styled);
        let snapshot = reopen(&env, &format!("post-{step}.xlsx"), &h.wb);
        verify(&snapshot, styled);
    }
    g.leave_session();
    h.leave_session();
}

#[test]
fn grouped_room_percent_and_dependants_undo_against_the_settled_literal() {
    precision_room_replay(true, false);
}

#[test]
fn grouped_room_percent_without_formulas_still_rounds_the_authored_values() {
    precision_room_replay(false, false);
}

#[test]
fn grouped_room_percent_in_manual_mode_keeps_history_replayable() {
    precision_room_replay(true, true);
}
