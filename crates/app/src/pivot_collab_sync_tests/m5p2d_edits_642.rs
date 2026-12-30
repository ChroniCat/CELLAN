#![cfg(test)]
use super::*;

#[test]
fn m5p2d_642_moving_pivot_keeps_dynamic_declarations_in_external_formula_rewrites() {
    let env = crate::test_env::TestEnv::new("pivot-external-dynamic");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for guest_move in [true, false] {
        let path = env.path(&format!("decl-{guest_move}.xlsx"));
        let mut wb = make_sales_workbook();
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
        save_room(&mut h, &mut g, false);
        check(&sheetcore::xlsx::load(&path).unwrap(), "L2");
        g.leave_session();
        h.leave_session();
    }
}
