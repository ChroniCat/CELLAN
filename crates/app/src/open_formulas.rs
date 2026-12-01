use std::sync::mpsc::Sender;

use sheetcore::formula::{
    self,
    deps::{Deps, OpenRecalc},
};
use sheetcore::{Workbook, xlsx::LoadDiag};

use super::OpenMsg;

/// Plain and password-protected opens share the same first display and calculation policy.
/// This runs on the document's open worker, including when its tab is parked.
pub(super) fn finish_open(
    tx: &Sender<OpenMsg>,
    mut wb: Workbook,
    mut diag: LoadDiag,
    hash: String,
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

    let links_current = wb.links.is_empty() || {
        let (report, changed, skipped) = sheetcore::xlinks::refresh_auto_safe(&mut wb);
        report.failed.is_empty() && changed.is_empty() && skipped == 0
    };
    if !automatic {
        let deps = Box::new(Deps::build(&wb));
        let _ = tx.send(OpenMsg::DepsReady(deps, wb.links));
        return;
    }

    if can_check_cache && links_current {
        let (mut deps, plan) = Deps::build_for_cached_open(&wb, dirty);
        match plan {
            OpenRecalc::Reuse => {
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
                let _ = tx.send(OpenMsg::Recalced(Box::new(wb), Box::new(deps)));
                return;
            }
            OpenRecalc::Full => {}
        }
    }
    formula::recalc_all(&mut wb);
    let deps = Deps::build_after_recalc(&wb);
    let _ = tx.send(OpenMsg::Recalced(Box::new(wb), Box::new(deps)));
}
