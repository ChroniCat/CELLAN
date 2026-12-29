#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use super::*;
use crate::test_env::FixtureSheets as _;

#[test] // #488. Complement the one-parent fixture with actual dense parent lists.
fn dense_cascade_does_not_stop_after_parent_4096() {
    use sheetcore::dv::{DataValidation, DvKind};
    let env = TestEnv::new("m2x04-dense-cascade");
    env.sc("SC_AUTO_SHARE", "0");
    for n in [4_096, 4_097, 5_000] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        a.wb.names = vec![("North".into(), None, "'List'!$G$1".into())];
        a.wb.names_dirty = true;
        let sh = a.wb.fixture_sheet_mut(0);
        sh.name = "List".into();
        sh.set(0, 6, text("Town"));
        sh.dv = vec![
            DataValidation {
                ranges: vec![(0, 0, n, 0)],
                kind: DvKind::List,
                f1: "\"North,South\"".into(),
                ..Default::default()
            },
            DataValidation {
                ranges: vec![(0, 1, n, 1)],
                kind: DvKind::List,
                f1: "=INDIRECT(A1)".into(),
                cascade_clear: true,
                ..Default::default()
            },
        ];
        sh.dv_dirty = true;
        for r in 0..=n {
            sh.set(r, 0, text("North"));
            sh.set(r, 1, text("Town"));
        }
        assert_eq!(a.dv_items(n - 1, 1), ["Town"]);
        select(&mut a, (0, 0, n - 1, 0));
        a.ribbon_action("ClearValues", &ctx);
        let check = |w: &Workbook, cleared: bool| {
            let pair = |r| [0, 1].map(|c| w.sheet(0).value(r, c));
            let before = [Value::text("North"), Value::text("Town")];
            assert_eq!(pair(n), before);
            let want = if cleared {
                [Value::Empty, Value::Empty]
            } else {
                before
            };
            for r in 0..n {
                assert_eq!(pair(r), want, "n={n}, r={r}");
            }
        };
        check(&a.wb, true);
        assert_eq!(a.undo.depth(), (1, 0));
        assert!(a.apply_undo(false));
        check(&a.wb, false);
        assert!(a.apply_undo(true));
        check(&a.wb, true);
    }
}

#[test] // #1140
fn same_list_choice_closes_as_cleanly_as_esc_but_another_choice_does_not() {
    let env = TestEnv::new("m2x04-dv-choice");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["esc", "same", "other"] {
        let (ctx, mut seed) = app_with_list("\"Apr,May\"");
        seed.wb.fixture_sheet_mut(0).set(1, 1, text("Apr"));
        let path = env.path(&format!("choice-{mode}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &seed.wb).unwrap();
        drop(seed);
        let mut a = crate::audit_history_tests::open(&path, "synthetic");
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        assert!(a.net.is_none());
        select(&mut a, (1, 1, 1, 1));
        ui_frame(&mut a, &ctx, vec![]);
        assert!(!a.wb.dirty);
        let before = state(&a);
        ui_frame(&mut a, &ctx, vec![key_event_alt(egui::Key::ArrowDown)]);
        assert!(a.interaction.dv_open.is_some());
        if mode == "other" {
            ui_frame(&mut a, &ctx, vec![key_event(egui::Key::ArrowDown, false)]);
        }
        let key = if mode == "esc" {
            egui::Key::Escape
        } else {
            egui::Key::Enter
        };
        ui_frame(&mut a, &ctx, vec![key_event(key, false)]);
        assert!(a.interaction.dv_open.is_none());
        assert_eq!(
            a.wb.sheet(0).value(1, 1),
            Value::text(if mode == "other" { "May" } else { "Apr" })
        );
        if mode == "other" {
            assert!(a.wb.dirty);
            assert_eq!(a.undo.depth(), (1, 0));
        } else {
            assert_eq!(state(&a), before);
        }
        a.open_in_new_tab(std::path::PathBuf::new());
        let n = a.workspace.tabs.len();
        assert!(n >= 2);
        a.close_tab(0);
        assert_eq!(
            a.workspace.tabs.len(),
            if mode == "other" { n } else { n - 1 },
            "{mode}"
        );
    }
}

#[test]
fn unchanged_list_label_still_converts_literal_type_or_clears_stale_children() {
    use sheetcore::dv::{DataValidation, DvKind};
    let env = TestEnv::new("list-choice-authored-state");
    env.sc("SC_AUTO_SHARE", "0");
    for cascade in [false, true] {
        let displayed = if cascade { "North" } else { "1" };
        let (ctx, mut a) = app_with_list(if cascade {
            "\"North,South\""
        } else {
            "\"1,2\""
        });
        let sheet_name = a.wb.sheet(0).name.clone();
        a.wb.names = vec![("North".into(), None, format!("'{sheet_name}'!$G$1"))];
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(1, 1, text(displayed));
        if cascade {
            sh.set(0, 6, text("Town"));
            sh.set(1, 2, text("Stale"));
            sh.dv.push(DataValidation {
                ranges: vec![(1, 2, 1, 2)],
                kind: DvKind::List,
                f1: "=INDIRECT(B2)".into(),
                cascade_clear: true,
                ..Default::default()
            });
        }
        select(&mut a, (1, 1, 1, 1));
        ui_frame(&mut a, &ctx, vec![key_event_alt(egui::Key::ArrowDown)]);
        assert!(a.interaction.dv_open.is_some());
        ui_frame(&mut a, &ctx, vec![key_event(egui::Key::Enter, false)]);
        assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
        assert_eq!(
            a.wb.sheet(0).value(1, 1),
            if cascade {
                Value::text("North")
            } else {
                Value::Number(1.)
            }
        );
        assert_eq!(a.wb.sheet(0).value(1, 2), Value::Empty);
        assert!(a.apply_undo(false));
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::text(displayed));
        if cascade {
            assert_eq!(a.wb.sheet(0).value(1, 2), Value::text("Stale"));
        }
    }
}
