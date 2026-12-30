#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_736_shared_gridlines_ignore_personal_zoom() {
    let saved = Workbook::new_blank();
    let mut host = saved.clone();
    host.sheets[0].show_gridlines = false;
    host.sheets[0].view_dirty = true;
    let mut local = host.clone();
    local.sheets[0].zoom_scale = 150;
    let covers = |local: &Workbook, host: &Workbook, prior: &Workbook| {
        CellShiftOverlay::capture(host).covers_pending_edits_since(
            local,
            &host.sheets,
            &prior.sheets,
            Some(&TakeoverSettings::capture(prior)),
        )
    };
    assert!(covers(&local, &host, &saved));
    assert!(!covers(&local, &saved, &saved));
    local.sheets[0].show_headings = false;
    assert!(!covers(&local, &host, &saved));
    assert_eq!(local.sheets[0].zoom_scale, 150);
}
