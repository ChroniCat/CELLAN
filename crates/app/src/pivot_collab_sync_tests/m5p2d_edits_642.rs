#![cfg(test)]
use super::*;

#[test]
fn m5p2d_642_moving_pivot_keeps_dynamic_declarations_in_external_formula_rewrites() {
    let env = crate::test_env::TestEnv::new("pivot-external-dynamic");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for guest_move in [true, false] {
        let path = env.path(&format!("decl-{guest_move}.xlsx"));
        let mut wb = make_sales_workbook();
        // Sum(North) = 100 + 121 and Sum(South) = 221, independent of sort order.
        wb.sheet_mut(0).set(2, 2, cell_num(221.));
        wb.sheet_mut(0).set(3, 2, cell_num(121.));
        wb.sheets.push(sheetcore::Sheet::new("Lookup"));
        for row in 0..=1 {
            wb.sheet_mut(1).set_with_dynamic_declaration(
                row,
                0,
                Cell {
                    formula: Some("=Data!F2*2".into()),
                    value: Value::Empty,
                },
                row == 1,
            );
        }
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let (mut h, mut g) = start_disk_room(&path);
        let (pid, name) = create_preset_pivot_with(&mut h, false, "E1", |o| o.autofit_cols = false);
        settle_pivots(&mut h, &mut g, &[&name]);
        save_room(&mut h, &mut g, false);
        let check = |book: &Workbook, address: &str| {
            for row in 0..=1 {
                let sh = book.sheet(1);
                assert!(sh.formula_of(row, 0).unwrap().contains(address));
                assert_eq!(sh.is_declared_dynamic_formula(row, 0), row == 1);
            }
        };
        check(&h.wb, "F2");
        check(&g.wb, "F2");
        if guest_move {
            let prior = g.net.as_ref().unwrap().protocol_negotiation();
            let before = (g.undo.depth(), g.wb.dirty, g.doc_gen, g.wb.pivots[0].anchor);
            g.net
                .as_ref()
                .unwrap()
                .set_protocol_negotiation_for_test(Some(sheetcore::sync::negotiate_with_current(
                    14, 14,
                )));
            assert!(
                move_report(&mut g, pid, Some("K1"))
                    .unwrap_err()
                    .contains("更新")
            );
            assert_eq!(
                (g.undo.depth(), g.wb.dirty, g.doc_gen, g.wb.pivots[0].anchor),
                before
            );
            assert!(g.doc.collab.shift_intro.pending_pivot_sync.is_empty());
            check(&g.wb, "F2");
            g.net
                .as_ref()
                .unwrap()
                .set_protocol_negotiation_for_test(prior);
            let net = g.net.as_ref().unwrap();
            assert!(net.supports_pivot_dynamic());
            net.set_pivot_wire_version_for_test(0);
            assert!(net.supports_pivot_sync());
            assert!(!net.supports_pivot_dynamic());
            assert!(
                move_report(&mut g, pid, Some("K1"))
                    .unwrap_err()
                    .contains("更新")
            );
            assert_eq!(
                (g.undo.depth(), g.wb.dirty, g.doc_gen, g.wb.pivots[0].anchor),
                before
            );
            check(&g.wb, "F2");
            g.net
                .as_ref()
                .unwrap()
                .set_pivot_wire_version_for_test(sheetcore::sync::PIVOT_WIRE_VERSION);
        }
        let actor = if guest_move { &mut g } else { &mut h };
        move_report(actor, pid, Some("K1")).unwrap();
        for (step, addr) in [(None, "L2"), (Some(false), "F2"), (Some(true), "L2")] {
            if let Some(redo) = step {
                let actor = if guest_move { &mut g } else { &mut h };
                assert!(actor.apply_undo(redo));
            }
            poll_all(&mut [&mut h, &mut g], |apps| {
                apps.iter().all(|a| {
                    !a.doc.collab.in_snapshot
                        && a.doc.collab.shift_intro.pending_pivot_sync.is_empty()
                        && a.wb
                            .sheet(1)
                            .formula_of(1, 0)
                            .is_some_and(|s| s.contains(addr))
                })
            });
            check(&h.wb, addr);
            check(&g.wb, addr);
        }
        // Join from the disk revision before the move. A full room snapshot
        // must agree with both peers, even after undo and redo.
        let mut late = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap());
        late.app.my_name = "Late".into();
        late.join_lock(&session_lock::read(&path).unwrap());
        poll_all(&mut [&mut h, &mut g, &mut late], |apps| {
            apps[2].doc.collab.joined_doc && !apps[2].doc.collab.in_snapshot
        });
        check(&late.wb, "L2");
        late.leave_session();
        save_room(&mut h, &mut g, false);
        let mut disk = sheetcore::xlsx::load(&path).unwrap();
        check(&disk, "L2");
        sheetcore::formula::recalc_all_force(&mut disk);
        for row in [0, 1] {
            assert_eq!(disk.sheet(1).value(row, 0), Value::Number(442.0));
        }
        g.leave_session();
        h.leave_session();
    }
}

#[test]
fn m5p2d_642_legacy_or_malformed_pivot_patch_cannot_clear_an_existing_declaration() {
    use sheetcore::pivot_sync::{PivotCellPatch, PivotSyncPatch};
    let _env = crate::test_env::TestEnv::new("pivot-declared-gates");
    let mut wb = make_sales_workbook();
    wb.sheets[0].set_with_dynamic_declaration(
        1,
        4,
        Cell {
            value: Value::Number(8.),
            formula: Some("=4+4".into()),
        },
        true,
    );
    let mut patch = PivotSyncPatch {
        label: "透视表同步".into(),
        cells: vec![PivotCellPatch {
            sheet: 0,
            row: 1,
            col: 4,
            style_idx: None,
            value: sheetcore::cell_shift_patch::ShiftValue {
                value: sheetcore::sync::ValueWire::Number(8.),
                formula: Some("=4+4".into()),
            },
        }],
        ..Default::default()
    };
    let a = make_app_with_wb(wb.clone());
    assert!(
        a.validate_pivot_sync_request(2, std::sync::Arc::new(patch.clone()))
            .is_err()
    );
    assert!(a.wb.sheet(0).is_declared_dynamic_formula(1, 4));
    assert!(patch.apply_to_workbook(&mut wb).is_err());
    assert!(wb.sheet(0).is_declared_dynamic_formula(1, 4));
    for invalid in [
        vec![(0, true, true), (0, true, false)],
        vec![(1, true, true)],
        vec![(0, false, false)],
    ] {
        patch.dynamic_cells = invalid;
        assert!(!patch.wire_valid());
    }
    patch.dynamic_cells = vec![(0, true, true)];
    patch.cells[0].value.formula = None;
    assert!(!patch.wire_valid());
    patch.dynamic_cells = vec![(0, true, false)];
    assert!(patch.declarations_match(&wb));
    patch.apply_to_workbook(&mut wb).unwrap();
    assert!(!wb.sheet(0).is_declared_dynamic_formula(1, 4));
    assert!(!patch.declarations_match(&wb));
    let (host, _legacy) = crate::net::host_with_legacy_peer_for_test();
    assert!(!host.supports_pivot_dynamic());
    let err = host
        .commit_host_pivot_sync(9191, std::sync::Arc::new(patch), None)
        .unwrap_err();
    assert_eq!(err, crate::net::PIVOT_DYNAMIC_NEEDS_UPGRADE);
    let mut book = make_sales_workbook();
    let mut sheet = sheetcore::Sheet::new("Dynamic");
    sheet.set_with_dynamic_declaration(
        1,
        0,
        Cell {
            formula: Some("=4+4".into()),
            value: Value::Number(8.),
        },
        true,
    );
    book.sheets.push(sheet);
    let mut insert = PivotSyncPatch::for_inserted_sheet("插入工作表", 1, &book).unwrap();
    assert!(insert.needs_pivot_dynamic());
    let mut other = make_sales_workbook();
    insert.apply_to_workbook(&mut other).unwrap();
    assert!(other.sheet(1).is_declared_dynamic_formula(1, 0));
    insert.dynamic_insertions.push((1, 0));
    assert!(!insert.wire_valid());
}

#[test]
fn m5p2d_642_old_host_cannot_replay_a_dynamic_move_as_ordinary_cell_writes() {
    use sheetcore::pivot_sync::{PivotCellPatch, PivotSyncPatch};
    let env = crate::test_env::TestEnv::new("legacy-replay");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("replay.xlsx");
    sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
    let (mut h, mut g) = start_disk_room(&path);
    g.net.as_ref().unwrap().set_pivot_sync_cap_for_test(false);
    let patch = PivotSyncPatch {
        label: "透视离线移动".into(),
        cells: vec![PivotCellPatch {
            sheet: 0,
            row: 5,
            col: 5,
            style_idx: None,
            value: sheetcore::cell_shift_patch::ShiftValue {
                value: sheetcore::sync::ValueWire::Number(8.),
                formula: Some("=4+4".into()),
            },
        }],
        dynamic_cells: vec![(0, false, true)],
        ..Default::default()
    };
    assert!(patch.wire_valid());
    let entry = crate::cell_shift::RejoinPivotEntry {
        doc_uid: g.doc_uid,
        coord: g.current_outbox_coord(),
        base_sheet_names: vec!["Data".into()],
        after_sheet_names: vec!["Data".into()],
        patch: std::sync::Arc::new(patch),
    };
    g.doc.collab.shift_intro.replay_pivot_queue.push_back(entry);
    g.pump_next_replay_pivot();
    assert_eq!(g.wb.sheet(0).value(5, 5), Value::Empty);
    assert!(g.status.contains("更新"), "{}", g.status);
    assert!(g.doc.collab.shift_intro.pending_pivot_sync.is_empty());
    assert!(g.doc.collab.shift_intro.replay_pivot_queue.is_empty());
    g.leave_session();
    h.leave_session();
}
