#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use super::*;
use crate::test_env::FixtureSheets as _;

#[test] // #1086
fn proof_and_conversion_share_the_actual_union_of_selected_text_coordinates() {
    let env = TestEnv::new("m2x04-convert");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    for mode in ["full", "filtered", "multi"] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut a = fresh(&ctx);
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(0, 0, text("备注"));
        sh.set(0, 1, text("金额"));
        for r in 1..=3 {
            sh.set(r, 0, text("以后 "));
            sh.set(r, 1, number(f64::from(r * 10)));
        }
        if mode == "filtered" {
            let mut f = sheetcore::sort_filter::Filter::new(0, 0, 3, 1);
            f.allows
                .insert(1, ["10".into(), "30".into()].into_iter().collect());
            sh.filter = Some(f);
            a.recalc_filter_hidden_on(0);
            assert!(a.wb.sheet(0).hidden_rows.contains(&2));
        }
        for _ in 0..3 {
            ui_frame(&mut a, &ctx, vec![]);
        }
        a.editor.name_buf = if mode == "multi" { "A2,A4" } else { "A2:A4" }.into();
        a.goto_name();
        ui_frame(&mut a, &ctx, vec![]);
        a.dialogs.review.proof_only_sel = true;
        a.proof_rescan();
        let mut rows = a
            .dialogs
            .review
            .proof_list
            .iter()
            .map(|i| i.row)
            .collect::<Vec<_>>();
        rows.sort_unstable();
        assert_eq!(
            rows,
            if mode == "full" {
                vec![1, 2, 3]
            } else {
                vec![1, 3]
            }
        );
        a.ribbon_action("ConvertTraditional", &ctx);
        let check = |w: &Workbook| {
            for r in 1..=3 {
                let expected = if mode != "full" && r == 2 {
                    "以后 "
                } else {
                    "以後 "
                };
                assert_eq!(w.sheet(0).value(r, 0), Value::text(expected));
            }
        };
        check(&a.wb);
        check(&reopened(&env, &format!("convert-{mode}.xlsx"), &a));
        assert_eq!(a.undo.depth(), (1, 0));
        assert!(a.apply_undo(false));
        for r in 1..=3 {
            assert_eq!(a.wb.sheet(0).value(r, 0), Value::text("以后 "));
        }
    }
}

#[test] // #939. Local prompt only. Never starts a provider.
fn summarize_selection_does_not_widen_an_empty_intersection_or_drop_later_blocks() {
    use crate::ai_quick_actions::{AiQuickKind, build_quick_prompt};
    let env = TestEnv::new("m2x04-summary");
    let _language = env.chinese_controls();
    let mut w = Workbook::new_blank();
    let sh = w.fixture_sheet_mut(0);
    sh.set(0, 1, text("金额"));
    sh.set(1, 1, number(10.));
    sh.set(2, 1, number(88_888.));
    sh.set(3, 1, number(7.));
    let build = |sel, rects: &[(u32, u32, u32, u32)]| {
        build_quick_prompt(AiQuickKind::SummarizeSelection, &w, 0, sel, rects).wire_text
    };
    let blank = build((99, 25), &[(99, 25, 99, 25)]);
    assert!(
        !blank.contains("88888") && !blank.contains("88898") && !blank.contains("88905"),
        "{blank}"
    );
    let full = build((0, 1), &[(0, 1, 3, 1)]);
    assert!(full.contains("合计=88905.00"), "{full}");
    for rects in [
        vec![(1, 1, 1, 1), (2, 1, 2, 1)],
        vec![(2, 1, 2, 1), (1, 1, 1, 1)],
        vec![(1, 1, 2, 1), (2, 1, 2, 1)],
    ] {
        let msg = build((2, 1), &rects);
        assert!(msg.contains("合计=88898.00"), "{msg}");
        assert!(!msg.contains("合计=88905.00"));
    }
}

#[test] // #1145
fn split_column_options_keep_their_source_positions() {
    let env = TestEnv::new("m2x04-slots");
    env.sc("SC_AUTO_SHARE", "0");
    for modes in ["文本,常规,跳过", "文本,,跳过", "文本,日期列,跳过"] {
        let mut a = fresh(&egui::Context::default());
        select(&mut a, (0, 0, 0, 0));
        a.wb.fixture_sheet_mut(0).set(0, 0, text("甲,乙,丙"));
        let before = state(&a);
        let status = a.status.clone();
        a.run_split(&DataDlg {
            tab: 1,
            header: false,
            delim: ",".into(),
            destination: "C1".into(),
            col_modes: modes.into(),
            ..Default::default()
        });
        let dst = |a: &SheetApp| [2, 3, 4].map(|c| a.wb.sheet(0).value(0, c));
        if modes.contains("日期列") {
            assert_eq!(state(&a), before);
            assert!(!a.status.is_empty() && a.status != status);
            assert!(a.status.contains('2'), "{}", a.status);
            assert_eq!(dst(&a), [Value::Empty, Value::Empty, Value::Empty]);
        } else {
            assert_eq!(
                dst(&a),
                [Value::text("甲"), Value::text("乙"), Value::Empty]
            );
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            assert_eq!(dst(&a), [Value::Empty, Value::Empty, Value::Empty]);
        }
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("甲,乙,丙"));
    }
}

#[test] // #1421
fn unmatched_formula_date_is_never_silently_replaced_by_its_serial() {
    let env = TestEnv::new("m2x04-date");
    env.sc("SC_AUTO_SHARE", "0");
    for literal in [false, true] {
        let mut a = fresh(&egui::Context::default());
        let style = a.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let sh = a.wb.fixture_sheet_mut(0);
        if literal {
            sh.set(0, 0, text("2025-12-31"));
        } else {
            sh.set(0, 0, formula("=DATE(2025,12,31)"));
            sh.set_style(0, 0, style);
        }
        sheetcore::formula::recalc_all_force(&mut a.wb);
        assert_eq!(a.wb.display_cell(0, 0, 0), "2025-12-31");
        select(&mut a, (0, 0, 0, 0));
        let before = state(&a);
        a.run_split(&DataDlg {
            tab: 1,
            delim: "-".into(),
            detect_types: true,
            ..Default::default()
        });
        if literal {
            assert_eq!(
                [0, 1, 2].map(|c| a.wb.sheet(0).value(0, c)),
                [2025., 12., 31.].map(Value::Number)
            );
            assert!(a.apply_undo(false));
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("2025-12-31"));
        } else {
            assert_eq!(state(&a), before);
            let check = |w: &Workbook| {
                assert_eq!(
                    w.sheet(0).formula_of(0, 0).unwrap().trim_start_matches('='),
                    "DATE(2025,12,31)"
                );
                assert_eq!(w.display_cell(0, 0, 0), "2025-12-31");
                for c in 1..=2 {
                    assert_eq!(w.sheet(0).value(0, c), Value::Empty);
                }
            };
            check(&a.wb);
            check(&reopened(&env, "date.xlsx", &a));
        }
    }
}
