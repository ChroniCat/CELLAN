//! Calculated and filled values that must not depend on how the work was started.
use super::*;
use crate::fill_seq::FillMode;
use crate::test_env::TestEnv;
use sheetcore::{Cell, Value};

fn ready(ctx: &egui::Context) -> Box<SheetApp> {
    crate::clear_test_clipboard();
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.prefs.name_onboarded = true;
    app.app.autosave = false;
    app
}

fn num(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

fn text(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}

/// A cell counted from the first example along the fill direction.
fn at(vertical: bool, i: u32) -> (u32, u32) {
    if vertical { (i, 0) } else { (0, i) }
}

fn put(app: &mut SheetApp, vertical: bool, cells: &[(u32, Cell)]) {
    for (i, cell) in cells {
        let (r, c) = at(vertical, *i);
        app.wb.sheet_mut(0).set(r, c, cell.clone());
    }
}

fn select(app: &mut SheetApp, vertical: bool, from: u32, to: u32) {
    app.sel = at(vertical, from);
    app.sel_end = at(vertical, to);
}

fn line(app: &SheetApp, vertical: bool, n: u32) -> Vec<Value> {
    (0..n).map(|i| at(vertical, i)).map(|(r, c)| app.wb.sheet(0).value(r, c)).collect()
}

#[test]
fn m5p1_502_long_numbers_continue_exactly_past_the_integer_limit() {
    let _env = TestEnv::new("m5p1-502");
    let ctx = egui::Context::default();
    let id = |n: u128| format!("ID{n}");
    let top = i64::MAX as u128;
    for vertical in [true, false] {
        // One example, two examples, a step of two, and the smaller neighbours as a control.
        for (samples, step) in [
            (vec![top - 1], 1i128),
            (vec![top - 2, top - 1], 1),
            (vec![top - 5, top - 3], 2),
            (vec![top, top + 1], 1),
            (vec![9_999_999_999_999_999_998, 9_999_999_999_999_999_999], 1),
            (vec![41, 42], 1),
        ] {
            let mut app = ready(&ctx);
            let n = samples.len() as u32;
            let cells: Vec<_> = samples.iter().enumerate().map(|(i, v)| (i as u32, text(&id(*v)))).collect();
            put(&mut app, vertical, &cells);
            select(&mut app, vertical, 0, n - 1);
            assert!(app.smart_fill_to_mode_checked(n + 3, vertical, FillMode::Smart, true));
            let last = *samples.last().unwrap() as i128;
            let mut want: Vec<_> = samples.iter().map(|v| Value::Text(id(*v).into())).collect();
            want.extend((1..=4).map(|k| Value::Text(id((last + k * step) as u128).into())));
            assert_eq!(line(&app, vertical, n + 4), want);
            assert_eq!(app.undo.depth(), (1, 0));
            // Copies, then the sequence again, then one step back to the examples only.
            app.reapply_last_fill(FillMode::CopyCells);
            let copy = Value::Text(id(samples[0]).into());
            assert_eq!(line(&app, vertical, n + 1)[n as usize], copy);
            app.reapply_last_fill(FillMode::FillSeries);
            assert_eq!(line(&app, vertical, n + 4), want);
            app.do_undo_now(false);
            app.do_undo_now(false);
            app.do_undo_now(false);
            assert_eq!(line(&app, vertical, n + 1)[n as usize], Value::Empty);
        }
        // Backwards: the examples follow the free cells.
        let mut app = ready(&ctx);
        put(&mut app, vertical, &[(4, text(&id(top + 2))), (5, text(&id(top + 3)))]);
        select(&mut app, vertical, 4, 5);
        assert!(app.smart_fill_to_mode_checked(0, vertical, FillMode::Smart, true));
        let want: Vec<_> = (0..6).map(|i| Value::Text(id(top - 2 + i).into())).collect();
        assert_eq!(line(&app, vertical, 6), want);
        // Leading zeros keep their width.
        let mut app = ready(&ctx);
        put(&mut app, vertical, &[(0, text("A-0009223372036854775806"))]);
        select(&mut app, vertical, 0, 0);
        assert!(app.smart_fill_to_mode_checked(2, vertical, FillMode::Smart, true));
        assert_eq!(line(&app, vertical, 3)[2], Value::Text("A-0009223372036854775808".into()));
    }
}

#[test]
fn m5p1_518_growth_that_cannot_be_continued_changes_nothing() {
    let _env = TestEnv::new("m5p1-518");
    let ctx = egui::Context::default();
    for vertical in [true, false] {
        // Within the range the series goes on, in both directions.
        let mut app = ready(&ctx);
        put(&mut app, vertical, &[(3, num(1.0)), (4, num(10.0))]);
        select(&mut app, vertical, 3, 4);
        assert!(app.smart_fill_to_mode_checked(6, vertical, FillMode::GrowthTrend, true));
        select(&mut app, vertical, 3, 4);
        assert!(app.smart_fill_to_mode_checked(1, vertical, FillMode::GrowthTrend, true));
        for (got, want) in line(&app, vertical, 7).into_iter().zip([0.0, 0.01, 0.1, 1.0, 10.0, 100.0, 1000.0]) {
            let got = match got { Value::Number(n) => n, Value::Empty => 0.0, other => panic!("{other:?}") };
            assert!((got - want).abs() <= want * 1e-9, "{got} {want}");
        }

        // Out of range at the far end, or examples a growth cannot go through.
        for (cells, last) in [
            (vec![num(1.0), num(10.0)], 309u32),
            (vec![num(1.0), num(0.1)], 330),
            (vec![num(1.0), text("十")], 6),
            (vec![num(0.0), num(10.0)], 6),
            (vec![num(-1.0), num(-10.0)], 6),
            (vec![num(5.0)], 6),
        ] {
            let mut app = ready(&ctx);
            let n = cells.len() as u32;
            let cells: Vec<_> = cells.into_iter().enumerate().map(|(i, c)| (i as u32, c)).collect();
            put(&mut app, vertical, &cells);
            put(&mut app, vertical, &[(n, text("保留"))]);
            app.undo.clear();
            select(&mut app, vertical, 0, n - 1);
            let before = line(&app, vertical, last + 1);
            assert!(!app.smart_fill_to_mode_checked(last, vertical, FillMode::GrowthTrend, true));
            assert_eq!(line(&app, vertical, last + 1), before);
            assert_eq!(app.undo.depth(), (0, 0));
            assert!(app.status.contains("增长趋势"), "{}", app.status);

            // Chosen from the fill options, the finished fill stays as it is.
            select(&mut app, vertical, 0, n - 1);
            assert!(app.smart_fill_to_mode_checked(last, vertical, FillMode::Smart, true));
            let filled = line(&app, vertical, last + 1);
            app.reapply_last_fill(FillMode::GrowthTrend);
            assert_eq!(line(&app, vertical, last + 1), filled);
            assert_eq!(app.undo.depth(), (1, 0));
            assert!(app.status.contains("增长趋势"), "{}", app.status);
            // The options stay usable.
            app.reapply_last_fill(FillMode::CopyCells);
            assert_eq!(line(&app, vertical, last + 1)[last as usize], cells[(last - n) as usize % cells.len()].1.value);
        }

        // Several lines at once: one that fails holds back the others as well.
        let mut app = ready(&ctx);
        for (i, v) in [(0u32, 1.0), (1, 10.0)] {
            let (r, c) = at(vertical, i);
            app.wb.sheet_mut(0).set(r, c, num(v));
            let (r, c) = if vertical { (r, 1) } else { (1, c) };
            app.wb.sheet_mut(0).set(r, c, num(-v));
        }
        app.sel = (0, 0);
        app.sel_end = (1, 1);
        assert!(!app.smart_fill_to_mode_checked(5, vertical, FillMode::GrowthTrend, true));
        assert_eq!(line(&app, vertical, 4)[2..], [Value::Empty, Value::Empty]);

        // A straight line past the range and a date past the calendar are refused alike.
        let mut app = ready(&ctx);
        put(&mut app, vertical, &[(0, num(1.0e308)), (1, num(1.5e308))]);
        select(&mut app, vertical, 0, 1);
        assert!(!app.smart_fill_to_mode_checked(3, vertical, FillMode::LinearTrend, true));
        assert_eq!(line(&app, vertical, 4)[2..], [Value::Empty, Value::Empty]);
        let mut app = ready(&ctx);
        put(&mut app, vertical, &[(0, num(2_958_465.0))]);
        select(&mut app, vertical, 0, 0);
        assert!(!app.smart_fill_to_mode_checked(2, vertical, FillMode::Months, true));
        assert_eq!(line(&app, vertical, 3)[1..], [Value::Empty, Value::Empty]);
        // Dec 16, 9999 + one month is out of bounds, even if adding one day is valid.
        put(&mut app, vertical, &[(0, num(2_958_450.0))]);
        select(&mut app, vertical, 0, 0);
        assert!(!app.smart_fill_to_mode_checked(1, vertical, FillMode::Months, true));
        assert_eq!(line(&app, vertical, 2)[1], Value::Empty);
    }
}

fn formula(s: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(s.into()) }
}

fn put_rows(app: &mut SheetApp, rows: &[(u32, u32, &[&str])]) {
    for (r, c, cells) in rows {
        for (i, s) in cells.iter().enumerate() {
            let cell = match s.parse::<f64>() {
                _ if s.starts_with('=') => formula(s),
                Ok(n) => num(n),
                Err(_) => text(s),
            };
            app.wb.sheet_mut(0).set(*r, *c + i as u32, cell);
        }
    }
}

/// Runs the background work of a workbook until nothing is left to calculate.
fn settle(app: &mut SheetApp, ctx: &egui::Context) {
    crate::audit_history_tests::wait(
        app,
        "重算",
        |a| a.tasks.recalc_pending() || !a.doc.calc.deps_built || a.doc.calc.bg_recalc_rx.is_some(),
        |a| {
            a.poll_silent_recalc();
            a.start_silent_recalc(ctx);
        },
    );
}

#[test]
fn m5p1_39_replaced_references_are_read_from_the_source_at_the_next_refresh() {
    use sheetcore::xlinks::{ExternalBook, build_book_filters};
    let env = TestEnv::new("m5p1-39");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut source = sheetcore::Workbook::new_blank();
    source.sheets[0].name = "Data".into();
    source.sheets[0].set(1, 1, num(111.0));
    source.sheets[0].set(2, 2, num(777.0));
    sheetcore::xlsx::save_atomic(&env.path("Price.xlsx"), &source).unwrap();
    for rows in [1023u32, 1024] {
        let path = env.path(&format!("report{rows}.xlsx"));
        let mut wb = sheetcore::Workbook::new_blank();
        wb.path = Some(path.clone());
        wb.links.push(ExternalBook {
            index: 1,
            target: "Price.xlsx".into(),
            sheets: vec!["Data".into()],
            ..Default::default()
        });
        for r in 0..rows {
            wb.sheets[0].set(r, 0, formula("=[1]Data!B2"));
        }
        assert_eq!(sheetcore::xlinks::refresh(&mut wb).ok, 1);
        sheetcore::formula::recalc_all_force(&mut wb);
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

        let mut app = crate::audit_history_tests::open(&path, "Editor");
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.app.prefs.backup_enabled = false;
        settle(&mut app, &ctx);
        let refreshed = |app: &mut SheetApp, cell: (u32, u32), want: f64, step: &str| {
            settle(app, &ctx);
            crate::doc_io::xlinks::request_refresh(app, &ctx, Some(1));
            crate::audit_history_tests::wait(
                app,
                "同步",
                |a| a.app.xlink_bg_rx.as_ref().is_some_and(|j| j.is_manual()),
                |a| a.poll_auto_xlinks(&ctx),
            );
            settle(app, &ctx);
            let book = &app.wb.links[0];
            let used = build_book_filters(&app.wb)[0].resolve(&book.sheets, &book.defined_names);
            for other in [(1, 1), (2, 2)] {
                assert_eq!(used.includes_cell(0, other.0, other.1), other == cell, "{rows} {step}");
            }
            for r in [0, rows / 2, rows - 1] {
                assert_eq!(app.wb.sheet(0).value(r, 0), Value::Number(want), "{rows} {step}");
            }
        };
        refreshed(&mut app, (1, 1), 111.0, "opened");
        app.find.in_formula = true;
        app.find.find = "B2".into();
        app.find.replace = "C3".into();
        app.replace_all();
        crate::audit_history_tests::wait(
            &mut app,
            "替换",
            |a| a.find_jobs.find_scan.is_some(),
            |a| a.poll_find_scan(),
        );
        assert_eq!(app.wb.sheet(0).formula_of(rows - 1, 0), Some("=[1]Data!C3"));
        refreshed(&mut app, (2, 2), 777.0, "replaced");
        assert!(app.apply_undo(false));
        refreshed(&mut app, (1, 1), 111.0, "undone");
        assert!(app.apply_undo(true));
        refreshed(&mut app, (2, 2), 777.0, "redone");
    }
}

#[test]
fn m5p1_147_converting_a_selection_leaves_wrong_digit_groups_alone() {
    let _env = TestEnv::new("m5p1-147");
    let ctx = egui::Context::default();
    let mut app = ready(&ctx);
    let kept = ["1,2", "12,34", "1,2,3", "1,,000", "12,34%", "1.2,34", "NaN", "Inf", "1e999", "01234567890123456"];
    let converted = [("1,234", 1234.0), ("1,000.01", 1000.01), ("1,234,567.89", 1_234_567.89), ("99", 99.0)];
    for (r, s) in kept.iter().chain(converted.iter().map(|(s, _)| s)).enumerate() {
        app.wb.sheet_mut(0).set(r as u32, 0, text(s));
    }
    let n = (kept.len() + converted.len()) as u32;
    let marked: Vec<u32> = sheetcore::errors::scan_wb(&app.wb, 0).iter().map(|i| i.row).collect();
    assert_eq!(marked, (kept.len() as u32..n).collect::<Vec<_>>());
    app.sel = (0, 0);
    app.sel_end = (n - 1, 0);
    assert_eq!(app.convert_selection_text_to_numbers(), converted.len());
    let values = |app: &SheetApp| (0..n).map(|r| app.wb.sheet(0).value(r, 0)).collect::<Vec<_>>();
    let texts = kept.iter().map(|s| Value::text(*s));
    let want: Vec<_> = texts.clone().chain(converted.iter().map(|(_, v)| Value::Number(*v))).collect();
    assert_eq!(values(&app), want);
    assert_eq!(app.undo.depth(), (1, 0));
    assert!(app.apply_undo(false));
    let before: Vec<_> = texts.chain(converted.iter().map(|(s, _)| Value::text(*s))).collect();
    assert_eq!(values(&app), before);
}

#[test]
fn m5p1_440_the_filter_list_keeps_its_choice_when_the_format_changes() {
    let env = TestEnv::new("m5p1-440");
    let _chinese = env.chinese_controls();
    let ctx = egui::Context::default();
    let frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
        let _ = ctx.run(input, |ctx| app.filter_dialog(ctx));
    };
    // Opens the list, types into its search box and confirms with Enter.
    let confirm = |app: &mut SheetApp, search: &str| {
        app.dialogs.data.filter_popup = crate::FilterPopup::open_for_range_in_workbook(
            &app.wb, 0, app.doc_gen, (0, 0, 3, 0), 0, egui::pos2(80.0, 60.0), Some(ctx.clone()),
        );
        frame(app, vec![]);
        frame(app, vec![]);
        if !search.is_empty() {
            frame(app, vec![egui::Event::Text(search.into())]);
        }
        let key = egui::Key::Enter;
        let modifiers = egui::Modifiers::NONE;
        frame(app, vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }]);
        assert!(app.dialogs.data.filter_popup.is_none());
    };
    let check = |app: &SheetApp, step: &str| {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.hidden_rows.intervals(), &[(2, 3)], "{step}");
        assert_eq!(sh.value(0, 2), Value::Number(0.125), "{step}");
    };
    let mut app = ready(&ctx);
    put_rows(&mut app, &[(0, 0, &["Amount"]), (1, 0, &["0.125"]), (2, 0, &["0.25"]), (3, 0, &["0.5"])]);
    app.wb.sheet_mut(0).set(0, 2, formula("=SUBTOTAL(9,A2:A4)"));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.start_filter();
    app.recalc_all_and_deps_adaptive();
    confirm(&mut app, "0.125");
    check(&app, "chosen");
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.ribbon_action("PercentStyle", &ctx);
    app.ribbon_action("IncreaseDecimal", &ctx);
    assert_eq!(app.wb.display_cell(0, 1, 0), "12.5%");
    check(&app, "formatted");
    app.ribbon_action("FilterReapply", &ctx);
    check(&app, "reapplied");
    confirm(&mut app, "");
    check(&app, "confirmed without a change");
    confirm(&mut app, "12.5");
    check(&app, "chosen by the new label");
    let path = env.path("filter.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    check(&app, "reopened");
    sheetcore::formula::recalc_all_force(&mut app.wb);
    check(&app, "calculated");
}

/// A7:B9 is a table whose second column repeats the first and shows only the rows with 1.
fn growing_table(app: &mut SheetApp, advanced: bool) {
    use sheetcore::{sort_filter::Filter, table::Table};
    put_rows(app, &[
        (6, 0, &["Code", "Value"]),
        (7, 0, &["1", "=A8"]),
        (8, 0, &["2", "=A9"]),
        (0, 3, &["Tag", "10", "Tag"]),
        (1, 3, &["yes", "10", "yes"]),
        (2, 3, &["no", "90"]),
        (0, 7, &["=SUBTOTAL(9,B8:B10)", "=SUBTOTAL(9,E2:E3)"]),
    ]);
    let mut f = Filter::new(6, 0, 8, 1);
    f.allows.insert(1, ["1".to_string()].into_iter().collect());
    let sh = app.wb.sheet_mut(0);
    sh.tables.push(Table {
        name: "Tab1".into(),
        display: "Tab1".into(),
        range: (6, 0, 8, 1),
        header_row: true,
        columns: vec!["Code".into(), "Value".into()],
        column_ids: vec![1, 2],
        filter: Some(Box::new(f)),
        ..Default::default()
    });
    app.recalc_all_and_deps_adaptive();
    app.recalc_filter_hidden();
    app.recalc_all_and_deps_adaptive();
    if advanced {
        app.apply_adv_filter_dlg(&crate::AdvFilterDlg {
            list_range: "D1:D3".into(),
            criteria_range: "F1:F2".into(),
            in_place: true,
            copy_to: String::new(),
            unique_only: false,
            msg: String::new(),
        })
        .unwrap();
    }
}

#[test]
fn m5p1_517_a_new_table_row_is_filtered_by_its_calculated_value() {
    let env = TestEnv::new("m5p1-517");
    let ctx = egui::Context::default();
    for (typed, shown) in [("1", true), ("2", false)] {
        for advanced in [false, true] {
            for manual in [false, true] {
                let case = format!("{typed} advanced={advanced} manual={manual}");
                let mut app = ready(&ctx);
                growing_table(&mut app, advanced);
                if manual {
                    app.doc.calc.manual_calc = true;
                    app.wb.calc_manual = true;
                }
                let check = |wb: &sheetcore::Workbook, grown: bool, calculated: bool, step: &str| {
                    let sh = wb.sheet(0);
                    let mut hidden = vec![(8, if grown && !shown { 9 } else { 8 })];
                    if advanced {
                        hidden.insert(0, (2, 2));
                    }
                    assert_eq!(sh.hidden_rows.intervals(), hidden, "{case} {step}");
                    let last = if grown { 9 } else { 8 };
                    assert_eq!(sh.tables[0].range, (6, 0, last, 1), "{case} {step}");
                    let value = if grown { Value::Number(typed.parse().unwrap()) } else { Value::Empty };
                    assert_eq!(sh.value(9, 1), value, "{case} {step}");
                    if calculated {
                        let sum = if grown && shown { 2.0 } else { 1.0 };
                        assert_eq!(sh.value(0, 7), Value::Number(sum), "{case} {step}");
                        let other = if advanced { 10.0 } else { 100.0 };
                        assert_eq!(sh.value(0, 8), Value::Number(other), "{case} {step}");
                    }
                };
                check(&app.wb, false, true, "before");
                crate::audit_history_tests::type_in(&mut app, 9, 0, typed);
                check(&app.wb, true, !manual, "typed");
                for (redo, step) in [(false, "undone"), (true, "redone")] {
                    assert!(app.apply_undo(redo));
                    check(&app.wb, redo, !manual, step);
                }
                let path = env.path("grown.xlsx");
                sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
                let mut disk = sheetcore::xlsx::load(&path).unwrap();
                check(&disk, true, !manual, "reopened");
                sheetcore::formula::recalc_all_force(&mut disk);
                check(&disk, true, true, "calculated");
            }
        }
    }
}

#[test]
fn m5p1_517_both_sides_of_a_room_filter_the_new_row_alike() {
    let env = TestEnv::new("m5p1-517-room");
    for typed in ["1", "2"] {
        let (mut host, mut guest) = crate::edit_filter_regression_tests::collab_pair(&env, |wb| {
            let mut seed = ready(&egui::Context::default());
            growing_table(&mut seed, false);
            wb.sheets = seed.wb.sheets.clone();
        });
        for side in [0, 1] {
            let app = if side == 0 { &mut host } else { &mut guest };
            app.recalc_all_and_deps_adaptive();
            assert_eq!(app.wb.sheet(0).hidden_rows.intervals(), &[(8, 8)]);
        }
        crate::audit_history_tests::type_in(&mut guest, 9, 0, typed);
        let hidden = [(8, if typed == "1" { 8 } else { 9 })];
        let sum = if typed == "1" { 2.0 } else { 1.0 };
        let good = |app: &SheetApp| {
            let sh = app.wb.sheet(0);
            sh.tables[0].range == (6, 0, 9, 1)
                && sh.value(9, 1) == Value::Number(typed.parse().unwrap())
                && sh.hidden_rows.intervals() == hidden
                && sh.value(0, 7) == Value::Number(sum)
        };
        crate::data_reorder::until(&mut host, &mut guest, |h, g| good(h) && good(g));
    }
}

#[test]
fn m5p1_1630_only_real_dependents_are_selected() {
    let env = TestEnv::new("m5p1-1630");
    let ctx = egui::Context::default();
    let build = || {
        let mut app = ready(&ctx);
        put_rows(&mut app, &[
            (4, 0, &["8"]),
            (5, 0, &["3"]),
            (5, 2, &["=A6*2", "=C6*2"]),
            (104, 0, &["=TODAY()", "=A105+1"]),
        ]);
        app.wb.sheet_mut(0).hidden_rows_user.insert(104);
        app.recalc_all_and_deps_adaptive();
        app
    };
    let jump = |app: &mut SheetApp, from: (u32, u32), all: bool| {
        app.sel = from;
        app.sel_end = from;
        app.doc.view.extra_sel.clear();
        app.jump_precedents_or_dependents(false, all);
        let mut rects = app.sel_rects();
        rects.sort_unstable();
        rects
    };
    let mut app = build();
    assert_eq!(jump(&mut app, (5, 0), false), [(5, 2, 5, 2)]);
    assert_eq!(jump(&mut app, (5, 0), true), [(5, 2, 5, 2), (5, 3, 5, 3)]);
    app.clear_rects(crate::ClearPart::Contents);
    let path = env.path("cleared.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let disk = sheetcore::xlsx::load(&path).unwrap();
    for wb in [&app.wb, &disk] {
        let sh = wb.sheet(0);
        assert_eq!(sh.formula_of(104, 0), Some("=TODAY()"));
        assert_eq!(sh.formula_of(104, 1), Some("=A105+1"));
        assert_eq!((sh.formula_of(5, 2), sh.formula_of(5, 3)), (None, None));
    }
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).formula_of(5, 3), Some("=C6*2"));

    // A cell nothing refers to selects nothing, at either depth.
    for all in [false, true] {
        let mut app = build();
        assert_eq!(jump(&mut app, (4, 0), all), [(4, 0, 4, 0)]);
        assert!(app.status.contains("没有其他单元格引用"), "{}", app.status);
        // The volatile formula does have a dependent of its own.
        assert_eq!(jump(&mut app, (104, 0), all), [(104, 1, 104, 1)]);
        assert_eq!(app.wb.sheet(0).formula_of(104, 1), Some("=A105+1"));
    }
}

#[test]
fn m5p1_1630_a_cut_off_search_says_that_it_is_not_complete() {
    let _env = TestEnv::new("m5p1-1630-many");
    let ctx = egui::Context::default();
    let mut app = ready(&ctx);
    put_rows(&mut app, &[(0, 0, &["1"])]);
    for r in 0..5000 {
        app.wb.sheet_mut(0).set(r, 2, formula("=$A$1+1"));
    }
    app.wb.sheet_mut(0).set(0, 4, formula("=C5000*2"));
    sheetcore::formula::recalc_all(&mut app.wb);
    app.set_deps(sheetcore::formula::deps::Deps::build(&app.wb).into());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.jump_precedents_or_dependents(false, false);
    assert!(app.status.contains("只选中了其中一部分"), "{}", app.status);

    // The whole result of a formula follows it, also where another formula reads a later cell of it.
    let mut app = ready(&ctx);
    put_rows(&mut app, &[(0, 0, &["1"]), (0, 6, &["=SEQUENCE(3,1,A1)"]), (0, 8, &["=G3+1"])]);
    app.recalc_all_and_deps_adaptive();
    assert_eq!(app.wb.sheet(0).value(0, 8), Value::Number(4.0));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.jump_precedents_or_dependents(false, true);
    let mut rects = app.sel_rects();
    rects.sort_unstable();
    assert_eq!(rects, [(0, 6, 0, 6), (0, 8, 0, 8)]);
    assert!(!app.status.contains("一部分"), "{}", app.status);
}
