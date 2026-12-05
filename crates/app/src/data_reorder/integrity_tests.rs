use super::*;
use crate::test_env::TestEnv;
use sheetcore::{Cell, Value, Workbook, xlsx};

fn number(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

#[test]
fn m41_edit_and_sort_broadcast_only_authored_spill_inputs() {
    use crate::cell_edit_ops::CellStyleHost;
    use sheetcore::sync::ValueWire;

    let env = TestEnv::new("m41-authored-broadcast");
    let (mut host, mut guest) = sort_apps(&env);
    host.wb.sheets[0].set(0, 2, Cell {
        value: Value::Empty,
        formula: Some("=SEQUENCE(4)".into()),
    });
    host.wb.sheets[0].set(3, 3, number(4.));
    sheetcore::formula::recalc_all_force(&mut host.wb);
    guest.wb.sheets[0] = host.wb.sheets[0].clone();
    guest.wb.sheets[0].remove(3, 3);
    guest.wb.calc_manual = true;
    guest.doc.calc.manual_calc = true;
    for r in 1..=3 {
        assert_eq!(host.wb.sheet(0).get_f64(r, 2), Some(f64::from(r + 1)));
        assert!(host.wb.sheet(0).authored_input(r, 2).is_none());
    }

    host.sync_local_cell_ops_live(0, &[(1, 2)]);
    host.broadcast_peer_cell_ops(0, &[(2, 2)]);
    let order = ((2, 2, 3, 3), false, vec![3, 2]);
    assert!(host.broadcast_line_permutation(
        0, order, [(3, 2, true), (3, 3, false)].into_iter(),
    ).is_some());
    let ops = &host.doc.collab.peer.as_ref().unwrap().cells;
    let values = [(1, 2), (2, 2), (3, 2), (3, 3)]
        .map(|(r, c)| ops.get(&(0, r, c)).unwrap().value.clone());
    assert_eq!(values, [
        ValueWire::Empty, ValueWire::Empty, ValueWire::Empty, ValueWire::Number(4.),
    ]);
    until(&mut host, &mut guest, |_, g| g.wb.sheet(0).get_f64(3, 3) == Some(4.));
    for r in 1..=3 {
        assert_eq!(guest.wb.sheet(0).get_f64(r, 2), Some(f64::from(r + 1)));
        assert!(guest.wb.sheet(0).authored_input(r, 2).is_none());
    }
}

fn invoices(wb: &mut Workbook) {
    for (r, id, amount) in [(2, 101., 100.), (3, 101., 990.), (4, 202., 2000.)] {
        wb.sheets[0].set(r, 0, number(id));
        wb.sheets[0].set(r, 1, number(amount));
    }
}

fn rows(wb: &Workbook, first: u32, amount: u32) -> Vec<(Value, Value)> {
    (first..first + 3)
        .map(|r| (wb.sheet(0).value(r, 0), wb.sheet(0).value(r, amount)))
        .collect()
}

#[test]
fn wide_dedup_compares_every_selected_column_and_moves_the_whole_record() {
    let env = TestEnv::new("wide-record-dedup");
    for width in [512, 513] {
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        for (r, id, amount) in [(0, 101., 100.), (1, 101., 990.), (2, 202., 2000.)] {
            app.wb.sheets[0].set(r, 0, number(id));
            app.wb.sheets[0].set(r, width - 1, number(amount));
        }
        let original = rows(&app.wb, 0, width - 1);
        app.sel = (0, 0);
        app.sel_end = (2, width - 1);
        app.open_dedup_dialog();
        let dlg = app.dialogs.data.dedup_dlg.take().unwrap();
        assert_eq!(dlg.rect, (0, 0, 2, width - 1));
        assert_eq!(dlg.cols, vec![true; width as usize]);
        let all: Vec<_> = (0..width).collect();
        app.apply_dedup(dlg.rect, false, &all);
        assert_eq!(rows(&app.wb, 0, width - 1), original);
        app.apply_dedup(dlg.rect, false, &[0]);
        let expected = vec![
            original[0].clone(),
            original[2].clone(),
            (Value::Empty, Value::Empty),
        ];
        let path = env.path(&format!("wide-{width}.xlsx"));
        xlsx::save_atomic(&path, &app.wb).unwrap();
        assert_eq!(rows(&xlsx::load(&path).unwrap(), 0, width - 1), expected);
        app.do_undo(false);
        assert_eq!(rows(&app.wb, 0, width - 1), original);
    }
}

#[test]
fn large_dedup_moves_a_metadata_only_last_column_with_its_record() {
    let env = TestEnv::new("wide-dedup-note-only-tail");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    invoices(&mut app.wb);
    let key = sheetcore::CellRef::new(4, 512);
    app.wb.sheet_mut(0).notes.insert(
        key,
        sheetcore::notes::Note {
            r: key.row,
            c: key.col,
            text: "Received 202".into(),
            author: "Finance".into(),
        },
    );
    app.sel = (2, 0);
    app.sel_end = (401, 512);
    app.open_dedup_dialog();
    let dialog = app.dialogs.data.dedup_dlg.take().unwrap();
    assert_eq!(dialog.rect, (2, 0, 4, 512));
    app.apply_dedup(dialog.rect, false, &[0]);
    let wait = std::time::Instant::now();
    while app.tasks.reorder.is_some() {
        app.poll_reorder();
        assert!(wait.elapsed().as_secs() < 10, "{}", app.status);
        std::thread::yield_now();
    }
    let path = env.path("dedup-note.xlsx");
    assert_eq!(
        app.wb.sheet(0).notes[&sheetcore::CellRef::new(3, 512)].text,
        "Received 202"
    );
    xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheet(0).value(3, 0), Value::Number(202.));
    assert_eq!(
        reopened.sheet(0).notes[&sheetcore::CellRef::new(3, 512)].text,
        "Received 202"
    );
    assert!(!reopened.sheet(0).notes.contains_key(&key));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).notes[&key].text, "Received 202");
    app.sel = (2, 0);
    app.sel_end = (401, 512);
    app.do_sort(0, false);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(202.));
    assert_eq!(
        app.wb.sheet(0).notes[&sheetcore::CellRef::new(2, 512)].text,
        "Received 202"
    );
}

#[test]
fn room_dedup_new_lease_or_changed_kept_record_leaves_every_row_intact_after_save() {
    let env = TestEnv::new("dedup-new-lease");
    for lock in [true, false] {
        let (mut h, mut g) = sort_apps_with_baseline(&env, invoices);
        let original = rows(&h.wb, 2, 1);
        if lock {
            h.sel = (3, 1);
            h.sel_end = h.sel;
            h.begin_edit(None);
            h.poll_net();
            assert_eq!(h.doc.collab.my_lock, Some((0, 3, 1)));
            assert!(g.doc.collab.locks.is_empty());
        } else {
            // An unchanged retained key also participates in the decision to drop a row.
            h.wb.sheets[0].set(2, 0, number(505.));
            h.broadcast_cells(&[(0, 2, 0)]);
        }
        g.apply_dedup((2, 0, 4, 1), false, &[0]);
        assert!(g.net.as_ref().unwrap().pending_structure());
        assert_eq!(rows(&g.wb, 2, 1), original);
        until(&mut h, &mut g, |_, g| {
            !g.net.as_ref().unwrap().pending_structure()
        });
        assert_eq!(g.undo.depth().0, 0, "{}", g.status);
        let mut expected = original;
        if !lock {
            expected[0].0 = Value::Number(505.);
        }
        for wb in [&h.wb, &g.wb] {
            assert_eq!(rows(wb, 2, 1), expected);
        }
        let path = env.path(if lock {
            "lock.xlsx"
        } else {
            "changed-key.xlsx"
        });
        xlsx::save_atomic(&path, &h.wb).unwrap();
        assert_eq!(rows(&xlsx::load(&path).unwrap(), 2, 1), expected);
    }
}

#[test]
fn room_dedup_and_sort_move_invoice_link_and_reject_the_entire_conflicting_undo() {
    let env = TestEnv::new("shared-linked-records");
    for dedup in [true, false] {
        let cached = if dedup { 4000. } else { 3900. };
        let (mut h, mut g) = sort_apps_with_baseline(&env, |wb| {
            invoices(wb);
            wb.calc_manual = !dedup;
            wb.sheets[0].set(
                4,
                2,
                Cell {
                    value: Value::Number(cached),
                    formula: Some("B5*2".into()),
                },
            );
            wb.sheets[0].notes.insert(
                sheetcore::CellRef::new(4, 1),
                sheetcore::notes::Note {
                    r: 4,
                    c: 1,
                    text: "Receipt 202".into(),
                    author: "Finance".into(),
                },
            );
            wb.sheets[0].hyperlinks.insert(
                (4, 1),
                sheetcore::hyperlinks::Hyperlink {
                    target: "receipt-202.pdf".into(),
                    external: true,
                    tooltip: "202".into(),
                    ..Default::default()
                },
            );
        });
        let original = rows(&h.wb, 2, 1);
        let rect = (2, 0, 4, 2);
        if dedup {
            g.apply_dedup(rect, false, &[0]);
        } else {
            g.sort_region(rect, 0, false);
        }
        let moved_row = if dedup { 3 } else { 2 };
        until(&mut h, &mut g, |h, g| {
            [h, g]
                .iter()
                .all(|a| a.wb.sheet(0).value(moved_row, 1) == Value::Number(2000.))
        });
        for a in [&h, &g] {
            assert_eq!(
                a.wb.sheet(0).hyperlinks[&(moved_row, 1)].target,
                "receipt-202.pdf"
            );
        }
        assert!(g.host_receipt_covers_workbook());
        let original_link = g.wb.sheet(0).hyperlinks[&(moved_row, 1)].clone();
        g.wb.sheet_mut(0)
            .hyperlinks
            .get_mut(&(moved_row, 1))
            .unwrap()
            .target = "unshared.pdf".into();
        assert!(!g.host_receipt_covers_workbook());
        g.wb.sheet_mut(0)
            .hyperlinks
            .insert((moved_row, 1), original_link);
        let path = env.path(if dedup { "dedup.xlsx" } else { "sort.xlsx" });
        xlsx::save_atomic(&path, &h.wb).unwrap();
        let disk = xlsx::load(&path).unwrap();
        assert_eq!(
            disk.sheet(0).hyperlinks[&(moved_row, 1)].target,
            "receipt-202.pdf"
        );
        assert_eq!(disk.sheet(0).value(moved_row, 0), Value::Number(202.));
        assert_eq!(disk.sheet(0).value(moved_row, 2), Value::Number(cached));
        assert_eq!(
            disk.sheet(0)
                .formula_of(moved_row, 2)
                .unwrap()
                .trim_start_matches('='),
            format!("B{}*2", moved_row + 1)
        );
        assert_eq!(
            disk.sheet(0).notes[&sheetcore::CellRef::new(moved_row, 1)].text,
            "Receipt 202"
        );
        g.do_undo(false);
        until(&mut h, &mut g, |h, g| {
            [h, g].iter().all(|a| rows(&a.wb, 2, 1) == original)
        });
        for a in [&h, &g] {
            let sh = a.wb.sheet(0);
            assert_eq!(sh.value(4, 2), Value::Number(cached));
            assert_eq!(sh.formula_of(4, 2).unwrap().trim_start_matches('='), "B5*2");
            assert_eq!(sh.hyperlinks[&(4, 1)].target, "receipt-202.pdf");
        }
        g.do_undo(true);
        until(&mut h, &mut g, |h, g| {
            [h, g]
                .iter()
                .all(|a| a.wb.sheet(0).value(moved_row, 1) == Value::Number(2000.))
        });
        for a in [&h, &g] {
            assert_eq!(a.wb.sheet(0).value(moved_row, 2), Value::Number(cached));
        }
        h.wb.sheets[0].set(moved_row, 1, number(2500.));
        h.broadcast_cells(&[(0, moved_row, 1)]);
        until(&mut h, &mut g, |_, g| {
            g.wb.sheet(0).value(moved_row, 1) == Value::Number(2500.)
        });
        let expected = rows(&h.wb, 2, 1);
        let history = g.undo.depth();
        g.do_undo(false);
        until(&mut h, &mut g, |_, g| {
            !g.net.as_ref().unwrap().pending_structure()
        });
        assert_eq!(g.undo.depth(), history);
        assert_eq!(rows(&h.wb, 2, 1), expected);
        assert_eq!(rows(&g.wb, 2, 1), expected);
        assert_eq!(
            g.wb.sheet(0).hyperlinks[&(moved_row, 1)].target,
            "receipt-202.pdf"
        );
    }
}
