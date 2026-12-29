#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use super::*;
use crate::test_env::FixtureSheets as _;
use sheetcore::charts::ChartKind;

fn chart(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = fresh(ctx);
    let sh = a.wb.fixture_sheet_mut(0);
    sh.set(0, 0, text("Month"));
    sh.set(0, 1, text("Revenue"));
    sh.set(1, 0, text("Jan"));
    sh.set(1, 1, number(300.));
    sh.set(2, 0, text("Feb"));
    sh.set(2, 1, number(600.));
    select(&mut a, (0, 0, 2, 1));
    a
}

#[test] // #638
fn move_chart_rejects_invalid_canvas_without_creating_an_empty_destination() {
    let env = TestEnv::new("m2x04-chart-move");
    env.sc("SC_AUTO_SHARE", "0");
    for (unit, n) in [("甲", 85), ("甲", 86), ("x", 256), ("x", 257)] {
        let ctx = egui::Context::default();
        let mut a = chart(&ctx);
        let title = unit.repeat(n);
        let sh = a.wb.fixture_sheet_mut(0);
        let mut ch = sheetcore::chart_write::chart_from_selection(
            sh,
            &sh.name,
            (0, 0, 2, 1),
            "Revenue",
            ChartKind::Column,
        );
        ch.x_axis.title = title.clone();
        ch.sync_axis_compat();
        sh.charts.push(ch);
        a.wb = reopened(&env, &format!("source-{}-{n}.xlsx", unit.len()), &a);
        assert_eq!(a.wb.sheet(0).charts[0].x_axis.title, title);
        let counts = |w: &Workbook| w.sheets.iter().map(|s| s.charts.len()).collect::<Vec<_>>();
        let before = state(&a);
        let selected = (a.sheet_idx, a.sel, a.interaction.selected_chart());
        let moved = a.move_chart_to_new_sheet(0);
        assert_eq!(moved, title.len() <= 256, "{title} {}", a.status);
        let expected = if moved { vec![0, 1] } else { vec![1] };
        assert_eq!(counts(&a.wb), expected);
        let disk = reopened(&env, &format!("after-{}-{n}.xlsx", unit.len()), &a);
        assert_eq!(counts(&disk), expected);
        let index = if moved { 1 } else { 0 };
        assert_eq!(disk.sheet(index).charts[0].x_axis.title, title);
        if moved {
            // Existing contract: undo the move, then undo adding the destination.
            assert_eq!(a.undo.depth(), (before.0.0 + 2, 0));
            assert!(a.apply_undo(false));
            assert_eq!(counts(&a.wb), vec![1, 0]);
            assert!(a.apply_undo(false));
            assert_eq!(counts(&a.wb), vec![1]);
            assert!(a.apply_undo(true));
            assert!(a.apply_undo(true));
            assert_eq!(counts(&a.wb), vec![0, 1]);
        } else {
            assert_eq!(state(&a), before);
            assert_eq!(
                (a.sheet_idx, a.sel, a.interaction.selected_chart()),
                selected
            );
        }
    }
}

#[test] // #1540
fn chart_switch_reports_only_a_confirmed_mutation_and_keeps_data_on_refusal() {
    let env = TestEnv::new("m2x04-chart-switch");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    for locked in [false, true] {
        let ctx = egui::Context::default();
        let mut a = chart(&ctx);
        a.open_chart_create_wizard(Some(ChartKind::Column));
        let mut draft = a.chart_studio.wizard.take().unwrap().preview_chart;
        draft.series[0].name = "Revenue".into();
        let index = a.insert_chart_in_memory(draft).unwrap();
        assert_eq!(a.interaction.selected_chart(), Some(index));
        if locked {
            a.wb.fixture_sheet_mut(0).protection = Some(Default::default());
        }
        let before = state(&a);
        let msg = a.status.clone();
        a.ribbon_action("ChartSwitchRowCol", &ctx);
        let names = |w: &Workbook| {
            w.sheet(0).charts[0]
                .series
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>()
        };
        let want = if locked {
            vec!["Revenue"]
        } else {
            vec!["Jan", "Feb"]
        };
        assert_eq!(names(&a.wb), want, "{}", a.status);
        assert_eq!(
            names(&reopened(&env, &format!("switch-{locked}.xlsx"), &a)),
            want
        );
        if locked {
            assert_eq!(state(&a), before);
            assert_ne!(a.status, msg);
            assert!(
                !a.status.contains("已切换") && !a.status.is_empty(),
                "{}",
                a.status
            );
        } else {
            assert!(a.status.contains("已切换"), "{}", a.status);
            assert!(a.apply_undo(false));
            assert_eq!(names(&a.wb), ["Revenue"]);
        }
    }
}
