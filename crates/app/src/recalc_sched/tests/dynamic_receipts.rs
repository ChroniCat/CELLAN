use crate::test_env::FixtureSheets as _;
use super::{
    MockRecalcHost, cancel_silent_recalc, fresh_deps_for_worker, poll_silent_recalc,
    spawn_silent_recalc_worker,
};
use crate::open_formula_tests::recalc_receipts::{
    assert_cache, deliver, wait_step, wait_without_delivering,
};
use crate::test_env::TestEnv;
use sheetcore::{
    Cell, Value, Workbook,
    formula::{self, deps::Deps},
};
use std::time::Instant;

const EXPRESSIONS: [&str; 2] = ["=INDIRECT(A1)", r#"=OFFSET(B1,0,IF(A1="B1",0,1))"#];

fn value(v: Value) -> Cell {
    Cell {
        value: v,
        formula: None,
    }
}

fn assert_pair(w: &Workbook, base: f64) {
    assert_eq!(w.sheet(0).value(0, 3), Value::Number(base));
    assert_eq!(w.sheet(0).value(0, 4), Value::Number(base + 1.));
}

// Represents the boundary just after replacing A1 but before reevaluating D1.
// For stale work the live graph was last evaluated on C1, the old snapshot on B1.
// For accepted work swap the direction to prove a new watch is actually published.
#[cfg(test)]
fn scheduled(expression: &str, accept: bool) -> (MockRecalcHost, Workbook) {
    let mut h = MockRecalcHost::new();
    let (live, pending) = if accept { ("B1", "C1") } else { ("C1", "B1") };
    let s = h.wb.fixture_sheet_mut(0);
    s.set(0, 0, value(Value::text(live)));
    s.set(0, 1, value(Value::Number(10.)));
    s.set(0, 2, value(Value::Number(20.)));
    for (c, fx) in [(3, expression), (4, "=D1+1")] {
        s.set(
            0,
            c,
            Cell {
                value: Value::Empty,
                formula: Some(fx.into()),
            },
        );
    }
    formula::recalc_all_force(&mut h.wb);
    h.calc.deps = Deps::build_after_recalc(&h.wb).into();
    h.calc.deps_built = true;
    // Warm the two runtime watches explicitly, even when the engine did not
    // retain a watch index from the preceding full evaluation.
    formula::recalc_dirty(&mut h.wb, &h.calc.deps, &[(0, 0, 0)]);
    assert_pair(&h.wb, if accept { 10. } else { 20. });
    assert!(!h.calc.deps.requires_full_recalc());
    let original = h.wb.clone();
    h.wb.fixture_sheet_mut(0).set(0, 0, value(Value::text(pending)));
    h.tasks.needs_full = false;
    h.tasks.dirty_recalc_seeds.insert((0, 0, 0));
    (h, original)
}

#[cfg(test)]
fn change_c1(w: &mut Workbook, graph: &Deps) {
    w.fixture_sheet_mut(0).set(0, 2, value(Value::Number(50.)));
    let count = formula::recalc_dirty(w, graph, &[(0, 0, 2)]);
    assert_pair(w, 50.);
    assert!(count >= 2, "D1 and E1 must be invalidated by C1");
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Delivery {
    Expired,
    Cancelled,
    Current,
}

#[cfg(test)]
fn trial(expression: &str, deferred: bool, delivery: Delivery) {
    let accept = delivery == Delivery::Current;
    let (mut host, original) = scheduled(expression, accept);
    if deferred {
        host.wb.fixture_sheet_mut(0).set(
            2,
            7,
            Cell {
                value: Value::Empty,
                formula: Some("=42".into()),
            },
        );
        host.calc.pending_dep_updates.push((0, 2, 7));
        host.tasks.dirty_recalc_seeds.insert((0, 2, 7));
    }
    let start = Instant::now();
    while host.calc.bg_recalc_rx.is_none() {
        spawn_silent_recalc_worker(&mut host, None);
        wait_step(start);
    }
    let result = wait_without_delivering(host.calc.bg_recalc_rx.as_mut().unwrap());
    let (_, _, _, snapshot, _) = &result.1;
    assert_pair(&snapshot.workbook, if accept { 20. } else { 10. });
    assert_pair(&host.wb, if accept { 10. } else { 20. });
    // A fork taken *after* the worker ran must still reflect the live watches.
    // This read of the original workbook does not heal the real dependency graph.
    let mut before_adoption = original.clone();
    let before_graph = host.calc.deps.fork_isolated();
    let generation = host.doc_gen;
    deliver(result);
    if !accept {
        host.wb = original;
        host.wb_epoch += 1;
    }
    if delivery == Delivery::Cancelled {
        cancel_silent_recalc(&mut host);
    } else {
        poll_silent_recalc(&mut host);
    }
    assert!(host.calc.bg_recalc_rx.is_none());
    assert_eq!(
        host.doc_gen != generation,
        accept,
        "{delivery:?}/{deferred}"
    );
    assert_pair(&host.wb, 20.);
    if accept {
        // The B1 watch belongs to the last committed computation until delivery.
        before_adoption
            .fixture_sheet_mut(0)
            .set(0, 1, value(Value::Number(40.)));
        formula::recalc_dirty(&mut before_adoption, &before_graph, &[(0, 0, 1)]);
        assert_pair(&before_adoption, 40.);
        if deferred {
            assert_eq!(host.wb.sheet(0).value(2, 7), Value::Number(42.));
        }
    } else {
        change_c1(&mut before_adoption, &before_graph);
    }
    change_c1(&mut host.wb, &host.calc.deps);
    formula::recalc_all_force(&mut host.wb);
    assert_pair(&host.wb, 50.);
}

#[test]
fn dropped_silent_results_cannot_retarget_live_dynamic_watches() {
    let _env = TestEnv::new("m2-watch-stale");
    for expression in EXPRESSIONS {
        for deferred in [false, true] {
            for delivery in [Delivery::Expired, Delivery::Cancelled] {
                trial(expression, deferred, delivery);
            }
        }
    }
}

#[test]
fn adopted_silent_results_move_dynamic_watches_only_on_delivery() {
    let _env = TestEnv::new("m2-watch-adopt");
    for expression in EXPRESSIONS {
        for deferred in [false, true] {
            trial(expression, deferred, Delivery::Current);
        }
    }
}

#[test]
fn in_save_incremental_calculation_cannot_retarget_live_watches_before_delivery() {
    let env = TestEnv::new("m2-watch-save");
    for (i, expression) in EXPRESSIONS.into_iter().enumerate() {
        let (mut host, mut live) = scheduled(expression, false);
        let path = env.path(&format!("save-{i}.xlsx"));
        let graph = fresh_deps_for_worker(&mut host).expect("incremental graph");
        host.tasks.start_save_checked(
            &mut host.wb,
            path.clone(),
            Some(graph),
            Some(host.doc_gen),
            None,
            |_| None,
        );
        assert!(host.tasks.save_recalculating);
        let save = host.tasks.saving.as_mut().unwrap();
        assert!(save.used_dirty_graph);
        let receipt = wait_without_delivering(&mut save.rx);
        assert!(receipt.1.is_ok());
        let before_graph = host.calc.deps.fork_isolated();
        deliver(receipt);
        host.tasks.poll_save(&mut host.wb).unwrap().unwrap();
        assert_cache(&path, &[("D1", 10.), ("E1", 11.)]);
        change_c1(&mut live, &before_graph);
    }
}

// The graph and the queued input form a controlled initial condition. The application
// itself owns dispatch, receipt validation, subsequent input, history and Save As.
#[test]
fn sheet_app_publishes_dynamic_watches_with_the_receipt_and_replays_new_values() {
    use crate::open_formula_tests::recalc_receipts::{
        edit, finish_calculation, finish_save, offline_open,
    };
    use eframe::egui;
    let env = TestEnv::new("m2-live-watches");
    env.sc("SC_AUTO_SHARE", "0");
    for (i, expression) in EXPRESSIONS.into_iter().enumerate() {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.doc.collab.auto_share = false;
        // Before the pending A1 change the committed graph watched C1.
        let (pending, mut prior) = scheduled(expression, false);
        app.wb = pending.wb;
        app.doc.calc.deps = pending.calc.deps;
        app.doc.calc.deps_built = true;
        app.tasks.needs_full = false;
        app.tasks.dirty_recalc_seeds.insert((0, 0, 0));
        let start = Instant::now();
        while app.doc.calc.bg_recalc_rx.is_none() {
            app.start_silent_recalc(&ctx);
            wait_step(start);
        }
        let result = wait_without_delivering(app.doc.calc.bg_recalc_rx.as_mut().unwrap());
        assert_pair(&result.1.3.workbook, 10.);
        assert_pair(&app.wb, 20.);
        let graph_before_delivery = app.doc.calc.deps.fork_isolated();
        deliver(result);
        finish_calculation(&mut app, &ctx);
        assert_pair(&app.wb, 10.);
        let depth = app.undo.depth().0;
        edit(&mut app, 0, 0, 0, "C1");
        finish_calculation(&mut app, &ctx);
        assert_pair(&app.wb, 20.);
        edit(&mut app, 0, 0, 2, "50");
        finish_calculation(&mut app, &ctx);
        assert_pair(&app.wb, 50.);
        assert_eq!(app.undo.depth().0, depth + 2);
        app.do_undo(false);
        finish_calculation(&mut app, &ctx);
        assert_pair(&app.wb, 20.);
        app.do_undo(true);
        finish_calculation(&mut app, &ctx);
        assert_pair(&app.wb, 50.);
        let path = env.path(&format!("dynamic-{i}.xlsx"));
        env.sc("SC_SAVE_AS", path.to_str().unwrap());
        assert!(app.command_exec("FileSaveAs", &ctx));
        assert!(app.has_pending_save(), "{}", app.status);
        finish_save(&mut app, &ctx, &path);
        env.retain_xlsx(&format!("138-{i}"), &path);
        assert_cache(&path, &[("C1", 50.), ("D1", 50.), ("E1", 51.)]);
        drop(app);
        let (reopened, _) = offline_open(&path);
        assert_pair(&reopened.wb, 50.);
        assert_eq!(reopened.wb.sheet(0).value(0, 0), Value::text("C1"));
        // The first task was still unadopted at the time of this fork. It must not
        // have erased C1 from the live graph even if the later edits worked.
        change_c1(&mut prior, &graph_before_delivery);
    }
}

#[test]
fn accepted_save_publishes_its_dynamic_watch_with_the_new_values() {
    use crate::open_formula_tests::recalc_receipts::{edit, finish_calculation};
    let env = TestEnv::new("m2-accepted-save-watches");
    env.sc("SC_AUTO_SHARE", "0");
    for (i, expression) in EXPRESSIONS.into_iter().enumerate() {
        for edit_after in [false, true] {
            let ctx = eframe::egui::Context::default();
            let mut app = crate::SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.app.autosave = false;
            app.app.prefs.backup_enabled = false;
            app.doc.collab.auto_share = false;
            let (pending, mut previous) = scheduled(expression, true);
            app.wb = pending.wb;
            app.doc.calc.deps = pending.calc.deps;
            app.doc.calc.deps_built = true;
            app.tasks.needs_full = false;
            app.tasks.dirty_recalc_seeds.insert((0, 0, 0));
            let path = env.path(&format!("save-{i}-{edit_after}.xlsx"));
            env.sc("SC_SAVE_AS", path.to_str().unwrap());
            app.save(true);
            assert!(app.tasks.save_recalculating, "{}", app.status);
            let save = app.tasks.saving.as_mut().unwrap();
            assert!(save.used_dirty_graph);
            let result = wait_without_delivering(&mut save.rx);
            assert!(result.1.is_ok());
            assert_cache(&path, &[("D1", 20.), ("E1", 21.)]);
            assert_pair(&app.wb, 10.);
            let old_graph = app.doc.calc.deps.fork_isolated();
            if edit_after {
                edit(&mut app, 0, 0, 7, "6");
            }
            deliver(result);
            app.poll_save();
            assert!(!app.has_pending_save());
            assert_eq!(app.wb.dirty, edit_after);
            finish_calculation(&mut app, &ctx);
            assert_pair(&app.wb, 20.);
            assert!(app.doc.calc.deps_built);
            let mut adopted = app.wb.clone();
            change_c1(&mut adopted, &app.doc.calc.deps.fork_isolated());
            previous.fixture_sheet_mut(0).set(0, 1, value(Value::Number(40.)));
            formula::recalc_dirty(&mut previous, &old_graph, &[(0, 0, 1)]);
            assert_pair(&previous, 40.);
        }
    }
}

#[cfg(test)]
#[test]
fn rejected_save_does_not_publish_the_discarded_watch_or_clear_pending_inputs() {
    let env = TestEnv::new("m2-discard-save-watches");
    for (i, expression) in EXPRESSIONS.into_iter().enumerate() {
        let (mut h, _) = scheduled(expression, false);
        let path = env.path(&format!("stale-{i}.xlsx"));
        let graph = fresh_deps_for_worker(&mut h).expect("incremental graph");
        h.tasks.start_save_checked(
            &mut h.wb,
            path.clone(),
            Some(graph),
            Some(h.doc_gen),
            None,
            |_| None,
        );
        let receipt = wait_without_delivering(&mut h.tasks.saving.as_mut().unwrap().rx);
        assert!(receipt.1.is_ok());
        assert_cache(&path, &[("D1", 10.), ("E1", 11.)]);
        // Model an untracked change during the save. Never accept the partial
        // results without a complete edit log, even with a valid current index.
        h.wb.fixture_sheet_mut(0).set(0, 0, value(Value::text("C1")));
        h.wb.dirty = true;
        h.tasks.save_concurrent_edits_overflow = true;
        h.tasks.save_poll_deps = Some(h.calc.deps.clone());
        deliver(receipt);
        let (_, applied) = h.tasks.poll_save(&mut h.wb).unwrap().unwrap();
        assert!(h.tasks.save_poll_deps.is_none());
        assert!(!applied && h.wb.dirty);
        assert!(h.tasks.needs_full && h.wb.calc_pending);
        assert!(h.tasks.dirty_recalc_seeds.contains(&(0, 0, 0)));
        assert_pair(&h.wb, 20.);
        change_c1(&mut h.wb, &h.calc.deps);
    }
}

#[test]
fn silent_replay_cap_rejects_the_whole_result_on_the_first_unrecordable_input() {
    use crate::recalc_sched::{CONCURRENT_EDIT_REPLAY_MAX_KEYS, record_concurrent_inputs};
    let _env = TestEnv::new("m2-silent-edit-cap");
    let (mut h, _) = scheduled(EXPRESSIONS[0], true);
    let start = Instant::now();
    while h.calc.bg_recalc_rx.is_none() {
        spawn_silent_recalc_worker(&mut h, None);
        wait_step(start);
    }
    let (tx, receipt) = wait_without_delivering(h.calc.bg_recalc_rx.as_mut().unwrap());
    assert_pair(&receipt.3.workbook, 20.);
    let keys: Vec<_> = (0..CONCURRENT_EDIT_REPLAY_MAX_KEYS as u32)
        .map(|r| (0, r, 8))
        .collect();
    for batch in keys.chunks(64) {
        record_concurrent_inputs(&mut h, batch);
    }
    assert_eq!(h.calc.bg_recalc_concurrent_edits, keys);
    assert!(h.calc.bg_recalc_rx.is_some());
    record_concurrent_inputs(&mut h, &[(0, 0, 9)]);
    assert!(h.calc.bg_recalc_concurrent_edits.is_empty());
    assert!(h.calc.bg_recalc_rx.is_none() && h.calc.bg_recalc_cancel.is_none());
    assert!(tx.send(receipt).is_err());
    assert!(h.tasks.dirty_recalc_seeds.contains(&(0, 0, 0)));
    assert_pair(&h.wb, 10.);
}

#[cfg(test)]
#[test]
fn adopting_one_independent_sheet_does_not_publish_watches_for_a_stale_sheet() {
    let env = TestEnv::new("m2-save-partial-independent");
    let (mut h, original) = scheduled(EXPRESSIONS[0], false);
    h.wb = original;
    let mut plain = sheetcore::Sheet::new("Independent");
    plain.set(0, 0, value(Value::Number(5.)));
    plain.set(
        0,
        1,
        Cell {
            formula: Some("=A1+1".into()),
            value: Value::Number(0.),
        },
    );
    h.wb.sheets.push(plain);
    h.calc.deps = Deps::build(&h.wb).into();
    // The live graph watches C1. The save will evaluate a pending switch to B1.
    formula::recalc_dirty(&mut h.wb, &h.calc.deps, &[(0, 0, 0)]);
    assert_eq!(h.wb.sheet(1).value(0, 1), Value::Number(0.));
    h.wb.fixture_sheet_mut(0).set(0, 0, value(Value::text("B1")));
    h.tasks.dirty_recalc_seeds.insert((1, 0, 0));
    let graph = fresh_deps_for_worker(&mut h).unwrap();
    let path = env.path("partial.xlsx");
    h.tasks
        .start_save_checked(&mut h.wb, path, Some(graph), Some(h.doc_gen), None, |_| {
            None
        });
    let save = h.tasks.saving.as_mut().unwrap();
    assert!(save.used_dirty_graph);
    let result = wait_without_delivering(&mut save.rx);
    assert!(result.1.is_ok());
    // A tracked edit and a visibility change invalidate cell-level adoption.
    // The independent summary can still be installed without touching sheet 0.
    h.wb.fixture_sheet_mut(0).set(0, 0, value(Value::text("C1")));
    h.wb.fixture_sheet_mut(0).hidden_rows_user.insert(3);
    h.wb.dirty = true;
    h.tasks.save_tracked_revs[0] = h.wb.sheet(0).cell_revision();
    h.tasks.save_concurrent_edits.push((0, 0, 0));
    h.tasks.save_poll_deps = Some(h.calc.deps.clone());
    deliver(result);
    let (_, applied) = h.tasks.poll_save(&mut h.wb).unwrap().unwrap();
    assert!(!applied && h.wb.dirty);
    assert_eq!(h.wb.sheet(1).value(0, 1), Value::Number(6.));
    assert_eq!(
        h.tasks.last_save_adoption,
        crate::document_tasks::SaveCalcAdoption::PartialAdopted
    );
    assert!(h.tasks.save_poll_deps.is_none());
    assert!(h.tasks.needs_full && h.wb.calc_pending);
    assert_pair(&h.wb, 20.);
    change_c1(&mut h.wb, &h.calc.deps);
}
