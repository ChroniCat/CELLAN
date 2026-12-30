#![cfg(test)]

use super::*;
use sheetcore::pivot_sync::PivotSyncPatch;

fn pivot_book(path: &std::path::Path) {
    let mut wb = make_sales_workbook();
    wb.sheets.push(sheetcore::Sheet::new("Lookup"));
    for row in 0..2 {
        rewrite(&mut wb, row, "=Data!F2*2", false);
    }
    sheetcore::xlsx::save_atomic(path, &wb).unwrap();
}

fn rewrite(book: &mut Workbook, row: u32, text: &str, dynamic: bool) {
    book.sheet_mut(1).set_with_dynamic_declaration(
        row,
        0,
        Cell {
            formula: Some(text.into()),
            value: Value::Empty,
        },
        dynamic,
    );
}

#[test]
fn pivot_move_replay_rejects_changed_reference_text_before_applying_any_cells() {
    let env = crate::test_env::TestEnv::new("pivot-move-text-conflict");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("before.xlsx");
    pivot_book(&path);
    let (mut host, mut guest) = start_disk_room(&path);
    let (id, name) = create_preset_pivot_with(&mut host, false, "E1", |o| o.autofit_cols = false);
    settle_pivots(&mut host, &mut guest, &[&name]);
    let mut other = make_app_with_wb(host.wb.clone());
    let before = other.wb.pivots[0].anchor;
    move_report(&mut host, id, Some("K1")).unwrap();
    let (_, edit) = host.undo.peek_pivot_undo(false).unwrap();
    let patch = PivotSyncPatch::from_undo_edit("移动透视表", edit, &host.wb, true);
    let bytes = serde_json::to_vec(&patch).unwrap();
    let wire: PivotSyncPatch = serde_json::from_slice(&bytes).unwrap();
    assert!(wire.wire_valid());
    assert_eq!(wire.previous_formulas.len(), 2);
    let mut bad = wire.clone();
    bad.previous_formulas[1] = wire.previous_formulas[0].clone();
    assert!(!bad.wire_valid());
    bad.previous_formulas[1].0 = wire.cells.len();
    assert!(!bad.wire_valid());

    // An intermediate address must not become a precondition on either side.
    let mut chain = edit.clone();
    let i = chain
        .deltas
        .iter()
        .position(|d| d.sheet == 1 && d.row == 1)
        .unwrap();
    let mut last = chain.deltas[i].clone();
    chain.deltas[i].after.formula = Some("=Data!I2*2".into());
    last.before = chain.deltas[i].after.clone();
    chain.deltas.insert(i + 1, last);
    let replay = PivotSyncPatch::from_undo_edit("移动透视表", &chain, &host.wb, true);
    assert_eq!(replay.previous_formulas, wire.previous_formulas);
    assert!(chain.rewritten_formulas_match(&other.wb, true));
    assert!(chain.rewritten_formulas_match(&host.wb, false));
    let back = PivotSyncPatch::from_undo_edit("撤销移动", &chain, &other.wb, false);
    assert!(back.previous_formulas_match(&host.wb));
    assert!(!back.previous_formulas_match(&other.wb));
    assert!(
        other
            .validate_pivot_sync_request(2, Arc::new(wire.clone()))
            .is_ok()
    );
    rewrite(&mut other.wb, 1, "=Data!F2*3", false);
    assert!(
        other
            .validate_pivot_sync_request(2, Arc::new(wire.clone()))
            .is_err()
    );
    assert!(wire.apply_to_workbook(&mut other.wb).is_err());
    assert_eq!(other.wb.sheet(1).formula_of(0, 0).unwrap(), "=Data!F2*2");
    assert_eq!(other.wb.sheet(1).formula_of(1, 0).unwrap(), "=Data!F2*3");
    assert_eq!(other.wb.pivots[0].anchor, before);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_undo_and_redo_retain_peer_formula_changes_and_history() {
    let env = crate::test_env::TestEnv::new("pivot-move-history-conflict");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for (redo, declaration_only) in [(false, false), (true, false), (false, true), (true, true)] {
        let path = env.path(&format!("history-{redo}-{declaration_only}.xlsx"));
        pivot_book(&path);
        let (mut host, mut guest) = start_disk_room(&path);
        let (id, name) =
            create_preset_pivot_with(&mut host, false, "E1", |o| o.autofit_cols = false);
        settle_pivots(&mut host, &mut guest, &[&name]);
        move_report(&mut host, id, Some("K1")).unwrap();
        for addr in if redo { &["L2", "F2"][..] } else { &["L2"][..] } {
            if *addr == "F2" {
                assert!(host.apply_undo(false));
            }
            poll_all(&mut [&mut host, &mut guest], |apps| {
                apps.iter().all(|a| {
                    a.doc.collab.shift_intro.pending_pivot_sync.is_empty()
                        && !a.doc.collab.in_snapshot
                        && a.wb
                            .sheet(1)
                            .formula_of(1, 0)
                            .is_some_and(|f| f.contains(*addr))
                })
            });
        }
        let original = host.wb.sheet(1).formula_of(1, 0).unwrap().to_string();
        let incoming = if declaration_only {
            // Same text, new authored declaration. No change to the cached result is required.
            rewrite(&mut host.wb, 1, &original, true);
            original.clone()
        } else {
            let text = original.replace("*2", "*3");
            assert_ne!(text, original);
            rewrite(&mut guest.wb, 1, &text, false);
            guest.broadcast_cells(&[(1, 1, 0)]);
            poll_all(&mut [&mut host, &mut guest], |apps| {
                apps[0]
                    .wb
                    .sheet(1)
                    .formula_of(1, 0)
                    .is_some_and(|f| f == text)
            });
            text
        };
        assert!(host.undo.next_is_pivot(redo));
        let stamp = (
            host.undo.depth(),
            host.doc_gen,
            host.wb.dirty,
            host.wb.pivots[0].anchor,
        );
        assert!(
            !host.apply_undo(redo),
            "redo={redo}, declaration_only={declaration_only}"
        );
        assert_eq!(
            stamp,
            (
                host.undo.depth(),
                host.doc_gen,
                host.wb.dirty,
                host.wb.pivots[0].anchor
            )
        );
        assert_eq!(host.wb.sheet(1).formula_of(1, 0).unwrap(), incoming);
        assert_eq!(
            host.wb.sheet(1).is_declared_dynamic_formula(1, 0),
            declaration_only
        );
        assert!(host.undo.next_is_pivot(redo));
        guest.leave_session();
        host.leave_session();
    }
}
