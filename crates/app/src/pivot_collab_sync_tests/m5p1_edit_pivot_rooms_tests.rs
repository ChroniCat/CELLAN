//! Pivot reports against what other members typed, on both copies and in the reopened file.
use super::*;

const TYPED: f64 = 987654.0;

fn pump(host: &mut SheetApp, guest: &mut SheetApp, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut quiet = 0;
    while quiet < 40 {
        for app in [&mut *host, &mut *guest] {
            app.poll_net();
            app.drain_collab_outbox_frame();
            app.poll_save();
            app.poll_pivot_model_bg();
        }
        let shift = &guest.doc.collab.shift_intro;
        let done = [&*host, &*guest].iter().all(|a| {
            a.tasks.saving.is_none()
                && a.doc.collab.outbox.is_empty()
                && !a.doc.collab.in_snapshot
                && a.net.as_ref().is_some_and(|n| n.is_live() && !n.pending_structure())
        }) && !guest.doc.collab.room_lost
            && guest.doc.collab.joined_doc
            && guest.doc.collab.rejoin_pivot_outbox.is_empty()
            && shift.pending_pivot_sync.is_empty()
            && shift.replay_pivot_queue.is_empty();
        quiet = if done { quiet + 1 } else { 0 };
        assert!(Instant::now() < deadline, "{what} 未完成：{} / {}", host.status, guest.status);
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn type_into(app: &mut SheetApp, sheet: usize, at: (u32, u32), text: &str) {
    app.activate_sheet_tab(sheet);
    app.sel = at;
    app.sel_end = at;
    app.begin_edit(Some(text.into()));
    assert!(app.commit_edit(None), "{}", app.status);
}

fn disconnect(host: &mut SheetApp, guest: &mut SheetApp) {
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    poll_all(&mut [host, guest], |p| p[1].doc.collab.room_lost);
}

fn quiet_room(path: &std::path::Path, wb: &Workbook) -> (Box<SheetApp>, Box<SheetApp>) {
    sheetcore::xlsx::save_atomic(path, wb).unwrap();
    let (mut host, mut guest) = start_disk_room(path);
    for app in [&mut host, &mut guest] {
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.local_history = false;
    }
    pump(&mut host, &mut guest, "加入");
    (host, guest)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Order {
    /// The host's value is on its way when the member starts.
    HostFirst,
    /// The member's request is on its way when the host types.
    MemberFirst,
}

/// A 4 x 3 report at E1 is moved to K1, or created at E1, while the host types into the middle of
/// the area it needs.
fn report_against_a_value(env: &crate::test_env::TestEnv, create: bool, online: bool, order: Order) {
    let case = format!("{} {} {order:?}", if create { "新建" } else { "移动" }, if online { "在线" } else { "断线" });
    let mut seed = make_app_with_wb(make_sales_workbook());
    if !create {
        create_preset_pivot_with(&mut seed, false, "E1", |o| o.auto_refresh = false);
    }
    let path = env.path(&format!("clash-{create}-{online}-{order:?}.xlsx"));
    let (mut host, mut guest) = quiet_room(&path, &seed.wb);
    let at = if create { (1, 5) } else { (1, 11) };
    let anchors = |wb: &Workbook| wb.pivots.iter().map(|p| p.anchor).collect::<Vec<_>>();
    let before = anchors(&host.wb);
    let report = |guest: &mut SheetApp| {
        if create {
            create_preset_pivot_with(guest, false, "E1", |o| o.auto_refresh = false);
        } else {
            let id = guest.wb.pivots[0].id;
            move_report(guest, id, Some("K1")).unwrap();
        }
    };
    if !online {
        disconnect(&mut host, &mut guest);
        // An unrelated edit made offline is not lost with the report.
        type_into(&mut guest, 0, (20, 0), "555");
    }
    if order == Order::HostFirst {
        type_into(&mut host, 0, at, "987654");
        host.drain_collab_outbox_all();
        report(&mut guest);
    } else {
        report(&mut guest);
        type_into(&mut host, 0, at, "987654");
    }
    guest.drain_collab_outbox_all();
    pump(&mut host, &mut guest, &case);

    for app in [&host, &guest] {
        assert_eq!(app.wb.sheet(0).value(at.0, at.1), Value::Number(TYPED), "{case}：{}", app.app.my_name);
        assert_eq!(anchors(&app.wb), before, "{case}：报表留在原处，{}", app.app.my_name);
        if !online {
            assert_eq!(app.wb.sheet(0).value(20, 0), Value::Number(555.0), "{case}：{}", app.app.my_name);
        }
    }
    let notice = guest.doc.load.notice.as_ref().map(|n| n.detail.clone()).unwrap_or_default();
    assert!(notice.contains(&sheetcore::model::cell_name(at.0, at.1)), "{case}：{notice}");
    host.save(false);
    pump(&mut host, &mut guest, &case);
    let disk = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(disk.sheet(0).value(at.0, at.1), Value::Number(TYPED), "{case}：重开的文件");
    assert_eq!(anchors(&disk), before, "{case}：重开的文件");
    guest.leave_session();
    host.leave_session();
}

#[test]
fn m5p1_726_a_report_never_lands_on_a_value_typed_meanwhile_online() {
    let env = crate::test_env::TestEnv::new("m5p1-726-online");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for create in [false, true] {
        for order in [Order::HostFirst, Order::MemberFirst] {
            report_against_a_value(&env, create, true, order);
        }
    }
}

#[test]
fn m5p1_726_a_report_never_lands_on_a_value_typed_meanwhile_offline() {
    let env = crate::test_env::TestEnv::new("m5p1-726-offline");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for create in [false, true] {
        for order in [Order::HostFirst, Order::MemberFirst] {
            report_against_a_value(&env, create, false, order);
        }
    }
}

#[test]
fn m5p1_726_the_hosts_own_report_waits_for_input_it_has_not_shown_yet() {
    let env = crate::test_env::TestEnv::new("m5p1-726-host");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for create in [false, true] {
        let mut seed = make_app_with_wb(make_sales_workbook());
        if !create {
            create_preset_pivot_with(&mut seed, false, "E1", |o| o.auto_refresh = false);
        }
        let path = env.path(&format!("host-{create}.xlsx"));
        let (mut host, mut guest) = quiet_room(&path, &seed.wb);
        let before: Vec<_> = host.wb.pivots.iter().map(|p| p.anchor).collect();
        let at = if create { (1, 5) } else { (1, 11) };
        type_into(&mut guest, 0, at, "987654");
        guest.drain_collab_outbox_all();
        let start = Instant::now();
        while !host.net.as_ref().unwrap().has_pending_host_writes() {
            assert!(start.elapsed() < Duration::from_secs(10), "输入未到达主持人");
            std::thread::sleep(Duration::from_millis(2));
        }
        if create {
            host.pivot_ui.create_wizard = None;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                create_preset_pivot_with(&mut host, false, "E1", |o| o.auto_refresh = false)
            }));
        } else {
            let id = host.wb.pivots[0].id;
            let _ = move_report(&mut host, id, Some("K1"));
        }
        assert!(host.status.contains(&sheetcore::model::cell_name(at.0, at.1)), "{}", host.status);
        pump(&mut host, &mut guest, "主持人放置报表");
        host.save(false);
        pump(&mut host, &mut guest, "保存");
        let disk = sheetcore::xlsx::load(&path).unwrap();
        for wb in [&host.wb, &guest.wb, &disk] {
            assert_eq!(wb.sheet(0).value(at.0, at.1), Value::Number(TYPED), "新建={create}");
            assert_eq!(wb.pivots.iter().map(|p| p.anchor).collect::<Vec<_>>(), before);
        }
        guest.leave_session();
        host.leave_session();
    }
}

#[test]
fn m5p1_726_a_free_target_and_the_reports_own_cells_are_still_usable() {
    let env = crate::test_env::TestEnv::new("m5p1-726-free");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for online in [true, false] {
        let mut seed = make_app_with_wb(make_sales_workbook());
        create_preset_pivot_with(&mut seed, false, "E1", |o| o.auto_refresh = false);
        let path = env.path(&format!("free-{online}.xlsx"));
        let (mut host, mut guest) = quiet_room(&path, &seed.wb);
        // F2 overlaps the report's present place, then K1 is free.
        for (cell, anchor) in [("F2", (1, 5)), ("K1", (0, 10))] {
            if !online {
                disconnect(&mut host, &mut guest);
            }
            let id = guest.wb.pivots[0].id;
            move_report(&mut guest, id, Some(cell)).unwrap();
            pump(&mut host, &mut guest, cell);
            for app in [&host, &guest] {
                assert_eq!(app.wb.pivots[0].anchor, anchor, "在线={online}：{} {}", app.app.my_name, app.status);
            }
            assert_eq!(pivots_digest(&host.wb), pivots_digest(&guest.wb));
        }
        assert_eq!(host.wb.sheet(0).value(1, 5), Value::Empty, "原位置已清空");
        // A value the member already received is refused before anything is sent.
        type_into(&mut host, 0, (1, 5), "987654");
        pump(&mut host, &mut guest, "对方输入送达");
        let id = guest.wb.pivots[0].id;
        assert!(move_report(&mut guest, id, Some("E1")).is_err() || guest.wb.pivots[0].anchor == (0, 10));
        pump(&mut host, &mut guest, "本地拒绝");
        host.save(false);
        pump(&mut host, &mut guest, "保存");
        let disk = sheetcore::xlsx::load(&path).unwrap();
        for wb in [&host.wb, &guest.wb, &disk] {
            assert_eq!((wb.pivots[0].anchor, wb.sheet(0).value(1, 5)), ((0, 10), Value::Number(TYPED)));
        }
        guest.leave_session();
        host.leave_session();
    }
}

/// Q2 of every sheet but the source, by sheet name.
fn second_quarter(wb: &Workbook) -> Vec<(String, Value)> {
    wb.sheets.iter().filter(|s| s.name != "Data").map(|s| (s.name.clone(), s.value(1, 16))).collect()
}

fn ledger_room(env: &crate::test_env::TestEnv, name: &str) -> (std::path::PathBuf, Box<SheetApp>, Box<SheetApp>) {
    let mut wb = make_sales_workbook();
    for (name, value) in [("Ledger", 200.0), ("Next", 300.0)] {
        let mut sheet = sheetcore::Sheet::new(name);
        sheet.set(1, 16, cell_num(value));
        wb.sheets.push(sheet);
    }
    let path = env.path(name);
    let (host, guest) = quiet_room(&path, &wb);
    (path, host, guest)
}

fn paint_and_merge(app: &mut SheetApp, sheet: usize) {
    app.activate_sheet_tab(sheet);
    app.sel = (8, 9);
    app.sel_end = (8, 9);
    let fill = [sheet as u8 * 40, 100, 60];
    app.apply_style(move |s| s.fill = Some(fill));
    app.sel = (10, 10);
    app.sel_end = (10, 10 + sheet as u32);
    app.merge_toggle();
}

fn painted(wb: &Workbook, sheet: usize) -> (Option<[u8; 3]>, Vec<(u32, u32, u32, u32)>) {
    let s = wb.sheet(sheet);
    (wb.styles.get(s.style_of(8, 9)).fill, s.merges.to_vec())
}

#[test]
fn m5p1_727_offline_input_after_a_new_report_sheet_stays_on_its_own_sheet() {
    let env = crate::test_env::TestEnv::new("m5p1-727");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for (case, inserts, first) in [("插一页后写", 1, false), ("先写再插页", 1, true), ("不插页", 0, false), ("插两页后写", 2, false)] {
        let (path, mut host, mut guest) = ledger_room(&env, &format!("ledger-{inserts}-{first}.xlsx"));
        disconnect(&mut host, &mut guest);
        if first {
            type_into(&mut guest, 1, (1, 16), "20202");
            type_into(&mut guest, 2, (1, 16), "30303");
        }
        for _ in 0..inserts {
            create_preset_pivot_with(&mut guest, true, "A3", |o| o.auto_refresh = false);
        }
        let last = guest.wb.sheets.len() - 1;
        assert_eq!((last, guest.wb.sheets[last].name.as_str()), (2 + inserts, "Next"));
        if inserts > 0 {
            for page in 1..=inserts {
                type_into(&mut guest, page, (1, 16), "10101");
            }
        }
        if !first {
            type_into(&mut guest, last - 1, (1, 16), "20202");
            type_into(&mut guest, last, (1, 16), "30303");
        }
        for page in 1..=last {
            paint_and_merge(&mut guest, page);
        }
        guest.drain_collab_outbox_all();
        let mut expected = vec![Value::Number(10101.0); inserts];
        expected.extend([20202.0, 30303.0].map(Value::Number));
        assert_eq!(second_quarter(&guest.wb).into_iter().map(|(_, v)| v).collect::<Vec<_>>(), expected);
        let names = sheet_names(&guest);
        pump(&mut host, &mut guest, case);
        host.save(false);
        pump(&mut host, &mut guest, case);
        let disk = sheetcore::xlsx::load(&path).unwrap();
        for (who, wb) in [("主持人", &host.wb), ("成员", &guest.wb), ("文件", &disk)] {
            assert_eq!(wb.sheets.iter().map(|s| s.name.clone()).collect::<Vec<_>>(), names, "{case}：{who}");
            let values: Vec<_> = second_quarter(wb).into_iter().map(|(_, v)| v).collect();
            assert_eq!(values, expected, "{case}：{who} {}", guest.status);
            for page in 1..=last {
                let area = (10, 10, 10, 10 + page as u32);
                let (fill, merges) = painted(wb, page);
                assert_eq!(fill, Some([page as u8 * 40, 100, 60]), "{case}：{who} 第 {page} 页填色");
                assert!(merges.contains(&area), "{case}：{who} 第 {page} 页合并 {merges:?}");
            }
        }
        assert_eq!(guest.doc.collab.cancelled_offline_drafts.len(), 0, "{case}");
        guest.leave_session();
        host.leave_session();
    }
}

#[test]
fn m5p1_727_input_whose_report_sheet_is_refused_is_kept_as_a_draft() {
    let env = crate::test_env::TestEnv::new("m5p1-727-refused");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let (path, mut host, mut guest) = ledger_room(&env, "refused.xlsx");
    disconnect(&mut host, &mut guest);
    let (_, report) = create_preset_pivot_with(&mut guest, true, "A3", |o| o.auto_refresh = false);
    for (page, value) in [(1, "10101"), (2, "20202"), (3, "30303")] {
        type_into(&mut guest, page, (1, 16), value);
    }
    let local_sheet = guest.wb.sheet(1).name.clone();
    let formula = format!("='{}'!Q2", local_sheet.replace('\'', "''"));
    type_into(&mut guest, 2, (1, 17), &formula);
    assert_eq!(guest.wb.sheet(2).value(1,17), Value::Number(10101.0));
    // The host makes a report of its own, so the room no longer has the member's starting state.
    create_preset_pivot_with(&mut host, true, "A3", |o| o.auto_refresh = false);
    assert_eq!(host.wb.sheet(1).name, local_sheet);
    type_into(&mut host, 1, (1, 16), "999");
    pump(&mut host, &mut guest, "重连");
    host.save(false);
    pump(&mut host, &mut guest, "保存");
    let disk = sheetcore::xlsx::load(&path).unwrap();
    let expected = second_quarter(&host.wb);
    for (who, wb) in [("主持人", &host.wb), ("成员", &guest.wb), ("文件", &disk)] {
        assert_eq!(second_quarter(wb), expected, "{who}");
        assert_eq!(wb.sheet(1).value(1, 16), Value::Number(999.0), "{who}：不得改写主持人的同名页");
        let ledger = wb.sheets.iter().find(|s| s.name == "Ledger").unwrap();
        assert_eq!(ledger.value(1, 17), Value::Empty, "{who}：不可把来宾公式接到主持人的同名页");
        assert_eq!(ledger.formula_of(1,17), None);
    }
    // Each typed value is either on its own sheet or in the member's drafts, never elsewhere.
    let drafts = guest.export_cancelled_offline_drafts_tsv();
    let on = |name: &str| expected.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
    for (sheet, typed, old) in [("Ledger", 20202.0, 200.0), ("Next", 30303.0, 300.0)] {
        let kept = on(sheet).unwrap();
        assert!(
            kept == Value::Number(typed) || kept == Value::Number(old) && drafts.contains(&typed.to_string()),
            "{sheet}：{kept:?} {drafts}"
        );
    }
    let landed = expected.iter().filter(|(_, v)| *v == Value::Number(10101.0)).count();
    assert_eq!(landed, 0, "{report}：{expected:?} {drafts}");
    assert!(drafts.contains("10101") && drafts.contains("!Q2"), "{drafts}");
    assert_eq!(expected.iter().filter(|(_, v)| *v == Value::Number(20202.0)).count().max(1), 1);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn m5p1_727_replay_does_not_rebind_a_reference_to_an_unrelated_sheet_with_the_same_name() {
    let env = crate::test_env::TestEnv::new("m5p1-727-formula");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    let names = ["Data", "Report 1", "Ledger"].map(String::from);
    let op = |col, formula: &str| sheetcore::sync::Op {
        sheet: 2, row: 1, col, ts: 12 + col as u64, site: 7,
        formula: Some(formula.into()), value: sheetcore::sync::ValueWire::Number(10101.),
    };
    let ops = vec![
        op(17, "='Report 1'!Q2"),
        op(18, "=Data!Q2"),
        op(19, "=\"'Report 1'!Q2\""),
    ];
    app.doc.collab.rejoin_outbox = Some((app.doc_uid, ops));
    let lost = app.renumber_queued_edits(&names, &names, &[names[1].clone()], true);
    assert_eq!(lost, 1, "拒绝的页不能用主持人的同名页代替");
    let kept = &app.doc.collab.rejoin_outbox.as_ref().unwrap().1;
    assert_eq!(kept.iter().map(|op| op.col).collect::<Vec<_>>(), [18,19]);
    let drafts = app.export_cancelled_offline_drafts_tsv();
    assert!(drafts.contains("Ledger") && drafts.contains("!Q2"), "{drafts}");
}
