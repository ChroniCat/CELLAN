use std::path::PathBuf;
use std::sync::mpsc::Sender;

use sheetcore::formula::{
    self,
    deps::{Deps, OpenRecalc},
};
use sheetcore::{Workbook, xlsx::LoadDiag};

use super::{OpenAuxData, OpenMsg};

pub(super) struct OpenAuxConfig {
    pub aux_tx: Sender<OpenAuxData>,
    pub path: Option<PathBuf>,
    pub my_pubkey: Option<String>,
    pub protected: bool,
    pub views_key: String,
    pub legacy_rev: bool,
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
    mut wb: Workbook,
    mut diag: LoadDiag,
    hash: String,
    aux: Option<OpenAuxConfig>,
) {
    let automatic = !wb.calc_manual && wb.sheets.iter().any(|s| s.has_formulas());
    let can_check_cache = automatic
        && !wb.calc_pending
        && !wb.load_incomplete
        && diag.is_complete()
        && diag.open_formula_cache.declared_current
        && std::env::var_os("SC_FORCE_RECALC").is_none();
    let dirty = std::mem::take(&mut diag.open_formula_cache.dirty_formulas);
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
    let mut aux_guard = JoinOnDrop(aux.map(|cfg| {
        let wb_aux = wb.clone();
        std::thread::spawn(move || {
            let my_pk = cfg.my_pubkey.or_else(|| {
                crate::audit_store::load_or_create_device_keypair()
                    .ok()
                    .map(|k| k.pubkey_hex)
            });
            let audit_verification = crate::audit_store::verify_workbook_full(
                cfg.path.as_deref(),
                &wb_aux,
                my_pk.as_deref(),
            );
            let recent_paths = cfg.path.as_deref().map(|p| {
                crate::recent::touch(p);
                crate::recent::load()
            });
            let revisions = if !cfg.protected {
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
            let views = crate::ui_prefs::load_views(&cfg.views_key);
            let _ = cfg.aux_tx.send(OpenAuxData {
                audit_verification,
                revisions,
                views,
                recent_paths,
                device_pubkey: my_pk,
            });
            drop(wb_aux);
        })
    }));

    let links_current = wb.links.is_empty() || {
        let (report, changed, skipped) = sheetcore::xlinks::refresh_auto_safe(&mut wb);
        report.failed.is_empty() && changed.is_empty() && skipped == 0
    };
    if !automatic {
        let deps = Box::new(Deps::build(&wb));
        aux_guard.join_now();
        let _ = tx.send(OpenMsg::DepsReady(deps, wb.links));
        return;
    }

    if can_check_cache && links_current {
        let (mut deps, plan) = Deps::build_for_cached_open(&wb, dirty);
        match plan {
            OpenRecalc::Reuse => {
                aux_guard.join_now();
                let _ = tx.send(OpenMsg::DepsReady(Box::new(deps), wb.links));
                return;
            }
            OpenRecalc::Dirty(seeds) => {
                formula::recalc_dirty(&mut wb, &deps, &seeds);
                // A scalar cached on disk can spill once its input is updated.
                for (si, sheet) in wb.sheets.iter().enumerate() {
                    for anchor in sheet.spill_shapes.keys() {
                        deps.refresh_spill_watch(&wb, (si, anchor.row, anchor.col));
                    }
                }
                deps.mark_computed_baseline(&wb);
                aux_guard.join_now();
                let _ = tx.send(OpenMsg::Recalced(Box::new(wb), Box::new(deps)));
                return;
            }
            OpenRecalc::Full => {}
        }
    }
    formula::recalc_all(&mut wb);
    let deps = Deps::build_after_recalc(&wb);
    aux_guard.join_now();
    let _ = tx.send(OpenMsg::Recalced(Box::new(wb), Box::new(deps)));
}
