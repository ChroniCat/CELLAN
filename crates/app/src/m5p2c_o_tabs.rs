#![cfg(test)]

use crate::{
    doc_io::tabs,
    document_tests::{app, book},
    recent,
    test_env::TestEnv,
};
use sheetcore::{Cell, Value};

#[test]
fn recent_pin_commands_apply_the_visible_intent_to_existing_items_only() {
    let env = TestEnv::new("pin-intent");
    let p = env.path("visible.xlsx");
    recent::touch(&p);
    let one = recent::load_entries();
    let two = recent::load_entries();
    for snapshot in [one, two] {
        recent::set_existing_pin(&snapshot[0].path, !snapshot[0].pinned);
        assert!(recent::is_pinned(&p));
    }
    for _ in 0..2 {
        recent::set_existing_pin(&p, false);
        assert!(!recent::is_pinned(&p));
    }
    recent::forget(&p);
    for desired in [false, true] {
        recent::set_existing_pin(&p, desired);
        assert!(recent::load_entries().is_empty());
    }
}

#[test]
fn submitting_the_displayed_stem_preserves_double_extensions() {
    let env = TestEnv::new("rename-stem");
    for name in ["double.xlsx.xlsx", "Q2.XLSX.xlsx", "normal.xlsx"] {
        let mut a = app();
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        let path = env.path(name);
        sheetcore::xlsx::save_atomic(&path, &book(11.)).unwrap();
        a.wb = sheetcore::xlsx::load(&path).unwrap();
        let uid = a.doc_uid;
        let draft = tabs::initial_tab_rename_draft(&*a, uid).unwrap();
        assert!(matches!(
            tabs::rename_tab_by_uid(&mut *a, uid, &draft),
            Ok(tabs::TabRenameOutcome::Unchanged)
        ));
        assert!(path.is_file());
        assert_eq!(a.wb.path.as_ref(), Some(&path));
    }
}

#[test]
fn backup_copy_and_replace_use_the_installed_calculation_mode() {
    let _env = TestEnv::new("restore-manual");
    for copy in [false, true] {
        for manual in [true, false] {
            let mut a = app();
            a.workspace.has_open_workbook = true;
            a.doc.calc.manual_calc = !manual;
            let mut b = book(11.);
            b.sheets[0].set(
                0,
                1,
                Cell {
                    value: Value::Number(11.),
                    formula: Some("=A1".into()),
                },
            );
            b.calc_manual = manual;
            b.dirty = false;
            if copy {
                tabs::open_detached_workbook_in_new_tab(&mut *a, b, "copy".into(), None);
            } else {
                tabs::replace_active_workbook_with_restored(&mut *a, b, "replace".into(), None);
            }
            assert_eq!((a.wb.calc_manual, a.doc.calc.manual_calc), (manual, manual));
            if manual {
                a.sel = (0, 0);
                a.sel_end = a.sel;
                a.begin_edit(Some("22".into()));
                assert!(a.commit_edit(None));
                assert!(a.wb.calc_pending);
                assert_eq!(a.wb.sheets[0].value(0, 1), Value::Number(11.));
                let mut forced = a.wb.clone();
                sheetcore::formula::recalc_all_force(&mut forced);
                assert_eq!(forced.sheets[0].value(0, 1), Value::Number(22.));
            }
        }
    }
}
