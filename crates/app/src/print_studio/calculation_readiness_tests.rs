//! Reads that permanently publish a calculated amount. A channel becoming
//! readable is insufficient, the document has to adopt the result first.

use super::*;
use crate::test_env::TestEnv;
use sheetcore::{Cell, Value, xlsx};
use std::time::{Duration, Instant};

fn sales(ctx: &egui::Context, rows: u32) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.app.autosave = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    // Keep these tests independent of installed printers.
    app.print_studio.printers_requested = true;
    let sh = app.wb.sheet_mut(0);
    for (r, c, n) in [(0, 0, 10.), (1, 0, 0.), (0, 2, 2.), (1, 2, 1.)] {
        sh.set(
            r,
            c,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        );
    }
    for r in 0..rows {
        sh.set(
            r,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=SUMPRODUCT($A$1:$A$2,$C$1:$C$2)".into()),
            },
        );
    }
    sh.page.print_area = Some((rows - 1, 1, rows - 1, 1));
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build_after_recalc(&app.wb).into();
    app.doc.calc.deps_built = true;
    assert_eq!(app.wb.sheet(0).value(rows - 1, 1), Value::Number(20.));
    app
}

fn change_price(app: &mut SheetApp, row: u32) {
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.begin_edit(Some("30".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(30.));
    app.sel = (row, 1);
    app.sel_end = app.sel;
}

fn settle(app: &mut SheetApp, ctx: &egui::Context) {
    let start = Instant::now();
    while app.tasks.recalc_pending() || app.doc.calc.bg_recalc_rx.is_some() {
        assert!(start.elapsed() < Duration::from_secs(30), "{}", app.status);
        app.start_silent_recalc(ctx);
        app.poll_silent_recalc();
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn assert_pdf(path: &Path, expected: &str) {
    let bytes = std::fs::read(path).unwrap();
    let doc = sheetcore::pdf_import::inspect_pdf(&bytes, &Default::default(), &Default::default())
        .unwrap();
    assert_eq!(doc.preview_rows, vec![vec![expected.to_owned()]]);
}

fn assert_preview_and_print(app: &mut SheetApp, ctx: &egui::Context, expected: &str) {
    app.dialogs.page_setup.print_preview = true;
    let _ = ctx.run(egui::RawInput::default(), |c| app.draw_print_studio(c));
    let cache = app
        .caches
        .normal_page_breaks
        .print_preview
        .as_ref()
        .unwrap();
    let (_, ops) = &cache.page_ops[&0];
    assert_eq!(ops.texts.len(), 1);
    assert_eq!(ops.texts[0].text.to_string(), expected);
    let plan =
        build_native_print_plan(&app.wb, 0, 0, &[app.sel_rect()], 0, 0, 1, 1, "", false).unwrap();
    let page = NativePrintPageStream::new(&app.wb, plan.sheets)
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(page.out.texts[0].text.to_string(), expected);
    app.dialogs.page_setup.print_preview = false;
}

#[test]
fn pending_print_and_pdf_wait_for_the_new_amount() {
    let env = TestEnv::new("pending-print-amount");
    let ctx = egui::Context::default();
    // Match the reported 18,000 dependents. The last row is outside the priority viewport.
    let mut app = sales(&ctx, 18_000);
    change_price(&mut app, 17_999);
    assert!(app.tasks.recalc_pending());
    assert!(!app.wb.calc_pending);
    assert_eq!(app.wb.sheet(0).value(17_999, 1), Value::Number(20.));
    let history = app.undo.depth();
    let path = env.path("sales.pdf");
    std::fs::write(&path, b"previous report").unwrap();
    app.export_pdf_from_studio_to(&path);
    assert!(
        std::fs::read(&path).unwrap() == b"previous report",
        "a pending preview overwrote the existing PDF"
    );
    assert!(!app.app.outputs.is_busy());
    app.dialogs.page_setup.print_preview = true;
    for _ in 0..2 {
        let _ = ctx.run(egui::RawInput::default(), |c| app.draw_print_studio(c));
        assert!(app.dialogs.page_setup.print_preview);
        assert!(app.caches.normal_page_breaks.print_preview.is_none());
    }
    settle(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(17_999, 1), Value::Number(60.));
    assert_preview_and_print(&mut app, &ctx, "60");
    app.export_pdf_from_studio_to(&path);
    assert_pdf(&path, "60");
    assert_eq!(app.undo.depth(), history);
}

#[test]
fn rmb_refuses_a_pending_selection_then_converts_once_and_roundtrips() {
    let env = TestEnv::new("pending-rmb-amount");
    let ctx = egui::Context::default();
    let mut app = sales(&ctx, 18_000);
    change_price(&mut app, 17_999);
    assert!(app.tasks.recalc_pending());
    assert!(!app.wb.calc_pending);
    app.doc.view.extra_sel.push((0, 2, 0, 2));
    let history = app.undo.depth();
    let generation = app.doc_gen;
    let seeds = app.tasks.dirty_recalc_seeds.clone();
    app.ribbon_action("RmbText", &ctx);
    assert_eq!(app.undo.depth(), history);
    assert_eq!(app.doc_gen, generation);
    assert_eq!(app.tasks.dirty_recalc_seeds, seeds);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(2.));
    assert!(app.wb.sheet(0).formula_of(17_999, 1).is_some());
    assert!(
        app.status.contains("计算") || app.status.contains("calculat"),
        "{}",
        app.status
    );

    app.doc.view.extra_sel.clear();
    settle(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(17_999, 1), Value::Number(60.));
    app.ribbon_action("RmbText", &ctx);
    assert_eq!(app.undo.depth(), (history.0 + 1, 0));
    let path = env.path("sales.xlsx");
    xlsx::save_atomic(&path, &app.wb).unwrap();
    let disk = xlsx::load(&path).unwrap();
    assert_eq!(
        disk.sheet(0).value(17_999, 1),
        Value::Text("陆拾元整".into())
    );
    assert!(disk.sheet(0).formula_of(17_999, 1).is_none());
    app.do_undo(false);
    settle(&mut app, &ctx);
    assert_eq!(app.undo.depth(), (history.0, 1));
    assert!(app.wb.sheet(0).formula_of(17_999, 1).is_some());
    assert_eq!(app.wb.sheet(0).value(17_999, 1), Value::Number(60.));
}

#[test]
fn unsettled_results_block_every_pdf_route_and_cached_png() {
    let env = TestEnv::new("pending-pdf-routes");
    let ctx = egui::Context::default();
    let mut app = sales(&ctx, 1);
    assert_preview_and_print(&mut app, &ctx, "20");
    let history = app.undo.depth();
    let path = env.path("report.pdf");
    let png = env.path("report.png");
    let (_tx, rx) = std::sync::mpsc::channel();
    app.doc.calc.bg_recalc_rx = Some(rx);
    assert!(!app.tasks.recalc_pending() && !app.wb.calc_pending);
    app.export_pdf_to(&path);
    assert!(!path.exists());
    app.export_workbook_pdf_to(&path);
    assert!(!path.exists());
    app.print_studio.scope = 2;
    app.export_pdf_from_studio_to(&path);
    assert!(!path.exists());
    app.print_studio.scope = 0;
    app.export_current_page_png_to(&png);
    assert!(app.tasks.png_export.is_none());
    assert!(!png.exists());
    app.prepare_system_print(|_, _| None);
    assert!(app.print_studio.dialog_prep.is_none());
    app.doc.calc.bg_recalc_rx = None;

    // The foreground F9 worker has a distinct channel. A failed worker can
    // leave a cancel handle without a receiver, requiring a new calculation.
    let (_f9, rx) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx);
    app.tasks.recalc_cancel = Some(Default::default());
    app.export_pdf_to(&path);
    assert!(!path.exists());
    app.tasks.open_rx = None;
    app.export_pdf_to(&path);
    assert!(!path.exists() && app.status.contains("F9"));
    app.tasks.recalc_cancel = None;

    app.sel = (0, 1);
    app.sel_end = app.sel;
    app.wb.calc_pending = true;
    app.export_pdf_to(&path);
    assert!(!path.exists());
    app.ribbon_action("RmbText", &ctx);
    assert!(app.wb.sheet(0).formula_of(0, 1).is_some());
    assert!(app.wb.calc_pending);
    app.wb.calc_pending = false;
    app.tasks.checking_open_formulas = true;
    app.export_workbook_pdf_to(&path);
    assert!(!path.exists());
    app.tasks.checking_open_formulas = false;
    assert_eq!(app.undo.depth(), history);
    assert!(!app.wb.dirty);
    app.export_pdf_to(&path);
    assert_pdf(&path, "20");
}

#[test]
fn pending_rmb_distinguishes_explicit_amounts_from_array_results() {
    let _env = TestEnv::new("rmb-explicit-amount");
    let ctx = egui::Context::default();
    let mut app = sales(&ctx, 1);
    app.sel = (0, 2);
    app.sel_end = app.sel;
    let history = app.undo.depth();
    app.tasks.needs_full = true;
    let position = sheetcore::CellRef::new(0, 2);
    app.wb.sheet_mut(0).spilled.insert(position);
    app.ribbon_action("RmbText", &ctx);
    assert!(app.status.contains("计算") || app.status.contains("calculat"));
    app.wb.sheet_mut(0).spilled.remove(&position);
    app.wb
        .sheet_mut(0)
        .arrays
        .push((sheetcore::CellRef::new(0, 1), (0, 1, 0, 2)));
    app.ribbon_action("RmbText", &ctx);
    assert!(app.status.contains("计算") || app.status.contains("calculat"));
    app.wb.sheet_mut(0).arrays.clear();
    app.wb.precision_as_displayed = true;
    app.ribbon_action("RmbText", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(2.));
    app.wb.precision_as_displayed = false;
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    app.ribbon_action("RmbText", &ctx);
    assert_eq!(app.undo.depth(), history);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(2.));
    app.wb.sheet_mut(0).protection = None;
    app.ribbon_action("RmbText", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Text("贰元整".into()));
    assert_eq!(app.undo.depth(), (history.0 + 1, 0));
}

#[test]
fn manual_output_keeps_cached_amount_without_recalculation() {
    let env = TestEnv::new("manual-print-amount");
    let ctx = egui::Context::default();
    let mut app = sales(&ctx, 1);
    app.wb.calc_manual = true;
    app.doc.calc.manual_calc = true;
    change_price(&mut app, 0);
    assert!(app.wb.calc_pending);
    assert_preview_and_print(&mut app, &ctx, "20");
    let path = env.path("manual.pdf");
    app.export_workbook_pdf_to(&path);
    assert_pdf(&path, "20");
    assert!(app.wb.calc_pending);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(20.));
    app.ribbon_action("RmbText", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("贰拾元整".into()));
    assert!(app.wb.calc_manual && app.doc.calc.manual_calc);
    assert!(app.doc.calc.bg_recalc_rx.is_none());
}

#[test]
fn published_formula_error_is_not_a_pending_or_numeric_amount() {
    let env = TestEnv::new("formula-error-output");
    let ctx = egui::Context::default();
    let mut app = sales(&ctx, 1);
    app.wb.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::Empty,
            formula: Some("=1/0".into()),
        },
    );
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.sel = (0, 1);
    app.sel_end = app.sel;
    let history = app.undo.depth();
    app.ribbon_action("RmbText", &ctx);
    assert_eq!(app.undo.depth(), history);
    assert!(app.wb.sheet(0).formula_of(0, 1).is_some());
    let path = env.path("error.pdf");
    app.export_pdf_to(&path);
    assert_pdf(&path, "#DIV/0!");
}

#[cfg(test)]
mod m4x_readiness;
