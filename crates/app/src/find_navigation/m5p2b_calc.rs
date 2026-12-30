#![cfg(test)]
use super::*;
use crate::test_env::{FixtureSheets as _, TestEnv};

#[test]
fn m5p2b_439_filtered_result_summary_reports_truncation_only_for_the_accepted_search() {
    let env = TestEnv::new("m5p2b-colored-blank-limit");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let mut style = app.wb.styles.get(0).clone();
    let blue = [65, 73, 230];
    style.fill = Some(blue);
    let id = app.wb.styles.intern(style);
    let limit = search::MAX_STYLED_BLANK_SEARCH_HITS;
    app.wb
        .fixture_sheet_mut(0)
        .set_style_rect(0, 0, limit as u32, 0, id);
    app.find.open = true;
    app.find.match_fill = Some(Some(blue));
    app.find_summary(true);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.is_find_indexing() {
        assert!(std::time::Instant::now() < deadline);
        app.finish_navigation_index();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let listed = app.current_find_hits().unwrap();
    assert_eq!(listed.len(), limit);
    assert!(app.find.clipped(&listed));
    assert_eq!(app.find.find_all.len(), limit);
    assert!(app.find.clipped(&app.find.find_all));
    assert!(
        app.status.contains("50000") && app.status.contains("总数未统计"),
        "{}",
        app.status
    );
    app.find.match_fill = Some(Some([123, 44, 78]));
    app.find_summary(true);
    while app.is_find_indexing() {
        assert!(std::time::Instant::now() < deadline);
        app.finish_navigation_index();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(app.current_find_count(), Some(0));
    assert!(!app.find.clipped(&app.find.find_all));
    assert!(!app.status.contains("总数未统计"));
}
