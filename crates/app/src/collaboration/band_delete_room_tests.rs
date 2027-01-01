//! 协作房间里“筛选 → 定位可见单元格 → 删除单元格 → 下方上移”的真实连接回归：
//! 两个方向的收敛、编辑锁、过期请求、重放、旧客户端、撤销重做和后加入成员。
use super::peer_equality_b3_tests::{
    connect_room, handshake_peer, join_late_current, make_app, poll_until,
};
use crate::SheetApp;
use crate::cell_shift_band_tests::{filter_sales_and_pick_visible, ledger_book, number, select};
use crate::ctx_menu_ops::CtxAct;
use crate::data_reorder::{sort_apps_with_baseline, until};
use eframe::egui;
use sheetcore::band_delete::BandRowIntervals;
use sheetcore::room_tx::{DeleteBandRowsPatch, RoomTxPatch};
use sheetcore::sync::CellShiftPhase;
use sheetcore::{Value, Workbook};
use std::sync::Arc;

const ROWS: u32 = 31;
const WAIT: u64 = 8_000;

fn ledger() -> Workbook {
    let mut wb = Workbook::new_blank();
    ledger_book(&mut wb, ROWS);
    sheetcore::formula::recalc_all(&mut wb);
    wb
}

/// 用户能看到或会被存盘的内容，包括数值、公式、筛选、隐藏行和透视表范围。
fn visible_state(app: &SheetApp) -> Vec<String> {
    let mut out = Vec::new();
    for sheet in &app.wb.sheets {
        for (key, cell, _) in sheet.iter_with_styles() {
            let Some(cell) = cell.map(|c| c.to_cell()) else { continue };
            out.push(format!("{} {},{} {:?} {:?}", sheet.name, key.row, key.col, cell.value, cell.formula));
        }
        out.push(format!("{:?}", sheet.filter.as_ref().map(|f| {
            let mut allows: Vec<_> = f
                .allows
                .iter()
                .map(|(col, set)| (*col, set.iter().cloned().collect::<std::collections::BTreeSet<_>>()))
                .collect();
            allows.sort();
            (f.range, allows)
        })));
        out.push(format!("{:?}", sheet.hidden_rows.intervals()));
        out.push(format!("{:?}", sheet.merges.as_slice()));
    }
    out.push(format!("{:?}", app.wb.pivots.iter().map(|p| (p.spec.source, p.rect)).collect::<Vec<_>>()));
    out
}

fn assert_same(app: &SheetApp, expected: &[String], who: &str) {
    let state = visible_state(app);
    for (a, b) in state.iter().zip(expected) {
        assert_eq!(a, b, "{who}");
    }
    assert_eq!(state.len(), expected.len(), "{who}");
}

fn settled(app: &SheetApp) -> bool {
    !app.net.as_ref().unwrap().pending_structure()
}

fn pick(app: &mut SheetApp, rects: &[(u32, u32, u32, u32)]) {
    select(app, rects[0]);
    app.doc.view.extra_sel.extend_from_slice(&rects[1..]);
    app.doc.view.bump_extra_sel_rev();
}

fn delete_up(app: &mut SheetApp) {
    app.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &egui::Context::default());
}

/// 同样的操作在离线工作簿上的结果，协作各方都应与它一致。
fn offline_states() -> (Vec<String>, Vec<String>) {
    let ctx = egui::Context::default();
    let mut app = make_app(ledger(), "Offline");
    filter_sales_and_pick_visible(&mut app, &ctx, ROWS);
    let before = visible_state(&app);
    delete_up(&mut app);
    assert!(app.status.contains("已删除 40 个单元格"), "{}", app.status);
    (before, visible_state(&app))
}

#[test]
fn room_visible_delete_up_matches_offline_from_both_sides_with_undo_redo_and_late_join() {
    let env = crate::test_env::TestEnv::new("band-delete-room-parity");
    let ctx = egui::Context::default();
    let (before, after) = offline_states();
    for guest_acts in [true, false] {
        let (mut host, mut guest, port) = connect_room(ledger(), "band.xlsx", None);
        let hidden = {
            let actor = if guest_acts { &mut guest } else { &mut host };
            filter_sales_and_pick_visible(actor, &ctx, ROWS);
            actor.wb.sheet(0).hidden_rows.clone()
        };
        poll_until(&mut [&mut host, &mut guest], WAIT, "filter converges", |p| {
            p.iter().all(|a| a.wb.sheet(0).hidden_rows == hidden && settled(a))
        });
        let depth = if guest_acts { guest.undo.depth() } else { host.undo.depth() };

        delete_up(if guest_acts { &mut guest } else { &mut host });
        poll_until(&mut [&mut host, &mut guest], WAIT, "delete converges", |p| {
            p.iter().all(|a| a.wb.pivots[0].spec.source == (0, 0, 21, 3) && settled(a))
        });
        assert_same(&host, &after, "host");
        assert_same(&guest, &after, "guest");
        let (actor, other) = if guest_acts { (&guest, &host) } else { (&host, &guest) };
        assert!(actor.status.contains("已删除 40 个单元格"), "{}", actor.status);
        assert!(actor.status.contains("透视表数据源范围已同步"), "{}", actor.status);
        assert_eq!(actor.sel_rects().len(), 1, "多段选区应收回");
        assert_eq!(actor.undo.depth(), (depth.0 + 1, 0));
        assert!(other.status.contains("删除单元格"), "{}", other.status);

        let late = join_late_current(port, "band.xlsx", 5, "Late", &mut host);
        assert_same(&late, &after, "late joiner after delete");
        drop(late);

        for redo in [false, true, false] {
            let actor = if guest_acts { &mut guest } else { &mut host };
            actor.do_undo(redo);
            let source = (0, 0, if redo { 21 } else { ROWS }, 3);
            poll_until(&mut [&mut host, &mut guest], WAIT, "history converges", |p| {
                p.iter().all(|a| a.wb.pivots[0].spec.source == source && settled(a))
            });
            let expected = if redo { &after } else { &before };
            assert_same(&host, expected, "host history");
            assert_same(&guest, expected, "guest history");
        }
        let late = join_late_current(port, "band.xlsx", 6, "Later", &mut host);
        assert_same(&late, &before, "late joiner after undo");

        // 撤销写回的内容随后还能正常编辑、保存。
        host.wb.sheet_mut(0).set(3, 1, number(1000.0));
        host.recalc_and_broadcast(&[(0, 3, 1)]);
        poll_until(&mut [&mut host, &mut guest], WAIT, "edit after undo", |p| {
            p[1].wb.sheets[1].value(0, 5) == Value::Number(f64::from(ROWS * (ROWS + 1) / 2 - 3 + 1000))
        });
        let path = env.path("band-room.xlsx");
        sheetcore::xlsx::save(&path, &guest.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheet(0).value(3, 1), Value::Number(1000.0));
        assert_eq!(reopened.pivots[0].spec.source, (0, 0, ROWS, 3));
    }
}

#[test]
fn room_single_block_over_pivot_source_or_filter_goes_through_band_delete() {
    let _env = crate::test_env::TestEnv::new("band-delete-room-single");
    let (mut host, mut guest, _) = connect_room(ledger(), "band.xlsx", None);
    guest.wb.sheet_mut(0).filter = None;
    let before = visible_state(&guest);
    pick(&mut guest, &[(2, 0, 4, 3)]);
    delete_up(&mut guest);
    assert!(guest.status.contains("等待主持人确认删除单元格"), "{}", guest.status);
    poll_until(&mut [&mut host, &mut guest], WAIT, "pivot source shrinks", |p| {
        p.iter().all(|a| a.wb.pivots[0].spec.source == (0, 0, ROWS - 3, 3) && settled(a))
    });
    assert_eq!(host.wb.sheet(0).value(2, 1), Value::Number(5.0));
    assert_eq!(visible_state(&host), visible_state(&guest));
    guest.do_undo(false);
    poll_until(&mut [&mut host, &mut guest], WAIT, "undo restores source", |p| {
        p.iter().all(|a| a.wb.pivots[0].spec.source == (0, 0, ROWS, 3) && settled(a))
    });
    assert_same(&host, &before, "host");
    assert_same(&guest, &before, "guest");
}

#[test]
fn room_band_delete_waits_for_other_members_edit_lock() {
    let _env = crate::test_env::TestEnv::new("band-delete-room-lock");
    let (mut host, mut guest, _) = connect_room(ledger(), "band.xlsx", None);
    let before = visible_state(&guest);
    let rects = [(5, 0, 5, 3), (9, 0, 10, 3)];

    // 主持人刚开始编辑会被上移的 C15，来宾还没收到编辑锁就发出删除。
    host.sel = (14, 2);
    host.sel_end = host.sel;
    host.begin_edit(None);
    host.poll_net();
    assert_eq!(host.doc.collab.my_lock, Some((0, 14, 2)));
    assert!(guest.doc.collab.locks.is_empty());
    pick(&mut guest, &rects);
    delete_up(&mut guest);
    assert!(!settled(&guest), "{}", guest.status);
    poll_until(&mut [&mut host, &mut guest], WAIT, "host refuses", |p| settled(p[1]));
    assert!(guest.status.contains("正在编辑 C15"), "{}", guest.status);

    // 收到编辑锁之后在本地就拦下，不再发给主持人。
    poll_until(&mut [&mut host, &mut guest], WAIT, "lease reaches guest", |p| {
        p[1].lock_holder_on(0, 14, 2).is_some()
    });
    pick(&mut guest, &rects);
    delete_up(&mut guest);
    assert!(settled(&guest) && guest.status.contains("正在编辑 C15"), "{}", guest.status);
    assert_same(&host, &before, "host");
    assert_same(&guest, &before, "guest");
    assert_eq!(guest.undo.depth(), (0, 0));

    // 编辑位置在删除列带以外时互不影响。
    host.cancel_edit();
    host.sel = (14, 6);
    host.sel_end = host.sel;
    host.begin_edit(None);
    poll_until(&mut [&mut host, &mut guest], WAIT, "lease moves", |p| {
        p[1].lock_holder_on(0, 14, 6).is_some() && p[1].lock_holder_on(0, 14, 2).is_none()
    });
    pick(&mut guest, &rects);
    delete_up(&mut guest);
    poll_until(&mut [&mut host, &mut guest], WAIT, "delete beside an edit", |p| {
        p.iter().all(|a| a.wb.pivots[0].spec.source == (0, 0, ROWS - 3, 3) && settled(a))
    });
    assert!(host.editing.is_some(), "列带以外的编辑不应被打断");
    assert_eq!(host.doc.collab.my_lock, Some((0, 14, 6)));
}

#[test]
fn room_band_delete_rejects_stale_content_and_keeps_concurrent_edits() {
    let _env = crate::test_env::TestEnv::new("band-delete-room-stale");
    let (mut host, mut guest, _) = connect_room(ledger(), "band.xlsx", None);
    let rects = [(5, 0, 5, 3), (9, 0, 10, 3)];

    // 来宾发出删除时，主持人已经改过其中一格。
    host.wb.sheet_mut(0).set(9, 1, number(5_000.0));
    host.recalc_and_broadcast(&[(0, 9, 1)]);
    pick(&mut guest, &rects);
    delete_up(&mut guest);
    poll_until(&mut [&mut host, &mut guest], WAIT, "stale request settles", |p| {
        settled(p[1]) && p[1].wb.sheet(0).value(9, 1) == Value::Number(5_000.0)
    });
    assert_eq!(guest.undo.depth(), (0, 0));
    assert_eq!(host.wb.pivots[0].spec.source, (0, 0, ROWS, 3), "{}", guest.status);
    assert_eq!(visible_state(&host), visible_state(&guest));

    // 主持人按自己的工作簿复核内容，不依赖消息到达的先后。
    let site = guest.net.as_ref().unwrap().site;
    let bands = BandRowIntervals::from_rects(&rects);
    let mut stale = guest.wb.clone();
    stale.sheet_mut(0).set(9, 1, number(9.0));
    let request = DeleteBandRowsPatch::prepare(&stale, 0, bands, "").unwrap();
    let request = Arc::new(RoomTxPatch::from(request));
    let refused = host.validate_room_tx_request(site, CellShiftPhase::Forward, request.clone());
    assert!(refused.unwrap_err().contains("已由其他成员修改"));

    // 主持人才有的工作表保护同样由主持人拦下。
    host.wb.sheet_mut(0).set(9, 1, number(9.0));
    host.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    });
    let refused = host.validate_room_tx_request(site, CellShiftPhase::Forward, request);
    assert!(refused.unwrap_err().contains("受保护"));
    host.wb.sheet_mut(0).protection = None;
    host.wb.sheet_mut(0).set(9, 1, number(5_000.0));

    // 改动落在保留的行上时删除照常完成，新内容跟着上移。
    pick(&mut guest, &rects);
    delete_up(&mut guest);
    poll_until(&mut [&mut host, &mut guest], WAIT, "retry commits", |p| {
        p.iter().all(|a| a.wb.pivots[0].spec.source == (0, 0, ROWS - 3, 3) && settled(a))
    });
    host.wb.sheet_mut(0).set(20, 1, number(777.0));
    host.recalc_and_broadcast(&[(0, 20, 1)]);
    poll_until(&mut [&mut host, &mut guest], WAIT, "edit reaches guest", |p| {
        p[1].wb.sheet(0).value(20, 1) == Value::Number(777.0)
    });
    guest.do_undo(false);
    poll_until(&mut [&mut host, &mut guest], WAIT, "undo keeps the edit", |p| {
        p.iter().all(|a| {
            a.wb.sheet(0).value(23, 1) == Value::Number(777.0)
                && a.wb.pivots[0].spec.source == (0, 0, ROWS, 3)
                && settled(a)
        })
    });
    assert_eq!(host.wb.sheet(0).value(9, 1), Value::Number(5_000.0));
    assert_eq!(visible_state(&host), visible_state(&guest));
}

#[test]
fn room_band_delete_replays_once_and_recovers_receipt_after_reconnect() {
    let env = crate::test_env::TestEnv::new("band-delete-room-receipt");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        for r in 0..12 {
            wb.sheet_mut(0).set(r, 3, number(f64::from(r)));
        }
    });
    let column = |app: &SheetApp| {
        (0..12).map(|r| app.wb.sheet(0).value(r, 3).display()).collect::<Vec<_>>().join(",")
    };
    let rects = [(2, 3, 2, 3), (5, 3, 6, 3)];
    let after = "0,1,3,4,7,8,9,10,11,,,";
    let patch = DeleteBandRowsPatch::prepare(&guest.wb, 0, BandRowIntervals::from_rects(&rects), "");
    let patch = Arc::new(RoomTxPatch::from(patch.unwrap()));
    let id = 0x4241_4e44;
    let request = |app: &SheetApp, phase| {
        app.net.as_ref().unwrap().request_room_tx(id, phase, patch.clone())
    };
    request(&guest, CellShiftPhase::Forward).unwrap();
    until(&mut host, &mut guest, |h, g| column(h) == after && column(g) == after && settled(g));

    // 来宾没收到确认就断线：重连时宿主补发回执，已删除的内容不会再删一次。
    guest.undo.clear();
    let net = guest.net.as_ref().unwrap();
    net.arm_room_tx_pending_for_test(id, CellShiftPhase::Forward, patch.clone());
    net.request_snapshot_resync();
    until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);
    until(&mut host, &mut guest, |_, g| {
        g.doc.collab.joined_doc
            && !g.doc.collab.in_snapshot
            && !g.doc.collab.room_lost
            && g.undo.depth() == (1, 0)
            && settled(g)
    });
    assert_eq!((column(&host).as_str(), column(&guest).as_str()), (after, after));

    // 同一请求重复到达时，宿主认出已处理过的编号并补发确认回执，
    // 访客端无需手工 finish_structure 即自动解除 pending_structure，且不会重复删除或叠加历史。
    request(&guest, CellShiftPhase::Forward).unwrap();
    assert!(
        guest.net.as_ref().unwrap().pending_structure(),
        "duplicate Forward request must arm pending_structure until host ack arrives"
    );
    until(&mut host, &mut guest, |_, g| settled(g));
    assert_eq!((column(&host).as_str(), column(&guest).as_str()), (after, after));
    assert_eq!(guest.undo.depth(), (1, 0), "duplicate Forward ack must not duplicate undo history");

    // 补回来的历史无需手工清理即可照常撤销、重做。
    guest.do_undo(false);
    let before = "0,1,2,3,4,5,6,7,8,9,10,11";
    until(&mut host, &mut guest, |h, g| column(h) == before && column(g) == before && settled(g));
    guest.do_undo(true);
    until(&mut host, &mut guest, |h, g| column(h) == after && column(g) == after && settled(g));
}

/// v2.15 按旧规则重放引用改写，且会忽略新的补丁字段，所以不能与新版同房。
#[test]
fn room_band_delete_is_refused_whole_while_an_older_client_is_present() {
    let _env = crate::test_env::TestEnv::new("band-delete-room-legacy");
    let (mut host, mut guest, port) = connect_room(ledger(), "band.xlsx", None);
    let joining = std::thread::spawn(move || handshake_peer(port, "band.xlsx", 7, 10, true));
    poll_until(&mut [&mut host, &mut guest], WAIT, "older client handshake", |_| {
        joining.is_finished()
    });
    let (_, _, denied) = joining.join().unwrap();
    assert_eq!(denied["t"], "Denied", "{denied}");
    assert!(denied["reason"].as_str().unwrap().contains("升级客户端"), "{denied}");

    pick(&mut guest, &[(5, 0, 5, 3), (9, 0, 10, 3)]);
    delete_up(&mut guest);
    poll_until(&mut [&mut host, &mut guest], WAIT, "delete after refusal", |p| {
        p.iter().all(|a| a.wb.pivots[0].spec.source == (0, 0, ROWS - 3, 3) && settled(a))
    });
}

/// 撤销内容超过单条协作事务上限时仍可删除，并明确说明不能撤销。
#[test]
fn room_band_delete_without_undo_payload_says_so() {
    let env = crate::test_env::TestEnv::new("band-delete-room-large");
    let rows = 30_000u32;
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        for r in 0..rows {
            for c in 1..15 {
                wb.sheet_mut(0).set(r, c, number(f64::from(r)));
            }
        }
    });
    let rects: Vec<_> = (0..rows).filter(|r| r % 2 == 1).map(|r| (r, 1, r, 14)).collect();
    pick(&mut guest, &rects);
    delete_up(&mut guest);
    let last = Value::Number(f64::from(rows - 2));
    until(&mut host, &mut guest, |h, g| {
        [h, g].iter().all(|a| a.wb.sheet(0).value(rows / 2 - 1, 14) == last) && settled(g)
    });
    assert!(guest.status.contains("协作期间不支持撤销"), "{}", guest.status);
    assert_eq!(guest.undo.depth(), (0, 0));
    assert_eq!(host.wb.sheet(0).value(rows / 2, 14), Value::Empty);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(2.0), "列带以外不动");
}

#[test]
fn m308_axis_receipt_reconnect_recovers_one_undo_and_one_repaired_snapshot() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{Cell, refs::Axis, room_tx::AxisPermutePatch, xlsx};
    let env = crate::test_env::TestEnv::new("m308-receipt");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("axis.xlsx");
    let mut wb = Workbook::new_blank();
    let sh = wb.fixture_sheet_mut(0);
    for (r, v) in [(1, 10.), (2, 20.), (3, 100.)] {
        sh.set(r, 0, number(v));
    }
    sh.set(0, 3, Cell { value: Value::Number(30.), formula: Some("=SUM(A2:A3)".into()) });
    sh.merge_range(1, 5, 2, 5);
    xlsx::save_atomic(&path, &wb).unwrap();
    let (mut h, mut g, port) = connect_room(xlsx::load(&path).unwrap(), "axis.xlsx", Some(path.clone()));
    let id = 703_172;
    let patch = Arc::new(RoomTxPatch::AxisPermute(
        AxisPermutePatch::from_drop(&g.wb, 0, Axis::Row, 2, 1, 11).unwrap(),
    ));
    assert_eq!(patch.required_axis_version(), 2);
    let moved = |a: &SheetApp| {
        a.wb.sheet(0).value(10, 0) == Value::Number(20.)
            && a.wb.sheet(0).value(2, 0) == Value::Number(100.)
            && settled(a)
    };
    g.net.as_ref().unwrap().request_room_tx(id, CellShiftPhase::Forward, patch.clone()).unwrap();
    poll_until(&mut [&mut h, &mut g], WAIT, "axis v2 committed", |p| p.iter().all(|a| moved(a)));
    assert_eq!(g.undo.depth(), (1, 0));
    // Deliberate missing receipt, following the existing band transaction test.
    // The room itself is real loopback. This does not simulate a physical unplug.
    g.undo.clear();
    let net = g.net.as_ref().unwrap();
    net.arm_room_tx_pending_for_test(id, CellShiftPhase::Forward, patch.clone());
    net.request_snapshot_resync();
    poll_until(&mut [&mut h, &mut g], WAIT, "resync begins", |p| p[1].doc.collab.room_lost);
    poll_until(&mut [&mut h, &mut g], WAIT, "resync ends", |p| {
        p[1].doc.collab.joined_doc
            && !p[1].doc.collab.room_lost
            && !p[1].doc.collab.in_snapshot
            && p[1].undo.depth() == (1, 0)
            && p.iter().all(|a| moved(a))
    });
    let restored = |a: &SheetApp| {
        let sh = a.wb.sheet(0);
        sh.value(2, 0) == Value::Number(20.)
            && sh.value(3, 0) == Value::Number(100.)
            && sh.formula_of(0, 3) == Some("=SUM(A2:A3)")
            && sh.value(0, 3) == Value::Number(30.)
            && sh.merge_at(1, 5) == Some((1, 5, 2, 5))
            && settled(a)
    };
    g.do_undo(false);
    poll_until(&mut [&mut h, &mut g], WAIT, "single undo restores inverse losses", |p| {
        p[1].undo.depth() == (0, 1) && p.iter().all(|a| restored(a))
    });
    let mut late = join_late_current(port, "axis.xlsx", 5, "Late", &mut h);
    poll_until(&mut [&mut h, &mut g, &mut late], WAIT, "restored baseline and merged cells", |p| {
        p.iter().all(|a| restored(a))
    });
    for a in [&*h, &*g, &*late] {
        let peer = a.doc.collab.peer.as_ref().unwrap();
        assert_eq!(peer.cells.get(&(0, 0, 3)).unwrap().formula.as_deref(), Some("=SUM(A2:A3)"));
    }
    g.do_undo(true);
    poll_until(&mut [&mut h, &mut g, &mut late], WAIT, "all three see redo", |p| {
        p[1].undo.depth() == (1, 0) && p.iter().all(|a| moved(a))
    });
    g.do_undo(false);
    poll_until(&mut [&mut h, &mut g, &mut late], WAIT, "all three see replay", |p| {
        p[1].undo.depth() == (0, 1) && p.iter().all(|a| restored(a))
    });
}

#[test]
fn m309_room_band_restore_preserves_the_last_note_and_moves_the_last_safe_one() {
    use sheetcore::{CellRef, sync::MAX_ROWS, xlsx};
    let env = crate::test_env::TestEnv::new("m309-band-localhost");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for (suffix, d, col) in [("safe", 3, 0), ("other", 1, 1), ("at-limit", 2, 0), ("last", 1, 0)] {
        let title = format!("band-{suffix}.xlsx");
        let path = env.path(&title);
        let mut wb = Workbook::new_blank();
        for r in 0..6 {
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut wb, 0).set(r, 0, number((r + 1) as f64));
        }
        xlsx::save_atomic(&path, &wb).unwrap();
        let (mut h, mut g, _) = connect_room(xlsx::load(&path).unwrap(), &title, Some(path.clone()));
        pick(&mut h, &[(1, 0, 1, 0), (3, 0, 3, 0)]);
        delete_up(&mut h);
        poll_until(&mut [&mut h, &mut g], WAIT, "band delete", |p| {
            p.iter().all(|a| settled(a) && a.wb.sheet(0).value(1, 0) == Value::Number(3.))
        });
        let (_, patch) = h.undo.peek_room_tx_patch(false).expect("missing band history");
        assert!(matches!(&*patch, sheetcore::tx::TxPatch::DeleteBandRows(_)));
        let tail = MAX_ROWS - d;
        assert!(g.set_comment_cell(0, tail, col, "peer note", Some("Guest"), false).unwrap());
        let has = |w: &Workbook, row| {
            w.sheet(0)
                .notes
                .get(&CellRef::new(row, col))
                .is_some_and(|n| n.text == "peer note" && n.r == row && n.c == col)
        };
        poll_until(&mut [&mut h, &mut g], WAIT, "member note", |p| {
            p.iter().all(|a| settled(a) && has(&a.wb, tail))
        });
        let pre = (h.undo.depth(), h.doc_gen);
        let ok = d == 3 || col == 1;
        let eligible = h.undo.room_shift_history_matches(&h.wb, false, false);
        let dest = if ok && col == 0 { MAX_ROWS - 1 } else { tail };
        let n = if ok { 2. } else { 3. };
        let check = |w: &Workbook| has(w, dest) && w.sheet(0).value(1, 0) == Value::Number(n);
        h.do_undo(false);
        poll_until(&mut [&mut h, &mut g], WAIT, "band undo verified", |p| {
            p.iter().all(|a| settled(a) && check(&a.wb))
        });
        assert_eq!(eligible, ok, "history guard on {suffix}");
        if ok {
            assert_eq!(h.undo.depth(), (0, 1));
        } else {
            assert_eq!((h.undo.depth(), h.doc_gen), pre);
        }
        h.save(false);
        poll_until(&mut [&mut h, &mut g], WAIT, "host save", |p| {
            !p[0].has_pending_save() && !p[0].wb.dirty
        });
        assert!(check(&xlsx::load(&path).unwrap()));
        g.leave_session();
        h.leave_session();
    }
}
