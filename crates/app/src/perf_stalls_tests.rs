//! Bulk commands that once held up the window. These check that they still do exactly the
//! same thing, in one undo step, and what happens around them while they are at work.

use crate::long_edit::{ASYNC_PLAN_CELLS, SelectionPlan, SelectionReport};
use crate::selection_edit::SelectionEdit;
use crate::test_env::TestEnv;
use crate::{AdvFilterDlg, SheetApp};
use eframe::egui;
use sheetcore::{Cell, Sheet, Value};

const ROWS: u32 = ASYNC_PLAN_CELLS as u32 + 500;

fn app() -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app
}

fn text(s: &str) -> Cell {
    Cell { value: Value::text(s), formula: None }
}

fn number(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

/// Columns A (text), B (numbers) and C (formulas over B) with a few styles and hidden rows.
fn fill(app: &mut SheetApp, rows: u32) {
    let mut bold = app.wb.styles.get(0).clone();
    bold.bold = true;
    let bold = app.wb.styles.intern(bold);
    let sh = app.wb.sheet_mut(0);
    for r in 0..rows {
        sh.set(r, 0, text(&match r % 4 {
            0 => format!("  item {r} "),
            1 => format!("plain{r}"),
            2 => format!("two  gaps {r}"),
            _ => " same ".to_owned(),
        }));
        sh.set(r, 1, number(f64::from(r) + 0.5));
        if r % 5 == 0 {
            sh.set_style(r, 1, bold);
        }
        if r % 1_000 == 7 {
            sh.set(r, 2, Cell { value: Value::Number(f64::from(r) * 2. + 1.), formula: Some(format!("B{}*2", r + 1).into()) });
        }
    }
    sh.hidden_rows.insert(11);
    sh.hidden_rows.insert(12_000);
    app.sel = (0, 0);
    app.sel_end = (rows - 1, 2);
    app.wb.dirty = false;
}

type Shown = Vec<(u32, u32, Cell, sheetcore::style::CellStyle)>;

fn shown(app: &SheetApp, sheet: usize) -> Shown {
    let sh = app.wb.sheet(sheet);
    let mut cells: Shown = sh
        .iter_rect((0, 0, sheetcore::sync::MAX_ROWS - 1, 5))
        .map(|(at, cell)| (at.row, at.col, cell.into_owned(), app.wb.styles.get(sh.style_of(at.row, at.col)).clone()))
        .collect();
    cells.sort_by_key(|c| (c.0, c.1));
    cells
}

fn commands() -> Vec<(&'static str, SelectionPlan, SelectionReport, fn(&mut SheetApp))> {
    let upper: SelectionPlan = SelectionPlan::Literals(std::sync::Arc::new(|v| {
        Ok(match v {
            Value::Text(s) => Some(Value::text(s.to_uppercase())),
            _ => None,
        })
    }));
    let triple = SelectionPlan::Literals(std::sync::Arc::new(|v| {
        Ok(match v {
            Value::Number(n) => Some(Value::Number(n * 3.)),
            _ => None,
        })
    }));
    vec![
        ("trim", SelectionPlan::Trim { respect_ignored: false }, SelectionReport::Trim, |app| {
            app.trim_selected_cells();
        }),
        ("upper", upper, SelectionReport::Edit, |app| {
            app.apply_selection_edit(SelectionEdit::Uppercase);
        }),
        ("multiply", triple, SelectionReport::Edit, |app| {
            app.apply_selection_edit(SelectionEdit::Multiply(3.));
        }),
        ("format", SelectionPlan::NumberFormat("#,##0.00".into()), SelectionReport::Edit, |app| {
            app.apply_selection_edit(SelectionEdit::NumberFormat { decimals: 2, thousands: true });
        }),
    ]
}

#[test]
fn perf_stalls_large_selection_edits_equal_the_direct_result_in_one_undo_step() {
    let _env = TestEnv::new("perf-stalls-selection");
    for (name, plan, _, run) in commands() {
        let (mut direct, mut large) = (app(), app());
        fill(&mut direct, ROWS);
        fill(&mut large, ROWS);
        let original = shown(&large, 0);
        // The same plan and commit without a worker.
        let rects = direct.sel_rects();
        let planned = plan.work_out(&direct.wb, 0, &rects, &Default::default()).ok().flatten().unwrap();
        assert!(!planned.writes.is_empty(), "{name}");
        assert!(direct.commit_selection_plan(0, planned, "direct", None).is_ok(), "{name}");

        run(&mut large);
        assert!(large.tasks.long_edit.is_some(), "{name} must not be planned in the frame that asked for it");
        assert_eq!(shown(&large, 0), original, "{name}: nothing changes before the commit");
        assert_eq!(large.undo.depth(), (0, 0));
        assert!(!large.wb.dirty);
        let installed = || crate::tx_exec::EXECUTED_BATCHES_INSTALLED.with(|n| n.get());
        let before = installed();
        large.drain_long_edit();
        assert_eq!(installed(), before + 1, "{name}: the window only takes over the finished batch");

        let expected = shown(&direct, 0);
        assert_ne!(expected, original, "{name}");
        assert!(shown(&large, 0) == expected, "{name}: {}", large.status);
        assert!(large.wb.dirty, "{name}");
        assert_eq!(large.undo.depth(), (1, 0), "{name}");
        assert!(large.apply_undo(false));
        assert!(shown(&large, 0) == original, "{name}: undo");
        assert!(large.apply_undo(true));
        assert!(shown(&large, 0) == expected, "{name}: redo");
    }
}

#[test]
fn perf_stalls_small_selection_edits_finish_in_the_same_frame() {
    let _env = TestEnv::new("perf-stalls-selection-small");
    for (name, _, _, run) in commands() {
        let mut app = app();
        fill(&mut app, 200);
        run(&mut app);
        assert!(app.tasks.long_edit.is_none(), "{name}");
        assert_eq!(app.undo.depth(), (1, 0), "{name}");
    }
}

#[test]
fn perf_stalls_cancelled_selection_edit_changes_nothing_and_undo_gives_it_up_first() {
    let _env = TestEnv::new("perf-stalls-selection-cancel");
    let mut app = app();
    fill(&mut app, ROWS);
    let whole = app.sel_end;
    app.sel_end = (100, 0);
    app.trim_selected_cells();
    assert_eq!(app.undo.depth(), (1, 0));
    app.sel_end = whole;
    let before = shown(&app, 0);
    for undo in [false, true] {
        app.apply_selection_edit(SelectionEdit::Multiply(3.));
        // A second bulk command is refused, a close or save sees the unfinished one.
        assert!(!app.apply_selection_edit(SelectionEdit::Uppercase));
        assert!(app.tasks.has_unfinished_edit());
        if undo {
            app.do_undo(true);
            assert!(app.tasks.long_edit.is_some(), "redo waits its turn");
            app.do_undo(false);
        } else {
            app.tasks.long_edit.as_ref().unwrap().cancel();
        }
        app.drain_long_edit();
        assert!(shown(&app, 0) == before);
        assert_eq!(app.undo.depth(), (1, 0), "the earlier step stays");
        assert!(!app.tasks.has_unfinished_edit());
    }
    app.do_undo(false);
    assert_eq!(app.undo.depth(), (0, 1));
}

#[test]
fn perf_stalls_selection_edit_is_planned_again_after_an_edit_and_dropped_after_a_layout_change() {
    use sheetcore::structural::{Structural, apply_structural_wb};
    let _env = TestEnv::new("perf-stalls-selection-stale");
    let mut app = app();
    fill(&mut app, ROWS);
    app.apply_selection_edit(SelectionEdit::Multiply(3.));
    app.wb.sheet_mut(0).set(20, 1, number(1_000.));
    app.wb.sheets.push(Sheet::new("Other"));
    assert!(app.switch_sheet_view(1));
    app.drain_long_edit();
    assert_eq!(app.wb.sheet(0).value(20, 1), Value::Number(3_000.));
    assert_eq!(app.wb.sheet(0).value(21, 1), Value::Number(64.5));
    assert_eq!(app.wb.sheet(1).len(), 0);
    assert_eq!(app.undo.depth(), (1, 0));

    assert!(app.switch_sheet_view(0));
    app.sel = (0, 0);
    app.sel_end = (ROWS - 1, 2);
    app.apply_selection_edit(SelectionEdit::Multiply(3.));
    apply_structural_wb(&mut app.wb, 0, &Structural::InsertRows { at: 3, n: 1 });
    let after = shown(&app, 0);
    app.drain_long_edit();
    assert!(shown(&app, 0) == after, "{}", app.status);
    assert_eq!(app.undo.depth(), (1, 0));
}

#[test]
fn perf_stalls_selection_edit_checks_protection_when_it_commits() {
    let _env = TestEnv::new("perf-stalls-selection-protected");
    let mut app = app();
    fill(&mut app, ROWS);
    let before = shown(&app, 0);
    app.trim_selected_cells();
    // Another person protects the sheet while the plan is being made.
    app.wb.sheet_mut(0).protection = Some(Default::default());
    app.drain_long_edit();
    assert!(shown(&app, 0) == before);
    assert_eq!(app.undo.depth(), (0, 0));
}

fn adv(unique_only: bool, copy_to: &str) -> AdvFilterDlg {
    AdvFilterDlg {
        list_range: format!("A1:B{}", crate::app_dialogs::ADV_FILTER_ASYNC_ROWS + 501),
        criteria_range: "E1:E2".into(),
        copy_to: copy_to.into(),
        in_place: copy_to.is_empty(),
        unique_only,
        msg: String::new(),
    }
}

fn adv_app() -> Box<SheetApp> {
    let mut app = app();
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, text("Name"));
    sh.set(0, 1, text("Amount"));
    for r in 1..=crate::app_dialogs::ADV_FILTER_ASYNC_ROWS + 500 {
        sh.set(r, 0, text(&format!("n{}", r % 700)));
        sh.set(r, 1, number(f64::from(r % 350)));
    }
    sh.set(0, 4, text("Amount"));
    sh.set(1, 4, text(">100"));
    app
}

fn finish_adv(app: &mut SheetApp, d: &AdvFilterDlg) -> Result<String, String> {
    let start = std::time::Instant::now();
    while app.dialogs.data.adv_filter_job.is_some() {
        if let Some(done) = app.poll_adv_filter_job(d) {
            return done;
        }
        assert!(start.elapsed().as_secs() < 60);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("no outcome");
}

mod numeric_filter_client;

#[test]
fn advanced_filter_rejects_unknown_headers_without_editing_in_both_dialog_paths() {
    let _env = TestEnv::new("advanced-filter-unknown-header");
    let mut app = adv_app();
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 3, text("Namme"));
    sh.set(1, 3, text("n1"));
    sh.set(1, 4, text(">0"));
    sh.set(2, 6, text("keep"));
    let initial = (app.wb.dirty, app.doc_gen, app.undo.depth());
    for copy_to in ["G1", ""] {
        if copy_to.is_empty() {
            app.wb.sheet_mut(0).hidden_rows.insert(2);
        }
        let sh = app.wb.sheet(0);
        let cells = sh.cell_version().clone();
        let hidden = sh.hidden_rows.clone();
        let filter_dirty = sh.filter_dirty;
        let mut long = adv(false, copy_to);
        long.criteria_range = "D1:E2".into();
        let mut short = long.clone();
        short.list_range = "A1:B3".into();
        let err = app.run_adv_filter_dlg(&short).expect("synchronous").unwrap_err();
        assert!(err.contains("D1") && err.contains("Namme"), "{err}");
        assert!(app.run_adv_filter_dlg(&long).is_none());
        assert_eq!(finish_adv(&mut app, &long).unwrap_err(), err);
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(0, 6), Value::Empty);
        assert_eq!(sh.value(2, 6), Value::text("keep"));
        assert!(sh.cell_version() == &cells);
        assert_eq!(sh.hidden_rows, hidden);
        assert_eq!(sh.filter_dirty, filter_dirty);
        assert!(!sh.in_place_advanced_filter);
        assert_eq!((app.wb.dirty, app.doc_gen, app.undo.depth()), initial);
    }
}

#[test]
fn perf_stalls_long_advanced_filter_equals_the_direct_one_and_notices_changes() {
    let _env = TestEnv::new("perf-stalls-advanced-filter");
    for (unique, copy_to) in [(false, ""), (true, ""), (false, "H1"), (true, "H1")] {
        for edited in [false, true] {
            let d = adv(unique, copy_to);
            let (mut direct, mut large) = (adv_app(), adv_app());
            assert!(large.run_adv_filter_dlg(&d).is_none(), "a long list is not evaluated in the window");
            assert!(large.wb.sheet(0).hidden_rows.is_empty());
            if edited {
                for app in [&mut direct, &mut large] {
                    app.wb.sheet_mut(0).set(5, 1, number(900.));
                    app.wb.sheet_mut(0).set(5, 0, text("late"));
                }
            }
            let expected = direct.apply_adv_filter_dlg(&d);
            assert!(expected.is_ok(), "{expected:?}");
            assert_eq!(finish_adv(&mut large, &d), expected);
            assert_eq!(large.wb.sheet(0).hidden_rows, direct.wb.sheet(0).hidden_rows);
            assert_eq!(large.undo.depth(), direct.undo.depth());
            let copied = |app: &SheetApp| -> Vec<_> {
                (0..20_000).map(|r| (app.wb.sheet(0).value(r, 7), app.wb.sheet(0).value(r, 8))).collect()
            };
            assert_eq!(copied(&large), copied(&direct));
        }
    }
    // The same complaint reaches the dialog, and closing it stops the search.
    let mut app = adv_app();
    let mut d = adv(false, "");
    d.criteria_range = "E1:E1".into();
    let expected = app.apply_adv_filter_dlg(&d);
    assert!(expected.is_err());
    assert!(app.run_adv_filter_dlg(&d).is_none());
    assert_eq!(finish_adv(&mut app, &d), expected);
    assert!(app.run_adv_filter_dlg(&d).is_none());
    app.dialogs.data.adv_filter_dlg = None;
    let _ = egui::Context::default().run(Default::default(), |ctx| app.adv_filter_dialog(ctx));
    assert!(app.dialogs.data.adv_filter_job.is_none());
    d.list_range = "A1:B50".into();
    d.criteria_range.clear();
    assert!(app.run_adv_filter_dlg(&d).is_some(), "a short list is done at once");
}

fn fonts() -> egui::Context {
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let _ = ctx.run(egui::RawInput::default(), |_| {});
    ctx
}

fn row_app(ctx: &egui::Context, rows: u32) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let mut wrap = app.wb.styles.get(0).clone();
    wrap.wrap = true;
    let wrap = app.wb.styles.intern(wrap);
    let sh = app.wb.sheet_mut(0);
    for r in 0..rows {
        sh.set_style(r, 0, wrap);
        sh.set(r, 0, text(["one", "one\ntwo", "one\ntwo\nthree"][(r % 3) as usize]));
    }
    sh.hidden_rows_user.insert(40);
    app.sel = (0, 0);
    app.sel_end = (rows - 1, 0);
    app
}

fn heights(app: &SheetApp, rows: u32) -> Vec<f32> {
    (0..rows).map(|r| app.wb.sheet(0).rows.size(r)).collect()
}

#[test]
fn perf_stalls_row_heights_in_slices_match_and_are_one_undo_step() {
    let _env = TestEnv::new("perf-stalls-row-heights");
    let ctx = fonts();
    let rows = 6_000;
    let mut app = row_app(&ctx, rows);
    let original = heights(&app, rows);
    let all: std::collections::HashMap<u32, f32> = app.compute_autofit_rows(&ctx, 0, rows - 1).into_iter().collect();
    app.autofit_sel_rows(&ctx);
    // Whether a frame was enough depends on the machine. An edit made meanwhile restarts it.
    if app.tasks.long_edit.is_some() {
        assert_eq!(heights(&app, rows), original, "nothing changes before the last row is known");
        assert_eq!(app.undo.depth(), (0, 0));
        app.wb.sheets.push(Sheet::new("Other"));
        assert!(app.switch_sheet_view(1));
        app.drain_long_edit();
        assert_eq!(app.sheet_idx, 1);
        assert!(app.switch_sheet_view(0));
    }
    let fitted = heights(&app, rows);
    for r in 0..rows {
        let want = if r == 40 { original[40] } else { all.get(&r).copied().unwrap_or(original[r as usize]) };
        assert!((fitted[r as usize] - want).abs() < 0.02, "row {r}: {} instead of {want}", fitted[r as usize]);
    }
    assert_ne!(fitted, original);
    assert_eq!(app.undo.depth(), (1, 0));
    assert!(app.apply_undo(false));
    assert_eq!(heights(&app, rows), original);
}

#[test]
fn perf_stalls_row_heights_restart_on_an_edit_and_can_be_cancelled() {
    let _env = TestEnv::new("perf-stalls-row-heights-cancel");
    let ctx = fonts();
    let rows = 40_000;
    let mut app = row_app(&ctx, rows);
    let original = heights(&app, rows);
    app.autofit_sel_rows(&ctx);
    assert!(app.tasks.long_edit.is_some(), "40,000 rows do not fit into one frame's budget");
    assert!(app.tasks.has_unfinished_edit());
    app.do_undo(false);
    app.drain_long_edit();
    assert_eq!(heights(&app, rows), original);
    assert_eq!(app.undo.depth(), (0, 0));

    app.autofit_sel_rows(&ctx);
    assert!(app.tasks.long_edit.is_some());
    app.wb.sheet_mut(0).set(0, 0, text("1\n2\n3\n4\n5\n6"));
    app.drain_long_edit();
    let fitted = heights(&app, rows);
    assert!(fitted[0] > fitted[2] * 1.5, "the edited row is measured as it is now: {} {}", fitted[0], fitted[2]);
    assert_eq!(app.undo.depth(), (1, 0));
}

fn wrap_text(app: &mut SheetApp) {
    crate::cell_edit_ops::open_format_dialog(app);
    app.dialogs.format.fmt_state.wrap = true;
    app.dialogs.format.fmt_touched.wrap = true;
    crate::cell_edit_ops::apply_format_dialog(app);
}

#[test]
fn perf_stalls_wrapping_many_rows_belongs_to_the_format_change() {
    let _env = TestEnv::new("perf-stalls-wrap");
    let ctx = fonts();
    let rows = 12_000;
    let mut app = row_app(&ctx, rows);
    for r in 0..rows {
        app.wb.sheet_mut(0).set(r, 0, text("a long sentence that needs several lines in a narrow column"));
        app.wb.sheet_mut(0).set_style(r, 0, 0);
    }
    let original = heights(&app, rows);
    wrap_text(&mut app);
    app.drain_long_edit();
    let wrapped = heights(&app, rows);
    assert!(wrapped[0] > original[0] * 1.5 && wrapped[rows as usize - 1] == wrapped[0], "{} {}", original[0], wrapped[0]);
    assert_eq!(wrapped[40], original[40], "a hidden row keeps its height");
    assert_eq!(app.undo.depth(), (1, 0), "heights belong to the change of format");
    app.do_undo(false);
    assert_eq!(heights(&app, rows), original);
    assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).wrap);
    // Undone before the heights were known: neither may come back.
    wrap_text(&mut app);
    if app.tasks.long_edit.is_some() {
        app.do_undo(false);
        app.drain_long_edit();
        assert_eq!(heights(&app, rows), original);
        assert_eq!(app.undo.depth().0, 0);
    }
}
