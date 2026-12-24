use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;

fn wait_for_open<T>(rx: &Receiver<T>, cancel: &AtomicBool) -> Option<T> {
    while !cancel.load(Ordering::Relaxed) {
        match rx.recv_timeout(std::time::Duration::from_millis(25)) {
            Ok(value) => return Some(value),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    None
}

use sheetcore::formula::deps::{Deps, OpenRecalc};
use sheetcore::{Workbook, xlsx::LoadDiag};

use super::{OpenAuxData, OpenMsg};

/// The calling thread participates in formula evaluation alongside the pool.
/// Large nested formulas can exhaust the default Windows worker stack in debug
/// builds. Use the same headroom as the native workbook acceptance probe.
pub(super) fn spawn_calculation(
    book: crate::recalc_sched::BookJob,
    on_error: Sender<OpenMsg>,
    job: impl FnOnce() + Send + 'static,
) {
    if let Err(err) = crate::recalc_sched::calc_worker_pool().submit_for_book(book, job) {
        let _ = on_error.send(OpenMsg::Failed(format!("无法启动工作簿计算线程：{err}")));
    }
}

/// Resolve link policy on the private loading snapshot, never on a displayed document.
/// Returns `(snapshot, changed_link_indices, has_untrusted_xlinks)`.
/// Only links whose cached values actually changed invalidate Excel's cached formula values;
/// untrusted or missing links keep their cached values untouched instead of forcing a full recalc.
fn prepare_open_links(mut snapshot: Workbook, offline_binary: bool) -> (Workbook, Vec<usize>, bool) {
    if snapshot.links.is_empty() || offline_binary || snapshot.document_signature_source.is_some() {
        return (snapshot, Vec::new(), false);
    }
    let was_refreshed: Vec<bool> = snapshot.links.iter().map(|l| l.refreshed).collect();
    let (_report, changed, skipped) = sheetcore::xlinks::refresh_auto_safe(&mut snapshot);
    let mut changed_indices: Vec<usize> = snapshot
        .links
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            let prev = was_refreshed.get(i).copied().unwrap_or(false);
            (l.refreshed && !prev).then_some(i)
        })
        .collect();
    if changed_indices.is_empty() && !changed.is_empty() {
        changed_indices = (0..snapshot.links.len()).collect();
    }
    (snapshot, changed_indices, skipped > 0)
}

/// The file hash runs alongside parsing. Once ready, reuse that same thread
/// for audit/revision I/O instead of starting another one after first present.
/// A dropped job sender ends the worker on a failed or pure-data open.
pub(super) struct OpenIoWorker {
    ready: std::sync::mpsc::Receiver<String>,
    next: Sender<Box<dyn FnOnce(String) + Send>>,
    handle: std::thread::JoinHandle<()>,
}

impl OpenIoWorker {
    pub(super) fn start(hash: impl FnOnce() -> String + Send + 'static) -> Self {
        let (done, ready) = std::sync::mpsc::channel();
        let (next, jobs) = std::sync::mpsc::channel::<Box<dyn FnOnce(String) + Send>>();
        let handle = crate::bg_gate::spawn_named("cellan-open-formulas", move || {
            let hash = hash();
            // Even if the parser stopped waiting, it may have queued a late delivery.
            let _ = done.send(hash.clone());
            if let Ok(job) = jobs.recv() {
                job(hash);
            }
        });
        Self { ready, next, handle }
    }

    pub(super) fn resolve(
        self,
        needed: bool,
        wait: bool,
        path: &Path,
        late: Sender<(PathBuf, String)>,
        cancel: &AtomicBool,
    ) -> (String, Option<Self>) {
        if !needed {
            return (String::new(), None);
        }
        let hash = if wait {
            let hash = wait_for_open(&self.ready, cancel);
            if cancel.load(Ordering::Relaxed) {
                return (String::new(), None);
            }
            hash
        } else {
            self.ready.try_recv().ok()
        };
        if let Some(hash) = hash {
            return (hash, Some(self));
        }
        // Never make a non-shared open wait for a slow file or network drive.
        let path = path.to_path_buf();
        let _ = self.next.send(Box::new(move |hash| {
            if !hash.is_empty() {
                let _ = late.send((path, hash));
            }
        }));
        (String::new(), None)
    }

    fn submit(self, cfg: OpenAuxConfig, wb: Option<Workbook>, cancel: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
        // Only called after receiving a hash, while the worker waits for this job.
        if let Err(unsent) = self.next.send(Box::new(move |_| run_open_aux(cfg, wb, &cancel))) {
            (unsent.0)(String::new());
        }
        self.handle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{channel, RecvTimeoutError};
    use std::time::Duration;

    #[test]
    fn shared_open_gets_hash_and_reuses_the_same_worker() {
        let env = crate::test_env::TestEnv::new("open-hash-ready");
        let (late, updates) = channel();
        let (id_tx, id_rx) = channel();
        let worker = OpenIoWorker::start(move || {
            id_tx.send(std::thread::current().id()).unwrap();
            "ready".into()
        });
        let (hash, worker) = worker.resolve(true, true, &env.path("a.xlsx"), late, &false.into());
        assert_eq!(hash, "ready");
        let worker = worker.unwrap();
        assert_eq!(worker.handle.thread().id(), id_rx.recv().unwrap());
        let (aux_tx, results) = channel();
        let cfg = OpenAuxConfig {
            aux_tx,
            revision_barrier: Default::default(),
            worker: None,
            path: None,
            my_pubkey: None,
            protected: false,
            views_key: String::new(),
            legacy_rev: false,
        };
        worker.submit(cfg, None, Arc::default()).join().unwrap();
        assert!(results.try_recv().is_ok());
        assert!(updates.try_recv().is_err());
    }

    #[test]
    fn closed_book_releases_shared_open_slot_before_hash_finishes() {
        let env = crate::test_env::TestEnv::new("cancel-shared-open-hash");
        let (release, wait) = channel::<()>();
        let (late, updates) = channel();
        let (done, result) = channel();
        let book = crate::recalc_sched::BookSchedule::default();
        let cancel = book.open_cancel.clone();
        let path = env.path("shared.xlsx");
        let io = OpenIoWorker::start(move || {
            let _ = wait.recv();
            "old".into()
        });
        let worker = std::thread::spawn(move || {
            let (hash, io) = io.resolve(true, true, &path, late, &cancel);
            done.send((hash, io.is_none())).unwrap();
        });
        drop(book);
        assert_eq!(result.recv_timeout(Duration::from_secs(5)).unwrap(), (String::new(), true));
        drop(release);
        worker.join().unwrap();
        assert!(matches!(updates.recv_timeout(Duration::from_secs(5)), Err(RecvTimeoutError::Disconnected)));
    }

    #[test]
    fn first_paint_precedes_revision_barrier_and_aux_loads_preceding_edits() {
        let env = crate::test_env::TestEnv::new("open-revision-barrier");
        let path = env.path("book.xlsx");
        let (release, wait) = channel();
        let (aux_tx, aux_rx) = channel();
        let (tx, rx) = channel();
        let cfg = OpenAuxConfig {
            aux_tx,
            revision_barrier: crate::RevisionBarrier(Some(wait)),
            worker: None,
            path: Some(path.clone()),
            my_pubkey: None,
            protected: false,
            views_key: String::new(),
            legacy_rev: false,
        };
        let worker = std::thread::spawn(move || {
            finish_open_with_aux(&tx, Workbook::new_blank(), LoadDiag::default(), String::new(), Some(cfg));
        });
        let timeout = Duration::from_secs(10);
        assert!(matches!(rx.recv_timeout(timeout), Ok(OpenMsg::Loaded(..))));
        assert!(matches!(aux_rx.recv_timeout(Duration::from_millis(50)), Err(RecvTimeoutError::Timeout)));
        let entry = sheetcore::revision::Entry::new("host", 1, "before open", "Sheet1");
        sheetcore::revision::append_audit(&path, &entry).unwrap();
        release.send(()).unwrap();
        worker.join().unwrap();
        let aux = aux_rx.recv_timeout(timeout).unwrap();
        assert_eq!(aux.revisions.len(), 1);
        assert_eq!(aux.revisions[0].label, "before open");
        assert!(matches!(rx.recv_timeout(timeout), Ok(OpenMsg::DepsReady(..))));
    }

    #[test]
    fn closing_after_first_paint_suppresses_late_open_results() {
        let env = crate::test_env::TestEnv::new("close-after-first-paint");
        for formula in [false, true] {
            let (release, wait) = channel();
            let (aux_tx, _aux_rx) = channel();
            let (tx, rx) = channel();
            let cfg = OpenAuxConfig {
                aux_tx,
                revision_barrier: crate::RevisionBarrier(Some(wait)),
                worker: None,
                path: Some(env.path("book.xlsx")),
                my_pubkey: None,
                protected: false,
                views_key: String::new(),
                legacy_rev: false,
            };
            let book = crate::recalc_sched::BookSchedule::default();
            let cancel = book.open_cancel.clone();
            let worker = std::thread::spawn(move || {
                let mut wb = Workbook::new_blank();
                if formula {
                    wb.sheets[0].set(0, 1, sheetcore::Cell {
                        value: sheetcore::Value::Empty, formula: Some("=A1+1".into()),
                    });
                }
                finish_open_with_aux_xlinks(
                    &tx, wb, LoadDiag::default(), String::new(), Some(cfg), None, &cancel,
                );
            });
            assert!(matches!(rx.recv_timeout(Duration::from_secs(10)), Ok(OpenMsg::Loaded(..))));
            drop(book);
            // Do not release the revision writer until the calculation slot is free.
            assert!(matches!(rx.recv_timeout(Duration::from_secs(5)), Err(RecvTimeoutError::Disconnected)));
            worker.join().unwrap();
            drop(release);
        }
    }

    #[test]
    fn early_hash_waits_for_loaded_even_when_reopening_the_same_path() {
        let env = crate::test_env::TestEnv::new("open-hash-order");
        let mut wb = Workbook::new_blank();
        let path = env.path("a.xlsx");
        wb.path = Some(path.clone());
        let (late, updates) = channel();
        let mut tasks = crate::document_tasks::DocumentTasks::default();
        tasks.open_rx = Some(channel().1);
        tasks.open_label = Some("a.xlsx".into());
        tasks.base_hash_rx = Some(updates);
        late.send((path, "new".into())).unwrap();
        let mut hash = String::from("old");
        assert!(tasks.poll_base_hash(&wb, &mut hash).is_none());
        assert_eq!(hash, "old");
        tasks.open_label = None;
        hash.clear();
        assert_eq!(tasks.poll_base_hash(&wb, &mut hash).as_deref(), Some("new"));
        assert_eq!(hash, "new");
        assert!(tasks.base_hash_rx.is_none());
    }

    #[test]
    fn slow_hash_is_forwarded_only_for_complete_workbooks_without_blocking_open() {
        let env = crate::test_env::TestEnv::new("open-hash-late");
        let path = env.path("a.xlsx");
        for needed in [false, true] {
            let (late, updates) = channel();
            let (send, release) = channel();
            let worker = OpenIoWorker::start(move || {
                release.recv_timeout(Duration::from_secs(5)).unwrap();
                "late".into()
            });
            let (hash, worker) = worker.resolve(needed, false, &path, late, &false.into());
            assert!(hash.is_empty() && worker.is_none());
            send.send(()).unwrap();
            let result = updates.recv_timeout(Duration::from_secs(5));
            if needed {
                assert_eq!(result.unwrap(), (path.clone(), "late".into()));
            } else {
                assert_eq!(result, Err(RecvTimeoutError::Disconnected));
            }
        }
    }
}

pub(super) struct OpenAuxConfig {
    pub aux_tx: Sender<OpenAuxData>,
    pub revision_barrier: crate::RevisionBarrier,
    pub worker: Option<OpenIoWorker>,
    pub path: Option<PathBuf>,
    pub my_pubkey: Option<String>,
    pub protected: bool,
    pub views_key: String,
    pub legacy_rev: bool,
}

/// Formats that cannot embed CELLAN's OOXML audit log or receive audit watermarks.
pub(super) fn is_non_ooxml_audit_unsupported(path: Option<&Path>) -> bool {
    path.and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("xls")
                || ext.eq_ignore_ascii_case("xlsb")
                || ext.eq_ignore_ascii_case("et")
                || ext.eq_ignore_ascii_case("ett")
                || ext.eq_ignore_ascii_case("ods")
                || ext.eq_ignore_ascii_case("csv")
                || ext.eq_ignore_ascii_case("tsv")
        })
}

/// Non-fatal informational notices on native/Office-converted workbooks (such as preserved
/// private parts or legacy password upgrade hints) do not invalidate formula caches.
pub(super) fn diag_allows_cached_open(diag: &LoadDiag) -> bool {
    !diag.has_fatal()
        && diag.problems.iter().all(|p| {
            matches!(
                p.what.as_str(),
                "原生格式附属部件" | "打开密码兼容提示" | "签名原件编辑基准"
            )
        })
}

fn run_open_aux(cfg: OpenAuxConfig, wb_aux: Option<Workbook>, cancel: &AtomicBool) {
    if cancel.load(Ordering::Relaxed) { return; }
    let (my_pk, audit_verification) = if let Some(wb_aux) = wb_aux {
        let my_pk = cfg.my_pubkey.or_else(|| {
            crate::audit_store::load_or_create_device_keypair()
                .ok()
                .map(|k| k.pubkey_hex)
        });
        let ver = crate::audit_store::verify_workbook_full(
            cfg.path.as_deref(),
            &wb_aux,
            my_pk.as_deref(),
        );
        drop(wb_aux);
        (my_pk, ver)
    } else {
        (cfg.my_pubkey, None)
    };
    if cancel.load(Ordering::Relaxed) { return; }
    let recent_paths = cfg.path.as_deref().map(|p| {
        crate::recent::touch(p);
        crate::recent::load()
    });
    let revisions = if !cfg.protected {
        // Parsing, first paint and audit verification may overlap the log writer.
        if let Some(ack) = cfg.revision_barrier.0 {
            let _ = wait_for_open(&ack, cancel);
            if cancel.load(Ordering::Relaxed) { return; }
        }
        cfg.path
            .as_deref()
            .map(|p| {
                if cfg.legacy_rev {
                    sheetcore::revision::load(p, 200)
                } else {
                    sheetcore::revision::load_audit(p, 500)
                }
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if cancel.load(Ordering::Relaxed) { return; }
    let views = crate::ui_prefs::load_views(&cfg.views_key);
    let _ = cfg.aux_tx.send(OpenAuxData {
        audit_verification,
        revisions,
        views,
        recent_paths,
        device_pubkey: my_pk,
    });
}

struct JoinOnDrop(Option<std::thread::JoinHandle<()>>);

impl JoinOnDrop {
    fn join_now(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for JoinOnDrop {
    fn drop(&mut self) {
        self.join_now();
    }
}

/// Plain and password-protected opens share the same first display and calculation policy.
/// This runs on the document's open worker, including when its tab is parked.
#[allow(dead_code)]
pub(super) fn finish_open(
    tx: &Sender<OpenMsg>,
    wb: Workbook,
    diag: LoadDiag,
    hash: String,
) {
    finish_open_with_aux(tx, wb, diag, hash, None);
}

pub(super) fn finish_open_with_aux(
    tx: &Sender<OpenMsg>,
    wb: Workbook,
    diag: LoadDiag,
    hash: String,
    aux: Option<OpenAuxConfig>,
) {
    finish_open_with_aux_xlinks(tx, wb, diag, hash, aux, None, &Arc::default());
}

pub(super) fn finish_open_with_aux_xlinks(
    tx: &Sender<OpenMsg>,
    mut wb: Workbook,
    mut diag: LoadDiag,
    hash: String,
    aux: Option<OpenAuxConfig>,
    untrusted_xlinks: Option<std::sync::Arc<std::sync::atomic::AtomicU8>>,
    cancel: &Arc<AtomicBool>,
) {
    // LoadControl is disarmed at first paint. The document still owns the remaining work.
    let cancelled = || cancel.load(std::sync::atomic::Ordering::Relaxed);
    if cancelled() { return; }
    let has_formulas = wb.sheets.iter().any(|s| s.has_formulas());
    let preserved_references = sheetcore::xlsx::is_preserved_biff_reference_warning(&wb, &diag);
    let cache = &diag.open_formula_cache;
    let unavailable_input = preserved_references
        && (cache.uses_biff_addin_operand
            || (cache.uses_biff_external_operand && cache.offline_biff_inputs.is_empty()));
    if unavailable_input && has_formulas && !wb.calc_manual {
        // A cached formula result is still useful for viewing. Without its inputs it
        // cannot be certified or recalculated, including formulas that depend on it.
        wb.calc_pending = true;
        wb.calc_pending_sheets.extend(wb.sheets.iter().enumerate()
            .filter(|(_, sheet)| sheet.has_formulas()).map(|(index, _)| index));
    }
    let automatic = !wb.calc_manual && has_formulas && !unavailable_input;
    let can_check_cache = automatic
        && !wb.calc_pending
        && (preserved_references || (!wb.load_incomplete && diag_allows_cached_open(&diag)))
        && diag.open_formula_cache.declared_current
        && std::env::var_os("SC_FORCE_RECALC").is_none();
    let dirty = std::mem::take(&mut diag.open_formula_cache.dirty_formulas);
    let mut offline_inputs = std::mem::take(&mut diag.open_formula_cache.offline_biff_inputs);
    if !preserved_references {
        offline_inputs.clear();
    }
    let aux_path = aux
        .as_ref()
        .and_then(|c| c.path.as_deref())
        .or(wb.path.as_deref());
    let skip_audit_verify = wb.audit.log.is_none()
        && !wb.audit.has_anomaly()
        && (is_non_ooxml_audit_unsupported(aux_path)
            || !crate::audit_store::has_path_watermark(aux_path));

    // Pre-warm local workbook open-position cache off the UI thread so `OpenMsg::Loaded`
    // restores the last sheet/cell/scroll on first paint with zero UI-thread disk I/O.
    crate::open_positions::warm_cache();

    // Pure-data non-audit workbooks (0 formulas, no links, no audit log or prior path watermark):
    // build the empty Deps immediately and move `wb` directly to the UI thread with zero
    // `Workbook::clone()` and zero extra thread spawn.
    if !has_formulas && wb.links.is_empty() && skip_audit_verify {
        let deps = Box::new(Deps::build(&wb));
        if let Some(flag) = untrusted_xlinks.as_ref() {
            flag.store(1, std::sync::atomic::Ordering::Release);
        }
        if tx
            .send(OpenMsg::Loaded(Box::new(wb), false, Box::new(diag), hash))
            .is_err()
        {
            return;
        }
        if let Some(cfg) = aux {
            run_open_aux(cfg, None, cancel);
        }
        if cancelled() { return; }
        let _ = tx.send(OpenMsg::DepsReady(deps, Vec::new()));
        return;
    }

    if tx
        .send(OpenMsg::Loaded(
            Box::new(wb.clone()),
            automatic,
            Box::new(diag),
            hash,
        ))
        .is_err()
    {
        return;
    }

    // Run audit verification, recent-list touch, revision-log loading, and view preferences
    // on a parallel worker thread overlapping with dependency construction so the UI thread
    // never blocks on full-workbook SHA-256 / ECDSA / disk I/O after `OpenMsg::Loaded`.
    // For `.xls` / legacy binary files and un-audited `.xlsx` without a prior local path
    // watermark, skip cloning `wb` and loading DPAPI keypairs.
    let mut aux_guard = JoinOnDrop(aux.map(|mut cfg| {
        let wb_aux = (!skip_audit_verify).then(|| wb.clone());
        let cancel = cancel.clone();
        match cfg.worker.take() {
            Some(worker) => worker.submit(cfg, wb_aux, cancel),
            None => crate::bg_gate::spawn_named("cellan-open-formulas", move || run_open_aux(cfg, wb_aux, &cancel)),
        }
    }));

    if cancelled() { return; }
    // Retained BIFF8/XLSB files keep their original binary container and cannot rewrite
    // `SUPBOOK`/`XCT`/`CRN` external-link caches on in-place save; signed workbooks must
    // also never silently mutate external link caches on open.
    let offline_binary = preserved_references
        || crate::doc_io::xlinks::is_auto_xlinks_suppressed(&wb);
    let (wb, changed_links, has_untrusted_xlinks) = prepare_open_links(wb, offline_binary);
    if let Some(flag) = untrusted_xlinks.as_ref() {
        flag.store(
            if has_untrusted_xlinks { 2 } else { 1 },
            std::sync::atomic::Ordering::Release,
        );
    }
    if cancelled() { return; }
    if !automatic {
        let Some(graph) = Deps::build_cancellable(&wb, cancel) else { return };
        let deps = Box::new(graph);
        aux_guard.join_now();
        if cancelled() { return; }
        let _ = tx.send(OpenMsg::DepsReady(deps, wb.links));
        return;
    }

    let mut dirty = dirty;
    let mut links_force_full = false;
    if !changed_links.is_empty() {
        if let Some(link_cells) = sheetcore::xlinks::formula_cells_for_links(&wb, &changed_links) {
            dirty.extend(link_cells);
        } else {
            links_force_full = true;
        }
    }

    if can_check_cache && !links_force_full {
        let (mut deps, plan) = Deps::plan_loaded_formula_cache(&wb, dirty);
        if cancelled() { return; }
        match plan {
            OpenRecalc::Reuse => {
                aux_guard.join_now();
                if cancelled() { return; }
                let _ = tx.send(OpenMsg::DepsReady(Box::new(deps), wb.links));
                return;
            }
            OpenRecalc::Dirty(seeds) => {
                let Some(wb) = crate::recalc_sched::calculate_open_snapshot(
                    wb, offline_inputs, Some((&deps, &seeds)), cancel,
                ) else { return };
                // A scalar cached on disk can spill once its input is updated.
                for (si, sheet) in wb.sheets.iter().enumerate() {
                    for anchor in sheet.spill_shapes.keys() {
                        deps.refresh_spill_watch(&wb, (si, anchor.row, anchor.col));
                    }
                }
                deps.mark_computed_baseline(&wb);
                aux_guard.join_now();
                if cancelled() { return; }
                let _ = tx.send(OpenMsg::Recalced(Box::new(wb), Box::new(deps)));
                return;
            }
            OpenRecalc::Full => {}
        }
    }
    let Some(wb) = crate::recalc_sched::calculate_open_snapshot(
        wb, offline_inputs, None, cancel,
    ) else { return };
    let Some(deps) = Deps::build_after_recalc_cancellable(&wb, cancel) else { return };
    aux_guard.join_now();
    if cancelled() { return; }
    let _ = tx.send(OpenMsg::Recalced(Box::new(wb), Box::new(deps)));
}
