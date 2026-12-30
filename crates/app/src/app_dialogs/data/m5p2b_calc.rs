#![cfg(test)]
use super::*;
use crate::test_env::{FixtureSheets as _, TestEnv};

#[test]
fn m5p2b_393_large_criteria_dispatch_even_for_a_short_list_and_drop_cancels() {
    let env = TestEnv::new("m5p2b-advanced-criteria");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let sh = app.wb.fixture_sheet_mut(0);
    for col in [0u32].into_iter().chain(3..54) {
        sh.set(
            0,
            col,
            sheetcore::Cell {
                value: sheetcore::Value::text("ID"),
                formula: None,
            },
        );
    }
    for (r, c, n) in [(1, 0, 1.), (2, 0, 2.), (8000, 53, 2.)] {
        sh.set(
            r,
            c,
            sheetcore::Cell {
                value: sheetcore::Value::Number(n),
                formula: None,
            },
        );
    }
    let dlg = AdvFilterDlg {
        list_range: "A1:A3".into(),
        criteria_range: "D1:BB8001".into(),
        copy_to: "F9001".into(),
        in_place: false,
        unique_only: false,
        msg: String::new(),
    };
    let before = app.wb.sheet(0).cell_version();
    let result = app.run_adv_filter_dlg(&dlg);
    assert!(
        result.is_none(),
        "criteria scan ran synchronously: {result:?}"
    );
    let job = app.dialogs.data.adv_filter_job.take().unwrap();
    let cancelled = job.cancelled.clone();
    drop(job);
    assert!(cancelled.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(app.wb.sheet(0).cell_version(), before);
    assert_eq!(app.wb.sheet(0).value(9000, 5), sheetcore::Value::Empty);
}
