use super::SheetApp;
use eframe::egui;
use sheetcore::errors::ErrorCheckRules;
use sheetcore::{Sheet, Workbook, store::CellVersion, table::Table};
use std::{
    collections::{HashSet, VecDeque},
    hash::{Hash, Hasher},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

// ============================================================================
// Runtime circular-reference registry (H17-app)
//
// Captures actual cycle cells reported by `sheetcore::formula::take_cycle_cells()`
// on every synchronous and asynchronous recalculation completion, validated against
// a lightweight `(coord_epoch, names_hash, tables_hash, Vec<(sheet.identity, CellVersion)>)`
// fingerprint so uncalculated mutations and manual-calc pending states fall back cleanly
// to static `find_cycles_cancellable`.
//
// H17 integration point for @verifier when merging `codex/ocr-formula-core`:
// Once `Workbook` carries `runtime_cycle_cells` / `runtime_cycle_cells_valid` /
// `runtime_cycles_on_sheet` / `adopt_runtime_cycles`, `query_runtime_cycles` below
// can read `wb.runtime_cycle_cells` directly when `wb.runtime_cycle_cells_valid` is true
// and `apply_recalculated_workbook` / `CalculatedSnapshot::apply*` can call
// `wb.adopt_runtime_cycles(&calculated)`.
// ============================================================================

const RUNTIME_CYCLE_CAP: usize = 64;

static RUNTIME_CYCLE_REV: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_runtime_cycle_rev() -> u64 {
    RUNTIME_CYCLE_REV.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Debug, PartialEq)]
struct RuntimeCycleFingerprint {
    coord_epoch: u64,
    names_hash: u64,
    tables_hash: u64,
    sheets: Vec<(u64, CellVersion)>,
}

impl RuntimeCycleFingerprint {
    fn capture(wb: &Workbook) -> Self {
        let mut nh = std::collections::hash_map::DefaultHasher::new();
        wb.names.hash(&mut nh);
        let mut th = std::collections::hash_map::DefaultHasher::new();
        wb.sheets.len().hash(&mut th);
        let mut sheets = Vec::with_capacity(wb.sheets.len());
        for sh in &wb.sheets {
            sh.name.hash(&mut th);
            sh.tables.len().hash(&mut th);
            for t in &sh.tables {
                t.name.hash(&mut th);
                t.range.hash(&mut th);
                t.header_row.hash(&mut th);
                t.totals_row.hash(&mut th);
                t.columns.hash(&mut th);
            }
            sheets.push((sh.identity, sh.cell_version().clone()));
        }
        Self {
            coord_epoch: wb.coord_epoch(),
            names_hash: nh.finish(),
            tables_hash: th.finish(),
            sheets,
        }
    }

    fn matches(&self, wb: &Workbook) -> bool {
        if self.coord_epoch != wb.coord_epoch() || self.sheets.len() != wb.sheets.len() {
            return false;
        }
        for ((sid, ver), sh) in self.sheets.iter().zip(&wb.sheets) {
            if *sid != sh.identity || ver != sh.cell_version() {
                return false;
            }
        }
        let mut nh = std::collections::hash_map::DefaultHasher::new();
        wb.names.hash(&mut nh);
        if self.names_hash != nh.finish() {
            return false;
        }
        let mut th = std::collections::hash_map::DefaultHasher::new();
        wb.sheets.len().hash(&mut th);
        for sh in &wb.sheets {
            sh.name.hash(&mut th);
            sh.tables.len().hash(&mut th);
            for t in &sh.tables {
                t.name.hash(&mut th);
                t.range.hash(&mut th);
                t.header_row.hash(&mut th);
                t.totals_row.hash(&mut th);
                t.columns.hash(&mut th);
            }
        }
        self.tables_hash == th.finish()
    }
}

struct RuntimeCycleEntry {
    doc_uid: Option<u64>,
    primary_sheet_id: u64,
    fingerprint: RuntimeCycleFingerprint,
    cycles: HashSet<(usize, u32, u32)>,
    valid: bool,
    rev: u64,
}

struct StagedBgCycles {
    uid: u64,
    epoch: u64,
    doc_gen: u64,
    is_full: bool,
    seeds: Vec<(usize, u32, u32)>,
    cycles: HashSet<(usize, u32, u32)>,
}

struct StagedWorkbookCycles {
    key: Vec<(u64, CellVersion)>,
    is_full: bool,
    single_sheet: Option<usize>,
    dirty_seeds: Vec<(usize, u32, u32)>,
    cycles: HashSet<(usize, u32, u32)>,
}

#[derive(Default)]
struct RuntimeCycleStore {
    entries: Vec<RuntimeCycleEntry>,
    bg_staged: VecDeque<StagedBgCycles>,
    wb_staged: VecDeque<StagedWorkbookCycles>,
    /// Last answer given to the UI. Every write to `entries` drops it.
    query: Option<RuntimeCycleQuery>,
}

/// Cycle cells found while calculating, sorted by sheet, row and column.
#[derive(Clone)]
struct RuntimeCycles {
    rev: u64,
    cells: Arc<Vec<(usize, u32, u32)>>,
    /// `false` when only part of the workbook has been calculated since it was opened: the
    /// listed cells are cycles, but cells missing from the list are unknown.
    complete: bool,
}

impl RuntimeCycles {
    fn on_sheet(&self, sheet_idx: usize) -> &[(usize, u32, u32)] {
        let lo = self.cells.partition_point(|&(si, _, _)| si < sheet_idx);
        let hi = self.cells.partition_point(|&(si, _, _)| si <= sheet_idx);
        &self.cells[lo..hi]
    }
}

/// Several callers ask for the cycles in every frame. This key uses cheap revisions so an idle
/// frame does not rehash all defined names, tables and cycle cells.
struct RuntimeCycleQuery {
    doc_uid: u64,
    document_generation: (u64, u64),
    coord_epoch: u64,
    core: (bool, bool, bool, usize),
    sheets: Vec<(u64, CellVersion)>,
    answer: Option<RuntimeCycles>,
}

impl RuntimeCycleQuery {
    fn core_state(wb: &Workbook) -> (bool, bool, bool, usize) {
        (
            wb.runtime_cycle_cells_valid,
            wb.calc_pending,
            wb_recalc_revs_match(wb),
            wb.runtime_cycle_cells.len(),
        )
    }

    fn matches(&self, doc_uid: u64, document_generation: (u64, u64), wb: &Workbook) -> bool {
        self.doc_uid == doc_uid
            && self.document_generation == document_generation
            && self.coord_epoch == wb.coord_epoch()
            && self.sheets.len() == wb.sheets.len()
            && self
                .sheets
                .iter()
                .zip(&wb.sheets)
                .all(|((id, cells), s)| *id == s.identity && cells == s.cell_version())
            && self.core == Self::core_state(wb)
    }
}

#[cfg(test)]
thread_local! {
    static RUNTIME_CYCLE_COMPUTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn runtime_cycle_store() -> &'static Mutex<RuntimeCycleStore> {
    static STORE: OnceLock<Mutex<RuntimeCycleStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(RuntimeCycleStore::default()))
}

#[inline]
fn wb_primary_sheet_id(wb: &Workbook) -> u64 {
    wb.sheets.first().map_or(0, |s| s.identity)
}

fn wb_calc_key(wb: &Workbook) -> Vec<(u64, CellVersion)> {
    wb.sheets
        .iter()
        .map(|s| (s.identity, s.cell_version().clone()))
        .collect()
}

fn upsert_runtime_entry(store: &mut RuntimeCycleStore, entry: RuntimeCycleEntry) {
    store.query = None;
    if let Some(pos) = store.entries.iter().position(|e| {
        (entry.doc_uid.is_some() && e.doc_uid == entry.doc_uid)
            || (e.primary_sheet_id != 0
                && e.primary_sheet_id == entry.primary_sheet_id
                && (entry.doc_uid.is_none() || e.doc_uid.is_none()))
    }) {
        store.entries.remove(pos);
    }
    store.entries.push(entry);
    while store.entries.len() > RUNTIME_CYCLE_CAP {
        store.entries.remove(0);
    }
}

pub(crate) fn record_runtime_cycles_full(
    doc_uid: Option<u64>,
    wb: &Workbook,
    mut cycles: HashSet<(usize, u32, u32)>,
) {
    cycles.retain(|&(si, _, _)| si < wb.sheets.len());
    let entry = RuntimeCycleEntry {
        doc_uid,
        primary_sheet_id: wb_primary_sheet_id(wb),
        fingerprint: RuntimeCycleFingerprint::capture(wb),
        cycles,
        valid: !wb.calc_pending,
        rev: next_runtime_cycle_rev(),
    };
    let mut store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
    upsert_runtime_entry(&mut store, entry);
}

pub(crate) fn record_runtime_cycles_sheet(
    doc_uid: Option<u64>,
    wb: &Workbook,
    sheet_idx: usize,
    cycles: HashSet<(usize, u32, u32)>,
) {
    let primary_sheet_id = wb_primary_sheet_id(wb);
    let mut store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
    let prev = store
        .entries
        .iter()
        .rev()
        .find(|e| {
            (doc_uid.is_some() && e.doc_uid == doc_uid)
                || (primary_sheet_id != 0 && e.primary_sheet_id == primary_sheet_id)
        })
        .filter(|e| e.fingerprint.coord_epoch == wb.coord_epoch());
    let mut merged = prev.map(|e| e.cycles.clone()).unwrap_or_default();
    let was_valid = prev.is_some_and(|e| e.valid);
    merged.retain(|&(si, _, _)| si < wb.sheets.len() && si != sheet_idx);
    for key in cycles {
        if key.0 < wb.sheets.len() {
            merged.insert(key);
        }
    }
    let only_this_sheet_has_formulas = wb
        .sheets
        .iter()
        .enumerate()
        .all(|(i, s)| i == sheet_idx || !s.has_formulas());
    let valid = !wb.calc_pending && (was_valid || only_this_sheet_has_formulas);
    let entry = RuntimeCycleEntry {
        doc_uid,
        primary_sheet_id,
        fingerprint: RuntimeCycleFingerprint::capture(wb),
        cycles: merged,
        valid,
        rev: next_runtime_cycle_rev(),
    };
    upsert_runtime_entry(&mut store, entry);
}

pub(crate) fn record_runtime_cycles_incremental(
    doc_uid: Option<u64>,
    wb: &Workbook,
    deps: Option<&sheetcore::formula::deps::Deps>,
    seeds: &[(usize, u32, u32)],
    completed: bool,
    new_cycles: HashSet<(usize, u32, u32)>,
) {
    let primary_sheet_id = wb_primary_sheet_id(wb);
    let (mut merged, was_valid) = {
        let store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
        let prev = store
            .entries
            .iter()
            .rev()
            .find(|e| {
                (doc_uid.is_some() && e.doc_uid == doc_uid)
                    || (primary_sheet_id != 0 && e.primary_sheet_id == primary_sheet_id)
            })
            .filter(|e| e.fingerprint.coord_epoch == wb.coord_epoch());
        match prev {
            Some(e) => (e.cycles.clone(), e.valid),
            None => (HashSet::new(), false),
        }
    };

    let need_closure = (!merged.is_empty() || (!was_valid && completed)) && !seeds.is_empty();
    let closure = if need_closure {
        deps.and_then(|d| d.edit_closure_limited(seeds, 16_384))
    } else {
        None
    };

    if !merged.is_empty() {
        for &seed in seeds {
            merged.remove(&seed);
        }
        if let Some(ref c) = closure {
            for k in c {
                merged.remove(k);
            }
        }
        merged.retain(|&(si, r, c)| {
            wb.sheets
                .get(si)
                .and_then(|s| s.get_view(r, c))
                .is_some_and(|v| v.formula().is_some())
        });
    }

    for key in new_cycles {
        if key.0 < wb.sheets.len() {
            merged.insert(key);
        }
    }

    let valid = if wb.calc_pending {
        false
    } else if was_valid {
        true
    } else if completed {
        let total_formulas: usize = wb.sheets.iter().map(|s| s.formula_count()).sum();
        if total_formulas == 0 {
            true
        } else if total_formulas <= 1_024 {
            let mut covered: HashSet<(usize, u32, u32)> = seeds.iter().copied().collect();
            if let Some(c) = closure {
                covered.extend(c);
            }
            wb.sheets.iter().enumerate().all(|(si, sh)| {
                sh.formula_cells()
                    .all(|(pos, _)| covered.contains(&(si, pos.row, pos.col)))
            })
        } else {
            false
        }
    } else {
        false
    };

    let entry = RuntimeCycleEntry {
        doc_uid,
        primary_sheet_id,
        fingerprint: RuntimeCycleFingerprint::capture(wb),
        cycles: merged,
        valid,
        rev: next_runtime_cycle_rev(),
    };
    let mut store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
    upsert_runtime_entry(&mut store, entry);
}

pub(crate) fn stage_bg_worker_cycles(
    uid: u64,
    epoch: u64,
    doc_gen: u64,
    is_full: bool,
    seeds: Vec<(usize, u32, u32)>,
    cycles: HashSet<(usize, u32, u32)>,
) {
    let mut store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
    store
        .bg_staged
        .retain(|s| !(s.uid == uid && s.epoch == epoch && s.doc_gen == doc_gen));
    store.bg_staged.push_back(StagedBgCycles {
        uid,
        epoch,
        doc_gen,
        is_full,
        seeds,
        cycles,
    });
    while store.bg_staged.len() > RUNTIME_CYCLE_CAP {
        store.bg_staged.pop_front();
    }
}

pub(crate) fn take_staged_bg_worker_cycles(
    uid: u64,
    epoch: u64,
    doc_gen: u64,
) -> Option<(bool, Vec<(usize, u32, u32)>, HashSet<(usize, u32, u32)>)> {
    let mut store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
    let pos = store
        .bg_staged
        .iter()
        .rposition(|s| s.uid == uid && s.epoch == epoch && s.doc_gen == doc_gen)?;
    let item = store.bg_staged.remove(pos)?;
    Some((item.is_full, item.seeds, item.cycles))
}

pub(crate) fn stage_workbook_calc_cycles(
    wb: &Workbook,
    is_full: bool,
    single_sheet: Option<usize>,
    dirty_seeds: Vec<(usize, u32, u32)>,
    cycles: HashSet<(usize, u32, u32)>,
) {
    let key = wb_calc_key(wb);
    let mut store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
    store.wb_staged.retain(|s| s.key != key);
    store.wb_staged.push_back(StagedWorkbookCycles {
        key,
        is_full,
        single_sheet,
        dirty_seeds,
        cycles,
    });
    while store.wb_staged.len() > RUNTIME_CYCLE_CAP {
        store.wb_staged.pop_front();
    }
}

pub(crate) fn take_staged_workbook_calc_cycles(
    wb: &Workbook,
) -> Option<(bool, Option<usize>, Vec<(usize, u32, u32)>, HashSet<(usize, u32, u32)>)> {
    let key = wb_calc_key(wb);
    let mut store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
    let pos = store.wb_staged.iter().rposition(|s| s.key == key)?;
    let item = store.wb_staged.remove(pos)?;
    Some((item.is_full, item.single_sheet, item.dirty_seeds, item.cycles))
}

pub(crate) fn adopt_workbook_calc_cycles(
    live_wb: &Workbook,
    staged: (bool, Option<usize>, Vec<(usize, u32, u32)>, HashSet<(usize, u32, u32)>),
) {
    let (is_full, single_sheet, dirty_seeds, cycles) = staged;
    if is_full {
        record_runtime_cycles_full(None, live_wb, cycles);
    } else if let Some(si) = single_sheet {
        record_runtime_cycles_sheet(None, live_wb, si, cycles);
    } else {
        record_runtime_cycles_incremental(None, live_wb, None, &dirty_seeds, !live_wb.calc_pending, cycles);
    }
}

pub(crate) fn forget_runtime_cycles_for_doc(doc_uid: u64) {
    let mut store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
    store.query = None;
    store.entries.retain(|e| e.doc_uid != Some(doc_uid));
    store.bg_staged.retain(|s| s.uid != doc_uid);
}

#[inline]
fn wb_recalc_revs_match(wb: &Workbook) -> bool {
    wb.recalc_cell_revs.len() == wb.sheets.len()
        && wb
            .sheets
            .iter()
            .zip(&wb.recalc_cell_revs)
            .all(|(s, &(cells, _))| s.cell_revision() == cells)
}

fn query_runtime_cycles(
    doc_uid: u64,
    document_generation: (u64, u64),
    wb: &Workbook,
) -> Option<RuntimeCycles> {
    {
        let store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(q) = store.query.as_ref()
            && q.matches(doc_uid, document_generation, wb)
        {
            return q.answer.clone();
        }
    }
    let answer = compute_runtime_cycles(doc_uid, wb);
    let query = RuntimeCycleQuery {
        doc_uid,
        document_generation,
        coord_epoch: wb.coord_epoch(),
        core: RuntimeCycleQuery::core_state(wb),
        sheets: wb_calc_key(wb),
        answer: answer.clone(),
    };
    runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner()).query = Some(query);
    answer
}

fn core_runtime_cycles(wb: &Workbook, complete: bool) -> RuntimeCycles {
    let mut all: Vec<(usize, u32, u32)> = wb
        .runtime_cycle_cells
        .iter()
        .copied()
        .filter(|&(si, r, c)| {
            wb.sheets.get(si).is_some_and(|s| complete || s.formula_of(r, c).is_some())
        })
        .collect();
    all.sort_unstable();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    wb.coord_epoch().hash(&mut h);
    all.hash(&mut h);
    // Tag high bit so core-backed revision hashes never collide with monotonic store revs.
    RuntimeCycles { rev: h.finish() | (1u64 << 63), cells: Arc::new(all), complete }
}

/// Look up the authoritative runtime cycle snapshot for `(doc_uid, wb)` when valid and fresh.
/// Prefers `Workbook::runtime_cycle_cells` directly whenever `wb.runtime_cycle_cells_valid`
/// and sheet revisions match the last recalculation; falls back to the app runtime-cycle store
/// (e.g. for literal-only edits or 0-formula workbooks) and returns `None` on uncalculated edits
/// so callers fall back to static `find_cycles_cancellable`. After a partial calculation the cycles
/// it met are returned with `complete == false`, to be combined with the static scan.
fn compute_runtime_cycles(doc_uid: u64, wb: &Workbook) -> Option<RuntimeCycles> {
    #[cfg(test)]
    RUNTIME_CYCLE_COMPUTES.with(|n| n.set(n.get() + 1));
    if wb.runtime_cycle_cells_valid && !wb.calc_pending && wb_recalc_revs_match(wb) {
        let primary_sheet_id = wb_primary_sheet_id(wb);
        let stale_meta = {
            let store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
            store
                .entries
                .iter()
                .rev()
                .find(|e| {
                    (doc_uid != 0 && e.doc_uid == Some(doc_uid))
                        || (e.doc_uid.is_none()
                            && primary_sheet_id != 0
                            && e.primary_sheet_id == primary_sheet_id)
                })
                .is_some_and(|e| {
                    e.fingerprint.coord_epoch == wb.coord_epoch()
                        && e.fingerprint.sheets.len() == wb.sheets.len()
                        && e.fingerprint
                            .sheets
                            .iter()
                            .zip(&wb.sheets)
                            .all(|((sid, ver), sh)| *sid == sh.identity && ver == sh.cell_version())
                        && !e.fingerprint.matches(wb)
                })
        };
        if !stale_meta {
            return Some(core_runtime_cycles(wb, true));
        }
    }
    {
        let store = runtime_cycle_store().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = store.entries.iter().rev().find(|e| {
            e.valid
                && (e.doc_uid.is_none() || e.doc_uid == Some(doc_uid))
                && e.fingerprint.matches(wb)
        }) {
            let mut all: Vec<(usize, u32, u32)> = entry
                .cycles
                .iter()
                .copied()
                .filter(|&(si, _, _)| si < wb.sheets.len())
                .collect();
            all.sort_unstable();
            return Some(RuntimeCycles { rev: entry.rev, cells: Arc::new(all), complete: true });
        }
    }
    if !wb.runtime_cycle_cells_valid && !wb.calc_pending && !wb.runtime_cycle_cells.is_empty() {
        let partial = core_runtime_cycles(wb, false);
        return (!partial.cells.is_empty()).then_some(partial);
    }
    None
}

/// Resolve the circular-reference target for the status bar:
/// `(target_sheet_idx, (row, col), total_cycle_count)`.
///
/// Prefers authoritative runtime cycle cells whenever the workbook has been calculated and
/// manual calculation is not pending; falls back to `cached_sheet_cycles` (from static
/// `find_cycles_cancellable`) only when manual-calc is pending or the workbook is uncalculated.
pub(crate) fn status_bar_cycle_target(
    doc_uid: u64,
    document_generation: (u64, u64),
    wb: &Workbook,
    active_sheet_idx: usize,
    cached_sheet_cycles: &[(u32, u32)],
    manual_calc: bool,
    recalc_pending: bool,
) -> Option<(usize, (u32, u32), usize)> {
    let runtime_active = !(manual_calc && wb.calc_pending) && !wb.calc_pending && !recalc_pending;
    let runtime = runtime_active
        .then(|| query_runtime_cycles(doc_uid, document_generation, wb))
        .flatten();
    let static_cells = match &runtime {
        Some(r) if r.complete => &[][..],
        _ => cached_sheet_cycles,
    };
    let Some(runtime) = runtime else {
        return static_cells.first().map(|&c0| (active_sheet_idx, c0, static_cells.len()));
    };
    let on_active = runtime.on_sheet(active_sheet_idx);
    let total = runtime.cells.len()
        + static_cells
            .iter()
            .filter(|&&(r, c)| on_active.binary_search(&(active_sheet_idx, r, c)).is_err())
            .count();
    let active_first = on_active
        .first()
        .map(|&(_, r, c)| (r, c))
        .into_iter()
        .chain(static_cells.first().copied())
        .min();
    if let Some(c0) = active_first {
        return Some((active_sheet_idx, c0, total));
    }
    // Prefer a visible sheet when jumping from another tab, otherwise fall back to the first cell.
    let target = runtime
        .cells
        .iter()
        .find(|&&(si, _, _)| wb.sheets.get(si).is_some_and(|s| !s.hidden))
        .or_else(|| runtime.cells.first())?;
    Some((target.0, (target.1, target.2), total))
}

#[derive(Clone, PartialEq)]
struct SheetCells {
    gate: crate::bg_gate::CoordGate,
    cells: CellVersion,
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::{Cell, Value};

    fn settle(app: &mut SheetApp, ctx: &egui::Context) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.refresh_diagnostics(ctx);
            if app
                .caches.diagnostics
                .worker
                .as_ref()
                .is_none_or(|w| w.active.is_none())
                && app.caches.diagnostics.pending.is_none()
            {
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "diagnostics did not finish"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn background_whitespace_marks_follow_rules_and_spill_ownership() {
        let _env = crate::test_env::TestEnv::new("background-whitespace-rules");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.ec.background = true;
        app.app.ec.rules = ErrorCheckRules { whitespace: true, ..ErrorCheckRules::NONE };
        for r in 0..500 {
            let value = if r < 2 { Value::text(" 123") } else { Value::Number(1.0) };
            app.wb.sheets[0].set(r, 0, Cell { value, formula: None });
        }
        app.wb.sheets[0].spilled.insert(sheetcore::CellRef::new(0, 0));
        settle(&mut app, &ctx);
        assert_eq!(app.caches.error_marks, HashSet::from([(1, 0)]));

        // Replace the spill owner at the same set size, with no value or style change.
        let tails = &mut app.wb.sheets[0].spilled;
        tails.remove(&sheetcore::CellRef::new(0, 0));
        tails.insert(sheetcore::CellRef::new(1, 0));
        settle(&mut app, &ctx);
        assert_eq!(app.caches.error_marks, HashSet::from([(0, 0)]));

        app.app.ec.rules.whitespace = false;
        app.refresh_diagnostics(&ctx);
        assert!(app.caches.error_marks.is_empty());
        settle(&mut app, &ctx);
        assert!(app.caches.error_marks.is_empty());

        app.app.ec.rules.number_as_text = true;
        settle(&mut app, &ctx);
        assert_eq!(app.caches.error_marks, HashSet::from([(0, 0)]));
    }

    #[test]
    fn prepared_open_workers_stay_idle_then_serve_the_first_document() {
        let env = crate::test_env::TestEnv::new("glow-open-workers");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.prepare_glow_open_workers(&ctx);
        assert!(!app.caches.diagnostics.is_busy());
        assert!(app.caches.diagnostics.worker.is_some());
        let writer = app.app.revision_writer.handle.as_ref().unwrap().thread().id();
        let monitor = app.app.session_monitor.as_ref().unwrap();
        assert!(monitor.last_cfg.path.is_none());
        app.prepare_glow_open_workers(&ctx);

        let path = env.path("first.xlsx");
        app.wb.path = Some(path.clone());
        app.tick_session_monitor(&ctx);
        let monitor = app.app.session_monitor.as_ref().unwrap();
        assert_eq!(monitor.last_cfg.path.as_ref(), Some(&path));
        assert_eq!(monitor.last_cfg.doc_uid, app.doc_uid);
        app.record_revision("first edit", &[]);
        app.app.revision_writer.flush();
        assert_eq!(writer, app.app.revision_writer.handle.as_ref().unwrap().thread().id());
        assert_eq!(sheetcore::revision::load_audit(&path, 500).len(), 1);

        for row in 0..1_000 {
            let value = if row == 3 { Value::Text("123".into()) } else { Value::Number(1.0) };
            app.wb.sheets[0].set(row, 0, Cell { value, formula: None });
        }
        app.app.ec.background = true;
        app.app.ec.rules.number_as_text = true;
        settle(&mut app, &ctx);
        assert!(app.caches.error_marks.contains(&(3, 0)));
    }

    #[test]
    fn delayed_marks_and_cycles_cannot_replace_new_inputs_or_a_new_sheet() {
        let _env = crate::test_env::TestEnv::new("delayed-diagnostic-results");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(Sheet::new("Small"));
        let number = || Cell {
            value: Value::Number(8.0),
            formula: None,
        };
        for r in 0..2_000 {
            app.wb.sheets[0].set(r, 0, number());
        }
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=Target".into()),
            },
        );
        app.wb.names.push(("Target".into(), None, "A1".into()));
        let mut style = app.wb.styles.get(0).clone();
        style.format = "@".into();
        let id = app.wb.styles.intern(style);
        app.wb.sheets[0].set_style(2, 0, id);
        app.app.ec.background = true;
        app.app.ec.rules.number_as_text = true;
        for switch_sheet in [false, true] {
            app.refresh_diagnostics(&ctx);
            let worker = app.caches.diagnostics.worker.as_mut().unwrap();
            let (deliver, temporary) = mpsc::channel();
            let original = std::mem::replace(&mut worker.outputs, temporary);
            let old = original
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert_eq!(old.cycles, [(0, 0)]);
            assert!(old.marks.contains(&(2, 0)));
            app.wb.sheets[1].set(3, 0, number());
            app.doc_gen += 1;
            app.refresh_diagnostics(&ctx);
            assert!(
                !app.caches.diagnostics
                    .worker
                    .as_ref()
                    .unwrap()
                    .active
                    .as_ref()
                    .unwrap()
                    .1
                    .load(Ordering::Relaxed)
            );
            if switch_sheet {
                app.sheet_idx = 1;
                app.wb.sheets[1].set_style(3, 0, id);
                app.refresh_diagnostics(&ctx); // Small-sheet diagnostics are immediate.
                assert!(app.caches.error_marks.contains(&(3, 0)));
            } else {
                app.wb.names[0].2 = "A2".into();
                app.wb.sheets[0].ignored_errors.insert((2, 0));
                app.doc_gen += 1;
            }
            deliver.send(old).unwrap();
            app.refresh_diagnostics(&ctx);
            assert!(!app.caches.error_marks.contains(&(2, 0)));
            assert!(app.caches.cycles.is_empty());
            if switch_sheet {
                assert!(app.caches.error_marks.contains(&(3, 0)));
            }
            app.caches.diagnostics.worker.as_mut().unwrap().outputs = original;
            settle(&mut app, &ctx);
            if !switch_sheet {
                app.wb.names[0].2 = "A1".into();
                app.wb.sheets[0].ignored_errors.clear();
                app.doc_gen += 1;
            }
        }
    }

    #[test]
    fn diagnostics_ignore_other_sheet_edits_and_follow_name_and_mark_inputs() {
        let _env = crate::test_env::TestEnv::new("scoped-diagnostics");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(Sheet::new("Other"));
        for i in 0..1_600 {
            app.wb.sheets[0].set(
                i,
                0,
                Cell {
                    value: Value::Number(8.0),
                    formula: None,
                },
            );
        }
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: Some("=Target".into()),
            },
        );
        app.wb.names.push(("Target".into(), None, "A1".into()));
        app.app.ec.background = true;
        app.app.ec.rules.number_as_text = true;
        settle(&mut app, &ctx);
        assert_eq!(app.caches.cycles, [(0, 0)]);
        app.wb.sheets[1].set(
            0,
            0,
            Cell {
                value: Value::Number(9.0),
                formula: None,
            },
        );
        app.tasks.last_edit = Some(std::time::Instant::now());
        app.doc_gen += 1;
        settle(&mut app, &ctx);
        assert!(app.caches.diagnostics.pending.is_none());
        assert_eq!(
            app.caches.diagnostics.seen.as_ref().unwrap().document_generation.0,
            app.doc_gen
        );
        app.wb.names[0].2 = "A2".into();
        app.doc_gen += 1;
        app.refresh_diagnostics(&ctx);
        assert!(app.caches.diagnostics.pending.is_some());
        app.tasks.last_edit = None;
        settle(&mut app, &ctx);
        assert!(app.caches.cycles.is_empty());
        let mut style = app.wb.styles.get(0).clone();
        style.format = "@".into();
        let style = app.wb.styles.intern(style);
        app.wb.sheets[0].set_style(2, 0, style);
        settle(&mut app, &ctx);
        assert!(app.caches.error_marks.contains(&(2, 0)));
        app.wb.sheets[0].ignored_errors.insert((2, 0));
        settle(&mut app, &ctx);
        assert!(!app.caches.error_marks.contains(&(2, 0)));
    }

    #[test]
    fn phase5_bg_gate_diagnostic_cache_invalidates_on_coord_epoch_and_keeps_other_sheet_edit() {
        use sheetcore::structural::{Structural, apply_structural_wb};

        let _env = crate::test_env::TestEnv::new("phase5-bg-gate-diagnostics");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(Sheet::new("Other"));
        for r in 0..1_600u32 {
            app.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(8.0),
                    formula: None,
                },
            );
        }
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: Some("=Target".into()),
            },
        );
        app.wb.names.push(("Target".into(), None, "A1".into()));
        let mut style = app.wb.styles.get(0).clone();
        style.format = "@".into();
        let text_sid = app.wb.styles.intern(style);
        app.wb.sheets[0].set_style(2, 0, text_sid);
        app.app.ec.background = true;
        app.app.ec.rules.number_as_text = true;

        settle(&mut app, &ctx);
        assert_eq!(app.caches.cycles, [(0, 0)]);
        assert!(app.caches.error_marks.contains(&(2, 0)));

        // Ordinary non-coordinate edit on sheet 1 must NOT invalidate sheet-0 cached diagnostics.
        app.wb.sheets[1].set(
            5,
            5,
            Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        app.doc_gen += 1;
        app.refresh_diagnostics(&ctx);
        assert_eq!(app.caches.cycles, [(0, 0)]);
        assert!(app.caches.error_marks.contains(&(2, 0)));
        assert!(app.caches.diagnostics.pending.is_none());

        // Trigger a background worker scan, hold its output, then advance wb.coord_epoch() on sheet 1.
        app.wb.sheets[0].set(
            3,
            0,
            Cell {
                value: Value::Number(12.0),
                formula: None,
            },
        );
        app.doc_gen += 1;
        app.refresh_diagnostics(&ctx);
        let worker = app.caches.diagnostics.worker.as_mut().unwrap();
        let (deliver, temporary) = mpsc::channel();
        let original = std::mem::replace(&mut worker.outputs, temporary);
        let stale_out = original
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(stale_out.cycles, [(0, 0)]);
        assert!(stale_out.marks.contains(&(2, 0)));

        apply_structural_wb(&mut app.wb, 1, &Structural::InsertRows { at: 0, n: 1 });
        deliver.send(stale_out).unwrap();
        app.refresh_diagnostics(&ctx);
        // Stale cache retired immediately AND stale worker result from the old coord_epoch rejected!
        assert!(app.caches.cycles.is_empty());
        assert!(app.caches.error_marks.is_empty());

        // Restoring worker outputs and settling recomputes fresh diagnostics at the new coord_epoch.
        app.caches.diagnostics.worker.as_mut().unwrap().outputs = original;
        settle(&mut app, &ctx);
        assert_eq!(app.caches.cycles, [(0, 0)]);
        assert!(app.caches.error_marks.contains(&(2, 0)));
        assert_eq!(
            app.caches.diagnostics.marks.as_ref().unwrap().source.gate.coord_epoch,
            app.wb.coord_epoch()
        );
    }

    #[test]
    fn diagnostic_lru_reuses_sheet_cache_across_switches_and_runs_formulas_async() {
        let _env = crate::test_env::TestEnv::new("diagnostic-lru-sheet-switch");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(Sheet::new("Sheet2"));
        // Even a small sheet with a formula must scan asynchronously so UI never runs find_cycles inline.
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=A1".into()),
            },
        );
        app.app.ec.background = true;
        app.app.ec.rules.number_as_text = true;

        app.refresh_diagnostics(&ctx);
        assert!(
            app.caches.diagnostics.worker.as_ref().is_some_and(|w| w.active.is_some()),
            "formula sheet must run diagnostics asynchronously"
        );
        settle(&mut app, &ctx);
        assert_eq!(app.caches.cycles, [(0, 0)]);

        // Switch to Sheet2 (plain small sheet -> immediate), stashing Sheet0 into LRU.
        app.sheet_idx = 1;
        app.wb.sheets[1].set(
            1,
            0,
            Cell {
                value: Value::Number(5.0),
                formula: None,
            },
        );
        app.refresh_diagnostics(&ctx);
        assert!(app.caches.cycles.is_empty());
        assert_eq!(app.caches.diagnostics.lru.len(), 1);

        // Switch back to Sheet0: must restore directly from LRU with ZERO worker scan!
        app.sheet_idx = 0;
        app.refresh_diagnostics(&ctx);
        assert_eq!(app.caches.cycles, [(0, 0)]);
        assert!(
            app.caches.diagnostics.worker.as_ref().is_none_or(|w| w.active.is_none()),
            "returning to cached sheet must hit LRU in O(1) without spawning a background scan"
        );
    }

    #[test]
    fn doc_switch_preserves_worker_and_restores_verified_lru_while_rejecting_edits() {
        use sheetcore::structural::{Structural, apply_structural_wb};

        let _env = crate::test_env::TestEnv::new("diag-doc-switch-lru");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.ec.background = true;
        app.app.ec.rules.number_as_text = true;

        // Tab 0: >1,000 cells + formula cycle + text-formatted number mark.
        for r in 0..1_200u32 {
            app.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(8.0),
                    formula: None,
                },
            );
        }
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=A1".into()),
            },
        );
        let mut txt_style = app.wb.styles.get(0).clone();
        txt_style.format = "@".into();
        let txt_sid = app.wb.styles.intern(txt_style);
        app.wb.sheets[0].set_style(2, 0, txt_sid);

        settle(&mut app, &ctx);
        assert!(app.caches.error_marks.contains(&(2, 0)));
        assert_eq!(app.caches.cycles, [(0, 0)]);
        let rev_tab0 = app.caches.error_marks_rev;
        assert_ne!(rev_tab0, 0);
        assert!(app.caches.diagnostics.worker.is_some());

        // Open Tab 1 (parks Tab 0 and calls `invalidate_on_doc_switch`).
        app.create_from_template(0);
        assert_eq!(app.workspace.tabs.len(), 2);
        assert!(app.caches.error_marks.is_empty(), "active error_marks cleared on doc switch");
        assert!(app.caches.cycles.is_empty(), "active cycles cleared on doc switch");
        assert!(
            app.caches.diagnostics.worker.is_some(),
            "doc switch must keep diagnostic worker thread alive instead of respawning"
        );
        assert_eq!(
            app.caches.diagnostics.lru.len(),
            1,
            "Tab 0 verified diagnostics must be stashed in bounded LRU on doc switch"
        );

        // Populate Tab 1 with >1,000 plain cells (no formulas) + one text-stored number:
        // formula-less cycles must settle immediately with `no_formulas == true`.
        for r in 0..1_200u32 {
            app.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(1.0),
                    formula: None,
                },
            );
        }
        app.wb.sheets[0].set(
            4,
            0,
            Cell {
                value: Value::Text("42".into()),
                formula: None,
            },
        );
        app.refresh_diagnostics(&ctx);
        assert!(
            app.caches.diagnostics.cycles.as_ref().is_some_and(|c| c.no_formulas),
            "formula-less sheet must settle cycles immediately without cloning names/tables"
        );
        settle(&mut app, &ctx);
        assert!(app.caches.error_marks.contains(&(4, 0)));
        assert!(app.caches.cycles.is_empty());

        // Switch back to Tab 0: must restore marks, cycles, and exact `error_marks_rev` in O(1)
        // with zero background scan!
        app.switch_tab(0);
        assert!(app.caches.error_marks.is_empty());
        assert!(app.caches.cycles.is_empty());
        assert!(app.caches.diagnostics.worker.is_some());
        app.refresh_diagnostics(&ctx);
        assert!(app.caches.error_marks.contains(&(2, 0)));
        assert_eq!(app.caches.cycles, [(0, 0)]);
        assert_eq!(
            app.caches.error_marks_rev, rev_tab0,
            "restoring unchanged error_marks from LRU must preserve error_marks_rev for Tier-2 hits"
        );
        assert!(
            app.caches.diagnostics.worker.as_ref().is_none_or(|w| w.active.is_none()),
            "returning to unchanged tab must hit LRU in O(1) without starting a worker scan"
        );
        assert!(app.caches.diagnostics.pending.is_none());

        // Switch back to Tab 1: Tab 1 must ALSO restore in O(1)!
        app.switch_tab(1);
        app.refresh_diagnostics(&ctx);
        assert!(app.caches.error_marks.contains(&(4, 0)));
        assert!(
            app.caches.diagnostics.worker.as_ref().is_none_or(|w| w.active.is_none()),
            "Tab 1 must also restore from cross-tab LRU in O(1)"
        );

        // Mutate Tab 0 while parked (clear cycle + structural row insert bumping coord_epoch),
        // then switch back: stale LRU entry must be rejected and fresh diagnostics computed.
        if let crate::doc_session::TabSlot::Parked(doc) = &mut app.workspace.tabs[0] {
            doc.core.wb.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Number(99.0),
                    formula: None,
                },
            );
            apply_structural_wb(&mut doc.core.wb, 0, &Structural::InsertRows { at: 0, n: 1 });
        } else {
            panic!("expected Tab 0 to be parked");
        }
        app.switch_tab(0);
        app.refresh_diagnostics(&ctx);
        assert!(
            app.caches.cycles.is_empty(),
            "stale stashed cycles must be rejected when parked tab mutated"
        );
        settle(&mut app, &ctx);
        assert!(app.caches.cycles.is_empty());
        assert!(
            !app.caches.error_marks.contains(&(2, 0)) && app.caches.error_marks.contains(&(3, 0)),
            "fresh scan after structural row insert must track shifted mark position (3, 0)"
        );
    }

    #[test]
    fn runtime_cycles_report_cross_sheet_avoid_untaken_if_false_positive_and_clear_on_break() {
        let _env = crate::test_env::TestEnv::new("runtime-cycles-h17");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].name = "Sheet1".into();
        app.wb.sheets.push(Sheet::new("Sheet2"));
        app.app.ec.background = false;

        // 1) Untaken branch `=IF(FALSE, A1, 1)` authored and recalculated via `fast_recalc_cells`:
        //    static `find_cycles` would false-positive, but runtime cycles must report NO cycle!
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=IF(FALSE, A1, 1)".into()),
            },
        );
        app.fast_recalc_cells(&[(0, 0, 0)]);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(1.0));
        settle(&mut app, &ctx);
        assert!(
            app.caches.cycles.is_empty(),
            "=IF(FALSE, A1, 1) must NOT falsely report a circular reference"
        );
        assert!(
            status_bar_cycle_target(
                app.doc_uid,
                (app.doc_gen, app.workspace.wb_epoch),
                &app.wb,
                0,
                &app.caches.cycles,
                app.doc.calc.manual_calc,
                app.tasks.recalc_pending(),
            )
            .is_none(),
            "status bar must NOT show circular reference for untaken =IF(FALSE, A1, 1)"
        );

        // 2) Cross-sheet cycle: Sheet1!A1 = =Sheet2!A1, Sheet2!A1 = =Sheet1!A1.
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=Sheet2!A1".into()),
            },
        );
        app.wb.sheets[1].set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=Sheet1!A1".into()),
            },
        );
        app.recalc_all_and_deps_adaptive();
        app.sheet_idx = 0;
        app.refresh_diagnostics(&ctx);
        assert!(
            status_bar_cycle_target(
                app.doc_uid,
                (app.doc_gen, app.workspace.wb_epoch),
                &app.wb,
                0,
                &app.caches.cycles,
                app.doc.calc.manual_calc,
                app.tasks.recalc_pending(),
            )
            .is_some(),
            "cross-sheet cycle must appear in status bar while viewing Sheet1"
        );
        // Switching to Sheet2 must ALSO show the cross-sheet cycle in status bar!
        app.sheet_idx = 1;
        app.refresh_diagnostics(&ctx);
        assert!(
            status_bar_cycle_target(
                app.doc_uid,
                (app.doc_gen, app.workspace.wb_epoch),
                &app.wb,
                1,
                &app.caches.cycles,
                app.doc.calc.manual_calc,
                app.tasks.recalc_pending(),
            )
            .is_some(),
            "cross-sheet cycle must appear in status bar while viewing Sheet2"
        );
        // At least one of the two sheets must have the runtime cycle cell in `caches.cycles`.
        app.sheet_idx = 0;
        app.refresh_diagnostics(&ctx);
        let sheet0_cycles = app.caches.cycles.clone();
        app.sheet_idx = 1;
        app.refresh_diagnostics(&ctx);
        let sheet1_cycles = app.caches.cycles.clone();
        assert!(
            sheet0_cycles.contains(&(0, 0)) || sheet1_cycles.contains(&(0, 0)),
            "cross-sheet cycle must populate diagnostic cycle list: s0={sheet0_cycles:?} s1={sheet1_cycles:?}"
        );

        // 3) Unrelated edit must NOT prematurely erase the active cycle.
        app.wb.sheets[0].set(
            5,
            0,
            Cell {
                value: Value::Number(123.0),
                formula: None,
            },
        );
        app.fast_recalc_cells(&[(0, 5, 0)]);
        assert!(
            status_bar_cycle_target(
                app.doc_uid,
                (app.doc_gen, app.workspace.wb_epoch),
                &app.wb,
                0,
                &app.caches.cycles,
                app.doc.calc.manual_calc,
                app.tasks.recalc_pending(),
            )
            .is_some(),
            "unrelated literal edit must preserve active cross-sheet cycle indicator"
        );

        // 4) Break the cycle (`Sheet2!A1 = 42` via `fast_recalc_cells`) -> indicator clears immediately!
        app.wb.sheets[1].set(
            0,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );
        app.fast_recalc_cells(&[(1, 0, 0)]);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(42.0));
        app.sheet_idx = 0;
        app.refresh_diagnostics(&ctx);
        assert!(
            app.caches.cycles.is_empty(),
            "breaking cross-sheet cycle must clear caches.cycles"
        );
        assert!(
            status_bar_cycle_target(
                app.doc_uid,
                (app.doc_gen, app.workspace.wb_epoch),
                &app.wb,
                0,
                &app.caches.cycles,
                app.doc.calc.manual_calc,
                app.tasks.recalc_pending(),
            )
            .is_none(),
            "breaking cross-sheet cycle must clear status bar indicator"
        );

        // 5) Manual calc pending falls back to static `find_cycles_cancellable`.
        app.doc.calc.manual_calc = true;
        app.wb.calc_manual = true;
        app.wb.sheets[0].set(
            2,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=A3".into()),
            },
        );
        app.fast_recalc_cells(&[(0, 2, 0)]);
        assert!(app.wb.calc_pending, "manual edit must mark calc_pending");
        settle(&mut app, &ctx);
        assert_eq!(
            app.caches.cycles,
            vec![(2, 0)],
            "manual-calc pending must fall back to static cycle detection"
        );
    }

    fn formula(text: &str) -> Cell {
        Cell { value: Value::Empty, formula: Some(text.into()) }
    }

    fn cycle_target(app: &SheetApp) -> Option<(usize, (u32, u32), usize)> {
        status_bar_cycle_target(
            app.doc_uid,
            (app.doc_gen, app.workspace.wb_epoch),
            &app.wb,
            app.sheet_idx,
            &app.caches.cycles,
            app.doc.calc.manual_calc,
            app.tasks.recalc_pending(),
        )
    }

    /// A workbook opened from trusted caches: formulas have values, but nothing was calculated.
    fn opened_from_caches() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Sheet2"));
        for r in 0..5u32 {
            wb.sheets[0].set(
                r,
                5,
                Cell { value: Value::Number(f64::from(r) + 1.0), formula: Some(format!("={r}+1").into()) },
            );
        }
        wb
    }

    #[test]
    fn cross_sheet_cycle_entered_after_a_cached_open_reaches_the_status_bar() {
        let _env = crate::test_env::TestEnv::new("cycle-after-cached-open");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.ec.background = false;
        app.wb = opened_from_caches();
        let name = app.wb.sheets[0].name.clone();
        app.doc.calc.deps = Arc::new(sheetcore::formula::deps::Deps::build_with_cached_baseline(&app.wb, true));
        app.doc.calc.deps_built = true;
        app.doc_gen += 1;
        settle(&mut app, &ctx);
        assert_eq!(cycle_target(&app), None);

        app.wb.sheets[0].set(0, 0, formula("=Sheet2!A1"));
        app.doc_gen += 1;
        app.fast_recalc_cells(&[(0, 0, 0)]);
        app.wb.sheets[1].set(0, 0, formula(&format!("='{name}'!A1")));
        app.doc_gen += 1;
        app.fast_recalc_cells(&[(1, 0, 0)]);
        assert!(!app.wb.runtime_cycle_cells_valid, "only part of the workbook was calculated");
        assert_eq!(cycle_target(&app), Some((0, (0, 0), 2)));

        app.wb.sheets[1].set(0, 0, Cell { value: Value::Number(3.0), formula: None });
        app.doc_gen += 1;
        app.fast_recalc_cells(&[(1, 0, 0)]);
        settle(&mut app, &ctx);
        assert_eq!(cycle_target(&app), None);
    }

    #[test]
    fn background_scan_follows_cycles_through_other_sheets() {
        let _env = crate::test_env::TestEnv::new("cycle-scan-other-sheets");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.ec.background = false;
        app.wb = opened_from_caches();
        let name = app.wb.sheets[0].name.clone();
        app.wb.sheets[0].set(0, 0, formula("=Sheet2!A1"));
        app.doc_gen += 1;
        settle(&mut app, &ctx);
        assert!(app.caches.cycles.is_empty());

        // The active sheet does not change here; only the other sheet closes the cycle.
        app.wb.sheets[1].set(0, 0, formula(&format!("='{name}'!A1")));
        app.doc_gen += 1;
        settle(&mut app, &ctx);
        assert_eq!(app.caches.cycles, vec![(0, 0)]);

        app.wb.sheets[1].set(0, 0, Cell { value: Value::Number(3.0), formula: None });
        app.doc_gen += 1;
        settle(&mut app, &ctx);
        assert!(app.caches.cycles.is_empty());
    }

    #[test]
    fn idle_frames_reuse_the_runtime_cycle_answer() {
        let _env = crate::test_env::TestEnv::new("cycle-idle-frames");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.ec.background = false;
        app.wb.sheets[0].set(0, 0, formula("=B1"));
        app.wb.sheets[0].set(0, 1, formula("=A1"));
        app.wb.names.push(("Kept".into(), None, "A1".into()));
        app.recalc_all_and_deps_adaptive();
        app.doc_gen += 1;
        app.refresh_diagnostics(&ctx);
        assert_eq!(cycle_target(&app), Some((0, (0, 0), 2)));

        // Other tests share the store, so allow a rare miss caused by a concurrent write.
        let before = RUNTIME_CYCLE_COMPUTES.with(std::cell::Cell::get);
        for _ in 0..200 {
            app.refresh_diagnostics(&ctx);
            assert_eq!(cycle_target(&app), Some((0, (0, 0), 2)));
        }
        let computed = RUNTIME_CYCLE_COMPUTES.with(std::cell::Cell::get) - before;
        assert!(computed < 200, "{computed} full lookups in 200 idle frames");

        app.wb.sheets[0].set(0, 1, Cell { value: Value::Number(4.0), formula: None });
        app.doc_gen += 1;
        app.fast_recalc_cells(&[(0, 0, 1)]);
        app.refresh_diagnostics(&ctx);
        assert_eq!(cycle_target(&app), None);
    }

    #[test]
    fn ocr_e2e_h17_workbook_runtime_cycles_drive_ui_indicator_and_bg_adoption() {
        let _env = crate::test_env::TestEnv::new("ocr-e2e-h17-wb-runtime-cycles");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].name = "Sheet1".into();
        app.wb.sheets.push(Sheet::new("Sheet2"));
        app.app.ec.background = false;

        // 1. Direct `sheetcore::formula::recalc_all_force` (without recalc_sched staging) populates
        //    `wb.runtime_cycle_cells` with BOTH cross-sheet cycle members -> UI reads it directly!
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=Sheet2!B2+1".into()) });
        app.wb.sheets[1].set(1, 1, Cell { value: Value::Empty, formula: Some("=Sheet1!A1+1".into()) });
        sheetcore::formula::recalc_all_force(&mut app.wb);
        assert!(app.wb.runtime_cycle_cells_valid);
        assert!(app.wb.runtime_cycle_cells.contains(&(0, 0, 0)));
        assert!(app.wb.runtime_cycle_cells.contains(&(1, 1, 1)));

        app.sheet_idx = 0;
        app.refresh_diagnostics(&ctx);
        assert_eq!(app.caches.cycles, vec![(0, 0)]);
        assert_eq!(
            status_bar_cycle_target(
                app.doc_uid,
                (app.doc_gen, app.workspace.wb_epoch),
                &app.wb,
                0,
                &app.caches.cycles,
                app.doc.calc.manual_calc,
                app.tasks.recalc_pending(),
            ),
            Some((0, (0, 0), 2)),
            "status bar on Sheet1 must show A1 and total count 2 across sheets"
        );
        app.sheet_idx = 1;
        app.refresh_diagnostics(&ctx);
        assert_eq!(app.caches.cycles, vec![(1, 1)]);
        assert_eq!(
            status_bar_cycle_target(
                app.doc_uid,
                (app.doc_gen, app.workspace.wb_epoch),
                &app.wb,
                1,
                &app.caches.cycles,
                app.doc.calc.manual_calc,
                app.tasks.recalc_pending(),
            ),
            Some((1, (1, 1), 2)),
            "status bar on Sheet2 must show B2 and total count 2 across sheets"
        );

        // 2. Background `CalculatedSnapshot` adoption (`apply_with_deps_and_edits`) adopts
        //    `wb.runtime_cycle_cells` cleanly when a cycle is broken in the background worker!
        app.wb.sheets[1].set(1, 1, Cell { value: Value::Number(10.0), formula: None });
        let revs: Vec<u64> = app.wb.sheets.iter().map(|s| s.cell_revision()).collect();
        let mut bg_wb = app.wb.clone_for_bg_recalc();
        sheetcore::formula::recalc_all_force(&mut bg_wb);
        assert!(bg_wb.runtime_cycle_cells.is_empty());
        let snap = crate::document_tasks::CalculatedSnapshot {
            revisions: revs,
            workbook: Box::new(bg_wb),
        };
        let outcome = snap.apply_with_deps_and_edits(&mut app.wb, None, &[]);
        assert_eq!(outcome, crate::document_tasks::ApplyOutcome::FullySynced);
        assert!(app.wb.runtime_cycle_cells.is_empty());
        assert!(app.wb.runtime_cycle_cells_valid);
        app.sheet_idx = 0;
        app.refresh_diagnostics(&ctx);
        assert!(app.caches.cycles.is_empty());
        assert!(
            status_bar_cycle_target(
                app.doc_uid,
                (app.doc_gen, app.workspace.wb_epoch),
                &app.wb,
                0,
                &app.caches.cycles,
                app.doc.calc.manual_calc,
                app.tasks.recalc_pending(),
            )
            .is_none()
        );

        // 3. Stably blocked `#SPILL!` (H16 fixed-point) must NOT trigger a circular-ref alert,
        //    whereas an oscillating spill cycle (`A1==SEQUENCE(B1), B1==IF(A2>0,1,3)`) MUST!
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(3)".into()) });
        app.wb.sheets[0].set(1, 0, Cell { value: Value::Number(99.0), formula: None });
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1".into()) });
        sheetcore::formula::recalc_all_force(&mut app.wb);
        app.refresh_diagnostics(&ctx);
        assert!(app.caches.cycles.is_empty(), "stably blocked #SPILL! must not report cycle");

        app.wb.sheets[0].set(1, 0, Cell::default());
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(B1)".into()) });
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=IF(A2>0,1,3)".into()) });
        sheetcore::formula::recalc_all_force(&mut app.wb);
        app.refresh_diagnostics(&ctx);
        assert!(
            !app.caches.cycles.is_empty(),
            "oscillating spill cycle must appear in runtime UI diagnostic cycles"
        );
    }
}

#[derive(Clone)]
struct MarkExclusions {
    ignored: sheetcore::model::CellSet<(u32, u32)>,
    spilled: sheetcore::model::CellSet<sheetcore::CellRef>,
}

impl MarkExclusions {
    fn capture(sheet: &Sheet) -> Self {
        Self { ignored: sheet.ignored_errors.clone(), spilled: sheet.spilled.clone() }
    }
}

impl PartialEq for MarkExclusions {
    fn eq(&self, other: &Self) -> bool {
        self.ignored.ptr_eq(&other.ignored) && self.spilled.ptr_eq(&other.spilled)
    }
}

#[derive(PartialEq)]
struct Observed {
    source: SheetCells,
    document_generation: (u64, u64),
    styles: u64,
    mark_options: Option<ErrorCheckRules>,
    exclusions: MarkExclusions,
    runtime_cycles_rev: Option<u64>,
}

struct Marks {
    source: SheetCells,
    styles: u64,
    options: ErrorCheckRules,
    exclusions: MarkExclusions,
}

struct Cycles {
    source: SheetCells,
    no_formulas: bool,
    names: Vec<(String, Option<usize>, String)>,
    sheets: Vec<(String, Vec<Table>)>,
    /// Formula revisions of all sheets, because a cycle can run through any of them.
    formulas: Vec<u64>,
}

fn formula_revisions(wb: &Workbook) -> Vec<u64> {
    wb.sheets.iter().map(formula_revision_key).collect()
}

/// Sheets without formulas cannot take part in a cycle, so edits there keep the scan valid.
fn formula_revision_key(sheet: &Sheet) -> u64 {
    if sheet.has_formulas() { sheet.formula_revision() } else { 0 }
}

impl Cycles {
    fn matches(&self, source: &SheetCells, wb: &Workbook, sheet_idx: usize) -> bool {
        if self.source != *source {
            return false;
        }
        if self.no_formulas {
            return !wb.sheet(sheet_idx).has_formulas();
        }
        self.names == wb.names
            && self.formulas.len() == wb.sheets.len()
            && self
                .formulas
                .iter()
                .zip(&wb.sheets)
                .all(|(rev, s)| *rev == formula_revision_key(s))
            && self.sheets.len() == wb.sheets.len()
            && self
                .sheets
                .iter()
                .zip(&wb.sheets)
                .all(|((name, tables), s)| *name == s.name && *tables == s.tables)
    }
}

impl Marks {
    fn matches(&self, observed: &Observed) -> bool {
        self.source == observed.source
            && self.styles == observed.styles
            && observed.mark_options == Some(self.options)
            && self.exclusions == observed.exclusions
    }
}

const SYNC_LIMIT: usize = 256;
const DIAG_LRU_CAP: usize = 24;

#[derive(Default)]
struct Results {
    marks: HashSet<(u32, u32)>,
    marks_rev: u64,
    cycles: Vec<(u32, u32)>,
    mark_key: Option<Marks>,
    cycle_key: Option<Cycles>,
}

impl Results {
    fn belongs_to(&self, doc_uid: u64) -> bool {
        self.mark_key.as_ref().is_some_and(|key| key.source.gate.doc_uid == doc_uid)
            || self.cycle_key.as_ref().is_some_and(|key| key.source.gate.doc_uid == doc_uid)
    }
}

struct Scan {
    book: Workbook,
    sheet: usize,
    source: SheetCells,
    styles: u64,
    marks: Option<ErrorCheckRules>,
    cycles: bool,
    formulas: Vec<u64>,
    stop: Arc<AtomicBool>,
    wake: egui::Context,
}

impl Scan {
    fn run(&mut self) -> Results {
        let mut result = Results::default();
        if let Some(options) = self.marks {
            result.marks = sheetcore::errors::mark_positions_with_rules(
                &self.book, self.sheet, options, &self.stop,
            );
            result.mark_key = Some(Marks {
                source: self.source.clone(),
                styles: self.styles,
                options,
                exclusions: MarkExclusions::capture(self.book.sheet(self.sheet)),
            });
        }
        if self.cycles && !self.stop.load(Ordering::Relaxed) {
            result.cycles =
                sheetcore::errors::find_cycles_cancellable(&self.book, self.sheet, &self.stop);
            result.cycle_key = Some(Cycles {
                source: self.source.clone(),
                no_formulas: false,
                names: std::mem::take(&mut self.book.names),
                sheets: self
                    .book
                    .sheets
                    .iter_mut()
                    .map(|s| (std::mem::take(&mut s.name), std::mem::take(&mut s.tables)))
                    .collect(),
                formulas: std::mem::take(&mut self.formulas),
            });
        }
        result
    }
}

enum Task {
    Scan(Box<Scan>),
    Dispose(Results),
}

struct Worker {
    input: mpsc::Sender<Task>,
    outputs: mpsc::Receiver<Results>,
    active: Option<(SheetCells, Arc<AtomicBool>)>,
}

impl Worker {
    fn new() -> Self {
        let (input, jobs) = mpsc::channel();
        let (send, outputs) = mpsc::channel();
        crate::bg_gate::spawn_named("cellan-diagnostic-cache", move || {
            while let Ok(job) = jobs.recv() {
                match job {
                    Task::Dispose(old) => {
                        drop(old);
                        crate::recalc_sched::collect_current_thread_heap();
                    }
                    Task::Scan(mut job) => {
                        let mut out = job.run();
                        if job.stop.load(Ordering::Relaxed) {
                            out = Results::default();
                        }
                        let wake = job.wake.clone();
                        drop(job);
                        if send.send(out).is_err() {
                            break;
                        }
                        wake.request_repaint();
                    }
                }
            }
        });
        Self {
            input,
            outputs,
            active: None,
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Some((_, stop)) = &self.active {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
pub(super) struct Diagnostics {
    seen: Option<Observed>,
    marks: Option<Marks>,
    cycles: Option<Cycles>,
    /// Monotonic revision generator for distinct diagnostic mark sets so restoring an unchanged
    /// sheet's `error_marks` from LRU can restore its exact revision for Tier-2 viewport hits.
    rev_seq: u64,
    /// Per-sheet LRU cache (keyed by `sheet.identity`, bounded to `DIAG_LRU_CAP`) so switching
    /// back and forth across sheets reuses verified diagnostics in O(1) without rescanning.
    lru: Vec<(u64, Results)>,
    pending: Option<(SheetCells, std::time::Instant)>,
    worker: Option<Worker>,
}

impl Diagnostics {
    // Runtime results are workbook-scoped. Only a validated *static*
    // sheet scan can be the fallback while calculation or a new scan waits.
    // The scan checked names, tables and cross-sheet formula revisions when
    // publishing seen. Reuse that decision until the generation changes.
    pub(crate) fn current_sheet_cycles<'a>(
        &self,
        doc_uid: u64,
        generation: (u64, u64),
        wb: &Workbook,
        si: usize,
        cells: &'a [(u32, u32)],
    ) -> &'a [(u32, u32)] {
        if !cells.is_empty()
            && let (Some(key), Some(seen)) = (self.cycles.as_ref(), self.seen.as_ref())
            && seen.document_generation == generation
            && seen.source == key.source
            && key.source.gate.matches_sheet(doc_uid, wb) == Some(si)
            && &key.source.cells == wb.sheet(si).cell_version()
        {
            cells
        } else {
            &[]
        }
    }

    #[cfg(any(feature = "glow", test))]
    pub(super) fn prepare_worker(&mut self) {
        self.worker.get_or_insert_with(Worker::new);
    }

    pub(super) fn reset_marks(&mut self) {
        self.seen = None;
    }

    fn dispose_large_results(worker: Option<&Worker>, old: Results) {
        if old.marks.capacity() > SYNC_LIMIT
            || old.cycles.capacity() > SYNC_LIMIT
            || old
                .mark_key
                .as_ref()
                .is_some_and(|m| m.exclusions.ignored.len() > SYNC_LIMIT || m.exclusions.spilled.len() > SYNC_LIMIT)
            || old
                .cycle_key
                .as_ref()
                .is_some_and(|c| c.names.len() > SYNC_LIMIT)
        {
            if let Some(w) = worker {
                let _ = w.input.send(Task::Dispose(old));
            }
        }
    }

    pub(crate) fn forget_document(&mut self, doc_uid: u64) {
        forget_runtime_cycles_for_doc(doc_uid);
        let retired = self.lru.extract_if(.., |(_, result)| result.belongs_to(doc_uid));
        for (_, result) in retired {
            Self::dispose_large_results(self.worker.as_ref(), result);
        }
        // A closed tab may be the last one. Do not depend on a future UI poll to
        // drain a cancelled scan's result. Leave a different tab's worker alone.
        if let Some((source, stop)) = self.worker.as_ref().and_then(|w| w.active.as_ref())
            && source.gate.doc_uid == doc_uid
        {
            stop.store(true, Ordering::Relaxed);
            crate::recalc_sched::dispose_large_value(self.worker.take());
        }
    }

    #[cfg(test)]
    pub(crate) fn has_cached_document(&self, doc_uid: u64) -> bool {
        self.lru.iter().any(|(_, result)| result.belongs_to(doc_uid))
    }

    fn alloc_marks_rev(&mut self, current_rev: u64) -> u64 {
        let next = self.rev_seq.max(current_rev).wrapping_add(1);
        let next = if next == 0 { 1 } else { next };
        self.rev_seq = next;
        next
    }

    /// Preserve the background diagnostic worker thread and bounded cross-tab LRU across
    /// document switches while stashing verified outgoing results and clearing active slots.
    pub(crate) fn on_doc_switch(
        &mut self,
        error_marks: &mut HashSet<(u32, u32)>,
        error_marks_rev: &mut u64,
        cycles: &mut Vec<(u32, u32)>,
    ) {
        if let Some(w) = self.worker.as_mut() {
            if let Some((_, stop)) = &w.active {
                stop.store(true, Ordering::Relaxed);
            }
        }
        let old_sheet_id = self
            .marks
            .as_ref()
            .and_then(|m| m.source.gate.sheet_identity)
            .or_else(|| self.cycles.as_ref().and_then(|c| c.source.gate.sheet_identity));
        let stashed_rev = *error_marks_rev;
        let stashed = Results {
            marks: std::mem::take(error_marks),
            marks_rev: stashed_rev,
            cycles: std::mem::take(cycles),
            mark_key: self.marks.take(),
            cycle_key: self.cycles.take(),
        };
        self.rev_seq = self.rev_seq.max(*error_marks_rev);
        *error_marks_rev = self.alloc_marks_rev(*error_marks_rev);
        self.seen = None;
        self.pending = None;
        if let Some(sid) = old_sheet_id {
            if let Some(pos) = self.lru.iter().position(|(id, _)| *id == sid) {
                let (_, replaced) = self.lru.remove(pos);
                Self::dispose_large_results(self.worker.as_ref(), replaced);
            }
            self.lru.push((sid, stashed));
            while self.lru.len() > DIAG_LRU_CAP {
                let (_, evicted) = self.lru.remove(0);
                Self::dispose_large_results(self.worker.as_ref(), evicted);
            }
        } else {
            Self::dispose_large_results(self.worker.as_ref(), stashed);
        }
    }

    #[cfg(test)]
    pub(super) fn is_busy(&self) -> bool {
        self.pending.is_some()
            || self.worker.as_ref().is_some_and(|w| w.active.is_some())
    }
}

impl SheetApp {
    pub(super) fn refresh_diagnostics(&mut self, ctx: &egui::Context) {
        let gate = crate::bg_gate::CoordGate::sheet(self.doc_uid, &self.wb, self.sheet_idx)
            .unwrap_or_else(|| crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb));
        let sheet: &Sheet = self.wb.sheet(self.sheet_idx);
        let sheet_id = sheet.identity;
        let source = SheetCells {
            gate,
            cells: sheet.cell_version().clone(),
        };
        let styles = sheet.display_style_revision();
        let options = self.app.ec.rules();
        let runtime_cycles_active = !(self.doc.calc.manual_calc && self.wb.calc_pending)
            && !self.wb.calc_pending
            && !self.tasks.has_pending_calculation(false);
        let runtime_sheet_cycles = runtime_cycles_active
            .then(|| {
                query_runtime_cycles(
                    self.doc_uid,
                    (self.doc_gen, self.workspace.wb_epoch),
                    &self.wb,
                )
            })
            .flatten()
            .filter(|r| r.complete);
        let observed = Observed {
            source: source.clone(),
            document_generation: (self.doc_gen, self.workspace.wb_epoch),
            styles,
            mark_options: self.app.ec.background.then_some(options),
            exclusions: MarkExclusions::capture(sheet),
            runtime_cycles_rev: runtime_sheet_cycles.as_ref().map(|r| r.rev),
        };
        self.poll_diagnostic_worker(&observed);
        if self.caches.diagnostics.seen.as_ref() == Some(&observed) {
            return;
        }
        let stale = self
            .caches.diagnostics
            .marks
            .as_ref()
            .is_some_and(|m| m.source.gate.is_stale(self.doc_uid, &self.wb))
            || self
                .caches.diagnostics
                .cycles
                .as_ref()
                .is_some_and(|c| c.source.gate.is_stale(self.doc_uid, &self.wb));
        let switched = self
            .caches.diagnostics
            .marks
            .as_ref()
            .is_some_and(|m| m.source.gate.sheet_idx != Some(self.sheet_idx))
            || self
                .caches.diagnostics
                .cycles
                .as_ref()
                .is_some_and(|c| c.source.gate.sheet_idx != Some(self.sheet_idx));
        if stale {
            self.retire_diagnostics();
            self.purge_stale_diagnostic_lru();
        } else if switched {
            self.stash_active_diagnostics_to_lru();
        }
        // Try O(1) LRU restoration when entering a sheet whose diagnostics were previously cached.
        if self.caches.diagnostics.marks.is_none() && self.caches.diagnostics.cycles.is_none() {
            self.restore_diagnostics_from_lru(sheet_id, &observed, &source);
        }
        let sheet = self.wb.sheet(self.sheet_idx);
        let async_scan = sheet.has_formulas()
            || sheet.len() > SYNC_LIMIT
            || sheet.ignored_errors.len() > SYNC_LIMIT
            || self.wb.names.len() > SYNC_LIMIT;
        // Completion wakes the UI. Its result is checked against live metadata,
        // so idle frames need no repeated name/format comparisons while it runs.
        if self.caches.diagnostics.marks.as_ref().is_some_and(|marks| marks.options != options) {
            let old = Results {
                marks: std::mem::take(&mut self.caches.error_marks),
                mark_key: self.caches.diagnostics.marks.take(),
                ..Default::default()
            };
            self.caches.error_marks_rev = self.caches.diagnostics.alloc_marks_rev(self.caches.error_marks_rev);
            self.dispose_large_diagnostics(old);
        }
        if async_scan && self.caches.diagnostics.worker.as_ref().is_some_and(|w| w.active.is_some()) {
            return;
        }
        let need_marks = self.app.ec.background
            && self
                .caches.diagnostics
                .marks
                .as_ref()
                .is_none_or(|m| !m.matches(&observed));
        let mut need_cycles = if let Some(runtime) = runtime_sheet_cycles {
            let rt_cycles: Vec<(u32, u32)> =
                runtime.on_sheet(self.sheet_idx).iter().map(|&(_, r, c)| (r, c)).collect();
            if self.caches.cycles != rt_cycles || self.caches.diagnostics.cycles.is_some() {
                let mut old = Results::default();
                old.cycles = std::mem::replace(&mut self.caches.cycles, rt_cycles);
                old.cycle_key = self.caches.diagnostics.cycles.take();
                self.dispose_large_diagnostics(old);
            }
            false
        } else {
            self.caches
                .diagnostics
                .cycles
                .as_ref()
                .is_none_or(|c| !c.matches(&source, &self.wb, self.sheet_idx))
        };
        if need_cycles && !sheet.has_formulas() {
            let mut old = Results::default();
            old.cycles = std::mem::take(&mut self.caches.cycles);
            old.cycle_key = self.caches.diagnostics.cycles.replace(Cycles {
                source: source.clone(),
                no_formulas: true,
                names: Vec::new(),
                sheets: Vec::new(),
                formulas: Vec::new(),
            });
            self.dispose_large_diagnostics(old);
            need_cycles = false;
        }
        if !need_marks && !need_cycles {
            self.caches.diagnostics.seen = Some(observed);
            self.caches.diagnostics.pending = None;
            return;
        }
        let recent_edit = self
            .tasks
            .last_edit
            .is_some_and(|t| t.elapsed().as_millis() < 1_200);
        if (need_marks || need_cycles)
            && self
                .caches.diagnostics
                .pending
                .as_ref()
                .is_none_or(|(p, _)| *p != source)
        {
            self.caches.diagnostics.pending = Some((source.clone(), std::time::Instant::now()));
        }
        let pending_ready = self
            .caches.diagnostics
            .pending
            .as_ref()
            .is_some_and(|(_, t)| t.elapsed().as_millis() >= 1_200);
        let idle = !async_scan
            || (self.editing.is_none() && (!recent_edit || pending_ready));
        if (need_marks || need_cycles) && !idle {
            ctx.request_repaint_after(std::time::Duration::from_millis(650));
            return;
        }
        if (need_marks || need_cycles) && async_scan {
            let mut book = Workbook::new_blank();
            let si = if need_cycles { self.sheet_idx } else { 0 };
            if need_cycles {
                // The scan ignores other sheets past its formula limit, so do not share them then.
                let cross_sheet = self.wb.sheets.iter().map(|s| s.formula_count()).sum::<usize>()
                    <= sheetcore::errors::MAX_CYCLE_SCAN_FORMULAS;
                book.names = self.wb.names.clone();
                book.sheets = self
                    .wb
                    .sheets
                    .iter()
                    .enumerate()
                    .map(|(i, s)| {
                        let mut view = if i == si || (cross_sheet && s.has_formulas()) {
                            s.search_snapshot()
                        } else {
                            Sheet::new(&s.name)
                        };
                        view.tables = s.tables.clone();
                        view
                    })
                    .collect();
            } else {
                book.sheets = vec![sheet.search_snapshot()];
            }
            if need_marks {
                book.styles = self.wb.styles.clone();
                book.sheets[si].ignored_errors = sheet.ignored_errors.clone();
                book.sheets[si].spilled = sheet.spilled.clone();
            }
            let stop = Arc::new(AtomicBool::new(false));
            let scan = Scan {
                book,
                sheet: si,
                source: source.clone(),
                styles,
                marks: need_marks.then_some(options),
                cycles: need_cycles,
                formulas: if need_cycles { formula_revisions(&self.wb) } else { Vec::new() },
                stop: stop.clone(),
                wake: ctx.clone(),
            };
            let worker = self.caches.diagnostics.worker.get_or_insert_with(Worker::new);
            if worker.input.send(Task::Scan(Box::new(scan))).is_ok() {
                worker.active = Some((source, stop));
            } else {
                self.caches.diagnostics.worker = None;
                ctx.request_repaint();
            }
            return;
        }
        let mut old = Results::default();
        if need_marks {
            let positions = sheetcore::errors::mark_positions_with_rules(
                &self.wb,
                self.sheet_idx,
                options,
                &AtomicBool::new(false),
            );
            old.marks = std::mem::replace(&mut self.caches.error_marks, positions);
            self.caches.error_marks_rev = self
                .caches
                .diagnostics
                .alloc_marks_rev(self.caches.error_marks_rev);
            old.mark_key = self.caches.diagnostics.marks.replace(Marks {
                source: source.clone(),
                styles,
                options,
                exclusions: observed.exclusions.clone(),
            });
        }
        if need_cycles {
            old.cycles = std::mem::replace(
                &mut self.caches.cycles,
                sheetcore::errors::find_cycles(&self.wb, self.sheet_idx),
            );
            old.cycle_key = self.caches.diagnostics.cycles.replace(Cycles {
                source,
                no_formulas: false,
                names: self.wb.names.clone(),
                sheets: self
                    .wb
                    .sheets
                    .iter()
                    .map(|s| (s.name.clone(), s.tables.clone()))
                    .collect(),
                formulas: formula_revisions(&self.wb),
            });
        }
        self.dispose_large_diagnostics(old);
        self.caches.diagnostics.seen = Some(observed);
        self.caches.diagnostics.pending = None;
    }

    fn poll_diagnostic_worker(&mut self, observed: &Observed) {
        let Some(worker) = self.caches.diagnostics.worker.as_mut() else {
            return;
        };
        let Some((source, stop)) = &worker.active else {
            return;
        };
        if *source != observed.source || source.gate.is_stale(self.doc_uid, &self.wb) {
            stop.store(true, Ordering::Relaxed);
        }
        let mut out = match worker.outputs.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.caches.diagnostics.worker = None;
                return;
            }
        };
        let cancelled = stop.load(Ordering::Relaxed);
        worker.active = None;
        if !cancelled {
            if out.mark_key.as_ref().is_some_and(|m| {
                !m.source.gate.is_stale(self.doc_uid, &self.wb)
                    && m.matches(observed)
            }) {
                std::mem::swap(&mut out.marks, &mut self.caches.error_marks);
                let next_rev = self
                    .caches
                    .diagnostics
                    .rev_seq
                    .max(self.caches.error_marks_rev)
                    .wrapping_add(1);
                let next_rev = if next_rev == 0 { 1 } else { next_rev };
                self.caches.diagnostics.rev_seq = next_rev;
                self.caches.error_marks_rev = next_rev;
                std::mem::swap(&mut out.mark_key, &mut self.caches.diagnostics.marks);
            }
            if observed.runtime_cycles_rev.is_none()
                && out.cycle_key.as_ref().is_some_and(|c| {
                    !c.source.gate.is_stale(self.doc_uid, &self.wb)
                        && c.matches(&observed.source, &self.wb, self.sheet_idx)
                })
            {
                std::mem::swap(&mut out.cycles, &mut self.caches.cycles);
                std::mem::swap(&mut out.cycle_key, &mut self.caches.diagnostics.cycles);
            }
        }
        // The same worker drops rejected and replaced large results before it
        // accepts the next scan. At most one scan is outstanding per app.
        let _ = worker.input.send(Task::Dispose(out));
    }

    fn stash_active_diagnostics_to_lru(&mut self) {
        let old_sheet_id = self
            .caches.diagnostics
            .marks
            .as_ref()
            .and_then(|m| m.source.gate.sheet_identity)
            .or_else(|| {
                self.caches.diagnostics
                    .cycles
                    .as_ref()
                    .and_then(|c| c.source.gate.sheet_identity)
            });
        let had_marks = !self.caches.error_marks.is_empty();
        let stashed_rev = self.caches.error_marks_rev;
        let stashed = Results {
            marks: std::mem::take(&mut self.caches.error_marks),
            marks_rev: stashed_rev,
            cycles: std::mem::take(&mut self.caches.cycles),
            mark_key: self.caches.diagnostics.marks.take(),
            cycle_key: self.caches.diagnostics.cycles.take(),
        };
        if had_marks {
            self.caches.error_marks_rev = self
                .caches
                .diagnostics
                .alloc_marks_rev(self.caches.error_marks_rev);
        }
        self.caches.diagnostics.seen = None;
        let Some(sid) = old_sheet_id else {
            self.dispose_large_diagnostics(stashed);
            return;
        };
        if let Some(pos) = self.caches.diagnostics.lru.iter().position(|(id, _)| *id == sid) {
            let (_, replaced) = self.caches.diagnostics.lru.remove(pos);
            self.dispose_large_diagnostics(replaced);
        }
        self.caches.diagnostics.lru.push((sid, stashed));
        while self.caches.diagnostics.lru.len() > DIAG_LRU_CAP {
            let (_, evicted) = self.caches.diagnostics.lru.remove(0);
            self.dispose_large_diagnostics(evicted);
        }
    }

    fn restore_diagnostics_from_lru(
        &mut self,
        sheet_id: u64,
        observed: &Observed,
        source: &SheetCells,
    ) {
        let Some(pos) = self
            .caches.diagnostics
            .lru
            .iter()
            .position(|(id, _)| *id == sheet_id)
        else {
            return;
        };
        let (_, mut cached) = self.caches.diagnostics.lru.remove(pos);
        let entry_stale = cached
            .mark_key
            .as_ref()
            .is_some_and(|m| m.source.gate.is_stale(self.doc_uid, &self.wb))
            || cached
                .cycle_key
                .as_ref()
                .is_some_and(|c| c.source.gate.is_stale(self.doc_uid, &self.wb));
        if !entry_stale {
            if self.app.ec.background
                && cached
                    .mark_key
                    .as_ref()
                    .is_some_and(|m| m.matches(observed))
            {
                let will_have = !cached.marks.is_empty() || !self.caches.error_marks.is_empty();
                std::mem::swap(&mut cached.marks, &mut self.caches.error_marks);
                if will_have {
                    self.caches.error_marks_rev = if !self.caches.error_marks.is_empty() && cached.marks_rev != 0 {
                        cached.marks_rev
                    } else {
                        self.caches
                            .diagnostics
                            .alloc_marks_rev(self.caches.error_marks_rev)
                    };
                }
                self.caches.diagnostics.marks = cached.mark_key.take();
            }
            if observed.runtime_cycles_rev.is_none()
                && cached
                    .cycle_key
                    .as_ref()
                    .is_some_and(|c| c.matches(source, &self.wb, self.sheet_idx))
            {
                std::mem::swap(&mut cached.cycles, &mut self.caches.cycles);
                self.caches.diagnostics.cycles = cached.cycle_key.take();
            }
        }
        self.dispose_large_diagnostics(cached);
    }

    fn purge_stale_diagnostic_lru(&mut self) {
        let mut kept = Vec::with_capacity(self.caches.diagnostics.lru.len());
        let drained = std::mem::take(&mut self.caches.diagnostics.lru);
        for (sid, entry) in drained {
            // Only purge stale entries belonging to the active document; entries stashed from
            // parked tabs are validated against their own `CoordGate` on return.
            let stale = entry
                .mark_key
                .as_ref()
                .is_some_and(|m| {
                    m.source.gate.doc_uid == self.doc_uid
                        && m.source.gate.is_stale(self.doc_uid, &self.wb)
                })
                || entry.cycle_key.as_ref().is_some_and(|c| {
                    c.source.gate.doc_uid == self.doc_uid
                        && c.source.gate.is_stale(self.doc_uid, &self.wb)
                });
            if stale {
                self.dispose_large_diagnostics(entry);
            } else {
                kept.push((sid, entry));
            }
        }
        self.caches.diagnostics.lru = kept;
    }

    fn retire_diagnostics(&mut self) {
        let had_marks = !self.caches.error_marks.is_empty();
        let old = Results {
            marks: std::mem::take(&mut self.caches.error_marks),
            marks_rev: 0,
            cycles: std::mem::take(&mut self.caches.cycles),
            mark_key: self.caches.diagnostics.marks.take(),
            cycle_key: self.caches.diagnostics.cycles.take(),
        };
        if had_marks {
            self.caches.error_marks_rev = self
                .caches
                .diagnostics
                .alloc_marks_rev(self.caches.error_marks_rev);
        }
        self.dispose_large_diagnostics(old);
        self.caches.diagnostics.seen = None;
    }

    fn dispose_large_diagnostics(&self, old: Results) {
        Diagnostics::dispose_large_results(self.caches.diagnostics.worker.as_ref(), old);
    }
}
