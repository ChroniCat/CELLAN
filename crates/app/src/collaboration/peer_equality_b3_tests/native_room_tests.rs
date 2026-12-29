//! Exercise real loopback ingress, host validation, replica application and history.
//! No application/network events are injected; guest state must arrive via the room.
use super::{
    Cell, CellRef, Sheet, SheetApp, Structural, Value, Workbook,
    connect_native_room as connect_room, handshake_peer, poll_until,
};
use crate::{
    data_reorder::vm05::{self, Seed},
    test_env::TestEnv,
};
use sheetcore::xlsx;

#[cfg(test)]
fn quiet(a: &mut SheetApp) {
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
}

#[cfg(test)]
fn ids(w: &Workbook) -> [u32; 4] {
    [0, 1, 2, 3].map(|r| {
        w.sheet(0)
            .rich_vm
            .get(&CellRef::new(r, 0))
            .copied()
            .unwrap_or(0)
    })
}

#[cfg(test)]
fn verify(
    path: &std::path::Path,
    w: &Workbook,
    expected: [u32; 4],
    keys: [u32; 4],
    a4: Option<f64>,
) {
    assert_eq!(ids(w), expected);
    assert_eq!(
        w.sheet(0).rich_vm.len(),
        expected.iter().filter(|&&n| n != 0).count()
    );
    for (r, id) in expected.iter().copied().enumerate() {
        let r = r as u32;
        if id != 0 {
            assert_eq!(vm05::rgb(path, w, 0, r, 0), vm05::rgb_for(id as usize - 1));
        } else {
            let value = if r == 3 {
                a4.map_or(Value::Empty, Value::Number)
            } else {
                Value::Empty
            };
            assert_eq!(w.sheet(0).value(r, 0), value);
        }
    }
    for (r, n) in keys.into_iter().enumerate() {
        assert_eq!(
            w.sheet(0).value(r as u32, 1),
            if n == 0 {
                Value::Empty
            } else {
                Value::Number(n as f64)
            }
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Move {
    Sort,
    Shift,
    Band,
    Axis,
}

#[cfg(test)]
fn through_room(case: Move, by_guest: bool, save_midway: bool) {
    let env = TestEnv::new("vm05-loopback");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("input.xlsx");
    let kind = if case == Move::Band {
        Seed::Band
    } else {
        Seed::Rows
    };
    let seed = vm05::source(&path, kind);
    let original = std::fs::read(&path).unwrap();
    let guest_file = env.path("peer.xlsx");
    // Use an identical *copy* so the guest can write independently after the
    // host adopts a later save. Same path, no intermediate host write, is the
    // separate #631 control below.
    let peer_path = if save_midway {
        std::fs::copy(&path, &guest_file).unwrap();
        guest_file
    } else {
        path.clone()
    };
    let (mut h, mut g, _) = connect_room(seed, "Grid.xlsx", Some(peer_path.clone()));
    let old = [1, 2, 3, 0];
    let amounts = [20, 10, 30, 0];
    for (a, p) in [(&mut *h, &path), (&mut *g, &peer_path)] {
        quiet(a);
        assert!(a.doc.collab.joined_doc && !a.doc.collab.in_snapshot);
        verify(p, &a.wb, old, amounts, (case == Move::Band).then_some(88.));
    }
    let actor = if by_guest { &mut *g } else { &mut *h };
    let depth = actor.undo.depth();
    match case {
        Move::Sort => actor.sort_region_data_only((0, 0, 2, 1), 1, true),
        Move::Shift => {
            crate::cell_shift_band_tests::select(actor, (0, 0, 0, 0));
            actor.shift_cells(true, false);
        }
        Move::Band => {
            crate::cell_shift_band_tests::select(actor, (1, 0, 1, 0));
            actor.doc.view.extra_sel.push((3, 0, 3, 0));
            actor.doc.view.bump_extra_sel_rev();
            actor.ctx_menu_run(
                crate::ctx_menu_ops::CtxAct::DeleteShiftUp,
                0,
                &eframe::egui::Context::default(),
            );
        }
        Move::Axis => {
            crate::structural_ops::structural(actor, Structural::InsertRows { at: 0, n: 1 })
        }
    }
    for step in 0..3 {
        let undo = step == 1;
        if step > 0 {
            let actor = if by_guest { &mut *g } else { &mut *h };
            actor.do_undo(!undo);
        }
        let (expected, keys) = if undo {
            (old, amounts)
        } else {
            match case {
                Move::Sort => ([2, 1, 3, 0], [10, 20, 30, 0]),
                Move::Shift => ([0, 1, 2, 3], amounts),
                Move::Band => ([1, 3, 0, 0], amounts),
                Move::Axis => ([0, 1, 2, 3], [0, 20, 10, 30]),
            }
        };
        let start = std::time::Instant::now();
        loop {
            for a in [&mut *h, &mut *g] {
                if a.tasks.reorder.is_some() {
                    a.poll_reorder();
                }
                a.drain_collab_outbox_frame();
                a.poll_net();
                a.sync_history();
            }
            // Wait for the cell movement, not the result to be tested.
            let done = |a: &SheetApp| {
                let sh = a.wb.sheet(0);
                let changed = match case {
                    Move::Sort => sh.value(0, 1) == Value::Number(if undo { 20. } else { 10. }),
                    Move::Shift => {
                        sh.value(if undo { 3 } else { 0 }, 0) == Value::Empty
                            && sh.value(if undo { 0 } else { 3 }, 0)
                                == Value::Error(sheetcore::formula::ErrKind::Value)
                    }
                    Move::Axis => sh.value(if undo { 2 } else { 3 }, 1) == Value::Number(30.),
                    Move::Band => {
                        sh.value(3, 0)
                            == if undo {
                                Value::Number(88.)
                            } else {
                                Value::Empty
                            }
                    }
                };
                changed
                    && a.tasks.reorder.is_none()
                    && !a.doc.collab.in_snapshot
                    && a.doc.collab.outbox.is_empty()
                    && a.net.as_ref().is_some_and(|n| !n.pending_structure())
            };
            if done(&h) && done(&g) {
                break;
            }
            assert!(
                start.elapsed().as_secs() < 10,
                "{case:?}/{step}: {} / {}",
                h.status,
                g.status
            );
            std::thread::sleep(std::time::Duration::from_millis(6));
        }
        let actor = if by_guest { &*g } else { &*h };
        assert_eq!(
            actor.undo.depth(),
            (depth.0 + usize::from(!undo), usize::from(undo))
        );
        let a4 = (case == Move::Band && undo).then_some(88.);
        for (which, a, p) in [("host", &*h, &path), ("guest", &*g, &peer_path)] {
            verify(p, &a.wb, expected, keys, a4);
            let out = env.path(&format!("{which}-{step}.xlsx"));
            xlsx::save(&out, &a.wb).unwrap();
            verify(&out, &xlsx::load(&out).unwrap(), expected, keys, a4);
            env.retain_xlsx(
                &format!("vm-{case:?}-{by_guest}-{save_midway}-{which}-{step}"),
                &out,
            );
        }
        if save_midway {
            xlsx::save_atomic_with_receipt(&path, &h.wb)
                .unwrap()
                .adopt_document(&mut h.wb, &path, true);
            verify(&path, &h.wb, expected, keys, a4);
            verify(&path, &xlsx::load(&path).unwrap(), expected, keys, a4);
        }
    }
    if !save_midway {
        assert_eq!(std::fs::read(path).unwrap(), original);
    }
}

#[test]
fn join_from_same_file_keeps_native_bindings_across_first_row_insert_by_either_peer() {
    for guest in [false, true] {
        through_room(Move::Axis, guest, false);
    }
}

#[test]
fn accepted_cell_shift_keeps_native_records_on_both_peers_and_after_undo() {
    for guest in [false, true] {
        through_room(Move::Shift, guest, true);
    }
}

#[test]
fn accepted_sort_keeps_native_records_on_both_peers_and_after_undo() {
    for guest in [false, true] {
        through_room(Move::Sort, guest, true);
    }
}

#[test]
fn deleted_bands_restore_the_green_record_with_and_without_host_save_adoption() {
    for save in [false, true] {
        through_room(Move::Band, false, save);
    }
    through_room(Move::Band, true, true);
}

#[test]
fn a_peer_that_omits_bindings_cannot_join_a_native_file() {
    let env = TestEnv::new("vm05-old");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("base.xlsx");
    let seed = vm05::source(&path, Seed::Rows);
    let (mut h, mut g, port) = connect_room(seed, "Bindings.xlsx", Some(path.clone()));
    quiet(&mut h);
    quiet(&mut g);
    let depth = h.undo.depth();
    let join = std::thread::spawn(move || handshake_peer(port, "Bindings.xlsx", 7, 13, true));
    poll_until(
        &mut [&mut h, &mut g],
        8000,
        "older peer receives decision",
        |_| join.is_finished(),
    );
    let (_, _, reply) = join.join().unwrap();
    assert_eq!(reply["t"], "Denied", "{reply}");
    assert!(
        reply["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("升级"),
        "{reply}"
    );
    assert_eq!(h.undo.depth(), depth);
    for a in [&*h, &*g] {
        verify(&path, &a.wb, [1, 2, 3, 0], [20, 10, 30, 0], None);
    }
}

#[test]
fn manual_result_and_stationary_dynamic_formula_survive_live_commit_and_disk() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("vm05-manual-room");
    env.sc("SC_AUTO_SHARE", "0");
    for guest in [false, true] {
        let mut w = Workbook::new_blank();
        w.calc_manual = true;
        w.fixture_sheet_mut(0).name = "Data".into();
        w.sheets.push(Sheet::new("Other"));
        for (row, amount) in [(0, 78.), (1, 3.)] {
            w.fixture_sheet_mut(0).set(
                row,
                0,
                Cell {
                    value: Value::Number(amount),
                    formula: Some("=1+2".into()),
                },
            );
        }
        for (si, f) in [(0, "=A1:A1*2"), (1, "=Data!A1:A1*2")] {
            w.fixture_sheet_mut(si).set(
                0,
                3,
                Cell {
                    value: Value::Number(156.),
                    formula: Some(f.into()),
                },
            );
            w.fixture_sheet_mut(si)
                .set_dynamic_formula_declaration(0, 3, true);
        }
        let path = env.path(&format!("manual-{guest}.xlsx"));
        xlsx::save_atomic(&path, &w).unwrap();
        let source = xlsx::load(&path).unwrap();
        let (mut h, mut g, _) = connect_room(source, "Manual.xlsx", Some(path));
        for a in [&mut *h, &mut *g] {
            quiet(a);
            assert_eq!(
                a.wb.sheet(0).value(0, 0),
                Value::Number(78.),
                "before shift"
            );
            assert!(a.wb.calc_manual);
            assert!((0..2).all(|si| a.wb.sheet(si).is_declared_dynamic_formula(0, 3)));
            a.doc.calc.manual_calc = true;
        }
        let actor = if guest { &mut *g } else { &mut *h };
        crate::cell_shift_band_tests::select(actor, (0, 0, 0, 0));
        actor.shift_cells(true, false);
        for (step, top) in [1u32, 0, 1].into_iter().enumerate() {
            if step > 0 {
                let actor = if guest { &mut *g } else { &mut *h };
                actor.do_undo(step == 2);
            }
            poll_until(&mut [&mut h, &mut g], 8000, "manual formula moved", |p| {
                p.iter().all(|a| {
                    a.wb.sheet(0)
                        .formula_of(if top == 1 { 2 } else { 0 }, 0)
                        .is_some()
                        && a.wb
                            .sheet(0)
                            .formula_of(if top == 1 { 0 } else { 2 }, 0)
                            .is_none()
                        && !a.net.as_ref().unwrap().pending_structure()
                })
            });
            for (tag, a) in [("h", &*h), ("g", &*g)] {
                let check = |w: &Workbook, expected: f64| {
                    assert_eq!(w.sheet(0).value(top, 0), Value::Number(expected));
                    assert_eq!(w.sheet(0).value(top + 1, 0), Value::Number(3.));
                    for si in 0..2 {
                        let sh = w.sheet(si);
                        assert!(sh.is_declared_dynamic_formula(0, 3));
                        assert!(sh.formula_of(0, 3).unwrap().contains(if top == 1 {
                            "A2"
                        } else {
                            "A1"
                        }));
                        assert_eq!(sh.value(0, 3), Value::Number(2. * expected));
                    }
                };
                check(&a.wb, 78.);
                let file = env.path(&format!("manual-{guest}-{tag}-{step}.xlsx"));
                xlsx::save(&file, &a.wb).unwrap();
                env.retain_xlsx(&format!("manual471-{guest}-{tag}-{step}"), &file);
                let mut disk = xlsx::load(&file).unwrap();
                check(&disk, 78.);
                sheetcore::formula::recalc_all_force(&mut disk);
                check(&disk, 3.);
            }
        }
    }
}

#[cfg(test)]
fn local_sparse_shift_roundtrip(tag: &str, first: f64) {
    use crate::test_env::FixtureSheets as _;

    let env = TestEnv::new("vm05-local-sparse-shift");
    env.sc("SC_AUTO_SHARE", "0");
    let mut w = Workbook::new_blank();
    w.calc_manual = true;
    w.fixture_sheet_mut(0).name = "Data".into();
    w.sheets.push(Sheet::new("Other"));
    for (r, n) in [(0, first), (1, 3.)] {
        w.fixture_sheet_mut(0).set(
            r,
            0,
            Cell {
                formula: Some("=1+2".into()),
                value: Value::Number(n),
            },
        );
    }
    for (si, f) in [(0, "=A1:A1*2"), (1, "=Data!A1:A1*2")] {
        let sh = w.fixture_sheet_mut(si);
        sh.set(
            0,
            3,
            Cell {
                formula: Some(f.into()),
                value: Value::Number(first * 2.),
            },
        );
        sh.set_dynamic_formula_declaration(0, 3, true);
    }
    let check = |book: &Workbook, stage: &str, top: u32, expected: f64| {
        assert!(book.calc_manual, "{tag} {stage} must remain manual");
        let data = book.sheet(0);
        for (r, n) in [(top, expected), (top + 1, 3.)] {
            assert_eq!(
                data.formula_of(r, 0),
                Some("=1+2"),
                "{tag} {stage} A{}",
                r + 1
            );
            assert_eq!(
                data.value(r, 0),
                Value::Number(n),
                "{tag} {stage} A{}",
                r + 1
            );
        }
        let blank = if top == 1 { 0 } else { 2 };
        assert!(
            data.formula_of(blank, 0).is_none(),
            "{tag} {stage} A{}",
            blank + 1
        );
        assert_eq!(
            data.value(blank, 0),
            Value::Empty,
            "{tag} {stage} A{}",
            blank + 1
        );
        for si in 0..2 {
            let sh = book.sheet(si);
            assert!(
                sh.is_declared_dynamic_formula(0, 3),
                "{tag} {stage} lost stationary declaration on {}!D1",
                sh.name
            );
            let f = sh.formula_of(0, 3).expect("D1 formula");
            let (want, stale) = if top == 1 { ("A2", "A1") } else { ("A1", "A2") };
            assert!(
                f.contains(want) && !f.contains(stale),
                "{tag} {stage} {}!D1 must refer to {want} but has {f}",
                sh.name
            );
            if si == 1 {
                assert!(
                    f.contains("Data") && f.contains('!'),
                    "{tag} {stage} Other!D1 {f}"
                );
            }
            assert_eq!(
                sh.value(0, 3),
                Value::Number(expected * 2.),
                "{tag} {stage} {}!D1",
                sh.name
            );
        }
    };

    let input = env.path(&format!("local-{tag}-source.xlsx"));
    xlsx::save_atomic(&input, &w).unwrap();
    let source = xlsx::load(&input).unwrap();
    check(&source, "source", 0, first);
    let mut app = super::make_app(source, "Local");
    quiet(&mut app);
    app.doc.calc.manual_calc = true;
    check(&app.wb, "opened", 0, first);
    assert!(app.net.is_none());
    assert_eq!(app.undo.depth(), (0, 0));
    crate::cell_shift_band_tests::select(&mut app, (0, 0, 0, 0));
    app.shift_cells(true, false);
    for (stage, top) in [("insert", 1u32), ("undo", 0), ("redo", 1)] {
        if stage != "insert" {
            let redo = stage == "redo";
            assert!(
                app.undo.next_is_cell_shift(redo),
                "{tag} entering {stage} must use SparseShift"
            );
            app.do_undo(redo);
        }
        assert!(
            app.net.is_none(),
            "{tag} {stage} unexpectedly joined a room"
        );
        assert_eq!(
            app.undo.depth(),
            if top == 1 { (1, 0) } else { (0, 1) },
            "{tag} {stage}"
        );
        assert!(
            app.undo.next_is_cell_shift(top == 0),
            "{tag} {stage} must leave SparseShift history"
        );
        check(&app.wb, stage, top, first);
        let file = env.path(&format!("local-{tag}-{stage}.xlsx"));
        xlsx::save(&file, &app.wb).unwrap();
        let mut disk = xlsx::load(&file).unwrap();
        check(&disk, &format!("{stage}-disk"), top, first);
        sheetcore::formula::recalc_all_force(&mut disk);
        check(&disk, &format!("{stage}-forced"), top, 3.);
    }
}

#[test]
fn local_sparse_shift_manual_same_formula_keeps_both_cached_results_and_declarations() {
    local_sparse_shift_roundtrip("different-caches", 78.);
}

#[test]
fn local_sparse_shift_equal_caches_keep_stationary_foreign_dynamic_declaration() {
    // Isolate declaration replay even if the cache regression above still fails on undo.
    local_sparse_shift_roundtrip("equal-caches", 3.);
}
