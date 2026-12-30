#![cfg(test)]

use super::*;
use sheetcore::{Cell, Value, xlinks::ExternalBook};
#[test]
fn m5p2d_825_passive_switch_respects_signed_cache_and_manual_refresh_remains_available() {
    let env = crate::test_env::TestEnv::new("825-cache");
    env.sc("SC_AUTO_SHARE", "0");
    for signed in [true, false] {
        let mut a = crate::document_tests::app();
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.wb.path = Some(env.path("report.xlsx"));
        let uid = a.doc_uid;
        let mut link = ExternalBook {
            index: 1,
            target: "live.xlsx".into(),
            sheets: vec!["Src".into()],
            ..Default::default()
        };
        link.cache.insert((0, 0, 0), Value::Number(42.));
        a.wb.links.push(link);
        a.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(42.),
                formula: Some("=[1]Src!A1".into()),
            },
        );
        if signed {
            a.wb.document_signature_source = Some([7; 32]);
        }
        a.wb.dirty = false;
        let history = a.undo.depth();
        a.open_in_new_tab(std::path::PathBuf::new());
        assert_eq!(a.workspace.tabs.len(), 2);
        a.wb.path = Some(env.path("live.xlsx"));
        a.wb.sheets[0].name = "Src".into();
        a.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(999.),
                formula: None,
            },
        );
        let source_uid = a.doc_uid;
        a.app.xlink_tab_uids.insert((uid, 1), source_uid);
        a.switch_tab(0);
        assert_eq!(a.doc_uid, uid);
        if signed {
            assert_eq!(
                a.wb.links[0].cache.get(&(0, 0, 0)),
                Some(&Value::Number(42.))
            );
            assert!(!a.wb.links[0].refreshed && !a.wb.dirty);
            assert_eq!(a.undo.depth(), history);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(42.));
            request_refresh(&mut *a, &egui::Context::default(), Some(1));
        }
        assert_eq!(
            a.wb.links[0].cache.get(&(0, 0, 0)),
            Some(&Value::Number(999.))
        );
    }
}

#[test]
fn m5p2d_825_unrelated_edit_undo_and_background_recalc_leave_signed_links_unchanged() {
    let env = crate::test_env::TestEnv::new("825-other-edit");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = crate::document_tests::app();
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.doc.collab.auto_share = false;
    a.app.autosave = false;
    a.wb.path = Some(env.path("live.xlsx"));
    a.wb.sheets[0].name = "Src".into();
    a.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(999.),
            formula: None,
        },
    );
    let source_uid = a.doc_uid;
    a.open_in_new_tab(std::path::PathBuf::new());
    assert_eq!(a.workspace.tabs.len(), 2);
    a.wb.path = Some(env.path("report.xlsx"));
    a.wb.document_signature_source = Some([7; 32]);
    let mut link = ExternalBook {
        index: 1,
        target: "live.xlsx".into(),
        sheets: vec!["Src".into()],
        ..Default::default()
    };
    link.cache.insert((0, 0, 0), Value::Number(42.));
    a.wb.links.push(link);
    let uid = a.doc_uid;
    a.app.xlink_tab_uids.insert((uid, 1), source_uid);
    a.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(42.),
            formula: Some("=[1]Src!A1".into()),
        },
    );
    for i in 0..1501 {
        a.wb.sheets[0].set(
            i,
            6,
            Cell {
                value: Value::Number(1.),
                formula: Some("=$F$1+1".into()),
            },
        );
    }
    a.doc.calc.deps = sheetcore::formula::deps::Deps::build_after_recalc(&a.wb).into();
    a.doc.calc.deps_built = true;
    let initial_links = a.wb.links.clone();
    let unchanged = |a: &crate::SheetApp| {
        assert_eq!(
            a.wb.links[0].cache.get(&(0, 0, 0)),
            Some(&Value::Number(42.))
        );
        assert_eq!(a.wb.links, initial_links);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(42.));
        assert!(a.app.xlink_bg_rx.is_none());
    };
    let input = |a: &mut crate::SheetApp, pos, text: &str| {
        a.sel = pos;
        a.sel_end = pos;
        a.begin_edit(Some(text.to_owned()));
        assert!(a.commit_edit(None));
    };
    let depth = a.undo.depth();
    input(&mut a, (2, 7), "5");
    assert_eq!(a.undo.depth(), (depth.0 + 1, 0));
    unchanged(&a);
    assert!(a.apply_undo(false));
    assert_eq!(a.wb.sheet(0).value(2, 7), Value::Empty);
    unchanged(&a);
    assert!(a.apply_undo(true));
    assert_eq!(a.wb.sheet(0).value(2, 7), Value::Number(5.));
    unchanged(&a);
    input(&mut a, (0, 5), "1");
    a.start_silent_recalc(&ctx);
    assert!(a.doc.calc.bg_recalc_rx.is_some());
    input(&mut a, (2, 7), "=3+4");
    crate::audit_history_tests::wait(
        &mut a,
        "计算完成",
        |a| a.tasks.recalc_pending() || a.doc.calc.bg_recalc_rx.is_some(),
        |a| {
            a.poll_silent_recalc();
            a.start_silent_recalc(&ctx);
        },
    );
    assert_eq!(a.wb.sheet(0).value(1500, 6), Value::Number(2.));
    assert_eq!(a.wb.sheet(0).value(2, 7), Value::Number(7.));
    unchanged(&a);
    // A full manual-mode switch invalidates an outstanding incremental receipt.
    input(&mut a, (0, 5), "2");
    assert!(a.tasks.recalc_pending());
    a.ribbon_action("CalcManual", &ctx);
    a.poll_silent_recalc();
    assert!(a.wb.calc_manual && a.doc.calc.manual_calc);
    assert!(a.wb.calc_pending && a.wb.calc_pending_sheets.contains(&0));
    unchanged(&a);
    request_refresh(&mut *a, &ctx, Some(1));
    assert_eq!(
        a.wb.links[0].cache.get(&(0, 0, 0)),
        Some(&Value::Number(999.))
    );
}
