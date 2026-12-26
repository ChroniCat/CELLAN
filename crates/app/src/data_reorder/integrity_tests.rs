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

#[test]
fn async_dedup_uses_prepared_cow_batch_with_undo_redo_styles_formulas_and_concurrent_edit() {
    let env = TestEnv::new("async-dedup-cow-batch");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.wb.path = Some(env.path("dedup_cow.xlsx"));

    let mut s_a = sheetcore::style::CellStyle::default();
    s_a.bold = true;
    let sid_a = app.wb.styles.intern(s_a);
    let mut s_b = sheetcore::style::CellStyle::default();
    s_b.italic = true;
    let sid_b = app.wb.styles.intern(s_b);

    // 7,000 rows x 4 cols = 28,000 > ASYNC_REORDER_CELLS (20,000)
    let total_rows = 7_000u32;
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("Key".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Seq".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("Double".into()), formula: None });
        sh.set(0, 3, Cell { value: Value::Text("Tag".into()), formula: None });
        for r in 1..total_rows {
            // Rows 1..=100 are distinct keys; rows 101..6999 repeat keys 0..100, except
            // row 5000 introduces one new distinct key "K-NEW" that must move up to row 101!
            let key = if r == 5_000 {
                "K-NEW".to_string()
            } else {
                format!("K-{:03}", (r - 1) % 100)
            };
            sh.set(r, 0, Cell { value: Value::Text(key.into()), formula: None });
            sh.set(r, 1, number(r as f64));
            sh.set(
                r,
                2,
                Cell {
                    value: Value::Number((r * 2) as f64),
                    formula: Some(format!("=B{}*2", r + 1).into()),
                },
            );
            sh.set(r, 3, number((r % 7) as f64));
            sh.set_style(r, 0, if r == 5_000 { sid_b } else { sid_a });
        }
        // Dynamic formula declaration on the moved row 5000 and on a deleted duplicate row 200
        sh.set_dynamic_formula_declaration(5_000, 2, true);
        sh.set_dynamic_formula_declaration(200, 2, true);
        sh.notes.insert(
            sheetcore::CellRef::new(5_000, 0),
            sheetcore::notes::Note {
                r: 5_000,
                c: 0,
                text: "Kept note".into(),
                author: "QA".into(),
            },
        );
        sh.hyperlinks.insert(
            (5_000, 1),
            sheetcore::hyperlinks::Hyperlink {
                target: "https://example.invalid/5000".into(),
                external: true,
                tooltip: "5000".into(),
                ..Default::default()
            },
        );
    }

    app.apply_dedup((0, 0, total_rows - 1, 3), true, &[0]);
    assert!(app.tasks.reorder.is_some(), "28,000-cell dedup must run on async CowBatch worker");

    // Concurrent edit outside dedup rect must survive rebase + take_reorder_changes.
    app.wb.sheet_mut(0).set(total_rows + 5, 0, number(888.0));

    let start = std::time::Instant::now();
    while app.tasks.reorder.is_some() {
        app.poll_reorder();
        assert!(start.elapsed().as_secs() < 30, "status={}", app.status);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    assert!(app.status.contains("已删除了 6898 行重复"), "status={}", app.status);
    assert_eq!(app.undo.depth(), (1, 0));
    {
        let sh = app.wb.sheet(0);
        // Row 5000 moved up to row 101 (right after the 100 initial distinct keys at rows 1..=100)
        assert_eq!(sh.value(101, 0), Value::Text("K-NEW".into()));
        assert_eq!(sh.value(101, 1), Value::Number(5_000.0));
        assert_eq!(sh.formula_of(101, 2), Some("=B102*2"));
        assert_eq!(sh.style_of(101, 0), sid_b);
        assert!(sh.is_declared_dynamic_formula(101, 2));
        assert!(!sh.is_declared_dynamic_formula(200, 2));
        assert!(!sh.is_declared_dynamic_formula(5_000, 2));
        assert_eq!(sh.notes[&sheetcore::CellRef::new(101, 0)].text, "Kept note");
        assert!(!sh.notes.contains_key(&sheetcore::CellRef::new(5_000, 0)));
        assert_eq!(sh.hyperlinks[&(101, 1)].target, "https://example.invalid/5000");
        assert!(!sh.hyperlinks.contains_key(&(5_000, 1)));
        // Cleared tail cell is blank while retaining its existing style
        assert_eq!(sh.value(102, 0), Value::Empty);
        assert_eq!(sh.value(5_000, 0), Value::Empty);
        assert_eq!(sh.style_of(5_000, 0), sid_b);
        assert_eq!(sh.style_of(102, 0), sid_a);
        // Concurrent outside edit survived
        assert_eq!(sh.value(total_rows + 5, 0), Value::Number(888.0));
    }
    let rev = app.doc.audit.rev.last().expect("revision sample recorded");
    assert_eq!(rev.cells.len(), sheetcore::revision::MAX_CELLS);

    // Undo restores all rows, styles, declarations, notes, hyperlinks without touching outside edit.
    assert!(app.apply_undo(false), "undo failed: {}", app.status);
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(101, 0), Value::Text("K-000".into()));
        assert_eq!(sh.style_of(101, 0), sid_a);
        assert_eq!(sh.value(5_000, 0), Value::Text("K-NEW".into()));
        assert_eq!(sh.formula_of(5_000, 2), Some("=B5001*2"));
        assert!(sh.is_declared_dynamic_formula(5_000, 2));
        assert!(sh.is_declared_dynamic_formula(200, 2));
        assert!(!sh.is_declared_dynamic_formula(101, 2));
        assert_eq!(sh.notes[&sheetcore::CellRef::new(5_000, 0)].text, "Kept note");
        assert_eq!(sh.hyperlinks[&(5_000, 1)].target, "https://example.invalid/5000");
        assert_eq!(sh.value(total_rows + 5, 0), Value::Number(888.0));
    }

    // Redo re-applies cleanly.
    assert!(app.apply_undo(true), "redo failed: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(101, 0), Value::Text("K-NEW".into()));
    assert_eq!(app.wb.sheet(0).value(5_000, 0), Value::Empty);
    assert!(app.wb.sheet(0).is_declared_dynamic_formula(101, 2));

    // Drain any background recalc triggered by redo before verifying merged-cell rejection on async dedup.
    let ctx = eframe::egui::Context::default();
    let drain_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while (app.tasks.recalc_pending() || app.doc.calc.bg_recalc_rx.is_some())
        && std::time::Instant::now() < drain_deadline
    {
        app.start_silent_recalc(&ctx);
        app.poll_silent_recalc();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(!app.tasks.recalc_pending() && app.doc.calc.bg_recalc_rx.is_none());

    // Merged cell inside async dedup rect must reject cleanly without changing data or undo.
    let undo_before = app.undo.depth();
    app.wb.sheet_mut(0).merges.push((1, 0, 2, 0));
    app.apply_dedup((0, 0, total_rows - 1, 3), true, &[0]);
    assert!(app.tasks.reorder.is_some());
    let start = std::time::Instant::now();
    while app.tasks.reorder.is_some() {
        app.poll_reorder();
        assert!(start.elapsed().as_secs() < 30);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(app.undo.depth(), undo_before);
    assert!(app.status.contains("无法删除重复"), "status={}", app.status);
}

#[test]
fn run_split_fast_rejects_oversized_and_allows_sparse_whole_column_and_applies_once() {
    let _env = TestEnv::new("run-split-fast-fail-and-sparse");
    let dlg = crate::DataDlg {
        tab: 1,
        delim: ",".into(),
        quote: true,
        detect_types: true,
        ..Default::default()
    };

    // 1. 200,005 full rows in col A -> rejected immediately by O(pages) pre-check without mutating
    let mut app_big = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    {
        let sh = app_big.wb.sheet_mut(0);
        for r in 0..200_005u32 {
            sh.set(r, 0, number(r as f64));
        }
    }
    app_big.wb.dirty = false;
    app_big.sel = (0, 0);
    app_big.sel_end = (1_048_575, 0);
    app_big.run_split(&dlg);
    assert!(app_big.status.contains("超过 20 万格"), "status={}", app_big.status);
    assert!(!app_big.wb.dirty);
    assert_eq!(app_big.undo.depth(), (0, 0));

    // 2. 80,000 rows x 3 cols = 240,000 > 200,000 -> streaming abort inside plan_text_to_columns
    let mut app_wide = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    {
        let sh = app_wide.wb.sheet_mut(0);
        let txt = sheetcore::Value::Text("a,b,c".into());
        for r in 0..80_000u32 {
            sh.set(r, 0, Cell { value: txt.clone(), formula: None });
        }
    }
    app_wide.wb.dirty = false;
    app_wide.sel = (0, 0);
    app_wide.sel_end = (79_999, 0);
    app_wide.run_split(&dlg);
    assert!(app_wide.status.contains("超过 20 万格"), "status={}", app_wide.status);
    assert!(!app_wide.wb.dirty);
    assert_eq!(app_wide.wb.sheet(0).value(0, 1), Value::Empty);

    // 3. Sparse whole-column selection A:A with only A1:A3 populated while Z500000 exists -> MUST succeed!
    let mut app_sparse = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    {
        let sh = app_sparse.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("甲,100".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("乙,200".into()), formula: None });
        sh.set(2, 0, Cell { value: Value::Text("丙,300".into()), formula: None });
        sh.set(499_999, 25, Cell { value: Value::Text("far".into()), formula: None });
    }
    app_sparse.sel = (0, 0);
    app_sparse.sel_end = (1_048_575, 0);
    app_sparse.run_split(&dlg);
    assert!(app_sparse.status.contains("已分成 2 列"), "status={}", app_sparse.status);
    assert_eq!(app_sparse.wb.sheet(0).value(0, 0), Value::Text("甲".into()));
    assert_eq!(app_sparse.wb.sheet(0).value(0, 1), Value::Number(100.0));
    assert_eq!(app_sparse.wb.sheet(0).value(2, 1), Value::Number(300.0));
    assert_eq!(app_sparse.wb.sheet(0).value(499_999, 25), Value::Text("far".into()));
    assert_eq!(app_sparse.undo.depth(), (1, 0));
    app_sparse.do_undo(false);
    assert_eq!(app_sparse.wb.sheet(0).value(0, 0), Value::Text("甲,100".into()));
    assert_eq!(app_sparse.wb.sheet(0).value(0, 1), Value::Empty);
}

#[test]
fn run_split_shifts_metadata_enforces_expanded_protection_rejects_filtered_and_undoes() {
    use sheetcore::hyperlinks::Hyperlink;
    use sheetcore::notes::{Note, ThreadEntry, ThreadedComment};
    use sheetcore::protection::{ProtPerms, SheetProtection};
    use sheetcore::richtext::RichRun;
    use sheetcore::style::CellStyle;

    let _env = TestEnv::new("run-split-metadata-protection-filter");
    let ctx = eframe::egui::Context::default();
    let dlg = crate::DataDlg {
        tab: 1,
        delim: ",".into(),
        quote: true,
        detect_types: true,
        ..Default::default()
    };

    // 1) Protected sheet where col A and col B are unlocked, but col C (right-shifted destination!)
    //    is LOCKED -> `run_split` MUST reject atomically with zero mutation!
    let mut app_prot = SheetApp::new_with_context(&ctx, None);
    let unlocked = app_prot.wb.styles.intern(CellStyle {
        locked: false,
        ..Default::default()
    });
    {
        let sh = app_prot.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("a,b".into()), formula: None });
        sh.set_style(0, 0, unlocked);
        sh.set(0, 1, Cell { value: Value::Text("ShiftMe".into()), formula: None });
        sh.set_style(0, 1, unlocked);
        // Col C (0, 2) stays default locked!
        sh.protection = Some(SheetProtection {
            sheet: true,
            perms: ProtPerms { format_cells: true, ..ProtPerms::default() },
            ..SheetProtection::default()
        });
    }
    app_prot.wb.dirty = false;
    app_prot.sel = (0, 0);
    app_prot.sel_end = (0, 0);
    app_prot.run_split(&dlg);
    assert!(app_prot.status.contains("受保护") || app_prot.status.contains("锁定"), "status={}", app_prot.status);
    assert_eq!(app_prot.wb.sheet(0).value(0, 0), Value::Text("a,b".into()));
    assert_eq!(app_prot.wb.sheet(0).value(0, 1), Value::Text("ShiftMe".into()));
    assert_eq!(app_prot.wb.sheet(0).value(0, 2), Value::Empty);
    assert!(!app_prot.wb.dirty);
    assert_eq!(app_prot.undo.depth(), (0, 0));

    // 2) Active filter `hidden_rows` intersecting selection -> rejected cleanly without mutation!
    let mut app_filt = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app_filt.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("a,b".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("c,d".into()), formula: None });
        sh.hidden_rows.insert(1);
    }
    app_filt.wb.dirty = false;
    app_filt.sel = (0, 0);
    app_filt.sel_end = (1, 0);
    app_filt.run_split(&dlg);
    assert!(app_filt.status.contains("筛选"), "status={}", app_filt.status);
    assert_eq!(app_filt.wb.sheet(0).value(0, 0), Value::Text("a,b".into()));
    assert_eq!(app_filt.wb.sheet(0).value(1, 0), Value::Text("c,d".into()));
    assert!(!app_filt.wb.dirty);
    assert_eq!(app_filt.undo.depth(), (0, 0));

    // 3) Full roundtrip: shift values + styles + rich + notes + threads + hyperlinks, clear vacated
    //    source cells on shorter rows (zero duplicates), 1-step Undo & Redo!
    let mut app = SheetApp::new_with_context(&ctx, None);
    let rich_b1 = vec![RichRun { bold: true, ..RichRun::plain("KeepB1") }];
    let note_b1 = Note { r: 0, c: 1, text: "memo-b1".into(), author: "u".into() };
    let thread_b2 = ThreadedComment {
        r: 1,
        c: 1,
        resolved: false,
        entries: vec![ThreadEntry {
            id: "id1".into(),
            author: "u".into(),
            timestamp: "2026-12-20T00:00:00Z".into(),
            text: "th-b2".into(),
        }],
    };
    let link_b2 = Hyperlink { target: "https://cellan.example".into(), external: true, ..Default::default() };
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("甲,乙,2026-03-05".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("KeepB1".into()), formula: None });
        sh.rich.insert((0, 1), rich_b1.clone());
        sh.notes.insert(sheetcore::CellRef::new(0, 1), note_b1.clone());
        sh.set(1, 0, Cell { value: Value::Text("单列".into()), formula: None });
        sh.set(1, 1, Cell { value: Value::Text("KeepB2".into()), formula: None });
        sh.threads.insert(sheetcore::CellRef::new(1, 1), thread_b2.clone());
        sh.hyperlinks.insert((1, 1), link_b2.clone());
    }
    let before_notes = app.wb.sheet(0).notes.clone();
    let before_threads = app.wb.sheet(0).threads.clone();
    let before_links = app.wb.sheet(0).hyperlinks.clone();
    let before_rich = app.wb.sheet(0).rich.clone();

    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.run_split(&dlg); // 1st click: overwrite confirm
    assert!(app.status.contains("覆盖"), "status={}", app.status);
    app.run_split(&dlg); // 2nd click: execute
    assert!(app.status.contains("已分成 3 列"), "status={}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("KeepB1".into()));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty, "vacated B2 MUST NOT duplicate KeepB2");
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Text("KeepB2".into()));
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 3)), Some(&rich_b1));
    assert_eq!(app.wb.sheet(0).notes.get(&sheetcore::CellRef::new(0, 3)).map(|n| n.text.as_str()), Some("memo-b1"));
    assert_eq!(app.wb.sheet(0).threads.get(&sheetcore::CellRef::new(1, 3)).map(|t| t.entries[0].text.as_str()), Some("th-b2"));
    assert_eq!(app.wb.sheet(0).hyperlinks.get(&(1, 3)), Some(&link_b2));
    assert_eq!(app.undo.depth(), (1, 0));

    // 1-step Undo restores cells, styles, rich, notes, threads, and hyperlinks!
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("甲,乙,2026-03-05".into()));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("KeepB1".into()));
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("KeepB2".into()));
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Empty);
    assert_eq!(app.wb.sheet(0).rich, before_rich);
    assert_eq!(app.wb.sheet(0).notes, before_notes);
    assert_eq!(app.wb.sheet(0).threads, before_threads);
    assert_eq!(app.wb.sheet(0).hyperlinks, before_links);

    // 1-step Redo restores the split + shifted metadata!
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("KeepB1".into()));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 3)), Some(&rich_b1));
    assert_eq!(app.wb.sheet(0).hyperlinks.get(&(1, 3)), Some(&link_b2));
}

#[test]
fn dedup_and_subtotal_app_respect_filters_and_undo_hidden_rows_user() {
    let _env = TestEnv::new("dedup-subtotal-filters-and-undo");
    let ctx = eframe::egui::Context::default();

    // 1) Small sync dedup: preserves filter-hidden row, compacts visible rows, permutes `hidden_rows_user` + Undo/Redo!
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        for (r, k, v) in [
            (0u32, "Key", 0.0),
            (1, "A", 1.0),
            (2, "A", 2.0), // filter-hidden
            (3, "A", 3.0), // visible duplicate
            (4, "B", 4.0), // visible, manually hidden in hidden_rows_user
            (5, "C", 5.0), // visible
        ] {
            sh.set(r, 0, Cell { value: Value::Text(k.into()), formula: None });
            sh.set(r, 1, number(v));
        }
        sh.hidden_rows.insert(2);
        sh.hidden_rows_user.insert(4);
    }
    app.apply_dedup((0, 0, 5, 1), true, &[0]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(1.0));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(2.0), "filter-hidden row 2 untouched");
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Text("B".into()));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("C".into()));
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty);
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&3), "B's manual hide moved from 4 to 3");
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&4));

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Text("A".into()));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("B".into()));
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&3), "undo restores hidden_rows_user");
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&4));

    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Text("B".into()));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&3), "redo re-applies hidden_rows_user");
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&4));

    // 2) Subtotal on filtered range (`hidden_rows` or active `Filter`) rejects cleanly in app without mutation!
    let mut sub_app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = sub_app.wb.sheet_mut(0);
        for (r, k, v) in [(0u32, "Cat", 0.0), (1, "A", 10.0), (2, "A", 20.0), (3, "B", 30.0)] {
            sh.set(r, 0, Cell { value: Value::Text(k.into()), formula: None });
            sh.set(r, 1, number(v));
        }
        sh.hidden_rows.insert(2);
    }
    sub_app.wb.dirty = false;
    let err = sub_app
        .subtotal_run_opts(
            "A1:B4",
            "A",
            "B",
            sheetcore::subtotal::SubFn::Sum,
            sheetcore::subtotal::SubtotalOpts::default(),
        )
        .unwrap_err();
    assert!(err.contains("筛选"), "err={err}");
    assert!(sub_app.status.contains("筛选"), "status={}", sub_app.status);
    assert!(!sub_app.wb.dirty);
    assert_eq!(sub_app.undo.depth(), (0, 0));
    assert_eq!(sub_app.wb.sheet(0).value(2, 1), Value::Number(20.0));
}

#[test]
fn async_dedup_rejects_in_range_filter_change_rebases_outside_manual_hide_and_applies_hidden_only() {
    let _env = TestEnv::new("async-dedup-hidden-rebase");
    let ctx = eframe::egui::Context::default();
    let seed_async = |app: &mut SheetApp| {
        let sh = app.wb.sheet_mut(0);
        for &(r, k, v) in &[
            (2u32, "Key", 0.0),
            (3, "A", 1.0),
            (4, "A", 2.0), // filter-hidden
            (5, "A", 3.0), // visible duplicate
            (6, "B", 4.0), // visible, manually hidden -> moves to row 5
        ] {
            sh.set(r, 0, Cell { value: Value::Text(k.into()), formula: None });
            sh.set(r, 1, number(v));
        }
        // Push width so rect (2, 0, 50, 512) exceeds ASYNC_REORDER_CELLS (20_000).
        sh.set(50, 512, number(999.0));
        sh.hidden_rows.insert(4);
        sh.hidden_rows_user.insert(0);  // outside (< r1)
        sh.hidden_rows_user.insert(6);  // inside
        sh.hidden_rows_user.insert(60); // outside (> r2)
    };
    let rect = (2, 0, 50, 512);
    let drain = |app: &mut SheetApp| -> u8 {
        super::LAST_REORDER_RESULT.with(|s| s.set(None));
        let wait = std::time::Instant::now();
        while app.tasks.reorder.is_some() {
            app.poll_reorder();
            assert!(wait.elapsed().as_secs() < 10, "timeout: {}", app.status);
            std::thread::yield_now();
        }
        super::LAST_REORDER_RESULT.with(|s| s.get().expect("reorder settled"))
    };

    // 1) In-range AutoFilter (`hidden_rows`) change while async dedup runs must REJECT.
    let mut app_filter = SheetApp::new_with_context(&ctx, None);
    seed_async(&mut app_filter);
    app_filter.apply_dedup(rect, true, &[0]);
    assert!(app_filter.tasks.reorder.is_some(), "expected async dedup path");
    app_filter.wb.sheet_mut(0).hidden_rows.insert(5);
    assert_eq!(drain(&mut app_filter), 4, "in-range hidden_rows change must settle as Rejected");
    assert_eq!(app_filter.wb.sheet(0).value(5, 1), Value::Number(3.0));
    assert!(app_filter.wb.sheet(0).hidden_rows_user.contains(&6));
    assert_eq!(app_filter.undo.depth(), (0, 0));

    // 2) In-range manual hide (`hidden_rows_user`) change while async dedup runs must REJECT.
    let mut app_manual = SheetApp::new_with_context(&ctx, None);
    seed_async(&mut app_manual);
    app_manual.apply_dedup(rect, true, &[0]);
    assert!(app_manual.tasks.reorder.is_some(), "expected async dedup path");
    app_manual.wb.sheet_mut(0).hidden_rows_user.insert(3);
    assert_eq!(drain(&mut app_manual), 4, "in-range hidden_rows_user change must settle as Rejected");
    assert_eq!(app_manual.wb.sheet(0).value(5, 1), Value::Number(3.0));
    assert_eq!(app_manual.undo.depth(), (0, 0));

    // 3) Concurrent outside-range manual hides/unhides during async dedup must REBASE and survive Undo!
    let mut app_rebase = SheetApp::new_with_context(&ctx, None);
    seed_async(&mut app_rebase);
    app_rebase.apply_dedup(rect, true, &[0]);
    assert!(app_rebase.tasks.reorder.is_some(), "expected async dedup path");
    {
        let sh = app_rebase.wb.sheet_mut(0);
        sh.hidden_rows_user.remove(&0); // outside unhide (< r1)
        sh.hidden_rows_user.insert(1);  // outside hide (< r1)
        sh.hidden_rows_user.insert(70); // outside hide (> r2)
    }
    assert_eq!(drain(&mut app_rebase), 1, "outside-range changes must rebase and settle as Applied");
    {
        let sh = app_rebase.wb.sheet(0);
        assert_eq!(sh.value(4, 1), Value::Number(2.0), "filter-hidden row 4 untouched");
        assert_eq!(sh.value(5, 0), Value::Text("B".into()));
        assert_eq!(sh.value(6, 0), Value::Empty);
        assert!(sh.hidden_rows_user.contains(&5), "B's hide followed it to row 5");
        assert!(!sh.hidden_rows_user.contains(&6), "old row 6 hide cleared");
        assert!(!sh.hidden_rows_user.contains(&0), "concurrent outside unhide preserved");
        assert!(sh.hidden_rows_user.contains(&1), "concurrent outside hide (< r1) preserved");
        assert!(sh.hidden_rows_user.contains(&60), "existing outside hide preserved");
        assert!(sh.hidden_rows_user.contains(&70), "concurrent outside hide (> r2) preserved");
    }
    app_rebase.do_undo(false);
    {
        let sh = app_rebase.wb.sheet(0);
        assert_eq!(sh.value(5, 0), Value::Text("A".into()));
        assert_eq!(sh.value(6, 0), Value::Text("B".into()));
        assert!(!sh.hidden_rows_user.contains(&5), "undo restores in-range hidden_rows_user");
        assert!(sh.hidden_rows_user.contains(&6));
        assert!(!sh.hidden_rows_user.contains(&0), "undo keeps concurrent outside unhide");
        assert!(sh.hidden_rows_user.contains(&1), "undo keeps concurrent outside hide (< r1)");
        assert!(sh.hidden_rows_user.contains(&60), "undo keeps existing outside hide");
        assert!(sh.hidden_rows_user.contains(&70), "undo keeps concurrent outside hide (> r2)");
    }

    // 4) `poll_reorder` on `PreparedChanges::Cells` with ONLY `hidden_rows_user` changes must settle as Applied.
    let mut app_cells = SheetApp::new_with_context(&ctx, None);
    app_cells.wb.sheet_mut(0).hidden_rows_user.insert(2);
    let source = app_cells.wb.sheet(0).reorder_snapshot();
    let mut prepared = source.clone();
    prepared.hidden_rows_user.remove(&2);
    prepared.hidden_rows_user.insert(1);
    prepared.layout_dirty = true;
    let changes = sheetcore::data_tools::RowChanges {
        deltas: Vec::new(),
        notes: sheetcore::undo::NoteUndoEdit::default(),
        hidden_rows_user: vec![(1, false, true), (2, true, false)],
        count: 1,
        permutation: None,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(Ok((source, prepared, super::PreparedChanges::Cells(changes), None)))
        .unwrap();
    let gate = crate::bg_gate::CoordGate::sheet(app_cells.doc_uid, &app_cells.wb, 0).unwrap();
    app_cells.tasks.reorder = Some(super::Pending {
        sheet: 0,
        target: crate::sheet_edit_target::SheetEditTarget::current(&app_cells, app_cells.sel),
        gate,
        rect: (0, 0, 3, 0),
        declared_header: false,
        conditional_format_gen: None,
        ai_ticket: None,
        operation: std::sync::Arc::new(super::Operation::Dedup {
            cols: vec![0],
            header: false,
            total_data_rows: 4,
        }),
        room_stamp: None,
        rx,
    });
    assert_eq!(drain(&mut app_cells), 1, "hidden_rows_user-only Cells reorder must settle as Applied");
    assert!(app_cells.wb.sheet(0).hidden_rows_user.contains(&1));
    assert!(!app_cells.wb.sheet(0).hidden_rows_user.contains(&2));
    assert_eq!(app_cells.undo.depth(), (1, 0));
    app_cells.do_undo(false);
    assert!(!app_cells.wb.sheet(0).hidden_rows_user.contains(&1));
    assert!(app_cells.wb.sheet(0).hidden_rows_user.contains(&2));
}

/// The first two rows come from the room's own baseline.
const FIRST: u32 = 2;

/// Many records, still small enough for the room's limits.
fn many(wb: &mut Workbook) {
    let mut fmt = wb.styles.get(0).clone();
    fmt.italic = true;
    let italic = wb.styles.intern(fmt);
    let sh = &mut wb.sheets[0];
    for r in 0..3_000 {
        sh.set(FIRST + r, 0, number(f64::from(r * 7 % 1_500)));
        sh.set(FIRST + r, 1, number(f64::from(r)));
        if r % 3 == 0 {
            sh.set_style(FIRST + r, 1, italic);
        }
    }
}

fn records(wb: &Workbook) -> Vec<(Value, Value)> {
    (FIRST..FIRST + 3_000).map(|r| (wb.sheet(0).value(r, 0), wb.sheet(0).value(r, 1))).collect()
}

fn wait_for_plan(app: &mut SheetApp) {
    let start = std::time::Instant::now();
    while app.tasks.reorder.is_some() {
        app.poll_reorder();
        assert!(start.elapsed().as_secs() < 30, "{}", app.status);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn perf_stalls_shared_reorder_prepares_its_request_on_the_worker_and_the_host_checks_it_once() {
    use std::sync::atomic::Ordering;
    let env = TestEnv::new("perf-stalls-shared-reorder");
    for dedup in [false, true] {
        for elsewhere in [false, true] {
            let (mut h, mut g) = sort_apps_with_baseline(&env, many);
            let original = records(&h.wb);
            let skipped = |app: &SheetApp| app.doc.collab.shift_intro.host_check_tx_matches_skipped.load(Ordering::Relaxed);
            let (before, prepared) = (skipped(&h), ROOM_PATCHES_PREPARED.with(|n| n.get()));
            if dedup {
                g.apply_dedup((FIRST, 0, FIRST + 2_999, 7), false, &[0]);
            } else {
                g.sort_region((FIRST, 0, FIRST + 2_999, 7), 0, true);
            }
            assert!(g.tasks.reorder.is_some());
            if elsewhere {
                // An edit the request does not depend on leaves it usable.
                g.wb.sheets[0].set(4_000, 5, number(5.));
                g.broadcast_cells(&[(0, 4_000, 5)]);
            }
            wait_for_plan(&mut g);
            assert_eq!(ROOM_PATCHES_PREPARED.with(|n| n.get()), prepared, "prepared in the window: {}", g.status);
            until(&mut h, &mut g, |h, g| {
                records(&h.wb) != original && records(&g.wb) == records(&h.wb)
                    && !g.net.as_ref().unwrap().pending_structure()
            });
            assert_eq!(skipped(&h), before + 1, "the host reads the range once");
            let kept = if dedup { 1_500 } else { 3_000 };
            for app in [&h, &g] {
                let sh = app.wb.sheet(0);
                for r in 0..kept {
                    let (key, id) = (sh.value(FIRST + r, 0), sh.value(FIRST + r, 1));
                    let Value::Number(id) = id else { panic!("row {r}: {id:?}") };
                    assert_eq!(key, Value::Number(f64::from(id as u32 * 7 % 1_500)));
                    assert_eq!(app.wb.styles.get(sh.style_of(FIRST + r, 1)).italic, id as u32 % 3 == 0, "row {r}");
                    if !dedup {
                        assert_eq!(key, Value::Number(f64::from(r / 2)));
                    }
                }
                assert_eq!(sh.value(FIRST + kept, 0), Value::Empty);
            }
            assert_eq!(g.undo.depth().0, 1);
        }
    }
}

#[test]
fn perf_stalls_shared_reorder_never_moves_a_record_edited_while_it_was_planned() {
    let env = TestEnv::new("perf-stalls-shared-reorder-conflict");
    let (mut h, mut g) = sort_apps_with_baseline(&env, many);
    g.sort_region((FIRST, 0, FIRST + 2_999, 7), 0, true);
    g.wb.sheets[0].set(10, 1, number(-77.));
    g.broadcast_cells(&[(0, 10, 1)]);
    let edited = records(&g.wb);
    let key = g.wb.sheet(0).value(10, 0);
    wait_for_plan(&mut g);
    until(&mut h, &mut g, |h, g| {
        records(&h.wb) == records(&g.wb) && !g.net.as_ref().unwrap().pending_structure()
    });
    for app in [&h, &g] {
        let sh = app.wb.sheet(0);
        // Either nothing moved, or the edited record moved as it is now. It is never lost.
        let at = (FIRST..FIRST + 3_000).find(|&r| sh.value(r, 1) == Value::Number(-77.)).expect("edit lost");
        assert_eq!(sh.value(at, 0), key);
        if at == 10 {
            assert_eq!(records(&app.wb), edited);
        }
    }
}
