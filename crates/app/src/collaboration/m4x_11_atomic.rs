#![cfg(test)]
use super::*;

#[test]
fn data_table_cells_and_array_share_one_receipt_even_at_background_boundary() {
    let env = TestEnv::new("m4x-shared-dtable");
    for used in [4u32, 2000, 2001] {
        let mut seed = Workbook::new_blank();
        let sh = seed.sheet_mut(0);
        sh.set(0, 0, number(2.));
        sh.set(1, 0, number(10.));
        sh.set(2, 0, number(20.));
        sh.set(0, 1, formula("=A1*3"));
        for r in 4..used {
            sh.set(r, 5, number(1.));
        }
        sheetcore::formula::recalc_all_force(&mut seed);
        let path = env.path(&format!("dtable-{used}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &seed).unwrap();
        let seed = sheetcore::xlsx::load(&path).unwrap();
        let (mut h, mut g, _) = connect_room(
            seed,
            path.file_name().unwrap().to_str().unwrap(),
            Some(path.clone()),
        );
        let rect = (1, 1, 2, 1);
        let compute = |wb: &Workbook| {
            sheetcore::formula::compute_data_table_snapshot(wb, 0, rect, "=TABLE(,A1)")
        };
        let depth = g.undo.depth();
        g.doc.collab.room_lost = true;
        let cells = compute(&g.wb);
        assert!(
            g.execute_data_table_tx(0, rect, cells, "模拟运算表")
                .is_err()
        );
        assert!(g.wb.sheet(0).arrays.is_empty());
        assert_eq!(g.wb.sheet(0).value(1, 1), Value::Empty);
        assert_eq!(depth, g.undo.depth());
        g.doc.collab.room_lost = false;
        let cells = compute(&g.wb);
        assert!(
            g.execute_data_table_tx(0, rect, cells, "模拟运算表")
                .unwrap()
        );
        assert!(g.wb.sheet(0).arrays.is_empty());
        assert_eq!(g.wb.sheet(0).value(1, 1), Value::Empty);
        let ctx = eframe::egui::Context::default();
        for expected in [30., 15.] {
            if expected == 15. {
                h.sel = (1, 0);
                h.sel_end = h.sel;
                h.begin_edit(Some("5".into()));
                h.commit_edit(None);
            }
            // The two result cells take a 2,000-cell sheet over the foreground
            // limit. Pump the normal frame workers without forcing a recalculation.
            let start = std::time::Instant::now();
            loop {
                for p in [&mut h, &mut g] {
                    p.poll_net();
                    p.poll_silent_recalc();
                    p.start_silent_recalc(&ctx);
                }
                let ready = [&h, &g].iter().all(|p| {
                    let s = p.wb.sheet(0);
                    s.value(1, 1) == Value::Number(expected)
                        && s.arrays.contains(&(CellRef::new(1, 1), rect))
                        && settled(p)
                });
                if ready {
                    break;
                }
                assert!(
                    start.elapsed().as_millis() < u128::from(WAIT),
                    "{used} input cells, expecting {expected}, peers {:?}",
                    [&h, &g].map(|p| {
                        let s = p.wb.sheet(0);
                        (
                            s.value(1, 1),
                            s.formula_of(1, 1),
                            s.arrays.len(),
                            p.status.as_str(),
                        )
                    }),
                );
                std::thread::sleep(std::time::Duration::from_millis(8));
            }
        }
        let out = env.path(&format!("reopen-{used}.xlsx"));
        sheetcore::xlsx::save_atomic(&out, &h.wb).unwrap();
        let read = sheetcore::xlsx::load(&out).unwrap();
        assert_eq!(read.sheet(0).value(1, 1), Value::Number(15.));
        assert!(read.sheet(0).arrays.contains(&(CellRef::new(1, 1), rect)));
        g.leave_session();
        h.leave_session();
    }
}

#[test]
fn plain_link_break_waits_for_the_same_receipt_as_its_cells() {
    let env = TestEnv::new("m4x-plain-links");
    let path = env.path("plain.xlsx");
    let mut wb = linked_book(&env.path("seed.xlsx"));
    wb.names.clear();
    let sh = wb.sheet_mut(0);
    sh.cf = Default::default();
    sh.dv.clear();
    sh.set(0, 2, number(777.));
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let wb = sheetcore::xlsx::load(&path).unwrap();
    let (mut h, mut g, _) = connect_room(wb, "plain.xlsx", Some(path));
    let depth = g.undo.depth();
    g.doc.collab.room_lost = true;
    assert!(g.execute_break_link_tx(0).is_none());
    assert_eq!(depth, g.undo.depth());
    g.doc.collab.room_lost = false;
    assert!(g.execute_break_link_tx(0).is_some(), "{}", g.status);
    assert_eq!(g.wb.links.len(), 2);
    assert!(g.wb.sheet(0).formula_of(0, 0).is_some());
    poll_until(&mut [&mut h, &mut g], WAIT, "plain break", |a| {
        a.iter().all(|p| {
            let s = p.wb.sheet(0);
            s.formula_of(0, 0).is_none()
                && s.value(0, 0) == Value::Number(100.)
                && p.wb.links.len() == 1
                && settled(p)
        })
    });
    assert!(g.host_receipt_covers_workbook());
}
