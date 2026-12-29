//! Shared test support for M2 / 04. Each test owns its own TestEnv.
#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use super::*;
use crate::test_env::TestEnv;
use sheetcore::sync::{MAX_COLS, MAX_ROWS};

mod axis;
mod cascade;
mod charts;
mod compound;
mod guard;
mod paste;
mod regions;
mod style;
mod totals;

fn fresh(ctx: &egui::Context) -> Box<SheetApp> {
    crate::clear_test_clipboard();
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.workspace.detached_canvas = false;
    a.app.prefs.name_onboarded = true;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    a
}

fn select(a: &mut SheetApp, area: (u32, u32, u32, u32)) {
    crate::cell_shift_band_tests::select(a, area);
}

fn also(a: &mut SheetApp, area: (u32, u32, u32, u32)) {
    a.doc.view.extra_sel.push(area);
    a.doc.view.bump_extra_sel_rev();
}

fn state(a: &SheetApp) -> ((usize, usize), u64, u64, bool, bool, usize) {
    (
        a.undo.depth(),
        a.doc_gen,
        a.wb.coord_epoch(),
        a.wb.dirty,
        a.doc.collab.outbox.is_empty(),
        a.doc.audit.rev.len(),
    )
}

fn reopened(env: &TestEnv, name: &str, a: &SheetApp) -> Workbook {
    let p = env.path(name);
    sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
    keep_after_save(env, &p);
    sheetcore::xlsx::load(&p).unwrap()
}

// Instrument only the shared reopened() helper in the new regression module.
// Other specimens call the same TestEnv::retain_xlsx directly.
fn keep_after_save(env: &TestEnv, path: &std::path::Path) {
    let stem = path.file_stem().unwrap().to_str().unwrap();
    let save = [
        "width-",
        "height-",
        "axis-",
        "link-",
        "note-true-",
        "note-false-",
        "pair-",
        "scenario-",
        "table-",
        "sum-auto-",
        "sum-head-",
        "convert-",
        "after-",
        "switch-",
    ]
    .iter()
    .any(|family| stem.starts_with(*family))
        || matches!(stem, "mix" | "date");
    if save {
        env.retain_xlsx(&format!("04-{stem}"), path);
    }
}
