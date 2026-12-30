#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
use sheetcore::{
    Cell, Value,
    formula::{
        self,
        deps::{Deps, OpenRecalc},
    },
    xlsx,
};

#[test]
fn m5p2d_132_complete_concurrent_paste_drains_both_pending_flags_before_save() {
    let iso = TestEnv::new("m5p2d-132");
    iso.sc("SC_AUTO_SHARE", "0");
    for n in [64, 65] {
        for small in [false, true] {
            crate::clear_test_clipboard();
            let ctx = egui::Context::default();
            let mut a = SheetApp::new_with_context(&ctx, None);
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            let p = iso.path(&format!("concurrent-{small}-{n}.xlsx"));
            let fx = |f: &str| Cell {
                value: Value::Empty,
                formula: Some(f.into()),
            };
            a.wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::Number(7.),
                    formula: None,
                },
            );
            a.wb.sheet_mut(0).set(0, 3, fx("=A1*2"));
            a.wb.sheet_mut(0).set(0, 4, fx("=D1+1"));
            for i in 0..1501 {
                a.wb.sheet_mut(0).set(i, 6, fx("=$F$1+1"));
            }
            formula::recalc_all_force(&mut a.wb);
            xlsx::save_atomic(&p, &a.wb).unwrap();
            a.wb = xlsx::load(&p).unwrap();
            formula::recalc_all_force(&mut a.wb);
            a.doc.calc.deps = std::sync::Arc::new(Deps::build_after_recalc(&a.wb));
            a.doc.calc.deps_built = true;
            assert!(!a.wb.calc_pending && !a.tasks.recalc_pending());
            a.sel = (0, 5);
            a.sel_end = a.sel;
            a.begin_edit(Some("1".into()));
            assert!(a.commit_edit(None));
            a.start_silent_recalc(&ctx);
            assert!(a.doc.calc.bg_recalc_rx.is_some());
            if small {
                a.sel = (2, 7);
                a.sel_end = a.sel;
                a.begin_edit(Some("5".into()));
                assert!(a.commit_edit(None));
            }
            a.sel = (0, 0);
            a.sel_end = a.sel;
            a.clip_paste(false, Some("23\n".repeat(n)));
            crate::audit_history_tests::wait(
                &mut a,
                "计算完成",
                |a| a.tasks.recalc_pending() || a.doc.calc.bg_recalc_rx.is_some(),
                |a| {
                    a.poll_silent_recalc();
                    a.start_silent_recalc(&ctx);
                },
            );
            let check = |w: &sheetcore::Workbook| {
                let sh = w.sheet(0);
                assert_eq!(sh.value(n as u32 - 1, 0), Value::Number(23.));
                assert_eq!(sh.value(0, 3), Value::Number(46.));
                assert_eq!(sh.value(0, 4), Value::Number(47.));
                if small {
                    assert_eq!(sh.value(2, 7), Value::Number(5.));
                }
                for i in 0..1501 {
                    assert_eq!(sh.value(i, 6), Value::Number(2.));
                }
                assert!(
                    !w.calc_pending && w.calc_pending_sheets.is_empty(),
                    "small={small} n={n} pending={} sheets={:?}",
                    w.calc_pending,
                    w.calc_pending_sheets
                );
            };
            let check_synced = |w: &sheetcore::Workbook, phase: &str| {
                check(w);
                assert!(
                    !w.needs_full_calc_on_load(),
                    "{phase} small={small} n={n} synced={:?} actual={}",
                    w.recalc_cell_revs,
                    w.sheet(0).cell_revision()
                );
            };
            check_synced(&a.wb, "before save");
            assert!(!a.tasks.recalc_pending());
            a.save(false);
            assert!(!a.tasks.save_recalculating);
            crate::audit_history_tests::wait(
                &mut a,
                "保存",
                |a| a.tasks.saving.is_some(),
                |a| {
                    a.poll_save();
                },
            );
            assert!(!a.wb.dirty);
            check_synced(&a.wb, "after save");
            drop(a);
            // Loading the package does not certify revisions. Check the cached
            // open plan first, then verify the actual UI adoption and a full pass.
            let mut loaded = xlsx::load(&p).unwrap();
            check(&loaded);
            assert_eq!(
                Deps::build_for_cached_open(&loaded, vec![]).1,
                OpenRecalc::Reuse
            );
            let opened = crate::audit_history_tests::open(&p, "Editor");
            check_synced(&opened.wb, "after open");
            formula::recalc_all_force(&mut loaded);
            check_synced(&loaded, "full recalc");
        }
    }
}
