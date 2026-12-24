//! Real XLSX files and one long-lived window. Cycle zero primes the same caches
//! and workers as measured cycles. Never keep a workbook clone in the probe.
use super::tests::render_tab_frame;
use crate::{SheetApp, TabSlot, egui, recalc_sched, shared_perf_tests, test_env::TestEnv};
use sheetcore::{Cell, Value, Workbook, xlsx};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn setting(key: &str, default: u32, range: std::ops::RangeInclusive<u32>) -> u32 {
    let n = std::env::var(key).map_or(default, |s| s.parse().expect("integer cycle setting"));
    assert!(range.contains(&n), "{key} out of range");
    n
}

fn make_file(path: &Path, rows: u32, id: u32) {
    let mut book = Workbook::new_blank();
    let sheet = &mut book.sheets[0];
    for r in 0..rows {
        let v = f64::from(id + r);
        sheet.set(
            r,
            0,
            Cell {
                value: Value::Number(v),
                formula: None,
            },
        );
        sheet.set(
            r,
            1,
            Cell {
                value: Value::Number(v * 2.0),
                formula: (r == 0 || r == rows - 1).then(|| format!("=A{}*2", r + 1).into()),
            },
        );
    }
    // Exercise CfStatsWorker (> 8_192 stat_area) alongside retained grid and diagnostics caches.
    sheet.cf.blocks.push(sheetcore::cf::CfBlock {
        ranges: vec![(0, 0, rows.max(10_000) - 1, 0)],
        rules: vec![sheetcore::cf::CfRule {
            priority: 1,
            stop: false,
            kind: sheetcore::cf::CfKind::bar_default(
                [99, 142, 198],
                sheetcore::cf::Cfvo::min(),
                sheetcore::cf::Cfvo::max(),
            ),
        }],
        pivot: false,
    });
    xlsx::save(path, &book).unwrap();
}

fn verify_tab(app: &SheetApp, path: &Path, rows: u32, id: u32) {
    assert_eq!(app.wb.path.as_deref(), Some(path));
    assert!(!app.wb.dirty && !app.tasks.has_io() && app.net.is_none());
    assert_eq!(app.undo.depth(), (0, 0));
    let sheet = app.wb.sheet(0);
    assert_eq!(sheet.len(), rows as usize * 2);
    for r in [0, rows - 1] {
        let v = f64::from(id + r);
        assert_eq!(sheet.value(r, 0), Value::Number(v));
        assert_eq!(sheet.value(r, 1), Value::Number(v * 2.0));
        assert_eq!(
            sheet.formula_of(r, 1),
            Some(format!("=A{}*2", r + 1).as_str())
        );
    }
    assert!(app.doc.calc.deps_built && !app.doc.calc.deps.is_empty());
}

fn open_all(app: &mut SheetApp, paths: &[PathBuf; 3]) {
    app.open_multiple_paths(paths.iter().cloned());
    assert_eq!(app.workspace.tabs.len(), 3);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        app.poll_open(); // also handles parked opens
        let ready = |t: &crate::document_tasks::DocumentTasks| {
            !t.busy
                && !t.has_io()
                && t.open_path.is_none()
                && t.open_aux_rx.is_none()
                && t.base_hash_rx.is_none()
                && !t.open_aux_pending
        };
        app.tasks
            .poll_base_hash(&app.wb, &mut app.doc.collab.wb_base_hash);
        let mut complete = ready(&app.tasks);
        for tab in &mut app.workspace.tabs {
            if let TabSlot::Parked(doc) = tab {
                doc.core
                    .tasks
                    .poll_base_hash(&doc.core.wb, &mut doc.state.collab.wb_base_hash);
                complete &= ready(&doc.core.tasks);
            }
        }
        if complete {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "open did not drain: {}",
            app.status
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn check_cache(app: &SheetApp, uid: u64, expected: bool) {
    let grid = &app.caches.cf_inputs;
    let axes = app.caches.normal_page_breaks.base_axes_lru.borrow();
    assert_eq!(
        grid.sheet_lru.iter().any(|s| s.doc_uid == uid),
        expected,
        "grid {uid}"
    );
    assert_eq!(
        axes.iter().any(|s| s.doc_uid == uid),
        expected,
        "axes {uid}"
    );
    assert_eq!(
        app.caches.diagnostics.has_cached_document(uid),
        expected,
        "diagnostics {uid}"
    );
}

#[test]
fn reopen_three_xlsx_releases_documents_after_each_cycle() {
    let env = TestEnv::new("workbook-cycles");
    env.sc("SC_AUTO_SHARE", "0");
    let rows = setting("CELLAN_CYCLE_ROWS", 4096, 2..=250_000);
    let cycles = setting("CELLAN_CYCLE_COUNT", 2, 1..=100);
    let paths: [PathBuf; 3] = std::array::from_fn(|i| {
        let path = env.path(&format!("cycle-{i}.xlsx"));
        make_file(&path, rows, i as u32 + 1);
        path
    });
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.app.autosave = false;
    app.app.prefs.name_onboarded = true;
    let mut seen = std::collections::HashSet::new();
    let mut baseline_threads: Option<u32> = None;
    let mut cf_worker_queue_ptr: Option<usize> = None;
    for cycle in 0..=cycles {
        let start = Instant::now();
        open_all(&mut app, &paths);
        let open_ms = start.elapsed().as_millis();
        let mut refs = Vec::new();
        for (i, path) in paths.iter().enumerate() {
            app.switch_tab(i);
            render_tab_frame(&mut app, &ctx);
            // A sheet with formulas and large CF rules schedules diagnostics and CfStatsWorker
            // asynchronously. Wait for both to settle so their caches actually populate and hold
            // sheet/page references before we test full eviction on close.
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.caches.diagnostics.is_busy()
                || app
                    .caches
                    .cf_inputs
                    .cf_worker
                    .as_ref()
                    .is_some_and(|w| w.in_flight.is_some())
                || app.caches.cf_inputs.cf_stats_deferred.is_some()
            {
                assert!(
                    Instant::now() < deadline,
                    "diagnostics/cf_worker stalled on tab {i}"
                );
                std::thread::sleep(Duration::from_millis(5));
                app.refresh_diagnostics(&ctx);
                if app
                    .caches
                    .cf_inputs
                    .cf_worker
                    .as_ref()
                    .is_some_and(|w| w.in_flight.is_some())
                    || app.caches.cf_inputs.cf_stats_deferred.is_some()
                {
                    render_tab_frame(&mut app, &ctx);
                }
            }
            if let Some(worker) = app.caches.cf_inputs.cf_worker.as_ref() {
                let q_ptr = Arc::as_ptr(&worker.queue) as usize;
                let expected = *cf_worker_queue_ptr.get_or_insert(q_ptr);
                assert_eq!(
                    q_ptr, expected,
                    "CfStatsWorker must be reused across workbook cycles without leaking threads"
                );
            }
            verify_tab(&app, path, rows, i as u32 + 1);
            let head = app.wb.sheet(0).get_view(0, 1).unwrap();
            let tail = app.wb.sheet(0).get_view(rows - 1, 1).unwrap();
            assert!(seen.insert(app.doc_uid), "document identity reused");
            refs.push((
                app.doc_uid,
                Arc::downgrade(&app.wb.pivot_cache_base),
                Arc::downgrade(&app.doc.calc.deps),
                Arc::downgrade(head.formula_arc().unwrap()),
                Arc::downgrade(tail.formula_arc().unwrap()),
            ));
        }
        assert!(
            cf_worker_queue_ptr.is_some(),
            "large CF rule (> 8_192 stat_area) must exercise CfStatsWorker"
        );
        check_cache(&app, refs[0].0, true);
        check_cache(&app, refs[1].0, true);
        let prior =
            recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(std::sync::atomic::Ordering::Relaxed);
        let closing = Instant::now();
        for (idx, original) in [(1, 1), (1, 2), (0, 0)] {
            app.request_close_tab(idx);
            let uid = refs[original].0;
            assert!(app.find_tab_by_uid(uid).is_none(), "failed to close {uid}");
            check_cache(&app, uid, false);
            if original != 0 {
                let survivor = if original == 1 { 2 } else { 0 };
                assert_eq!(app.doc_uid, refs[survivor].0);
                verify_tab(&app, &paths[survivor], rows, survivor as u32 + 1);
                if original == 1 {
                    check_cache(&app, refs[0].0, true);
                }
                render_tab_frame(&mut app, &ctx);
            }
        }
        let close_ms = closing.elapsed().as_millis();
        let offloaded = recalc_sched::DISPOSED_LARGE_WORKBOOKS
            .load(std::sync::atomic::Ordering::Relaxed)
            .saturating_sub(prior);
        if rows as usize * 2 >= recalc_sched::LARGE_WORKBOOK_DISPOSAL_CELLS {
            assert!(
                offloaded >= 3,
                "expected three large workbooks to be queued for disposal"
            );
        }
        assert!(matches!(app.workspace.tabs.as_slice(), [TabSlot::Active]));
        assert!(!app.workspace.has_open_workbook && app.workspace.show_start);
        assert!(!seen.contains(&app.doc_uid));
        assert!(app.caches.cf_inputs.grid.cells.is_empty());
        assert!(app.caches.cf_inputs.sheet_lru.is_empty());
        assert!(app.caches.normal_page_breaks.base_axes.borrow().is_none());
        assert!(
            app.caches
                .normal_page_breaks
                .base_axes_lru
                .borrow()
                .is_empty()
        );
        assert!(app.caches.normal_page_breaks.compare_cf_inputs.is_none());
        assert!(app.wb.path.is_none() && !app.wb.dirty && !app.tasks.has_io());
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.tasks.has_pending_calculation(app.doc.calc.deps_pending));
        assert!(app.doc.calc.bg_recalc_rx.is_none() && app.doc.calc.bg_deps_rx.is_none());
        for &(uid, ..) in &refs {
            check_cache(&app, uid, false);
        }

        let drain = Instant::now();
        let mut quiet_since = None;
        let jobs = loop {
            let jobs = recalc_sched::workload();
            let live = refs
                .iter()
                .filter(|(_, wb, deps, head, tail)| {
                    wb.strong_count() != 0
                        || deps.strong_count() != 0
                        || head.strong_count() != 0
                        || tail.strong_count() != 0
                })
                .count();
            if live == 0 && jobs.queued == 0 && jobs.running == 0 && jobs.snapshots == 0 {
                if quiet_since.get_or_insert_with(Instant::now).elapsed()
                    >= Duration::from_millis(25)
                {
                    break jobs;
                }
            } else {
                quiet_since = None;
            }
            assert!(
                drain.elapsed() < Duration::from_secs(10),
                "cycle {cycle}: live={live}, queued={}, running={}, snapshots={}",
                jobs.queued,
                jobs.running,
                jobs.snapshots
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        let drain_ms = drain.elapsed().as_millis();
        let resources = shared_perf_tests::process_resources().unwrap();
        if cycle == 0 {
            baseline_threads = Some(resources.threads);
        } else if let Some(base) = baseline_threads {
            // Allow minor OS thread-pool/concurrent-test jitter without tolerating per-cycle leaks.
            assert!(
                resources.threads <= base + 4,
                "cycle {cycle}: thread count grew from baseline {base} to {}",
                resources.threads
            );
        }
        println!(
            "WORKBOOK_CYCLE {}",
            serde_json::json!({
                "cycle": cycle, "rows": rows, "closed": refs.len(), "open_ms": open_ms,
                "large_disposals_queued": offloaded,
                "close_ms": close_ms, "drain_ms": drain_ms, "resources": resources,
                "calc_queued": jobs.queued, "calc_running": jobs.running,
                "silent_snapshots": jobs.snapshots, "disposed_batches": jobs.disposed,
            })
        );
    }
    assert_eq!(seen.len(), 3 * (cycles as usize + 1));
}
