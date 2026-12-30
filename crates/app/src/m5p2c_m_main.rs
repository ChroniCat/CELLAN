#![cfg(test)]
use super::*;
use crate::test_env::FixtureSheets;

#[test]
fn m5p2c_1034_elapsed_pause_during_a_renewal_requires_reverification() {
    use std::time::{Duration, Instant};
    let _env = crate::test_env::TestEnv::new("m5p2c_elapsed_renew");
    for (network, elapsed, accept) in [(true, 5, true), (false, 65, true), (true, 65, false)] {
        let t = Instant::now();
        let mut shared = HostHeartbeatShared {
            stopped: false,
            wake_now: false,
            user_name: "Test".into(),
            wake_ctx: None,
            conflict_winner: None,
            fw_blocked_update: None,
            office_editor_update: None,
            lock_publish_error_update: None,
            lease_lost: None,
            lease: host_lease::LeaseClock::new(Duration::from_secs(20), Duration::ZERO),
            renewed_at: t,
            on_network_share: network,
        };
        assert!(!host_lease::may_have_successor(Duration::from_secs(5)));
        let after = t + Duration::from_secs(elapsed);
        assert_eq!(shared.finish_renewal(after, Duration::from_secs(1)), accept);
        assert_eq!(shared.renewed_at, if accept { after } else { t });
    }
}

#[test]
fn m5p2c_1040_macro_copy_requires_saved_marker_and_successful_exit() {
    let _env = crate::test_env::TestEnv::new("m5p2c_macro_exit");
    let marker = "CELLAN_MACRO_COPY_SAVED\r\n";
    for (success, text, expected) in [
        (false, "OK", false),
        (true, "ordinary OK\n", false),
        (false, marker, false),
        (true, "", false),
        (true, "other CELLAN_MACRO_COPY_SAVED", false),
        (true, marker, true),
    ] {
        assert_eq!(
            SheetApp::saved_macro_receipt(success, text),
            expected,
            "{success} {text:?}"
        );
    }
}

#[test]
fn m5p2c_1041_timeout_keeps_slot_until_late_terminal_receipt() {
    let env = crate::test_env::TestEnv::new("m5p2c_macro_late");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for success in [false, true] {
        let (tx, rx) = std::sync::mpsc::channel();
        app.app.macro_run_rx = Some(rx);
        let copy = env.path("isolated.xlsm");
        tx.send(Err(SheetApp::macro_timeout_message("Synthetic", &copy)))
            .unwrap();
        crate::doc_io::export_import::poll_bg_import_and_macro(&mut *app, &ctx);
        assert!(app.app.macro_run_rx.is_some(), "{}", app.status);
        assert!(app.status.contains("尚未确认") && app.status.contains("isolated.xlsm"));
        assert!(!app.status.contains("已强制中止"));
        assert!(app.dialogs.collab_chart_app.macro_result_dlg.is_none());
        // No workbook path or macro process. The pending job owns the only slot.
        app.run_macro_via_excel("");
        assert!(app.status.contains("上一个宏"));
        tx.send(if success {
            Ok(("saved".to_owned(), copy.clone()))
        } else {
            Err("copy was not saved".into())
        })
        .unwrap();
        crate::doc_io::export_import::poll_bg_import_and_macro(&mut *app, &ctx);
        assert!(app.app.macro_run_rx.is_none());
        assert_eq!(
            app.dialogs.collab_chart_app.macro_result_dlg.take(),
            success.then_some(("saved".to_owned(), copy))
        );
    }
}

#[test]
fn m5p2c_646_local_request_grants_only_the_second_range_and_keeps_document_clean() {
    use sheetcore::protection::ProtectedRange;
    let _env = crate::test_env::TestEnv::new("m5p2c_range_grant");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let left = ProtectedRange::new("Totals", vec![(0, 0, 1, 0)], "");
    let right = ProtectedRange::new("Totals", vec![(0, 3, 1, 3)], "");
    app.wb.fixture_sheet_mut(0).protected_ranges = vec![left, right.clone()];
    let sh = app.wb.sheet(0);
    let key = right.unlock_key(&sh.protected_ranges, &sh.name);
    let identity = sh.identity;
    let original = (app.undo.depth(), app.wb.dirty);
    assert_eq!(app.request_protected_range_unlock(0, &key, ""), Ok(true));
    assert_eq!(
        app.doc.analysis.range_grants,
        vec![(app.doc_uid, identity, right)]
    );
    assert!(app.status.contains("Totals") && !app.status.contains('\u{1e}'));
    assert!(app.request_protected_range_unlock(0, "Totals", "").is_err());
    assert_eq!(app.doc.analysis.range_grants.len(), 1);
    assert_eq!((app.undo.depth(), app.wb.dirty), original);
}

#[test]
fn m5p2c_646_host_and_guest_resolve_only_the_requested_duplicate() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use sheetcore::protection::{ProtectedRange, SheetProtection};
    let env = crate::test_env::TestEnv::new("m5p2c-duplicate-grant");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let first = ProtectedRange::new("Budget", vec![(0, 0, 0, 0)], "first");
    let second = ProtectedRange::new("Budget", vec![(0, 3, 0, 3)], "second");
    let (mut h, mut g) = sort_apps_with_baseline(&env, |w| {
        let sh = w.fixture_sheet_mut(0);
        sh.protection = Some(SheetProtection {
            sheet: true,
            ..Default::default()
        });
        sh.protected_ranges = vec![first.clone(), second.clone()];
    });
    let sh = g.wb.sheet(0);
    let key = second.unlock_key(&sh.protected_ranges, &sh.name);
    let before = (h.undo.depth(), g.undo.depth(), h.wb.dirty, g.wb.dirty);
    assert_eq!(
        g.request_protected_range_unlock(0, &key, "second"),
        Ok(false)
    );
    until(&mut h, &mut g, |a, b| {
        !a.doc.collab.peer_range_grants.is_empty() && !b.doc.analysis.range_grants.is_empty()
    });
    let recipient = (2, h.wb.sheet(0).identity);
    assert_eq!(
        h.doc.collab.peer_range_grants.get(&recipient).unwrap(),
        &[second.clone()]
    );
    assert_eq!(
        g.doc.analysis.range_grants,
        vec![(g.doc_uid, g.wb.sheet(0).identity, second.clone())]
    );
    assert!(!g.status.contains('\u{1e}'));
    assert!(g.request_protected_range_unlock(0, &key, "first").is_err());
    assert!(
        g.request_protected_range_unlock(0, "Budget", "first")
            .is_err()
    );
    assert_eq!(g.doc.analysis.range_grants.len(), 1);
    assert_eq!(
        before,
        (h.undo.depth(), g.undo.depth(), h.wb.dirty, g.wb.dirty)
    );
}

#[test]
fn m5p2c_646_guest_requests_use_the_same_unicode_bound_as_the_host() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use sheetcore::protection::{ProtectedRange, SheetProtection};
    let env = crate::test_env::TestEnv::new("m5p2c-unicode-grant");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let ranges: Vec<_> = ["批".repeat(86), "额".repeat(255), "🍵".repeat(255)]
        .into_iter()
        .enumerate()
        .map(|(i, name)| ProtectedRange::new(name, vec![(0, i as u32, 0, i as u32)], ""))
        .collect();
    let (mut h, mut g) = sort_apps_with_baseline(&env, |w| {
        let sh = w.fixture_sheet_mut(0);
        sh.protection = Some(SheetProtection { sheet: true, ..Default::default() });
        sh.protected_ranges = ranges.clone();
    });
    let recipient = (2, h.wb.sheet(0).identity);
    let before = (h.undo.depth(), g.undo.depth(), h.wb.dirty, g.wb.dirty);
    for (i, range) in ranges.iter().enumerate() {
        let sh = g.wb.sheet(0);
        let key = range.unlock_key(&sh.protected_ranges, &sh.name);
        assert_eq!(key, range.title);
        assert_eq!(g.request_protected_range_unlock(0, &key, ""), Ok(false));
        until(&mut h, &mut g, |a, b| {
            a.doc.collab.peer_range_grants.get(&recipient).is_some_and(|r| r.len() == i + 1)
                && b.doc.analysis.range_grants.len() == i + 1
        });
        assert_eq!(h.doc.collab.peer_range_grants[&recipient], ranges[..=i]);
        assert_eq!(g.doc.analysis.range_grants[i], (g.doc_uid, g.wb.sheet(0).identity, range.clone()));
    }
    assert_eq!(before, (h.undo.depth(), g.undo.depth(), h.wb.dirty, g.wb.dirty));
}
