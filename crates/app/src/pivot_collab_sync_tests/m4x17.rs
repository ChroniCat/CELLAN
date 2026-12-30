#![cfg(test)]

use super::*;

fn sum(w: &Workbook, id: u64) -> Value {
    let p = w.pivots.iter().find(|p| p.id == id).unwrap();
    w.sheet(p.target_sheet).value(p.rect.2, p.rect.3)
}

#[test]
fn remote_refresh_keeps_sibling_pending_until_host_tick() {
    let env = crate::test_env::TestEnv::new("m4x17-remote");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for from_guest in [false, true] {
        let path = env.path(&format!("shared-{from_guest}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
        let (mut host, mut guest) = start_disk_room(&path);
        let (first, name) =
            create_preset_pivot_with(&mut host, true, "A3", |opt| opt.auto_refresh = false);
        settle_pivots(&mut host, &mut guest, &[&name]);
        let (second, name2) =
            create_preset_pivot_with(&mut host, true, "A3", |opt| opt.auto_refresh = false);
        settle_pivots(&mut host, &mut guest, &[&name, &name2]);
        for id in [first, second] {
            let p = host.wb.pivots.iter_mut().find(|p| p.id == id).unwrap();
            p.spec.rows = vec![AxisField::plain(0)];
            p.spec.cols.clear();
            p.spec.values = vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }];
            p.spec.filters.clear();
            p.ensure_ext_synced();
            assert!(host.recompute_pivot_by_id_checked(id, "prepare", true));
            let digest = pivots_digest(&host.wb);
            poll_all(&mut [&mut host, &mut guest], |apps| {
                pivots_digest(&apps[1].wb) == digest && sum(&apps[1].wb, id) == Value::Number(500.)
            });
        }
        host.wb.sheets[0].set(1, 2, cell_num(600.));
        host.broadcast_cells(&[(0, 1, 2)]);
        poll_all(&mut [&mut host, &mut guest], |apps| {
            apps[1].wb.sheet(0).value(1, 2) == Value::Number(600.)
        });
        let actor = if from_guest { &mut guest } else { &mut host };
        assert!(actor.recompute_pivot_by_id_checked(first, "refresh first", true));
        poll_all(&mut [&mut host, &mut guest], |apps| {
            apps.iter()
                .all(|a| sum(&a.wb, first) == Value::Number(1000.))
                && apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
        });
        let receiver = if from_guest { &mut host } else { &mut guest };
        let p = receiver.wb.pivots.iter().find(|p| p.id == second).unwrap();
        assert_eq!(sum(&receiver.wb, second), Value::Number(500.));
        assert_ne!(p.last_source_rev, receiver.wb.sheet(0).cell_revision());
        receiver.sheet_idx = p.target_sheet;
        receiver.sel = p.anchor;
        receiver.sel_end = receiver.sel;
        assert!(receiver.run_pivot_command("PivotToggleAutoRefresh"));
        poll_all(&mut [&mut host, &mut guest], |apps| {
            apps.iter().all(|a| {
                a.wb.pivots
                    .iter()
                    .any(|p| p.id == second && p.options.auto_refresh)
            })
        });
        host.tick_pivot_auto_refresh();
        poll_all(&mut [&mut host, &mut guest], |apps| {
            apps.iter()
                .all(|a| sum(&a.wb, second) == Value::Number(1000.))
        });
        let generations = (host.doc_gen, guest.doc_gen);
        for _ in 0..3 {
            host.tick_pivot_auto_refresh();
            guest.tick_pivot_auto_refresh();
            host.poll_net();
            guest.poll_net();
        }
        assert_eq!(generations, (host.doc_gen, guest.doc_gen));
        let copy = env.path("check.xlsx");
        sheetcore::xlsx::save_atomic(&copy, &host.wb).unwrap();
        let u = sheetcore::xlsx::load(&copy).unwrap();
        assert_eq!(u.pivots.len(), 2);
        for p in &u.pivots {
            assert_eq!(sum(&u, p.id), Value::Number(1000.));
        }
        guest.leave_session();
        host.leave_session();
    }
}
