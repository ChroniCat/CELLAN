#![cfg(test)]

use super::*;

/// Exercise a timeout on the actual room cache before two real members join.
/// The production wait is 15 seconds, so expire only this first request immediately.
pub(in crate::net) fn verify_late_joins(
    wb: &sheetcore::Workbook,
    digests: &BTreeMap<String, sheetcore::pic::MediaDigest>,
) {
    let (host, port) = crate::net::tests::host_for_test(1, "Host", "Assets", "room");
    let mut peer = sheetcore::sync::Peer::new(1);
    let base = sheetcore::Workbook::new_blank();
    peer.seed_workbook(&base);
    host.seed_snapshot(
        &peer,
        &base,
        Cursor {
            sheet: 0,
            site: 1,
            name: "Host".into(),
            color: 1,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    let (rev, save, tag) = {
        let w = lock_unpoison(host.host_watermark.as_ref().unwrap());
        (w.overlay_rev, w.save_gen, w.current_overlay_tag())
    };
    let pending = PendingMediaIndex::new();
    let shift = host.shift_host.as_ref().unwrap();
    shift.store_seeded_overlay_with_media(
        rev,
        save,
        tag,
        CellShiftOverlay::capture_deferred_media(wb, &BTreeMap::new()),
        Some(pending.clone()),
        None,
        wb,
    );
    let prepared = lock_unpoison(&shift.overlay_cache).cached.clone().unwrap();
    prepared.encoded_parts_waiting(true, Duration::ZERO).unwrap();
    assert_eq!(prepared.encode_calls(), 1);
    pending.resolve(digests.clone());
    let join_late = |site| {
        let member = crate::net::join(
            site,
            format!("Viewer{site}"),
            "Assets".into(),
            &format!("127.0.0.1:{port}"),
            "room".into(),
        )
        .unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(6);
        let mut received = false;
        loop {
            let event = member
                .events
                .recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            match event {
                NetEvent::CellShiftOverlay { overlay, .. } => {
                    assert!(overlay.wire_valid());
                    assert_eq!(overlay.skipped_pictures(), 0);
                    let entries = overlay.picture_media_manifest().unwrap();
                    assert_eq!(entries.len(), 1);
                    let entry = &entries[0];
                    assert_eq!(entry.sha256, digests[&entry.part].sha256);
                    assert_eq!(entry.byte_len, digests[&entry.part].byte_len);
                    assert!(!entry.in_memory);
                    received = true;
                }
                NetEvent::SnapshotDone => break,
                _ => {}
            }
        }
        assert!(received, "member {site} did not receive the picture overlay");
        member
    };
    let first = join_late(2);
    let second = join_late(3);
    assert_eq!(prepared.encode_calls(), 2);
    second.shutdown();
    first.shutdown();
    host.shutdown();
}
