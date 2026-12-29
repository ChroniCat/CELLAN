use crate::test_env::FixtureSheets as _;
use super::{AdvFilterDlg, Cell, TestEnv, Value, app, finish_adv, number, text};
use crate::open_formula_tests::recalc_receipts::{finish_calculation, finish_save, offline_open};
use eframe::egui;
use sheetcore::{Workbook, formula};

fn expression(s: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(s.into()),
    }
}

#[cfg(test)]
fn sample(big: bool, long: bool) -> (Box<crate::SheetApp>, u32, f64, f64) {
    let mut a = app();
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    let end = if long {
        crate::app_dialogs::ADV_FILTER_ASYNC_ROWS + 1
    } else {
        3
    };
    let (hi, lo) = if big {
        (1_000_000_000_000_001., 1_000_000_000_000_000.)
    } else {
        (1001., 1000.)
    };
    let s = a.wb.fixture_sheet_mut(0);
    s.set(0, 0, text("ID"));
    s.set(0, 3, text("ID"));
    s.set(1, 3, expression("=A2"));
    s.set(1, 0, expression(if big { "=10^15+1" } else { "=1000+1" }));
    s.set(2, 0, expression(if big { "=10^15" } else { "=1000" }));
    for r in 3..=end {
        s.set(r, 0, number(lo)); // exactly one low ID should survive uniqueness
    }
    s.set(3, 7, text("keep"));
    formula::recalc_all_force(&mut a.wb);
    a.doc.calc.deps = formula::deps::Deps::build_after_recalc(&a.wb).into();
    a.doc.calc.deps_built = true;
    assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(hi));
    assert_eq!(a.wb.sheet(0).value(1, 3), Value::Number(hi));
    assert_eq!(a.wb.sheet(0).value(2, 0), Value::Number(lo));
    assert_ne!(hi, lo);
    (a, end, hi, lo)
}

fn verify(unique: bool) {
    let env = TestEnv::new("m2-advanced-ids");
    env.sc("SC_AUTO_SHARE", "0");
    for (big, long, in_place) in [
        (false, false, false),
        (true, false, false),
        (true, false, true),
        (true, true, false),
    ] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut a, end, hi, lo) = sample(big, long);
        let dlg = AdvFilterDlg {
            list_range: format!("A1:A{}", end + 1),
            criteria_range: if unique {
                String::new()
            } else {
                "D1:D2".into()
            },
            copy_to: if in_place { String::new() } else { "H1".into() },
            unique_only: unique,
            in_place,
            msg: String::new(),
        };
        let depth = a.undo.depth().0;
        let first = a.run_adv_filter_dlg(&dlg);
        assert_eq!(first.is_none(), long, "did not enter requested route");
        let result = match first {
            Some(v) => v,
            None => {
                assert_eq!(a.wb.sheet(0).value(0, 7), Value::Empty);
                assert_eq!(a.undo.depth().0, depth);
                finish_adv(&mut a, &dlg)
            }
        };
        result.expect("filter must finish");
        finish_calculation(&mut a, &ctx);
        assert_eq!(a.undo.depth().0, depth + 1);
        let check = |w: &Workbook| {
            let s = w.sheet(0);
            assert_eq!(s.value(1, 0), Value::Number(hi));
            assert_eq!(s.value(2, 0), Value::Number(lo));
            assert_eq!(s.value(3, 7), Value::text("keep"));
            if in_place {
                assert!(!s.hidden_rows.contains(&1));
                assert_eq!(s.hidden_rows.contains(&2), !unique);
                assert!(s.hidden_rows.contains(&3));
                assert_eq!(s.value(0, 7), Value::Empty);
            } else {
                assert_eq!(s.value(0, 7), Value::text("ID"));
                assert_eq!(s.value(1, 7), Value::Number(hi), "the exact ID in A2");
                assert_eq!(
                    s.value(2, 7),
                    if unique {
                        Value::Number(lo)
                    } else {
                        Value::Empty
                    }
                );
                assert!(s.hidden_rows.is_empty());
            }
        };
        check(&a.wb);
        a.do_undo(false);
        finish_calculation(&mut a, &ctx);
        assert_eq!(a.undo.depth().0, depth);
        assert!(a.wb.sheet(0).hidden_rows.is_empty());
        for row in 0..3 {
            assert_eq!(a.wb.sheet(0).value(row, 7), Value::Empty);
        }
        a.do_undo(true);
        finish_calculation(&mut a, &ctx);
        check(&a.wb);
        if big && !long && !in_place {
            let path = env.path("copied-ids.xlsx");
            env.sc("SC_SAVE_AS", path.to_str().unwrap());
            assert!(a.command_exec("FileSaveAs", &ctx));
            assert!(a.has_pending_save(), "{}", a.status);
            finish_save(&mut a, &ctx, &path);
            env.retain_xlsx(if unique { "395-copy" } else { "394-copy" }, &path);
            drop(a);
            let (reopened, _) = offline_open(&path);
            check(&reopened.wb);
        }
    }
}

#[test]
fn exact_numeric_condition_returns_the_same_record_in_both_dialog_routes() {
    verify(false);
}

#[test]
fn distinct_numeric_ids_survive_dialog_copy_hidden_rows_undo_and_reopen() {
    verify(true);
}
