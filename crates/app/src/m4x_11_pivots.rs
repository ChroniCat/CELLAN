#![cfg(test)]
use super::*;

#[test]
fn legacy_room_refuses_inserting_a_pivot_over_an_existing_ledger() {
    let env = crate::test_env::TestEnv::new("m4x-pivot-legacy");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("ledger.xlsx");
    let mut wb = make_sales_workbook();
    wb.sheets.push(sheetcore::Sheet::new("Ledger"));
    wb.sheets.push(sheetcore::Sheet::new("Next"));
    wb.sheet_mut(1).set(2, 0, cell_text("KeepA3"));
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let (mut h, mut g) = start_disk_room(&path);
    g.net.as_ref().unwrap().set_pivot_sync_cap_for_test(false);
    g.sheet_idx = 0;
    g.sel = (0, 0);
    g.sel_end = (3, 2);
    g.open_pivot_create_wizard(None);
    let mut wiz = g.pivot_ui.create_wizard.take().unwrap();
    wiz.source_text = "Data!A1:C4".into();
    wiz.dest_new_sheet = true;
    let before = g.undo.depth();
    assert!(g.try_create_pivot_from_plan(&wiz, None).is_err());
    assert_eq!(before, g.undo.depth());
    g.sheet_idx = 1;
    g.sel = (6, 1);
    g.sel_end = g.sel;
    g.begin_edit(Some("20202".into()));
    g.commit_edit(None);
    poll_all(&mut [&mut h, &mut g], |peers| {
        peers
            .iter()
            .all(|a| a.wb.sheet(1).value(6, 1) == Value::Number(20202.))
    });
    for peer in [&h, &g] {
        assert_eq!(peer.wb.sheets.len(), 3);
        assert_eq!(peer.wb.sheet(1).name, "Ledger");
        assert_eq!(peer.wb.sheet(1).value(2, 0), Value::text("KeepA3"));
    }
    // A member may have inserted a sheet offline before discovering that
    // the replacement host cannot replay that edit. Refuse before resync.
    g.net.as_ref().unwrap().set_pivot_sync_cap_for_test(true);
    g.net
        .as_ref()
        .unwrap()
        .inject_event_for_test(net::NetEvent::Disconnected("网络中断".into()));
    g.poll_net();
    assert!(g.doc.collab.room_lost);
    create_pivot_via_wizard(&mut g, true, "");
    assert_eq!(g.wb.sheet(2).name, "Ledger");
    assert!(g.offline_pivot_requires_sheet_sync());
    let net = g.net.as_ref().unwrap();
    net.set_pivot_sync_cap_for_test(false);
    net.inject_event_for_test(net::NetEvent::Welcome {
        room_id: net.connected_room_id(),
        peers: vec![],
        delta_sync: true,
        clock: 42,
    });
    g.poll_net();
    assert!(g.net.is_none() && g.doc.collab.guest_rejoin.is_none());
    assert_eq!(g.wb.sheet(2).name, "Ledger");
    assert_eq!(g.wb.sheet(2).value(6, 1), Value::Number(20202.));
    h.poll_net();
    assert_eq!(h.wb.sheet(1).name, "Ledger");
    assert_eq!(h.wb.sheet(1).value(2, 0), Value::text("KeepA3"));
    g.leave_session();
    h.leave_session();
}

#[test]
fn move_at_soft_limit_preserves_frozen_values_outside_formulas_and_legacy_cells() {
    let env = crate::test_env::TestEnv::new("m4x-pivot-moves");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for (count, legacy) in [(4u32, false), (5, false), (5, true)] {
        let n = 12497u32;
        let path = env.path(&format!("move-{count}-{legacy}.xlsx"));
        let mut w = make_sales_workbook();
        w.sheets.push(sheetcore::Sheet::new("Lookup"));
        for r in 1..=n + 1 {
            w.sheet_mut(0).set(
                r,
                0,
                cell_text(&format!("G{:05}", if r == n + 1 { n } else { r })),
            );
            w.sheet_mut(0).set(r, 1, cell_text("P"));
            w.sheet_mut(0).set(r, 2, cell_num((r + 100) as f64));
        }
        let mut a = make_app_with_wb(w);
        let (pid, _) = create_preset_pivot_with(&mut a, false, "E1", |o| {
            o.auto_refresh = false;
            o.auto_expand_source = false;
            o.autofit_cols = false;
        });
        let q = &mut a.wb.pivots[0];
        q.spec.source = (0, 0, n + 1, 2);
        q.spec.rows = vec![AxisField::plain(0)];
        q.spec.cols.clear();
        q.spec.values = vec![ValueField {
            col: 2,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }];
        q.spec.filters.clear();
        q.ensure_ext_synced();
        let yes = a.recompute_pivot_by_id_checked(pid, "刷新数据透视表", true);
        for _ in 0..5000 {
            a.poll_pivot_model_bg();
            if a.pivot_ui.bg_rx.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(3));
        }

        assert!(yes);
        let old = a.wb.pivots[0].rect;
        let sentinel = old.2 - old.0 + 1;
        for r in 0..count {
            a.wb.sheet_mut(1).set_with_dynamic_declaration(
                r,
                0,
                Cell {
                    formula: Some("=Data!F2*2".into()),
                    value: Value::Empty,
                },
                false,
            );
        }
        a.wb.sheet_mut(0).set(sentinel, 11, cell_num(987654321.));
        sheetcore::formula::recalc_all_force(&mut a.wb);
        a.wb.dirty = true;
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();

        let (mut h, mut g) = start_disk_room(&path);
        if legacy {
            g.net.as_ref().unwrap().set_pivot_sync_cap_for_test(false);
        }
        h.sheet_idx = 0;
        h.sel = (n, 0);
        h.sel_end = h.sel;
        h.begin_edit(Some("NewGroup".into()));
        h.commit_edit(None);
        poll_all(&mut [&mut h, &mut g], |a| {
            a.iter()
                .all(|p| p.wb.sheet(0).value(n, 0) == Value::text("NewGroup"))
        });
        let prior = g.wb.sheet(0).value(1, 5);
        let Value::Number(amount) = &prior else {
            panic!("missing source result")
        };
        let expected = Value::Number(*amount * 2.);
        g.sheet_idx = 0;
        g.sel = (0, 4);
        g.sel_end = g.sel;
        let id = g.wb.pivots[0].id;
        move_report(&mut g, id, Some("K1")).unwrap();
        let (label, edit) = g.undo.peek_pivot_undo(false).expect("pivot move");
        let patch = sheetcore::pivot_sync::PivotSyncPatch::from_undo_edit(label, edit, &g.wb, true);
        assert_eq!(patch.cells.len(), 49996 + count as usize);
        assert!(patch.wire_valid() && patch.recompute_targets.is_empty());
        // Legacy clients transmit the sorted cells in 512-op frames. F2 and
        // L2 arrive in the first frame, while Lookup formulas are in the last.
        // Check the author immediately, then wait for the full edit on the host.
        let moved = |app: &SheetApp| {
            app.wb.sheet(0).value(1, 11) == prior
                && app.wb.sheet(0).value(1, 5) == Value::Empty
                && (0..count).all(|r| app.wb.sheet(1).formula_of(r, 0).is_some_and(|f| f == "=Data!L2*2"))
        };
        assert!(moved(&g), "local move failed: count={count}, legacy={legacy}");
        poll_all(&mut [&mut h, &mut g], |a| {
            // poll_net handles incoming events only. As in a normal UI frame,
            // send the next bounded batch of the compatibility outbox too.
            for peer in a.iter_mut() {
                peer.drain_collab_outbox_frame();
            }
            a.iter().all(|p| moved(p) && p.doc.collab.outbox.is_empty())
        });
        for peer in [&h, &g] {
            assert_eq!(
                peer.wb.sheet(0).value(sentinel, 11),
                Value::Number(987654321.)
            );
            assert!(
                peer.wb
                    .sheet(1)
                    .formula_of(0, 0)
                    .is_some_and(|f| f.contains("L2")),
                "{:?}",
                peer.wb.sheet(1).formula_of(0, 0)
            );
        }
        let out = env.path(&format!("out-{count}-{legacy}.xlsx"));
        sheetcore::xlsx::save_atomic(&out, &h.wb).unwrap();
        let mut reopened = sheetcore::xlsx::load(&out).unwrap();
        sheetcore::formula::recalc_all_force(&mut reopened);
        assert_eq!(
            reopened.sheet(0).value(sentinel, 11),
            Value::Number(987654321.)
        );
        for r in 0..count {
            assert_eq!(reopened.sheet(1).value(r, 0), expected);
        }
        if !legacy {
            g.apply_undo(false);
            poll_all(&mut [&mut h, &mut g], |a| {
                a.iter().all(|p| {
                    p.wb.sheet(0).value(1, 5) == prior && p.wb.sheet(0).value(1, 11) == Value::Empty
                })
            });
        }
        g.leave_session();
        h.leave_session();
    }
}

#[test]
fn disconnected_pivot_chart_edits_are_refused_before_delta_and_full_rejoin() {
    let env = crate::test_env::TestEnv::new("m4x-pivot-chart-offline");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let mut seed = make_app_with_wb(make_sales_workbook());
    create_pivot_via_wizard(&mut seed, false, "E1");
    seed.sel = seed.wb.pivots[0].anchor;
    seed.sel_end = seed.sel;
    assert!(seed.run_pivot_command("PivotChart"));
    let path = env.path("charts.xlsx");
    sheetcore::xlsx::save_atomic(&path, &seed.wb).unwrap();
    let (mut h, mut g) = start_disk_room(&path);
    let prior = g.wb.sheet(0).charts[0].title.clone();
    assert!(!g.wb.sheet(0).charts[0].pivot_source.is_empty());
    for full in [false, true] {
        if full {
            g.net.as_ref().unwrap().force_full_snapshot_on_reconnect();
        }
        g.net.as_ref().unwrap().disconnect_socket_for_test();
        poll_all(&mut [&mut h, &mut g], |a| a[1].doc.collab.room_lost);
        let depth = g.undo.depth();
        let dirty = g.wb.dirty;
        assert!(!g.mutate_chart_at(0, "修改透视图", |ch| {
            ch.title = "Edited".into();
            true
        }));
        g.delete_chart_at(0);
        assert_eq!(depth, g.undo.depth());
        assert_eq!(dirty, g.wb.dirty);
        assert_eq!(g.wb.sheet(0).charts[0].title, prior);
        poll_all(&mut [&mut h, &mut g], |a| {
            !a[1].doc.collab.room_lost && !a[1].doc.collab.in_snapshot && a[1].doc.collab.joined_doc
        });
        for peer in [&h, &g] {
            assert_eq!(peer.wb.sheet(0).charts[0].title, prior);
        }
    }
    assert!(g.mutate_chart_at(0, "修改透视图", |ch| {
        ch.title = "Online".into();
        true
    }));
    poll_all(&mut [&mut h, &mut g], |a| {
        a.iter().all(|p| p.wb.sheet(0).charts[0].title == "Online")
    });
    g.leave_session();
    h.leave_session();
}
