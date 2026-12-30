#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_656_large_verified_audit_reaches_live_and_late_guests() {
    use sheetcore::audit::*;
    let _env = crate::test_env::TestEnv::new("ocr-flow05-audit");
    let key = generate_keypair().unwrap();
    let author = AuditAuthor {
        display_name: "A".into(),
        os_user: "synthetic".into(),
        machine: "box".into(),
        pubkey_hex: key.pubkey_hex.clone(),
    };
    let mut wb = sheetcore::Workbook::new_blank();
    let mut log = AuditLog::enable(&wb, author.clone(), &key, 1_700_000_000_000).unwrap();
    let mut states = vec![Arc::new(log.clone())];
    let mut seed = 1u64;
    for step in 1..=3 {
        let base = wb.clone();
        for r in 0..120u32 {
            let mut terms = Vec::new();
            for _ in 0..if step == 1 { 4 } else { 23 } {
                let term: String = (0..235)
                    .map(|_| {
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ab"
                            [(seed >> 58) as usize] as char
                    })
                    .collect();
                terms.push(format!("\"{term}\""));
            }
            wb.sheet_mut(0).set(
                r,
                0,
                sheetcore::Cell {
                    formula: Some(format!("={}", terms.join("&")).into()),
                    value: sheetcore::Value::Empty,
                },
            );
        }
        sheetcore::formula::recalc_all_force(&mut wb);
        let delta = compute_net_diff(&base, &wb, &author, &Default::default(), &[]);
        log.append_commit(
            &wb,
            author.clone(),
            &key,
            "保存修改",
            &delta,
            &[],
            None,
            1_700_000_000_000 + step * 60_000,
        )
        .unwrap();
        let s = log.encode_base64().unwrap();
        let v = AuditLog::decode_base64(&s).unwrap().verify_against_workbook(&wb);
        assert_eq!(v.severity, AuditSeverity::Verified);
        assert!(s.len() < sheetcore::sync::max_json_frame_bytes_for_tag("AuditSync"));
        assert_eq!(AuditLog::decode_base64(&s).unwrap().head_seq(), log.head_seq());
        states.push(Arc::new(log.clone()));
    }
    assert!(states.last().unwrap().encode_base64().unwrap().len() > 1024 * 1024);
    let mut frame = Msg::AuditSync {
        doc_id: log.doc_id.clone(),
        head_seq: log.head_seq(),
        payload_b64: log.encode_base64().unwrap(),
    };
    assert!(!frame.is_within_limits());
    assert!(frame.is_within_authenticated_host_limits());
    if let Msg::AuditSync { payload_b64, .. } = &mut frame {
        payload_b64.push_str("=!!!");
    }
    assert!(!frame.is_within_authenticated_host_limits());
    let legacy_limit = 1024 * 1024;
    let room_limit = Msg::host_audit_payload_limit();
    let current = sheetcore::sync::ProtocolCapabilities::current_with_transport(true, true);
    let mut legacy = current.clone();
    legacy.protocol_gen = 14;
    for (n, modern, older) in [
        (0, false, false),
        (legacy_limit - 4, true, true),
        (legacy_limit, true, true),
        (legacy_limit + 4, true, false),
        (room_limit, true, false),
        (room_limit + 4, false, false),
    ] {
        for (caps, expected) in [(&current, modern), (&legacy, older)] {
            let msg = room_audit_message(
                log.doc_id.clone(),
                4,
                "A".repeat(n),
                caps.supports_large_audit_sync(),
            );
            assert_eq!(matches!(msg, Msg::AuditSync { .. }), expected, "size {n}");
            assert!(msg.is_within_authenticated_host_limits());
            if !expected {
                assert!(matches!(msg, Msg::AuditModeRejected { reason } if reason.contains('4')));
            }
        }
    }
    let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.wb = wb.clone();
    let latest = states.last().unwrap();
    app.wb.audit.log = Some(latest.clone());
    let prior = &states[0];
    let encoded = prior.encode_base64().unwrap();
    for (id, head, body) in [
        (latest.doc_id.clone(), latest.head_seq(), String::new()),
        ("another-document".into(), latest.head_seq(), encoded.clone()),
        (latest.doc_id.clone(), prior.head_seq(), encoded.clone()),
        (latest.doc_id.clone(), latest.head_seq() + 1, encoded.clone()),
    ] {
        app.on_receive_audit_sync(crate::audit_ui::AuditPayload::from_room(id, head, body));
        if let Some(rx) = app.tasks.audit_sync_rx.take() {
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(5)),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
            ));
        }
        assert!(Arc::ptr_eq(app.wb.audit.log.as_ref().unwrap(), latest));
    }
    let deliver = |app: &mut crate::SheetApp, i: usize| {
        let log = &states[i];
        app.on_receive_audit_sync(crate::audit_ui::AuditPayload::from_room(
            log.doc_id.clone(),
            log.head_seq(),
            log.encode_base64().unwrap(),
        ));
    };
    let settle = |app: &mut crate::SheetApp| {
        let end = std::time::Instant::now() + Duration::from_secs(8);
        while app.tasks.audit_sync_rx.is_some() {
            app.poll_audit_async();
            assert!(std::time::Instant::now() < end);
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    app.wb.audit.log = Some(prior.clone());
    deliver(&mut app, 1);
    assert!(app.tasks.audit_sync_rx.is_some());
    app.wb.audit.log = Some(latest.clone());
    settle(&mut app);
    assert!(Arc::ptr_eq(app.wb.audit.log.as_ref().unwrap(), latest));
    for order in [&[3, 1][..], &[1, 3, 2][..]] {
        app.wb.audit.log = Some(prior.clone());
        for &i in order {
            deliver(&mut app, i);
        }
        settle(&mut app);
        assert_eq!(app.wb.audit.log.as_ref().unwrap().head_seq(), latest.head_seq());
    }
    let (h, port) = tests::host_for_test(1, "Host", "AuditDoc", "pw");
    let mut peer = sheetcore::sync::Peer::new(1);
    peer.seed_workbook(&wb);
    h.seed_snapshot(
        &peer,
        &wb,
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
    let addr = format!("127.0.0.1:{port}");
    let expect = |peer: &Net, want: &AuditLog| {
        let until = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < until {
            if let Ok(NetEvent::AuditSync {
                doc_id,
                head_seq,
                payload_b64,
            }) = peer.events.recv_timeout(Duration::from_millis(50))
                && head_seq == want.head_seq()
            {
                assert_eq!(doc_id, want.doc_id);
                assert_eq!(payload_b64, want.encode_base64().unwrap());
                return;
            }
        }
        panic!("missing audit revision {}", want.head_seq());
    };
    h.publish_audit_sync_arc(states[0].clone());
    let g = join(2, "Guest".into(), "AuditDoc".into(), &addr, "pw".into()).unwrap();
    expect(&g, &states[0]);
    for state in &states[1..] {
        h.publish_audit_sync_arc(state.clone());
        expect(&g, state);
    }
    let j = join(3, "Late".into(), "AuditDoc".into(), &addr, "pw".into()).unwrap();
    expect(&j, states.last().unwrap());
    j.shutdown();
    g.shutdown();
    h.shutdown();
}

#[test]
fn m5p2d_sync_677_late_media_replaces_timeout_for_same_overlay() {
    use super::cell_shift::{OverlayCacheKey, PendingMediaIndex, PreparedOverlayIntro};
    let _env = crate::test_env::TestEnv::new("ocr-med05-timeout");
    let mut wb = sheetcore::Workbook::new_blank();
    let part = "xl/media/late.png".to_string();
    wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (1, 0, 2, 2),
        part: part.clone(),
        ext: "png".into(),
        name: "late".into(),
        ..Default::default()
    });
    let digests = BTreeMap::from([(part, sheetcore::pic::MediaDigest::of_bytes(b"test"))]);
    for late in [false, true] {
        let overlay = CellShiftOverlay::capture_deferred_media(&wb, &BTreeMap::new());
        assert!(overlay.has_unresolved_media_manifest());
        let pending = PendingMediaIndex::new();
        let key = OverlayCacheKey {
            overlay_rev: 1,
            coord_ack_seq: 0,
            save_gen: 0,
            app_overlay_rev: 0,
        };
        let p = PreparedOverlayIntro::from_overlay_with_media_index(key, overlay, Some(pending.clone()));
        if !late {
            pending.resolve(digests.clone());
        }
        for i in 0..3 {
            if i == 1 && late {
                pending.resolve(digests.clone());
            }
            let frames = p.encoded_parts_waiting(true, Duration::ZERO).unwrap();
            let mut raw = Vec::new();
            for f in frames.iter() {
                let Msg::CellShiftOverlayPart { raw_data, .. } =
                    sheetcore::sync::decode_msg_compact(&f.decode_compact_bytes().unwrap()).unwrap()
                else {
                    panic!()
                };
                raw.extend_from_slice(&raw_data);
            }
            let d: CellShiftOverlay = serde_json::from_slice(&raw).unwrap();
            let expected = !(late && i == 0);
            assert_eq!(
                d.skipped_pictures(),
                if expected { 0 } else { 1 },
                "late={late}, i={i}"
            );
            assert_eq!(
                d.picture_media_manifest().map(|items| items.len()).unwrap_or(0),
                usize::from(expected)
            );
        }
        assert_eq!(p.encode_calls(), if late { 2 } else { 1 });
    }
    super::cell_shift::m5p2d_overlay::verify_late_joins(&wb, &digests);
}

#[test]
fn m5p2d_sync_678_late_index_preserves_live_memory_and_respects_removal() {
    let env = crate::test_env::TestEnv::new("ocr-med05-cat");
    use crate::collab_media::HostMediaCatalog;
    use sheetcore::{
        Workbook,
        pic::{MediaDigest, Picture},
        xlsx,
    };
    let a = Picture {
        rect: (1, 0, 4, 4),
        part: "xl/media/a.png".into(),
        data: Some(Arc::new(vec![3u8; 1024])),
        ext: "png".into(),
        name: "A".into(),
        ..Default::default()
    };
    let b = Picture {
        rect: (1, 4, 4, 9),
        part: "xl/media/b.png".into(),
        data: Some(Arc::new(vec![4u8; 1536])),
        ext: "png".into(),
        name: "B".into(),
        ..Default::default()
    };
    let bd = MediaDigest::of_arc(b.data.as_ref().unwrap());
    let mut w = Workbook::new_blank();
    let s = w.sheet_mut(0);
    s.pictures.push(a);
    s.pictures_dirty = true;
    w.dirty = true;
    let p = env.path("base.xlsx");
    xlsx::save_atomic(&p, &w).unwrap();
    let mut h = xlsx::load(&p).unwrap();
    let before = collect_workbook_media_refs_cached(&h);
    let digests = h.index_picture_media_digests();
    println!(
        "seed disk parts={} memory={} indexed={}",
        before.disk_picture_parts.len(),
        before.in_memory.len(),
        digests.len()
    );
    h.sheet_mut(0).pictures.push(b);
    let after = collect_workbook_media_refs_cached(&h);
    for late in [true, false] {
        let catalog = HostMediaCatalog::default();
        let epoch = catalog.begin_media_index(before.disk_picture_parts.clone());
        let publish = || catalog.finish_media_index(epoch, build_host_media_entries(&before, &digests), None);
        let can_read = |digest: &[u8; 32]| {
            catalog
                .lookup_allowed(1, digest, std::time::Instant::now())
                .is_ok()
        };
        if !late {
            publish();
        }
        for (sha, bytes) in &after.in_memory {
            catalog.upsert_in_memory(*sha, bytes.clone());
        }
        assert!(can_read(&bd.sha256));
        if late {
            publish();
        }
        assert!(can_read(&bd.sha256));
        let ad = digests.values().next().unwrap().sha256;
        assert!(can_read(&ad));
        let prior = catalog.begin_media_index(before.disk_picture_parts.clone());
        catalog.retain_disk_parts(&Default::default());
        catalog.finish_media_index(prior, build_host_media_entries(&before, &digests), None);
        assert!(!can_read(&ad), "retired disk part cannot return");
        assert!(can_read(&bd.sha256));
        let join = catalog.snapshot_revision();
        catalog.upsert_in_memory(bd.sha256, after.in_memory[&bd.sha256].clone());
        catalog.publish_snapshot(join, build_host_media_entries(&before, &digests), None);
        assert!(!can_read(&ad) && can_read(&bd.sha256));
        let stale = catalog.begin_media_index(before.disk_picture_parts.clone());
        catalog.replace_whitelist(Vec::new());
        catalog.finish_media_index(stale, build_host_media_entries(&before, &digests), None);
        assert!(!can_read(&ad) && !can_read(&bd.sha256));

        use crate::collab_media::HostMediaSource;
        let mut entries = build_host_media_entries(&before, &digests);
        let mut second = entries[0].clone();
        let copy = "xl/media/copy.png".to_string();
        if let HostMediaSource::PackagePart { part, .. } = &mut second.source {
            part.clone_from(&copy);
        }
        entries.push(second);
        catalog.replace_whitelist(entries);
        catalog.retain_disk_parts(&[copy.clone()].into_iter().collect());
        let disk = || {
            catalog
                .lookup_allowed(1, &ad, std::time::Instant::now())
                .unwrap()
                .source
        };
        assert!(matches!(disk(),HostMediaSource::PackagePart { part, .. } if part == copy));
        catalog.upsert_in_memory(ad, Arc::new(vec![3u8; 1024]));
        assert!(matches!(disk(), HostMediaSource::InMemory(_)));
        catalog.release_unused_in_memory(&Default::default());
        assert!(matches!(disk(),HostMediaSource::PackagePart { part, .. } if part == copy));
        catalog.retain_disk_parts(&Default::default());
        assert!(!can_read(&ad));
    }
}

#[test]
fn m5p2d_sync_683_delayed_pivot_style_fill_respects_newer_commit() {
    let env = crate::test_env::TestEnv::new("sync_pivot_shadow");
    let limit = sheetcore::pivot_sync::MAX_PIVOT_SYNC_CELLS;
    for n in [3, limit, limit + 4] {
        let (h, port) = tests::host_for_test(1, "Host", "Pivot", "room");
        let seq = lock_unpoison(h.host_watermark.as_ref().unwrap()).seq;
        let green = Some([84, 169, 55]);
        let mut style = sheetcore::style::CellStyle::default_dark();
        style.fill = green;
        h.broadcast_style(0, vec![(1, 5, style.clone()), (1, 11, style.clone())]);
        let current = |c| {
            latest_cell_style(
                h.host_baseline.as_ref(),
                None,
                h.host_styles.as_ref().unwrap(),
                h.delta_styles.as_ref(),
                0,
                1,
                c,
            )
            .and_then(|s| s.fill)
        };
        let delta = |c| {
            lock_unpoison(h.delta_styles.as_ref().unwrap())
                .get(&(0, 1, c))
                .and_then(|s| s.fill)
        };
        assert_eq!(current(5), green);
        assert_eq!(delta(11), green);
        assert!(lock_unpoison(h.host_watermark.as_ref().unwrap()).seq > seq);
        let mut fill = vec![(0, 1, 5, None), (0, 1, 11, None), (0, 1, 12, Some(style))];
        fill.extend((3..n).map(|r| (0, r as u32, 12, None)));
        assert_eq!(fill.len(), n);
        let mut wb = sheetcore::Workbook::new_blank();
        h.sync_host_pivot_recompute_cells(seq, vec![], fill, Some(CellShiftOverlay::capture(&wb)));
        for col in [5, 11, 12] {
            assert_eq!(current(col), green);
            assert_eq!(delta(col), green);
        }
        if n > limit {
            let member = join(
                2,
                "Viewer".into(),
                "Pivot".into(),
                &format!("127.0.0.1:{port}"),
                "room".into(),
            )
            .unwrap();
            let until = std::time::Instant::now() + Duration::from_secs(7);
            loop {
                match member
                    .events
                    .recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
                    .unwrap()
                {
                    NetEvent::Styles {
                        snapshot: true,
                        items,
                        ..
                    } => {
                        for (si, r, c, st) in items {
                            if si == 0 && r == 1 && matches!(c, 5 | 11 | 12) {
                                let id = wb.styles.intern(st);
                                wb.sheet_mut(0).set_style(r, c, id);
                            }
                        }
                    }
                    NetEvent::SnapshotDone => break,
                    _ => {}
                }
            }
            member.shutdown();
            let path = env.path("member-styles.xlsx");
            sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
            let disk = sheetcore::xlsx::load(&path).unwrap();
            for book in [&wb, &disk] {
                for col in [5, 11, 12] {
                    assert_eq!(
                        book.styles.get(book.sheet(0).style_of(1, col)).fill,
                        green,
                        "column {col}"
                    );
                }
            }
        }
        let now = lock_unpoison(h.host_watermark.as_ref().unwrap()).seq;
        h.sync_host_pivot_recompute_cells(now, vec![], vec![(0, 1, 11, None)], None);
        assert_eq!(current(11), None);
        assert_eq!(delta(11), None);
        h.shutdown();
    }
}

#[test]
fn m5p2d_sync_692_duplicate_sheet_logs_remain_bounded_and_ordered() {
    let _env = crate::test_env::TestEnv::new("ocr-flow05-wm");
    for n in [6000u32, 4999, 5000, 5001, 10005] {
        let mut w = HostWatermark::default();
        let add = |w: &mut HostWatermark, i: u32| {
            w.record_merge(0, (0, 0, 0, 1), i % 2 == 0);
            w.record_sheet_meta(
                0,
                sheetcore::sync::SheetMetaKind::RowHeights(vec![(1, 20. + (i % 2) as f32)]),
            );
        };
        for i in 0..n {
            add(&mut w, i);
        }
        for k in 1..=5 {
            w.remap_sheets_duplicate(0, k);
            w.finalize_structural_barrier();
            assert!(
                w.merges.len() <= MAX_WATERMARK_META_LOG,
                "merges={}, meta={}",
                w.merges.len(),
                w.sheet_meta.len()
            );
            assert!(w.sheet_meta.len() <= MAX_WATERMARK_META_LOG);
            assert!(w.merges.iter().map(|v| v.0).is_sorted());
            assert!(w.sheet_meta.iter().map(|v| v.0).is_sorted());
            assert_eq!(w.meta_floor_seq, w.seq);
            assert!(w.merges.is_empty() && w.sheet_meta.is_empty());
            add(&mut w, n + k as u32);
        }
        assert!(w.merges.back().unwrap().0 > w.meta_floor_seq);
        assert!(w.sheet_meta.back().unwrap().0 > w.meta_floor_seq);
    }
}

#[test]
fn m5p2d_sync_701_successful_range_result_remains_causally_ordered() {
    let _env = crate::test_env::TestEnv::new("sync_result_order");
    for granted in [false, true] {
        let m = Msg::RangeUnlockResult {
            sheet: 0,
            title: "Area".into(),
            granted,
            reason: String::new(),
        };
        assert_eq!(is_peer_priority_control_msg(&m), !granted);
        let queue = PeerLiveQueue::new(4, 32, 1024 * 1024, Duration::from_secs(10), false);
        let (peer, _) = LiveSender::new(queue.clone(), Arc::new(AtomicBool::new(false)));
        let (tx, _) = channel();
        let (events, _) = EvtTx::new(tx, true);
        let dispatcher = net_cursor::HostDispatchQueue::<Cmd>::new();
        let roster = Mutex::new(RoomRoster::new(1, "Host".into()));
        let active = Arc::new(AtomicBool::new(true));
        let run = |cmd: Cmd| {
            dispatch_host_cmd(
                cmd,
                &roster,
                &events,
                &active,
                &dispatcher,
                &AtomicBool::new(false),
            );
        };
        for _ in 0..8 {
            run(Cmd::Deliver(
                vec![peer.clone()],
                RoomChange::PreEncodedLine("older settings".into()),
            ));
        }
        let delivery = Cmd::Deliver(vec![peer], RoomChange::Message(m));
        assert_eq!(is_priority_host_cmd(&delivery), !granted);
        run(delivery);
        for i in 0..9 {
            let LiveFrame::Line(line) = queue.try_recv().unwrap() else {
                panic!("expected JSON")
            };
            if i == if granted { 8 } else { 0 } {
                assert!(
                    matches!(serde_json::from_str::<Msg>(&line), Ok(Msg::RangeUnlockResult{granted:g,..}) if g == granted)
                );
            } else {
                assert_eq!(line, "older settings");
            }
        }
    }
    let (host, port) = tests::host_for_test(1, "Host", "Labels", "pw");
    let member = join(
        2,
        "Guest".into(),
        "Labels".into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
    )
    .unwrap();
    let expect = |peer: &Net, matches: &dyn Fn(&NetEvent) -> bool| {
        let end = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let ev = peer
                .events
                .recv_timeout(end.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            if matches(&ev) {
                break;
            }
        }
    };
    expect(&member, &|ev| matches!(ev, NetEvent::SnapshotDone));
    for title in ["文".repeat(86), "文".repeat(255), "🍵".repeat(255)] {
        assert!(member.request_range_unlock(0, title.clone(), String::new()));
        expect(
            &host,
            &|ev| matches!(ev,NetEvent::RangeUnlockRequested{site:2,sheet:0,title:s,..} if s==&title),
        );
        for granted in [true, false] {
            host.reply_range_unlock(2, 0, title.clone(), granted, String::new());
            expect(
                &member,
                &|ev| matches!(ev,NetEvent::RangeUnlockResult{sheet:0,granted:g,title:s,..} if s==&title && *g==granted),
            );
        }
    }
    assert!(!member.request_range_unlock(0, "文".repeat(256), String::new()));
    member.shutdown();
    host.shutdown();
}

#[test]
fn m5p2d_sync_737_discarded_generation_preserves_prefetched_save() {
    let _env = crate::test_env::TestEnv::new("ocr-writer05");
    let (host, port) = tests::host_for_test(1, "Host", "test", "pw");
    let g = join(
        2,
        "Member".into(),
        "test".into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
    )
    .unwrap();
    let start = std::time::Instant::now();
    loop {
        let ev = g
            .events
            .recv_timeout(Duration::from_secs(3))
            .expect("waiting for test room");
        if matches!(ev, NetEvent::SnapshotDone) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(6));
    }
    let gen_now = g.connection_generation.load(Ordering::Acquire);
    println!("generation={gen_now}");
    assert!(gen_now >= 1);
    use sheetcore::{cells::Shift, structural::CellShift};
    let mut book = sheetcore::Workbook::new_blank();
    book.sheet_mut(0).set(
        0,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::Number(9.),
            formula: None,
        },
    );
    let shift = CellShiftPatch::prepare(&book, 0, CellShift::new((0, 0, 0, 0), Shift::Vertical, true)).unwrap();
    for mode in [
        "plain",
        "old-pivot",
        "old-pivot-pad",
        "old-structure",
        "old-shift",
        "old-room",
    ] {
        let count = 12;
        for k in 0..count {
            if mode.starts_with("old-pivot") {
                let _ = g.cmd.send(Cmd::GuestPivotSyncRequest {
                    conn_gen: gen_now - 1,
                    site: 2,
                    id: k + 1,
                    revision: 0,
                    patch: Arc::new(Default::default()),
                });
                if mode.ends_with("pad") {
                    let _ = g.cmd.send(Cmd::PumpUpdate);
                }
            }
            if mode == "old-shift" {
                g.cmd
                    .send(Cmd::GuestCellShiftRequest {
                        conn_gen: gen_now - 1,
                        site: 2,
                        id: k + 1,
                        revision: 0,
                        phase: Default::default(),
                        patch: Arc::new(shift.clone()),
                    })
                    .unwrap();
            }
            if mode == "old-room" {
                g.cmd
                    .send(Cmd::GuestRoomTxRequest {
                        conn_gen: gen_now - 1,
                        site: 2,
                        id: k + 1,
                        revision: 0,
                        phase: Default::default(),
                        patch: Arc::new(RoomTxPatch::CellShift(shift.clone())),
                    })
                    .unwrap();
            }
            if mode == "old-structure" {
                let _ = g
                    .cmd
                    .send(Cmd::GuestStructure(gen_now - 1, Msg::SaveReq { site: 2 }));
            }
            g.request_save();
        }
        let mut received = 0;
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while received < count && std::time::Instant::now() < until {
            if let Ok(NetEvent::SaveRequested { .. }) = host.events.recv_timeout(Duration::from_millis(20)) {
                received += 1;
            }
        }
        assert_eq!(received, count, "{mode}");
    }
    g.shutdown();
    host.shutdown();
}
