use std::path::{Path, PathBuf};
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

fn run_open_aux(cfg: OpenAuxConfig, wb_aux: Option<Workbook>) {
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
    let has_formulas = wb.sheets.iter().any(|s| s.has_formulas());
    let automatic = !wb.calc_manual && has_formulas;
    let can_check_cache = automatic
        && !wb.calc_pending
        && !wb.load_incomplete
        && diag_allows_cached_open(&diag)
        && diag.open_formula_cache.declared_current
        && std::env::var_os("SC_FORCE_RECALC").is_none();
    let dirty = std::mem::take(&mut diag.open_formula_cache.dirty_formulas);
    let aux_path = aux
        .as_ref()
        .and_then(|c| c.path.as_deref())
        .or(wb.path.as_deref());
    let skip_audit_verify = is_non_ooxml_audit_unsupported(aux_path)
        && wb.audit.log.is_none()
        && !wb.audit.has_anomaly();

    // Pure-data legacy/non-audit workbooks (e.g. large_data.xls with 0 formulas and no links):
    // build the empty Deps immediately and move `wb` directly to the UI thread with zero
    // `Workbook::clone()` and zero extra thread spawn.
    if !has_formulas && wb.links.is_empty() && skip_audit_verify {
        let deps = Box::new(Deps::build(&wb));
        if tx
            .send(OpenMsg::Loaded(Box::new(wb), false, Box::new(diag), hash))
            .is_err()
        {
            return;
        }
        if let Some(cfg) = aux {
            run_open_aux(cfg, None);
        }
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
    // For `.xls` / legacy binary files that cannot carry embedded audit logs, skip cloning
    // `wb`, loading DPAPI keypairs, and parsing `audit_watermarks.json`.
    let mut aux_guard = JoinOnDrop(aux.map(|cfg| {
        let wb_aux = (!skip_audit_verify).then(|| wb.clone());
        std::thread::spawn(move || run_open_aux(cfg, wb_aux))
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
