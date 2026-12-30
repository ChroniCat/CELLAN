use super::*;
use std::time::{Duration, Instant};

/// Fills an unrelated column until the workbook holds `total` cells.
fn pad_to(app: &mut SheetApp, total: usize) {
    let sheet = app.wb.sheet_mut(0);
    let mut row = 0;
    while sheet.len() < total {
        sheet.set(row, 20, number(1.0));
        row += 1;
    }
    assert_eq!(app.wb.sheets.iter().map(|s| s.len()).sum::<usize>(), total);
}

/// Results and dependencies as they are once a workbook has been opened.
fn settled(app: &mut SheetApp) {
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.wb.dirty = false;
}

fn settle(app: &mut SheetApp, pending: fn(&SheetApp) -> bool) {
    let start = Instant::now();
    while pending(app) {
        app.poll_async_ui_jobs();
        app.poll_silent_recalc();
        assert!(start.elapsed() < Duration::from_secs(10), "{}", app.status);
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn reopened(env: &TestEnv, app: &SheetApp, name: &str) -> sheetcore::Workbook {
    let path = env.path(name);
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    sheetcore::xlsx::load(&path).unwrap()
}

fn goal_app(env: &TestEnv, ctx: &egui::Context, a1: Cell, total: usize) -> Box<SheetApp> {
    let mut app = super::app(env, ctx);
    app.wb.sheet_mut(0).set(0, 0, a1);
    app.wb.sheet_mut(0).set(0, 1, formula("=A1*2"));
    pad_to(&mut app, total);
    settled(&mut app);
    let dialog = &mut app.dialogs.what_if;
    dialog.goal_dlg = true;
    dialog.goal_target = "B1".into();
    dialog.goal_goal = "6".into();
    dialog.goal_input = "A1".into();
    app
}

fn solve(app: &mut SheetApp, ctx: &egui::Context) {
    Screen::new(ctx, |app, ctx| app.goal_window(ctx)).click(app, "求解", 0);
    settle(app, |app| app.doc.calc.bg_goal_seek_rx.is_some());
}

#[test]
fn m5p1_1114_a_formula_is_never_replaced_by_the_solved_number() {
    let env = TestEnv::new("m5p1-1114-formula");
    for total in [2000, 2001] {
        let ctx = egui::Context::default();
        let mut app = goal_app(&env, &ctx, formula("=1+2"), total);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(6.0), "目标已经达到");
        solve(&mut app, &ctx);
        assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some("=1+2"), "{total} 格：可变单元格的公式");
        assert_eq!(app.undo.depth(), (0, 0), "{total} 格：没有历史");
        assert!(!app.wb.dirty);
        assert!(app.dialogs.what_if.goal_preview.is_none(), "{total} 格：没有可接受的结果");
        let message = app.dialogs.what_if.goal_msg.clone();
        assert!(message.contains("A1") && message.contains("公式"), "{total} 格：{message}");
        let disk = reopened(&env, &app, &format!("formula-{total}.xlsx"));
        assert_eq!(disk.sheet(0).formula_of(0, 0), Some("=1+2"));
        assert_eq!(disk.sheet(0).value(0, 1), Value::Number(6.0));
    }
}

#[test]
fn m5p1_1114_both_sizes_preview_before_anything_is_written() {
    let env = TestEnv::new("m5p1-1114-preview");
    for total in [2000, 2001] {
        for accept in [true, false] {
            let ctx = egui::Context::default();
            let mut app = goal_app(&env, &ctx, number(1.0), total);
            solve(&mut app, &ctx);
            let found = app.dialogs.what_if.goal_preview.as_ref().map(|(_, x)| *x);
            assert!(
                found.is_some_and(|x| (x - 3.0).abs() < 1e-6),
                "{total} 格：先给预览，{found:?} {}",
                app.dialogs.what_if.goal_msg
            );
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0), "{total} 格：接受前不改原值");
            assert_eq!(app.undo.depth(), (0, 0));

            let screen = Screen::new(&ctx, |app, ctx| app.goal_window(ctx));
            assert!(screen.shows(&mut app, "求解预览"), "{total} 格：窗口显示预览");
            screen.click(&mut app, if accept { "接受结果" } else { "还原原值" }, 0);
            settle(&mut app, |app| app.doc.calc.bg_recalc_rx.is_some());
            let expected = if accept { (3.0, 6.0, 1) } else { (1.0, 2.0, 0) };
            let sheet = app.wb.sheet(0);
            let (Value::Number(a1), Value::Number(b1)) = (sheet.value(0, 0), sheet.value(0, 1)) else {
                panic!("A1/B1 应为数字");
            };
            assert!((a1 - expected.0).abs() < 1e-6 && (b1 - expected.1).abs() < 1e-6, "{total} 格 接受={accept}：{a1} {b1}");
            assert_eq!(app.undo.depth().0, expected.2);
            if accept {
                assert!(app.apply_undo(false));
                assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
            }
        }
    }
}

#[test]
fn m5p1_1114_a_constant_that_already_meets_the_goal_changes_nothing() {
    let env = TestEnv::new("m5p1-1114-met");
    for total in [2000, 2001] {
        let ctx = egui::Context::default();
        let mut app = goal_app(&env, &ctx, number(3.0), total);
        solve(&mut app, &ctx);
        assert!(app.dialogs.what_if.goal_preview.is_none(), "{total} 格");
        assert_eq!(app.undo.depth(), (0, 0), "{total} 格");
        assert!(!app.wb.dirty, "{total} 格");
        let message = &app.dialogs.what_if.goal_msg;
        assert!(message.contains("已是目标值"), "{total} 格：{message}");
    }
}

/// A1 =E1+F1, B1:C1 =1/=2, A2:A3 10/20, and A1:C3 selected.
fn table_app(env: &TestEnv, ctx: &egui::Context, total: usize, row: &str, col: &str) -> Box<SheetApp> {
    let mut app = super::app(env, ctx);
    let sheet = app.wb.sheet_mut(0);
    for (r, c, cell) in [
        (0, 0, formula("=E1+F1")),
        (0, 1, formula("=1")),
        (0, 2, formula("=2")),
        (1, 0, number(10.0)),
        (2, 0, number(20.0)),
    ] {
        sheet.set(r, c, cell);
    }
    if total > 0 {
        pad_to(&mut app, total);
    }
    settled(&mut app);
    app.sel = (0, 0);
    app.sel_end = (2, 2);
    let dialog = &mut app.dialogs.what_if;
    dialog.dtable_dlg = true;
    dialog.dtable_row = row.into();
    dialog.dtable_col = col.into();
    app
}

fn run_table(app: &mut SheetApp, ctx: &egui::Context) -> (Value, Value) {
    Screen::new(ctx, |app, ctx| app.dtable_window(ctx)).click(app, "确定", 0);
    settle(app, |app| app.doc.calc.bg_data_table_rx.is_some());
    (app.wb.sheet(0).value(1, 1), app.wb.sheet(0).value(2, 2))
}

#[test]
fn m5p1_1015_a_mistyped_input_cell_is_reported_instead_of_ignored() {
    let env = TestEnv::new("m5p1-1015");
    let number = Value::Number;
    for total in [0, 2010] {
        let ctx = egui::Context::default();
        let mut two = table_app(&env, &ctx, total, "E1", "F1");
        assert_eq!(run_table(&mut two, &ctx), (number(11.0), number(22.0)), "双变量，{total} 格");
        let mut one = table_app(&env, &ctx, total, " ", "F1");
        assert_eq!(run_table(&mut one, &ctx), (number(1.0), number(2.0)), "留空行输入，{total} 格");

        for (row, col, wrong) in [("E0", "F1", "E0"), ("E1", "F0", "F0"), ("E1", "收入", "收入")] {
            let mut app = table_app(&env, &ctx, total, row, col);
            assert_eq!(run_table(&mut app, &ctx), (Value::Empty, Value::Empty), "{row}/{col}，{total} 格");
            assert_eq!(app.undo.depth(), (0, 0));
            assert!(!app.wb.dirty);
            assert!(app.dialogs.what_if.dtable_dlg, "窗口保持打开以便更正");
            assert_eq!((app.dialogs.what_if.dtable_row.as_str(), app.dialogs.what_if.dtable_col.as_str()), (row, col));
            let message = app.dialogs.what_if.dtable_msg.clone();
            assert!(message.contains(wrong), "{message}");
            // Correcting the address in place runs the two-variable table.
            app.dialogs.what_if.dtable_row = "E1".into();
            app.dialogs.what_if.dtable_col = "F1".into();
            assert_eq!(run_table(&mut app, &ctx), (number(11.0), number(22.0)));
        }
    }
}
