#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use super::*;
use crate::test_env::FixtureSheets as _;

fn band(i: u32, columns: bool) -> (u32, u32, u32, u32) {
    if columns {
        (0, i, MAX_ROWS - 1, i)
    } else {
        (i, 0, i, MAX_COLS - 1)
    }
}

fn setup(ctx: &egui::Context, columns: bool) -> Box<SheetApp> {
    let mut a = fresh(ctx);
    for i in 0..6 {
        let (r, c, _, _) = band(i, columns);
        a.wb.fixture_sheet_mut(0)
            .set(r, c, number(f64::from(i + 1)));
    }
    a
}

fn values(a: &SheetApp, columns: bool, count: u32) -> Vec<Value> {
    (0..count)
        .map(|i| {
            let (r, c, _, _) = band(i, columns);
            a.wb.sheet(0).value(r, c)
        })
        .collect()
}

#[test] // #538. Actual Ctrl+- dispatch, including the row-number/index boundary.
fn minus_keeps_the_outside_tail_until_the_true_full_column() {
    let env = TestEnv::new("m2x04-minus");
    env.sc("SC_AUTO_SHARE", "0");
    for end in [999_999, 1_000_000, MAX_ROWS - 2, MAX_ROWS - 1] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        a.wb.fixture_sheet_mut(0).set(MAX_ROWS - 1, 0, text("keep"));
        a.wb.fixture_sheet_mut(0)
            .set(MAX_ROWS - 1, 1, text("right"));
        select(&mut a, (0, 0, end, 0));
        let before = state(&a);
        run_keys(&mut a, &ctx, vec![ctrl_key_event(egui::Key::Minus)]);
        crate::edit_regression_tests::m204_probe_file(&env, &a.wb, &format!("minus-{end}"));
        if end < MAX_ROWS - 1 {
            assert!(
                a.dialogs
                    .cell_sheet
                    .shift_cells_dlg
                    .as_ref()
                    .is_some_and(|d| !d.insert),
                "end={end}"
            );
            assert_eq!(state(&a), before);
        } else {
            assert!(a.dialogs.cell_sheet.shift_cells_dlg.is_none());
            assert_eq!(a.wb.sheet(0).value(MAX_ROWS - 1, 0), Value::text("right"));
            assert!(a.apply_undo(false));
        }
        assert_eq!(a.wb.sheet(0).value(MAX_ROWS - 1, 0), Value::text("keep"));
        assert_eq!(a.wb.sheet(0).value(MAX_ROWS - 1, 1), Value::text("right"));
    }
}

#[test] // #1067
fn ribbon_axis_applies_each_nonadjacent_band_in_one_step() {
    let env = TestEnv::new("m2x04-axis-command");
    env.sc("SC_AUTO_SHARE", "0");
    for col in [false, true] {
        for cmd in ["insert", "delete", "key"] {
            let ctx = egui::Context::default();
            let mut a = setup(&ctx, col);
            let before = values(&a, col, 6);
            select(&mut a, band(1, col));
            also(&mut a, band(4, col));
            match cmd {
                "key" => run_keys(&mut a, &ctx, vec![ctrl_key_event(egui::Key::Minus)]),
                "insert" => a.ribbon_action(if col { "InsertColumn" } else { "InsertRow" }, &ctx),
                _ => a.ribbon_action(if col { "DeleteColumn" } else { "DeleteRow" }, &ctx),
            }
            let expected = if cmd == "insert" {
                vec![1, 0, 2, 3, 4, 0, 5, 6]
            } else {
                vec![1, 3, 4, 6, 0, 0, 0, 0]
            };
            assert_eq!(
                values(&a, col, 8),
                expected
                    .into_iter()
                    .map(|n| if n == 0 {
                        Value::Empty
                    } else {
                        Value::Number(f64::from(n))
                    })
                    .collect::<Vec<_>>(),
                "{col} {cmd} {}",
                a.status
            );
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            assert_eq!(values(&a, col, 6), before);
        }
    }
}

#[test] // #589
fn context_axis_delete_hide_and_unhide_use_normalized_membership() {
    let env = TestEnv::new("m2x04-ctx-axis");
    env.sc("SC_AUTO_SHARE", "0");
    for col in [false, true] {
        for (first, second, extend) in [(1, 2, true), (1, 2, false), (2, 1, false), (1, 3, false)] {
            for op in 0..3 {
                let ctx = egui::Context::default();
                let mut a = setup(&ctx, col);
                let before = values(&a, col, 6);
                let _ = a.select_axis_header(first, col, false, false);
                let _ = a.select_axis_header(second, col, !extend, extend);
                for index in [first, second] {
                    assert!(a.sel_rects().iter().any(|&(r1, c1, r2, c2)| if col {
                        c1 <= index && index <= c2
                    } else {
                        r1 <= index && index <= r2
                    }));
                }
                let included = |i| i == first || i == second;
                let hidden = |a: &SheetApp, i| {
                    if col {
                        a.wb.sheet(0).hidden_cols.contains(&i)
                    } else {
                        a.wb.sheet(0).hidden_rows_user.contains(&i)
                    }
                };
                if op == 2 {
                    let s = a.wb.fixture_sheet_mut(0);
                    for i in [first, second] {
                        if col {
                            s.hidden_cols.insert(i);
                        } else {
                            s.hidden_rows_user.insert(i);
                        }
                    }
                }
                let act = match (col, op) {
                    (true, 0) => CtxAct::DeleteCols,
                    (false, 0) => CtxAct::DeleteRows,
                    (true, 1) => CtxAct::HideCols,
                    (false, 1) => CtxAct::HideRows,
                    (true, _) => CtxAct::UnhideCols,
                    (false, _) => CtxAct::UnhideRows,
                };
                a.ctx_menu_run(act, second as usize, &ctx);
                assert_eq!(
                    a.undo.depth(),
                    (1, 0),
                    "{col}/{first}/{second}/{op} {}",
                    a.status
                );
                if op == 0 {
                    let expected = (0..6)
                        .filter(|&i| !included(i))
                        .map(|i| Value::Number(f64::from(i + 1)))
                        .collect::<Vec<_>>();
                    assert_eq!(values(&a, col, 4), expected);
                } else {
                    for i in 0..6 {
                        assert_eq!(hidden(&a, i), op == 1 && included(i), "op {op} axis {i}");
                    }
                }
                assert!(a.apply_undo(false));
                assert_eq!(values(&a, col, 6), before);
                for i in 0..6 {
                    assert_eq!(hidden(&a, i), op == 2 && included(i));
                }
            }
        }
    }
}

#[test] // #1194
fn inline_insert_default_and_enter_match_but_a_typed_one_is_explicit() {
    let env = TestEnv::new("m2x04-insert-count");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    for method in ["button", "enter", "typed1"] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        a.wb.fixture_sheet_mut(0).set(12, 0, text("footer"));
        ui_frame(&mut a, &ctx, vec![]);
        select(&mut a, (1, 0, 2, MAX_COLS - 1));
        also(&mut a, (5, 0, 7, MAX_COLS - 1));
        a.interaction.ctx_menu = Some(CtxMenuState {
            pos: egui::pos2(80., 115.),
            frame: ctx.cumulative_pass_nr(),
            sub: None,
            kind: CtxKind::Rows,
            idx: 1,
            key: 0,
            sub_key: 0,
        });
        for _ in 0..6 {
            ui_frame(&mut a, &ctx, vec![]);
        }
        let m = a.interaction.ctx_rects[0];
        let menu = a.head_ctx_menu_rows(false);
        let idx = menu
            .iter()
            .position(|r| r.act == Some(CtxAct::InsertRows))
            .unwrap();
        let y = ctx_row_top(&menu, idx, m.top() + 4.) + CTX_ROW_H * 0.5;
        click(
            &mut a,
            &ctx,
            egui::pos2(
                if method == "button" {
                    m.left() + 60.
                } else {
                    m.right() - 50.
                },
                y,
            ),
        );
        if method != "button" {
            assert!(a.interaction.ctx_menu.is_some());
            if method == "typed1" {
                ui_frame(&mut a, &ctx, vec![egui::Event::Text("1".into())]);
            }
            ui_frame(&mut a, &ctx, vec![key_event(egui::Key::Enter, false)]);
        }
        ui_frame(&mut a, &ctx, vec![]);
        let add = if method == "typed1" { 2 } else { 5 };
        assert_eq!(
            a.wb.sheet(0).value(12 + add, 0),
            Value::text("footer"),
            "{method} {}",
            a.status
        );
        assert_eq!(a.undo.depth(), (1, 0));
        assert!(a.apply_undo(false));
        assert_eq!(a.wb.sheet(0).value(12, 0), Value::text("footer"));
    }
}

#[test] // #340
fn empty_shift_is_inert_unless_a_formula_tracks_the_moved_cell() {
    let env = TestEnv::new("m2x04-empty-shift");
    env.sc("SC_AUTO_SHARE", "0");
    for tracked in [false, true] {
        let mut a = fresh(&egui::Context::default());
        a.wb.fixture_sheet_mut(0).name = "Data".into();
        a.wb.fixture_sheet_mut(0).set(0, 0, number(1.));
        a.wb.sheets.push(sheetcore::Sheet::new("Report"));
        if tracked {
            a.wb.fixture_sheet_mut(1).set(
                0,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=Data!F51".into()),
                },
            );
        }
        select(&mut a, (50, 5, 50, 5));
        let before = state(&a);
        a.shift_cells(true, true);
        if !tracked {
            assert_eq!(state(&a), before);
            continue;
        }
        assert!(
            a.wb.sheet(1)
                .formula_of(0, 0)
                .is_some_and(|s| s.contains("G51"))
        );
        assert!(a.apply_undo(false));
        assert!(
            a.wb.sheet(1)
                .formula_of(0, 0)
                .is_some_and(|s| s.contains("F51"))
        );
    }
}
