#![cfg(test)]
use super::*;
use crate::test_env::{FixtureSheets as _, TestEnv};
use sheetcore::{Cell, Value};

thread_local! {
    static SCANNED: std::cell::Cell<usize> = const{std::cell::Cell::new(0)};
}

pub(super) fn scanned_target() {
    SCANNED.set(SCANNED.get() + 1);
}

#[test]
fn m5p2b_1433_translation_preflight_reuses_the_active_source_columns() {
    let env = TestEnv::new("m5p2b-translate-boundary");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    for right in [
        sheetcore::sync::MAX_COLS - 1,
        sheetcore::sync::MAX_COLS - 2,
        2,
    ] {
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.fixture_sheet_mut(0);
        for r in 0..100_000 {
            sh.set(
                r,
                0,
                Cell {
                    value: Value::text("repeated phrase"),
                    formula: None,
                },
            );
        }
        sh.set(
            0,
            1,
            Cell {
                value: Value::text("second source"),
                formula: None,
            },
        );
        sh.set(
            0,
            right,
            Cell {
                value: Value::Number(1.),
                formula: None,
            },
        );
        let v = app.split_view();
        let sh = &v.book.sheets[0];
        let rects = [(0, 0, 99_999, 1)];
        let mut p = TranslatePanel::new(sh.identity, AiConfig::default());
        p.skip_codes = false;
        p.settle_collect(&v, 0, &rects);
        let plan = p
            .collect_cache
            .as_ref()
            .unwrap()
            .plan
            .as_ref()
            .unwrap()
            .clone();
        assert_eq!(plan.unique_texts.len(), 2);
        assert_eq!(plan.targets.len(), 100_001);
        SCANNED.set(0);
        p.session = Some(TranslationSession::new(
            SheetTranslateStamp::capture(sh),
            rects.into(),
            plan,
            p.lang.clone(),
            right,
        ));
        assert_eq!(SCANNED.get(), 100_001);
        p.output_mode = TranslateOutputMode::AdjacentRightColumn;
        p.set_preview_edit(0, "one translation");
        for (second, needed) in [("", 1), ("another translation", 2), ("", 1)] {
            p.set_preview_edit(1, second);
            SCANNED.set(0);
            for _ in 0..20 {
                assert_eq!(
                    p.check_can_apply(&v, 0).is_ok(),
                    right + 1 + needed <= sheetcore::sync::MAX_COLS
                );
            }
            eprintln!(
                "#1433 right={right} needed={needed} preflight visits={}",
                SCANNED.get()
            );
            assert_eq!(SCANNED.get(), 0, "right={right}, needed={needed}");
        }
        assert_eq!(sh.value(0, right), Value::Number(1.));
    }
}

#[test]
fn m5p2b_1433_manual_and_model_edits_share_and_release_each_needed_column_once() {
    let env = TestEnv::new("m5p2b-translate-columns");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    let sh = app.wb.fixture_sheet_mut(0);
    for (r, c, text) in [
        (0, 0, "A phrase"),
        (0, 1, "A phrase"),
        (1, 0, "B phrase"),
        (2, 0, "A phrase"),
    ] {
        sh.set(
            r,
            c,
            Cell {
                value: Value::text(text),
                formula: None,
            },
        );
    }
    let v = app.split_view();
    let sh = &v.book.sheets[0];
    let rects = [(0, 0, 2, 1)];
    let mut p = TranslatePanel::new(sh.identity, AiConfig::default());
    p.skip_codes = false;
    p.settle_collect(&v, 0, &rects);
    let plan = p
        .collect_cache
        .as_ref()
        .unwrap()
        .plan
        .as_ref()
        .unwrap()
        .clone();
    let one = plan
        .unique_texts
        .iter()
        .position(|v| v == "A phrase")
        .unwrap();
    let two = 1 - one;
    p.session = Some(TranslationSession::new(
        SheetTranslateStamp::capture(sh),
        rects.into(),
        plan,
        p.lang.clone(),
        1,
    ));
    p.set_preview_edit(one, "manual");
    let session = p.session.as_mut().unwrap();
    session.set_entry(two, true, "model".into());
    assert_eq!(
        session
            .active_columns
            .iter()
            .map(|(&c, &n)| (c, n))
            .collect::<Vec<_>>(),
        vec![(0, 2), (1, 1)]
    );
    p.set_preview_edit(one, "");
    let session = p.session.as_mut().unwrap();
    assert_eq!(
        session
            .active_columns
            .iter()
            .map(|(&c, &n)| (c, n))
            .collect::<Vec<_>>(),
        vec![(0, 1)]
    );
    session.set_entry(two, false, String::new());
    assert!(session.active_columns.is_empty());
}
