#![cfg(test)]
use super::*;
use std::sync::Arc;

#[test]
fn m5p2b_s_1586_oversized_item_does_not_displace_valid_cached_fields() {
    let _env = crate::test_env::TestEnv::new("s-view-distinct-items");
    let ctx = eframe::egui::Context::default();
    let mut a = crate::SheetApp::new_with_context(&ctx, None);
    let key = |c| -> DistinctItemsCacheKey { (1, 1, (0, 0, 20, 2), c, GroupByCacheKey::None) };
    let entry = |n: usize| {
        let items: Arc<[DistinctFieldItem]> = Arc::from(vec![DistinctFieldItem {
            label: "A".repeat(n),
            key: "a".into(),
        }]);
        let approx_bytes = approx_distinct_entry_bytes(&items, None);
        DistinctItemsCacheEntry {
            rev: DistinctItemsRev {
                cell_rev: 1,
                style_rev: 1,
                styles_len: 1,
                is_1904: false,
            },
            items,
            summary: None,
            summary_count_max_rows: 0,
            approx_bytes,
            last_used: 0,
        }
    };
    let cap = entry(512).approx_bytes;
    let oversize = entry(513);
    assert_eq!(oversize.approx_bytes, cap + 1);
    let result = Arc::clone(&oversize.items);
    let ui = &mut a.pivot_ui;
    ui.insert_distinct_items_entry_with_caps(key(0), entry(512), 64, cap);
    assert_eq!(ui.distinct_items_cache_bytes, cap);
    ui.insert_distinct_items_entry_with_caps(key(1), oversize, 64, cap);
    assert!(
        ui.distinct_items_cache_bytes <= cap,
        "used {} cap {cap}",
        ui.distinct_items_cache_bytes
    );
    assert!(ui.distinct_items_cache.contains_key(&key(0)));
    assert!(!ui.distinct_items_cache.contains_key(&key(1)));
    assert_eq!(result[0].label.len(), 513);
    ui.insert_distinct_items_entry_with_caps(key(0), entry(514), 64, cap);
    assert_eq!(
        ui.distinct_items_cache_bytes, 0,
        "same-key stale cache must be retired"
    );
    assert!(ui.distinct_items_cache.is_empty());
}

#[test]
fn m5p2b_s_1586_slicer_owns_oversized_result_until_hidden_and_rejects_late_replies() {
    let _env = crate::test_env::TestEnv::new("s-view-oversized-slicer");
    let ctx = eframe::egui::Context::default();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    let source = (0, 0, 10000, 1);
    let key = (
        app.doc_uid,
        app.wb.sheet(0).identity,
        source,
        0,
        GroupByCacheKey::None,
    );
    let rev = app.distinct_items_rev_for_sheet(0);
    let prefix = "x".repeat(3350);
    let items: Arc<[DistinctFieldItem]> = (0..5500)
        .map(|i| {
            let label = format!("{prefix}{i:04}");
            DistinctFieldItem {
                key: label.clone(),
                label,
            }
        })
        .collect();
    let size = approx_distinct_entry_bytes(&items, None);
    assert!(size > DISTINCT_ITEMS_CACHE_MAX_BYTES);
    let (tx, rx) = std::sync::mpsc::channel();
    let done = || BgDistinctItemsDone {
        epoch: 0,
        key: key.clone(),
        rev,
        items: items.clone(),
        approx_bytes: size,
    };
    let _ = app.distinct_items_for_slicer(&ctx, Some(0), source, 0, &GroupBy::None);
    app.pivot_ui.bg_distinct_rx = Some(rx);
    let epoch = app.pivot_ui.distinct_items_cache_epoch;
    tx.send(BgDistinctItemsDone { epoch, ..done() }).unwrap();
    assert!(app.poll_bg_distinct_items());
    for _ in 0..3 {
        let shown = app.distinct_items_for_slicer(&ctx, Some(0), source, 0, &GroupBy::None);
        assert!(Arc::ptr_eq(&items, &shown.items));
        assert!(!shown.stale && !shown.loading);
        assert_eq!(app.pivot_ui.distinct_items_cache_bytes, 0);
        assert!(app.pivot_ui.bg_distinct_in_flight.is_empty());
        app.pivot_ui.finish_slicer_displays();
    }
    app.pivot_ui.finish_slicer_displays();
    assert!(app.pivot_ui.slicer_displays.is_empty());
    tx.send(BgDistinctItemsDone { epoch, ..done() }).unwrap();
    assert!(!app.poll_bg_distinct_items());
    assert!(app.pivot_ui.slicer_displays.is_empty());
    assert!(app.pivot_ui.distinct_items_cache.is_empty());
    eprintln!("oversized field={size}, cache=0, no resubmission or stale result");
}
