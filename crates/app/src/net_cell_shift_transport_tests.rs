use super::*;
use sheetcore::{Cell, Value, Workbook, cells::Shift, structural::CellShift};
use std::time::Instant;

fn wait_event(net: &Net, expected: impl Fn(&NetEvent) -> bool) -> NetEvent {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let event = net
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("room event");
        if expected(&event) {
            return event;
        }
    }
}

fn seed(host: &Net) -> (Workbook, Arc<CellShiftPatch>) {
    let mut wb = Workbook::new_blank();
    let cell = Cell {
        value: Value::Number(7.),
        formula: None,
    };
    wb.sheet_mut(0).set(0, 0, cell.clone());
    let mut peer = sheetcore::sync::Peer::new(host.site);
    peer.seed_cell(0, 0, 0, &cell);
    host.seed_snapshot(
        &peer,
        &wb,
        Cursor {
            site: host.site,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    let patch =
        CellShiftPatch::prepare(&wb, 0, CellShift::new((0, 0, 0, 0), Shift::Vertical, true))
            .unwrap();
    (wb, Arc::new(patch))
}

fn check(host: &Net) -> Sender<Result<Arc<CellShiftPatch>, String>> {
    let NetEvent::CheckCellShift { reply, .. } =
        wait_event(host, |ev| matches!(ev, NetEvent::CheckCellShift { .. }))
    else {
        unreachable!()
    };
    reply
}

fn send_overlay(host: &Net, wb: &Workbook) {
    let reply = match wait_event(host, |ev| {
        matches!(
            ev,
            NetEvent::CaptureCellShiftOverlay(_) | NetEvent::CaptureLegacyInlineOverlay(_)
        )
    }) {
        NetEvent::CaptureCellShiftOverlay(reply) | NetEvent::CaptureLegacyInlineOverlay(reply) => {
            reply
        }
        _ => unreachable!(),
    };
    reply.send(CellShiftOverlay::capture(wb)).unwrap();
}

#[test]
fn partial_cell_shift_room_mixed_version_keeps_edits_and_requires_upgrade_for_new_coordinates() {
    let _env = crate::test_env::TestEnv::new("shift-mixed-room");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let (_, patch) = seed(&host);
    let (mut legacy, welcome) = thread_compat_tests::LegacyPeer::handshake(port, 2, "", 0);
    assert_eq!(welcome["t"], "Welcome");
    let op = tests::op(12, 91., 20, 2);
    legacy.send(serde_json::json!({"t":"Op","site":op.site,"ts":op.ts,"row":op.row,"col":op.col,"sheet":op.sheet,"value":op.value,"formula":null}));
    wait_event(
        &host,
        |ev| matches!(ev,NetEvent::Ops(ops) if ops.iter().any(|o|o.row==12)),
    );
    host.request_cell_shift(1, CellShiftPhase::Forward, patch.clone())
        .unwrap();
    wait_event(
        &host,
        |ev| matches!(ev,NetEvent::StructuralRejected(msg) if msg.contains("旧版本")),
    );
    host.finish_structure();
    drop(legacy);
    wait_event(&host, |ev| matches!(ev, NetEvent::PeerLeft(2)));
    host.request_cell_shift(2, CellShiftPhase::Forward, patch.clone())
        .unwrap();
    check(&host).send(Ok(patch)).unwrap();
    wait_event(&host, |ev| {
        matches!(ev, NetEvent::CellShiftCommitted { id: 2, .. })
    });
    let (_, refusal) = thread_compat_tests::LegacyPeer::handshake(port, 2, "", 0);
    assert_eq!(refusal["t"], "Denied");
    assert!(refusal["reason"].as_str().unwrap().contains("升级"));
}

#[test]
fn partial_cell_shift_room_reconnect_recovers_accepted_receipt_and_rejects_missing_undo() {
    let _env = crate::test_env::TestEnv::new("shift-reconnect-receipt");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let (mut wb, patch) = seed(&host);
    let guest = join(
        2,
        "Guest".into(),
        "doc".into(),
        &format!("127.0.0.1:{port}"),
        "test-pw".into(),
    )
    .unwrap();
    wait_event(&guest, |e| matches!(e, NetEvent::SnapshotDone));
    guest
        .request_cell_shift(21, CellShiftPhase::Forward, patch.clone())
        .unwrap();
    check(&host).send(Ok(patch.clone())).unwrap();
    let NetEvent::CellShiftCommitted { seq, .. } = wait_event(&host, |ev| {
        matches!(ev, NetEvent::CellShiftCommitted { id: 21, .. })
    }) else {
        unreachable!()
    };
    assert!(patch.apply_committed(&mut wb, true));
    host.ack_cell_shift(seq);
    // Lose the receipt at the UI boundary. Retain the original transaction identity.
    guest.request_snapshot_resync();
    wait_event(&guest, |ev| matches!(ev, NetEvent::Disconnected(_)));
    send_overlay(&host, &wb);
    let receipt = wait_event(&guest, |ev| {
        matches!(
            ev,
            NetEvent::CellShiftCommitted { snapshot: true, .. } | NetEvent::SnapshotDone
        )
    });
    assert!(
        matches!(receipt,NetEvent::CellShiftCommitted {id:21,site:2,phase:CellShiftPhase::Forward,seq:recovered,patch:returned,..} if seq==recovered && returned==patch)
    );
    assert!(matches!(
        wait_event(&guest, |ev| matches!(
            ev,
            NetEvent::CellShiftCommitted { .. } | NetEvent::SnapshotDone
        )),
        NetEvent::SnapshotDone
    ));
    guest.finish_structure();
    guest.ack_cell_shift(seq);
    guest
        .request_cell_shift(21, CellShiftPhase::Undo, patch)
        .unwrap();
    let pending = check(&host);
    assert!(
        lock_unpoison(&guest.shift_pending)
            .as_ref()
            .is_some_and(|(id, phase, _)| *id == 21 && *phase == CellShiftPhase::Undo)
    );
    // Stop both ends of the old socket before releasing the uncommitted host vote.
    host.disconnect_socket_for_test();
    guest.request_snapshot_resync();
    drop(pending);
    let mut refusals = Vec::new();
    loop {
        match wait_event(&guest, |ev| {
            matches!(
                ev,
                NetEvent::Disconnected(_)
                    | NetEvent::StructuralRejected(_)
                    | NetEvent::CellShiftCommitted { .. }
            )
        }) {
            NetEvent::Disconnected(_) => break,
            NetEvent::StructuralRejected(reason) => refusals.push(reason),
            event => panic!("uncommitted undo appeared on the old connection: {event:?}"),
        }
    }
    send_overlay(&host, &wb);
    let mut saw_overlay = false;
    loop {
        match wait_event(&guest, |ev| {
            matches!(
                ev,
                NetEvent::StructuralRejected(_)
                    | NetEvent::CellShiftOverlay { .. }
                    | NetEvent::CellShiftCommitted { .. }
                    | NetEvent::SnapshotDone
            )
        }) {
            NetEvent::StructuralRejected(reason) => refusals.push(reason),
            NetEvent::CellShiftOverlay { seq: sequence, .. } => {
                assert_eq!(sequence, seq);
                saw_overlay = true;
            }
            NetEvent::SnapshotDone => break,
            event => panic!("uncommitted undo appeared in restored history: {event:?}"),
        }
    }
    assert!(saw_overlay);
    assert_eq!(
        refusals.len(),
        1,
        "old and new socket outcomes: {refusals:?}"
    );
    assert!(lock_unpoison(&guest.shift_pending).is_none());
    guest.finish_structure();
    assert!(!guest.pending_structure());
}

#[test]
fn partial_cell_shift_room_reconnect_clears_a_request_that_never_reached_host() {
    let _env = crate::test_env::TestEnv::new("shift-no-wire-receipt");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let (_, patch) = seed(&host);
    let guest = join(
        2,
        "Guest".into(),
        "doc".into(),
        &format!("127.0.0.1:{port}"),
        "test-pw".into(),
    )
    .unwrap();
    wait_event(&guest, |e| matches!(e, NetEvent::SnapshotDone));
    // The command queue was lost with the connection immediately after local registration.
    // The host never saw this id and therefore has no operation to replay.
    *lock_unpoison(&guest.shift_pending) = Some((93, CellShiftPhase::Forward, patch));
    guest.pending_structure.store(true, Ordering::Release);
    guest.request_snapshot_resync();
    wait_event(&guest, |ev| matches!(ev, NetEvent::Disconnected(_)));
    let mut saw_overlay = false;
    let mut rejected = 0;
    loop {
        match wait_event(&guest, |ev| {
            matches!(
                ev,
                NetEvent::CellShiftOverlay { .. }
                    | NetEvent::StructuralRejected(_)
                    | NetEvent::CellShiftCommitted { .. }
                    | NetEvent::SnapshotDone
            )
        }) {
            NetEvent::CellShiftOverlay { seq: 0, .. } => saw_overlay = true,
            NetEvent::StructuralRejected(reason) => {
                assert!(reason.contains("未确认"));
                rejected += 1;
            }
            NetEvent::SnapshotDone => break,
            event => panic!("unsent operation appeared on recovery: {event:?}"),
        }
    }
    assert!(saw_overlay);
    assert_eq!(rejected, 1);
    assert!(lock_unpoison(&guest.shift_pending).is_none());
    guest.finish_structure();
    assert!(!guest.pending_structure());
}

fn handshake_legacy_room_tx(
    port: u16,
    site: u32,
    full_tx_overlay: bool,
) -> (BufReader<TcpStream>, TcpStream, sheetcore::wire::Session, serde_json::Value) {
    handshake_room_with_features(port, site, full_tx_overlay, false)
}

fn handshake_room_with_features(port: u16, site: u32, full_tx_overlay: bool, conditional: bool)
    -> (BufReader<TcpStream>, TcpStream, sheetcore::wire::Session, serde_json::Value) {
    handshake_room_capabilities(port, site, full_tx_overlay, conditional, true)
}

fn handshake_room_capabilities(port: u16, site: u32, full_tx_overlay: bool, conditional: bool, record_moves: bool)
    -> (BufReader<TcpStream>, TcpStream, sheetcore::wire::Session, serde_json::Value) {
    let proto_gen = if record_moves {
        sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED
    } else {
        1
    };
    handshake_room_with_gen(port, site, proto_gen, full_tx_overlay, conditional, record_moves)
}

fn handshake_room_with_gen(
    port: u16,
    site: u32,
    proto_gen: u16,
    full_tx_overlay: bool,
    conditional: bool,
    record_moves: bool,
) -> (BufReader<TcpStream>, TcpStream, sheetcore::wire::Session, serde_json::Value) {
    handshake_room_with_axis(port, site, proto_gen, full_tx_overlay, conditional, record_moves, None)
}

fn handshake_room_with_axis(
    port: u16,
    site: u32,
    proto_gen: u16,
    full_tx_overlay: bool,
    conditional: bool,
    record_moves: bool,
    axis: Option<u16>,
) -> (BufReader<TcpStream>, TcpStream, sheetcore::wire::Session, serde_json::Value) {
    use serde_json::{json, Value};
    let writer = TcpStream::connect(("127.0.0.1", port)).unwrap();
    writer
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(writer.try_clone().unwrap());
    let challenge = read_line_bounded(&mut reader, MAX_PREAUTH_LINE)
        .unwrap()
        .unwrap();
    let challenge: Value = serde_json::from_str(&challenge).unwrap();
    assert_eq!(challenge["t"], "ChallengeSalt");
    let salt = sheetcore::wire::b64_decode(challenge["salt"].as_str().unwrap()).unwrap();
    let room_salt =
        sheetcore::wire::b64_decode(challenge["room_salt"].as_str().unwrap()).unwrap();
    let room = sheetcore::wire::RoomKey::derive("test-pw", &room_salt);
    let mut session = sheetcore::wire::Session::client_side(&room, &salt);
    // Neither the earlier room-tx protocol nor v1.90 advertises overlay_unicode_labels.
    let mut hello = json!({
        "t": "Hello",
        "site": site,
        "name": format!("LegacyRoomTx {site}"),
        "doc": "doc",
        "proof": room.proof(challenge["nonce"].as_u64().unwrap()),
        "auth": format!("legacy-rtx-{site}"),
        "protocol_gen": proto_gen,
        "min_protocol_gen": 1,
        "base_hash": "",
        "cell_shifts_v2": true,
        "room_tx": true,
        "sort_permutation": true,
        "palette_styles": true,
        "resume_room": "",
        "resume_watermark": 0,
        "resume_struct_rev": 0,
        "binary_v3": false,
        "compact_v3": false
    });
    if conditional {
        hello["conditional_paste"] = json!(true);
        hello["overlay_unicode_labels"] = json!(true);
    }
    if record_moves {
        hello["reorder_tx"] = json!(true);
    }
    if full_tx_overlay {
        hello["full_tx_overlay"] = json!(true);
    }
    if let Some(version) = axis {
        hello["axis_structural_version"] = json!(version);
    }
    let mut w = writer;
    write_line(&mut w, &session.seal(&hello.to_string())).unwrap();
    let line = read_line_bounded(&mut reader, MAX_LINE).unwrap().unwrap();
    let response: Value =
        serde_json::from_str(&session.open(&line).expect("valid encrypted response")).unwrap();
    (reader, w, session, response)
}

#[test]
fn legacy_overlay_join_rechecks_the_workbook_before_welcome() {
    let _env = crate::test_env::TestEnv::new("legacy-overlay-join");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let mut workbook = Workbook::new_blank();
    workbook.sheets[0].protected_ranges.push(sheetcore::protection::ProtectedRange::new(
        "财".repeat(90), vec![(0, 0, 0, 0)], "",
    ));
    let mut peer = sheetcore::sync::Peer::new(host.site);
    peer.seed_workbook(&workbook);
    host.seed_snapshot(&peer, &workbook, Cursor {
        site: host.site, name: "Host".into(), color: 0, sheet: 0,
        row: 0, col: 0, end_row: None, end_col: None,
    });
    let (_, _, _, denied) = handshake_legacy_room_tx(port, 2, true);
    assert_eq!(denied["t"], "Denied");
    assert!(denied["reason"].as_str().unwrap().contains("升级"));

    // Local metadata edits need not advance the room watermark. The same client can retry.
    workbook.sheets[0].protected_ranges.clear();
    host.enable_cell_shift_authority();
    let reconnect = std::thread::spawn(move || handshake_legacy_room_tx(port, 2, true));
    send_overlay(&host, &workbook);
    let (reader, writer, _, welcome) = reconnect.join().unwrap();
    assert_eq!(welcome["t"], "Welcome");
    drop((reader, writer));
    wait_event(&host, |ev| matches!(ev, NetEvent::PeerLeft(2)));

    workbook.sheets[0].pictures.push(sheetcore::pic::Picture {
        part: "xl/media/logo.png".into(),
        data: Some(Arc::new(vec![42])),
        ..Default::default()
    });
    let reconnect = std::thread::spawn(move || handshake_legacy_room_tx(port, 2, true));
    send_overlay(&host, &workbook);
    let (_, _, _, denied) = reconnect.join().unwrap();
    assert_eq!(denied["t"], "Denied");
    assert!(denied["reason"].as_str().unwrap().contains("图片"));

    let guest = join(3, "Guest".into(), "doc".into(), &format!("127.0.0.1:{port}"), "test-pw".into()).unwrap();
    send_overlay(&host, &workbook);
    let NetEvent::CellShiftOverlay { overlay, .. } =
        wait_event(&guest, |ev| matches!(ev, NetEvent::CellShiftOverlay { .. }))
    else { unreachable!() };
    let mut restored = Workbook::new_blank();
    assert!(overlay.apply_to_adopting_sheets(&mut restored));
    assert_eq!(restored.sheets[0].pictures, workbook.sheets[0].pictures);
}

#[test]
fn phase7_f2_new_host_gates_axis_permute_with_legacy_full_overlay_false_guest() {
    use sheetcore::{
        refs::Axis,
        tx::{AxisPermutePatch, DefinedNameIntent, DefinedNamesPatch, RoomTxPatch},
    };

    let _env = crate::test_env::TestEnv::new("p7-f2-new-host-legacy-guest");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let (wb, _) = seed(&host);

    // 1) Legacy 1c84f4f peer (room_tx=true, full_tx_overlay omitted/false) is admitted before AxisPermute.
    let (mut legacy_reader, mut legacy_writer, mut legacy_sess, welcome) =
        handshake_legacy_room_tx(port, 2, false);
    assert_eq!(welcome["t"], "Welcome");
    assert_eq!(welcome["room_tx"], serde_json::json!(true));
    assert_eq!(welcome["full_tx_overlay"], serde_json::json!(true));
    wait_event(&host, |ev| matches!(ev, NetEvent::PeerJoined(2, ..)));

    let axis_patch = Arc::new(RoomTxPatch::AxisPermute(
        AxisPermutePatch::from_drop(&wb, 0, Axis::Row, 0, 1, 3).expect("axis permute patch"),
    ));

    // 2) Host attempting AxisPermute while full_tx_overlay=false peer is connected must be blocked.
    host.request_room_tx(101, CellShiftPhase::Forward, axis_patch.clone())
        .unwrap();
    wait_event(&host, |ev| {
        matches!(ev, NetEvent::StructuralRejected(msg) if msg.contains("完整元数据快照") && msg.contains("升级"))
    });
    host.finish_structure();

    // 3) The legacy peer itself attempting AxisPermute must also be rejected with upgrade message.
    let peer_req = Msg::RoomTxRequest {
        site: 2,
        id: 102,
        phase: CellShiftPhase::Forward,
        revision: 0,
        patch: axis_patch.clone(),
    };
    write_line(
        &mut legacy_writer,
        &legacy_sess.seal(&serde_json::to_string(&peer_req).unwrap()),
    )
    .unwrap();
    loop {
        let line = read_line_bounded(&mut legacy_reader, MAX_LINE)
            .unwrap()
            .unwrap();
        let msg: serde_json::Value =
            serde_json::from_str(&legacy_sess.open(&line).expect("open frame")).unwrap();
        if msg["t"] == "RoomTxRejected" {
            let reason = msg["reason"].as_str().unwrap_or("");
            assert!(
                reason.contains("完整元数据快照") && reason.contains("升级"),
                "unexpected rejection reason: {reason}"
            );
            break;
        }
    }

    // 4) DefinedNames (not requiring full AxisPermute overlay) still succeeds while room_tx=true peer is connected.
    let dn_patch = Arc::new(RoomTxPatch::DefinedNames(
        DefinedNamesPatch::prepare(
            &wb,
            &DefinedNameIntent::Define {
                name: "TaxRate".into(),
                scope: None,
                formula: "0.06".into(),
            },
        )
        .expect("prepare DefinedNames"),
    ));
    host.request_room_tx(103, CellShiftPhase::Forward, dn_patch.clone())
        .unwrap();
    let NetEvent::CheckRoomTx { reply, .. } =
        wait_event(&host, |ev| matches!(ev, NetEvent::CheckRoomTx { .. }))
    else {
        unreachable!()
    };
    reply.send(Ok(dn_patch)).unwrap();
    wait_event(&host, |ev| {
        matches!(ev, NetEvent::RoomTxCommitted { id: 103, .. })
    });
    host.finish_structure();

    // 5) Once legacy peer leaves, AxisPermute succeeds and commits.
    drop(legacy_reader);
    drop(legacy_writer);
    wait_event(&host, |ev| matches!(ev, NetEvent::PeerLeft(2)));

    host.request_room_tx(104, CellShiftPhase::Forward, axis_patch.clone())
        .unwrap();
    let NetEvent::CheckRoomTx { reply, .. } =
        wait_event(&host, |ev| matches!(ev, NetEvent::CheckRoomTx { .. }))
    else {
        unreachable!()
    };
    reply.send(Ok(axis_patch)).unwrap();
    wait_event(&host, |ev| {
        matches!(ev, NetEvent::RoomTxCommitted { id: 104, .. })
    });
    host.finish_structure();

    // 6) Legacy peer (room_tx=true, full_tx_overlay=false) trying to join/rejoin after AxisPermute must be DENIED.
    let (_, _, _, refusal) = handshake_legacy_room_tx(port, 2, false);
    assert_eq!(refusal["t"], "Denied", "expected Denied, got {refusal}");
    let reason = refusal["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("完整元数据快照") && reason.contains("升级"),
        "unexpected denial reason: {reason}"
    );
}

#[test]
fn phase7_f2_rejects_unknown_future_overlay_format_version() {
    use serde_json::json;
    use std::io::{BufRead, Write};

    let _env = crate::test_env::TestEnv::new("p7-f2-future-overlay-ver");
    let wb = Workbook::new_blank();
    let future_bytes = {
        let mut val = serde_json::to_value(CellShiftOverlay::capture(&wb)).unwrap();
        val.as_object_mut()
            .unwrap()
            .insert("format_version".into(), json!(99));
        serde_json::to_vec(&val).unwrap()
    };

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let salt = [3u8; 16];
        let room_salt = [5u8; 16];
        let room_key = sheetcore::wire::RoomKey::derive("pw", &room_salt);
        let challenge = Msg::ChallengeSalt {
            nonce: 77,
            salt: sheetcore::wire::b64_encode(&salt),
            room_salt: sheetcore::wire::b64_encode(&room_salt),
            protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
            min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            room_tag: String::new(),
        };
        let mut line = serde_json::to_string(&challenge).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).unwrap();
        stream.flush().unwrap();

        let mut sess = sheetcore::wire::Session::host_side(&room_key, &salt);
        let mut hello_line = String::new();
        reader.read_line(&mut hello_line).unwrap();
        let _ = sess.open(hello_line.trim()).expect("open Hello");

        let mut send_msg = |msg: &Msg| {
            let mut f = sess.seal(&serde_json::to_string(msg).unwrap());
            f.push('\n');
            stream.write_all(f.as_bytes()).unwrap();
            stream.flush().unwrap();
        };
        send_msg(&Msg::Welcome {
            site: 2,
            doc: "doc".into(),
            peers: vec![(1, "FutureHost".into(), 1)],
            protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
            min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            style_wire_version: 0,
            axis_structural_version: 0,
            row_height_wire_version: 0,
            chart_filter_version: 0,
            cell_float_version: 0,
            delta_sync: false,
            clock: 1,
            batch_ops: true,
            cell_shifts: true,
            room_tx: true,
            full_tx_overlay: true,
            conditional_paste: true,
            reorder_tx: true,
            table_image_sync: true,
            pivot_sync: true,
            validation_sync: true,
            table_filter_sync: true,
            sort_permutation: true,
            structural_ack: true,
            thread_changes: true,
            palette_styles: true,
            room_id: "future-room".into(),
            watermark: 1,
            structure_revision: 0,
            binary_v3: false,
            compact_v3: false,
            acked_op_ts: 0,
        });
        send_msg(&Msg::CellShiftOverlayPart {
            seq: 1,
            index: 0,
            last: true,
            data: hex::encode(&future_bytes),
            raw_data: Vec::new(),
        });
        send_msg(&Msg::Snapshot { ops: Vec::new() });
        // Keep socket open until guest closes/denies so Windows TCP does not RST unread frames.
        let mut eof = String::new();
        let _ = reader.read_line(&mut eof);
    });

    let guest = join(
        2,
        "Guest".into(),
        "doc".into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_denied = None;
    while Instant::now() < deadline {
        match guest
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(NetEvent::Denied(reason)) => {
                got_denied = Some(reason);
                break;
            }
            Ok(NetEvent::CellShiftOverlay { .. }) => {
                panic!("unknown future overlay format_version must NEVER be accepted");
            }
            Ok(NetEvent::SnapshotDone) => {
                panic!("snapshot must NOT complete after unknown future overlay format_version");
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let reason = got_denied.expect("expected NetEvent::Denied for unknown future format_version");
    assert!(
        reason.contains("v99") && reason.contains("升级"),
        "unexpected denial reason: {reason}"
    );
    guest.shutdown();
    let _ = server.join();
}

#[test]
fn phase7_f2_direction_b_rejects_post_axis_permute_v0_overlay_from_legacy_host() {
    use serde_json::json;
    use std::io::{BufRead, Write};

    let _env = crate::test_env::TestEnv::new("p7-f2-dir-b-legacy-v0-seq1");
    let wb = Workbook::new_blank();
    // Legacy 1c84f4f host payload: format_version omitted (defaults to 0) and missing v1 tables/layout.
    let v0_bytes = {
        let mut val = serde_json::to_value(CellShiftOverlay::capture(&wb)).unwrap();
        let obj = val.as_object_mut().unwrap();
        obj.remove("format_version");
        if let Some(sheets) = obj.get_mut("sheets").and_then(|s| s.as_array_mut()) {
            for sh in sheets {
                if let Some(so) = sh.as_object_mut() {
                    so.remove("tables");
                    so.remove("layout");
                }
            }
        }
        serde_json::to_vec(&val).unwrap()
    };

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let salt = [11u8; 16];
        let room_salt = [13u8; 16];
        let room_key = sheetcore::wire::RoomKey::derive("pw", &room_salt);
        let challenge = Msg::ChallengeSalt {
            nonce: 91,
            salt: sheetcore::wire::b64_encode(&salt),
            room_salt: sheetcore::wire::b64_encode(&room_salt),
            protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            min_protocol_gen: 1,
            room_tag: String::new(),
        };
        let mut line = serde_json::to_string(&challenge).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).unwrap();
        stream.flush().unwrap();

        let mut sess = sheetcore::wire::Session::host_side(&room_key, &salt);
        let mut hello_line = String::new();
        reader.read_line(&mut hello_line).unwrap();
        let _ = sess.open(hello_line.trim()).expect("open Hello");

        let mut send_json = |v: serde_json::Value| {
            let mut f = sess.seal(&v.to_string());
            f.push('\n');
            stream.write_all(f.as_bytes()).unwrap();
            stream.flush().unwrap();
        };
        // Exercise the legacy overlay codec with the current record admission contract.
        send_json(json!({
            "t": "Welcome",
            "protocol_gen": sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            "min_protocol_gen": 1,
            "reorder_tx": true,
            "site": 2,
            "doc": "doc",
            "peers": [[1, "LegacyHost", 1]],
            "delta_sync": false,
            "clock": 5,
            "batch_ops": true,
            "cell_shifts_v2": true,
            "room_tx": true,
            "sort_permutation": true,
            "structural_ack": true,
            "thread_changes": true,
            "palette_styles": true,
            "room_id": "legacy-room-after-permute",
            "watermark": 2,
            "structure_revision": 0,
            "binary_v3": false,
            "compact_v3": false,
            "acked_op_ts": 0
        }));
        // Legacy host already performed an unsaved coordinate transform (`seq: 1`) and sends v0 overlay.
        send_json(
            serde_json::to_value(Msg::CellShiftOverlayPart {
                seq: 1,
                index: 0,
                last: true,
                data: hex::encode(&v0_bytes),
                raw_data: Vec::new(),
            })
            .unwrap(),
        );
        send_json(serde_json::to_value(Msg::Snapshot { ops: Vec::new() }).unwrap());
        // Keep socket open until guest closes/denies so Windows TCP does not RST unread frames.
        let mut eof = String::new();
        let _ = reader.read_line(&mut eof);
    });

    let guest = join(
        2,
        "NewGuest".into(),
        "doc".into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_denied = None;
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        match guest
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(NetEvent::Denied(reason)) => {
                got_denied = Some(reason);
                break;
            }
            Ok(NetEvent::CellShiftOverlay { .. }) => {
                panic!("legacy v0 overlay with seq>0 from full_tx_overlay=false host must NOT be accepted");
            }
            Ok(NetEvent::SnapshotDone) => {
                panic!("snapshot must NOT complete after rejecting legacy post-permute v0 overlay");
            }
            Ok(ev) => {
                seen.push(format!("{ev:?}"));
            }
            Err(_) => break,
        }
    }
    let reason = got_denied.unwrap_or_else(|| {
        panic!("expected NetEvent::Denied for Direction B legacy post-permute v0 overlay; seen={seen:?}")
    });
    assert!(
        reason.contains("完整元数据快照") && reason.contains("升级"),
        "unexpected denial reason: {reason}"
    );
    guest.shutdown();
    let _ = server.join();
}


#[test]
fn m308_v1_inserted_borders_still_commit_and_rejoin_with_gen13_or_older_gen14() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{
        room_tx::AxisStructuralPatch,
        structural::Structural,
        style::{Border, CellStyle},
    };
    let _env = crate::test_env::TestEnv::new("m308-v1-positive");
    for generation in [
        sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
        sheetcore::sync::PROTOCOL_GEN_CURRENT,
    ] {
        let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
        let mut wb = Workbook::new_blank();
        let b = Border { style: 1, color: [11, 22, 33] };
        let id = wb.styles.intern(CellStyle { border: [b; 4], ..Default::default() });
        let sh = wb.fixture_sheet_mut(0);
        for row in 0..2 {
            sh.set(row, 0, Cell { value: Value::Number(4.), formula: None });
            sh.set_style(row, 0, id);
        }
        let mut peer = sheetcore::sync::Peer::new(host.site);
        peer.seed_workbook(&wb);
        host.seed_snapshot(
            &peer,
            &wb,
            Cursor {
                site: host.site,
                name: "Host".into(),
                color: 1,
                sheet: 0,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );
        let insert = Arc::new(RoomTxPatch::AxisStructural(
            AxisStructuralPatch::prepare_with_inserted_borders(
                &wb,
                0,
                Structural::InsertRows { at: 1, n: 1 },
            )
            .unwrap(),
        ));
        assert_eq!(insert.required_axis_version(), 1);
        let (r, w, _, msg) = handshake_room_with_axis(port, 2, generation, true, true, true, Some(1));
        assert_eq!(msg["t"], "Welcome", "{msg}");
        wait_event(&host, |e| matches!(e, NetEvent::PeerJoined(2, ..)));
        assert!(host.supports_axis_version(1));
        assert!(!host.supports_axis_version(2));
        host.request_room_tx(887, CellShiftPhase::Forward, insert.clone()).unwrap();
        let NetEvent::CheckRoomTx { reply, .. } =
            wait_event(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
        else {
            unreachable!()
        };
        reply.send(Ok(insert.clone())).unwrap();
        let NetEvent::RoomTxCommitted { seq, .. } =
            wait_event(&host, |e| matches!(e, NetEvent::RoomTxCommitted { id: 887, .. }))
        else {
            unreachable!()
        };
        assert!(insert.apply_committed(&mut wb, true));
        host.ack_room_tx(seq);
        host.finish_structure();
        drop((r, w));
        wait_event(&host, |e| matches!(e, NetEvent::PeerLeft(2)));
        // Only v1 reached commit. The journal retains v1, not the host maximum.
        let (_, _, _, reply) = handshake_room_with_axis(port, 3, generation, true, true, true, None);
        assert_eq!(reply["t"], "Denied", "{reply}");
        // The commit made the prepared snapshot stale, so the host asks its client for one.
        let rejoin = std::thread::spawn(move || {
            handshake_room_with_axis(port, 4, generation, true, true, true, Some(1))
        });
        send_overlay(&host, &wb);
        let (_, _, _, reply) = rejoin.join().unwrap();
        assert_eq!(reply["t"], "Welcome", "{reply}");
    }
}

#[test]
fn m308_guest_refuses_v2_before_filling_any_request_slot() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{refs::Axis, room_tx::AxisPermutePatch};
    let _env = crate::test_env::TestEnv::new("m308-guest-local");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let mut wb = Workbook::new_blank();
    wb.fixture_sheet_mut(0).set(
        0,
        3,
        Cell { value: Value::Number(0.), formula: Some("=SUM(A2:A3)".into()) },
    );
    let mut peer = sheetcore::sync::Peer::new(host.site);
    peer.seed_workbook(&wb);
    host.seed_snapshot(
        &peer,
        &wb,
        Cursor {
            site: host.site,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    let guest =
        join(2, "Guest".into(), "doc".into(), &format!("127.0.0.1:{port}"), "test-pw".into()).unwrap();
    wait_event(&guest, |e| matches!(e, NetEvent::SnapshotDone));
    let p = Arc::new(RoomTxPatch::AxisPermute(
        AxisPermutePatch::from_drop(&wb, 0, Axis::Row, 2, 1, 11).unwrap(),
    ));
    assert_eq!(p.required_axis_version(), 2);
    assert!(guest.supports_axis_version(2));
    // Inject only the negotiated v1 outcome. This is a prequeue branch test,
    // not evidence of a previous executable having joined the room.
    guest.axis_wire_cap.store(1, Ordering::Release);
    for phase in [CellShiftPhase::Forward, CellShiftPhase::Undo, CellShiftPhase::Redo] {
        let msg = guest.request_room_tx(704, phase, p.clone()).unwrap_err();
        assert_eq!(msg, AXIS_INVERSE_NEEDS_UPGRADE);
        assert!(guest.supports_inserted_borders());
        assert!(!guest.pending_structure());
        assert!(lock_unpoison(&guest.room_tx_pending).is_none());
    }
}

#[test]
fn inserted_borders_gate_legacy_gen9_before_commit_and_on_late_join() {
    use sheetcore::{room_tx::AxisStructuralPatch, structural::Structural, style::{Border, CellStyle}};
    let _env = crate::test_env::TestEnv::new("axis-border-version-roster");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let (mut wb, _) = seed(&host);
    let border = Border { style: 1, color: [64, 32, 16] };
    let sid = wb.styles.intern(CellStyle { border: [border; 4], ..Default::default() });
    wb.sheet_mut(0).set_style(0, 0, sid);
    wb.sheet_mut(0).set_style(1, 0, sid);
    let patch = Arc::new(RoomTxPatch::AxisStructural(
        AxisStructuralPatch::prepare_with_inserted_borders(&wb, 0, Structural::InsertRows { at: 1, n: 1 }).unwrap()
    ));
    assert!(patch.needs_inserted_border_sync());
    let (r, w, _, welcome) = handshake_room_with_gen(port, 2, sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED, true, true, true);
    assert_eq!(welcome["t"], "Welcome", "{welcome}");
    wait_event(&host, |e| matches!(e, NetEvent::PeerJoined(2, ..)));
    assert!(!host.supports_inserted_borders());
    assert!(host.request_room_tx(110, CellShiftPhase::Forward, patch.clone()).is_err());
    let legacy = Arc::new(RoomTxPatch::AxisStructural(
        AxisStructuralPatch::prepare(&wb, 0, Structural::InsertRows { at: 1, n: 1 }).unwrap()
    ));
    host.request_room_tx(109, CellShiftPhase::Forward, legacy.clone()).unwrap();
    let NetEvent::CheckRoomTx { reply, .. } = wait_event(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. })) else { unreachable!() };
    reply.send(Ok(legacy)).unwrap();
    let NetEvent::RoomTxCommitted { seq, .. } =
        wait_event(&host, |e| matches!(e, NetEvent::RoomTxCommitted { id: 109, .. })) else { unreachable!() };
    host.ack_room_tx(seq);
    host.finish_structure();
    drop((r, w));
    wait_event(&host, |e| matches!(e, NetEvent::PeerLeft(2)));
    assert!(host.supports_inserted_borders());
    host.request_room_tx(111, CellShiftPhase::Forward, patch.clone()).unwrap();
    let reply = match wait_event(&host, |event| matches!(event,
        NetEvent::CheckRoomTx { .. } | NetEvent::StructuralRejected(_))) {
        NetEvent::CheckRoomTx { reply, .. } => reply,
        NetEvent::StructuralRejected(reason) => panic!("all-current room rejected insert: {reason}"),
        _ => unreachable!(),
    };
    reply.send(Ok(patch)).unwrap();
    wait_event(&host, |e| matches!(e, NetEvent::RoomTxCommitted { id: 111, .. }));
    host.finish_structure();
    let (_, _, _, denied) = handshake_room_with_gen(port, 3, sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED, true, true, true);
    assert_eq!(denied["t"], "Denied", "{denied}");
    assert!(denied["reason"].as_str().unwrap().contains("插入边框"), "{denied}");
}

#[test]
fn dynamic_array_tx_gates_gen6_before_commit_and_on_late_join() {
    let _env = crate::test_env::TestEnv::new("dynamic-array-tx-gen6");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let (before, _) = seed(&host);
    let mut after = before.clone();
    after.sheet_mut(0).set_with_dynamic_declaration(
        0, 1, Cell { value: Value::Number(7.), formula: Some("=A1".into()) }, true,
    );
    let patch = Arc::new(RoomTxPatch::ConditionalPaste(
        sheetcore::cell_shift_patch::ConditionalPastePatch::between(&before, &after, 0, true, false).unwrap(),
    ));
    // Under Gen 8 (min Gen 7), retired Gen 6 peers are gated at handshake before commit.
    let (_, _, _, retired_before) = handshake_room_with_gen(port, 2, 6, true, true, true);
    assert_eq!(retired_before["t"], "Denied", "{retired_before}");
    assert!(
        retired_before["reason"].as_str().unwrap_or("").contains("升级客户端"),
        "{retired_before}"
    );
    // Gen 7 (N - 1) peers support dynamic array transactions and commit cleanly.
    let (r, w, _, welcome) = handshake_room_with_features(port, 2, true, true);
    assert_eq!(welcome["t"], "Welcome", "{welcome}");
    wait_event(&host, |e| matches!(e, NetEvent::PeerJoined(2, ..)));
    assert!(host.supports_dynamic_array_tx());
    host.request_room_tx(4, CellShiftPhase::Forward, patch.clone()).unwrap();
    let NetEvent::CheckRoomTx { reply, .. } =
        wait_event(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. })) else { unreachable!() };
    reply.send(Ok(patch)).unwrap();
    wait_event(&host, |e| matches!(e, NetEvent::RoomTxCommitted { id: 4, .. }));
    host.finish_structure();
    // Late Gen 7 peers join cleanly after dynamic array commit; retired Gen 6 peers remain denied.
    let late_join = std::thread::spawn(move || handshake_room_with_features(port, 3, true, true));
    send_overlay(&host, &after);
    let (r3, w3, _, late_gen7) = late_join.join().unwrap();
    assert_eq!(late_gen7["t"], "Welcome", "{late_gen7}");
    let (_, _, _, denied) = handshake_room_with_gen(port, 4, 6, true, true, true);
    assert_eq!(denied["t"], "Denied", "{denied}");
    assert!(denied["reason"].as_str().unwrap_or("").contains("升级客户端"), "{denied}");
    drop((r3, w3, r, w));
}

#[test]
fn conditional_paste_room_negotiates_old_guests_before_and_after_first_commit() {
    use sheetcore::{
        cell_shift_patch::ConditionalPastePatch,
        cf::{CfBlock, CfKind, CfRule, Dxf},
    };
    let _env = crate::test_env::TestEnv::new("cf-paste-wire-legacy");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let (before, _) = seed(&host);
    let mut after = before.clone();
    let cf = &mut after.sheet_mut(0).cf;
    cf.dxfs.push(Dxf {
        bold: true,
        ..Default::default()
    });
    cf.blocks.push(CfBlock {
        ranges: vec![(0, 2, 0, 2)],
        rules: vec![CfRule {
            kind: CfKind::Expr {
                formula: "C1>0".into(),
                dxf: 0,
            },
            priority: 1,
            stop: false,
        }],
        pivot: false,
    });
    let patch = Arc::new(RoomTxPatch::ConditionalPaste(
        ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap(),
    ));
    let (reader, writer, _, hello) = handshake_legacy_room_tx(port, 2, true);
    assert_eq!(hello["t"], "Welcome");
    assert_eq!(hello["conditional_paste"], true);
    wait_event(&host, |e| matches!(e, NetEvent::PeerJoined(2, ..)));
    host.request_room_tx(4, CellShiftPhase::Forward, patch.clone())
        .unwrap();
    let ev = wait_event(&host, |e| matches!(e, NetEvent::StructuralRejected(_)));
    assert!(matches!(ev,NetEvent::StructuralRejected(s) if s.contains("升级")));
    host.finish_structure();
    drop((reader, writer));
    wait_event(&host, |e| matches!(e, NetEvent::PeerLeft(2)));
    host.request_room_tx(5, CellShiftPhase::Forward, patch.clone())
        .unwrap();
    let NetEvent::CheckRoomTx { reply, .. } =
        wait_event(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
    else {
        unreachable!()
    };
    reply.send(Ok(patch)).unwrap();
    wait_event(&host, |e| {
        matches!(e, NetEvent::RoomTxCommitted { id: 5, .. })
    });
    host.finish_structure();
    let (_, _, _, denied) = handshake_legacy_room_tx(port, 2, true);
    assert_eq!(denied["t"], "Denied");
    assert!(denied["reason"].as_str().unwrap().contains("升级"));
}

#[test]
fn room_cell_images_require_support_before_a_legacy_member_can_join_or_edit() {
    use sheetcore::{Cell, Value, cell_images::CellImage, cell_shift_patch::ConditionalPastePatch};
    let _env = crate::test_env::TestEnv::new("cell-image-capabilities");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let (before, _) = seed(&host);
    let mut after = before.clone();
    let asset = CellImage {
        data: Arc::new(vec![1, 2, 3]),
        width: 1,
        height: 1,
        ext: "png".into(),
        alt: String::new(),
    };
    after.cell_images.insert("ID_TEST".into(), asset);
    after.sheet_mut(0).set(
        2,
        1,
        Cell {
            formula: Some(r#"_xlfn.DISPIMG("ID_TEST",1)"#.into()),
            value: Value::Empty,
        },
    );
    let patch = Arc::new(RoomTxPatch::ConditionalPaste(
        ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap(),
    ));
    let (reader, writer, _, hello) = handshake_room_with_features(port, 2, true, true);
    assert_eq!(hello["table_image_sync"], true);
    wait_event(&host, |e| matches!(e, NetEvent::PeerJoined(2, ..)));
    host.request_room_tx(7, CellShiftPhase::Forward, patch.clone())
        .unwrap();
    let ev = wait_event(&host, |e| matches!(e, NetEvent::StructuralRejected(_)));
    assert!(matches!(ev, NetEvent::StructuralRejected(s) if s.contains("升级")));
    host.finish_structure();
    drop((reader, writer));
    wait_event(&host, |e| matches!(e, NetEvent::PeerLeft(2)));
    host.request_room_tx(8, CellShiftPhase::Forward, patch.clone())
        .unwrap();
    let NetEvent::CheckRoomTx { reply, .. } =
        wait_event(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
    else {
        unreachable!()
    };
    reply.send(Ok(patch)).unwrap();
    wait_event(&host, |e| {
        matches!(e, NetEvent::RoomTxCommitted { id: 8, .. })
    });
    host.finish_structure();
    let (_, _, _, denied) = handshake_room_with_features(port, 2, true, true);
    assert_eq!(denied["t"], "Denied");
    assert!(denied["reason"].as_str().unwrap().contains("升级"));
}

#[test]
fn room_validations_require_support_before_a_legacy_member_can_join_or_edit() {
    use sheetcore::{
        cell_shift_patch::ConditionalPastePatch,
        dv::{DataValidation, DvKind},
    };
    let _env = crate::test_env::TestEnv::new("validation-sync-capabilities");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let (before, _) = seed(&host);
    let mut after = before.clone();
    after.sheet_mut(0).dv.push(DataValidation {
        ranges: vec![(11, 14, 14, 14)],
        kind: DvKind::List,
        f1: r#""普通常规,普通常规1""#.into(),
        ..Default::default()
    });
    let patch = Arc::new(RoomTxPatch::ConditionalPaste(
        ConditionalPastePatch::between(&before, &after, 0, false, false).unwrap(),
    ));
    let (reader, writer, _, welcome) = handshake_room_with_features(port, 2, true, true);
    assert_eq!(welcome["validation_sync"], true);
    wait_event(&host, |e| matches!(e, NetEvent::PeerJoined(2, ..)));
    host.request_room_tx(17, CellShiftPhase::Forward, patch.clone())
        .unwrap();
    let ev = wait_event(&host, |e| matches!(e, NetEvent::StructuralRejected(_)));
    assert!(matches!(ev, NetEvent::StructuralRejected(s) if s.contains("升级")));
    host.finish_structure();
    drop((reader, writer));
    wait_event(&host, |e| matches!(e, NetEvent::PeerLeft(2)));
    host.request_room_tx(18, CellShiftPhase::Forward, patch.clone())
        .unwrap();
    let NetEvent::CheckRoomTx { reply, .. } =
        wait_event(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
    else {
        unreachable!()
    };
    reply.send(Ok(patch)).unwrap();
    wait_event(&host, |e| {
        matches!(e, NetEvent::RoomTxCommitted { id: 18, .. })
    });
    host.finish_structure();
    let (_, _, _, denied) = handshake_room_with_features(port, 2, true, true);
    assert_eq!(denied["t"], "Denied");
    assert!(denied["reason"].as_str().unwrap().contains("升级"));
}
#[test]
fn legacy_guest_cannot_write_individual_cells_to_a_new_room_before_its_first_record_transaction() {
    let env = crate::test_env::TestEnv::new("legacy-record-admission");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let mut book = Workbook::new_blank();
    let mut peer = sheetcore::sync::Peer::new(1);
    let records = [(101., 100.), (101., 990.), (202., 2000.)];
    for (row, &(id, amount)) in records.iter().enumerate() {
        for (col, value) in [(0,id), (1,amount)] {
            let cell = Cell { value: Value::Number(value), formula: None };
            peer.seed_cell(0,row as u32,col,&cell);
            book.sheet_mut(0).set(row as u32,col,cell);
        }
    }
    host.seed_snapshot(&peer,&book,Cursor { site:1,name:"Host".into(),color:1,sheet:0,row:0,col:0,end_row:None,end_col:None });
    let (_, _, _, denied) = handshake_room_capabilities(port, 2, true, true, false);
    assert_eq!(denied["t"], "Denied");
    assert!(denied["reason"].as_str().unwrap().contains("升级客户端"));
    let guest = join(3, "Guest".into(), "doc".into(), &format!("127.0.0.1:{port}"), "test-pw".into()).unwrap();
    let mut reopened = Workbook::new_blank();
    loop {
        match wait_event(&guest, |e| matches!(e,NetEvent::Ops(_) | NetEvent::SnapshotDone)) {
            NetEvent::Ops(batch) => for op in batch {
                reopened.sheet_mut(op.sheet).set(op.row,op.col,Cell {
                    formula: op.formula, value: (&op.value).into(),
                });
            },
            NetEvent::SnapshotDone => break,
            _ => unreachable!(),
        }
    }
    assert!(!host.events.try_iter().any(|e| matches!(e,NetEvent::PeerJoined(2,..) | NetEvent::Ops(_))));
    let path = env.path("before-first-transaction.xlsx");
    sheetcore::xlsx::save_atomic(&path,&reopened).unwrap();
    let disk = sheetcore::xlsx::load(&path).unwrap();
    for (row, &(id, amount)) in records.iter().enumerate() {
        assert_eq!(disk.sheet(0).value(row as u32,0), Value::Number(id));
        assert_eq!(disk.sheet(0).value(row as u32,1), Value::Number(amount));
    }
}

#[test]
fn guarded_reorder_requires_capable_room_members_before_writing_or_joining() {
    use sheetcore::cell_shift_patch::ConditionalPastePatch;
    let _env = crate::test_env::TestEnv::new("legacy-record-reorder");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let (before, _) = seed(&host);
    let mut after = before.clone();
    after.sheets[0].set(0, 0, Cell { value: Value::Number(81.), formula: None });
    let patch = Arc::new(RoomTxPatch::ConditionalPaste(
        ConditionalPastePatch::between_reorder(&before, &after, 0, (0,0,1,1), true).unwrap()
    ));
    // This peer understands record moves but disabled one of their required codecs.
    let (reader,writer,_,welcome) = handshake_room_with_features(port,2,true,false);
    assert_eq!(welcome["reorder_tx"],true);
    wait_event(&host, |e| matches!(e, NetEvent::PeerJoined(2,..)));
    host.request_room_tx(40,CellShiftPhase::Forward,patch.clone()).unwrap();
    assert!(matches!(wait_event(&host, |e| matches!(e,NetEvent::StructuralRejected(_))),
        NetEvent::StructuralRejected(message) if message.contains("升级")));
    host.finish_structure();
    drop((reader,writer));
    wait_event(&host, |e| matches!(e,NetEvent::PeerLeft(2)));
    host.request_room_tx(41,CellShiftPhase::Forward,patch.clone()).unwrap();
    let NetEvent::CheckRoomTx { reply, .. } = wait_event(&host,|e|matches!(e,NetEvent::CheckRoomTx {..})) else { unreachable!() };
    reply.send(Ok(patch)).unwrap();
    wait_event(&host,|e|matches!(e,NetEvent::RoomTxCommitted{id:41,..}));
    let (_,_,_,message) = handshake_room_with_features(port,3,true,false);
    assert_eq!(message["t"],"Denied");
}

#[test]
fn m308_mixed_axis_rooms_recheck_before_commit_and_remember_undo_version() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{
        refs::Axis,
        room_tx::{AxisPermutePatch, RoomTxPatch},
    };
    let _env = crate::test_env::TestEnv::new("m308-axis-mixed");
    for old_gen in [
        sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
        sheetcore::sync::PROTOCOL_GEN_CURRENT,
    ] {
        let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
        let mut wb = Workbook::new_blank();
        let sh = wb.fixture_sheet_mut(0);
        sh.set(0, 3, Cell { value: Value::Number(30.), formula: Some("=SUM(A2:A3)".into()) });
        for (r, n) in [(1, 10.), (2, 20.), (3, 100.)] {
            sh.set(r, 0, Cell { value: Value::Number(n), formula: None });
        }
        let mut peer = sheetcore::sync::Peer::new(host.site);
        peer.seed_workbook(&wb);
        host.seed_snapshot(
            &peer,
            &wb,
            Cursor {
                site: host.site,
                name: "Host".into(),
                color: 1,
                sheet: 0,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );
        let make = |from| {
            Arc::new(RoomTxPatch::AxisPermute(
                AxisPermutePatch::from_drop(&wb, 0, Axis::Row, from, 1, 11).unwrap(),
            ))
        };
        let blocked = make(2);
        let safe = make(7);
        assert_eq!(blocked.required_axis_version(), 2);
        assert_eq!(safe.required_axis_version(), 0);
        // A v1-only member joins before the host submits anything.
        let (r, w, _, admit) = handshake_room_with_axis(port, 2, old_gen, true, true, true, Some(1));
        assert_eq!(admit["t"], "Welcome", "{admit}");
        assert_eq!(admit["axis_structural_version"], 1);
        wait_event(&host, |e| matches!(e, NetEvent::PeerJoined(2, ..)));
        assert!(host.supports_inserted_borders());
        assert!(!host.supports_axis_version(2));
        let error = host.request_room_tx(700, CellShiftPhase::Forward, blocked.clone()).unwrap_err();
        assert!(error.contains("升级"), "{error}");
        assert!(!host.pending_structure());
        // A geometry-only move is legal with the same member.
        host.request_room_tx(701, CellShiftPhase::Forward, safe.clone()).unwrap();
        let NetEvent::CheckRoomTx { reply, .. } =
            wait_event(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
        else {
            unreachable!()
        };
        reply.send(Ok(safe)).unwrap();
        let NetEvent::RoomTxCommitted { seq, .. } =
            wait_event(&host, |e| matches!(e, NetEvent::RoomTxCommitted { id: 701, .. }))
        else {
            unreachable!()
        };
        host.ack_room_tx(seq);
        host.finish_structure();
        drop((r, w));
        wait_event(&host, |e| matches!(e, NetEvent::PeerLeft(2)));
        assert!(host.supports_axis_version(2));
        // Simulate the owner confirmation without opening a window. The only
        // v2 operation must not be the last visible state in this test.
        for phase in [CellShiftPhase::Forward, CellShiftPhase::Undo] {
            host.request_room_tx(702, phase, blocked.clone()).unwrap();
            let NetEvent::CheckRoomTx { reply, .. } =
                wait_event(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
            else {
                unreachable!()
            };
            reply.send(Ok(blocked.clone())).unwrap();
            let NetEvent::RoomTxCommitted { seq, .. } = wait_event(
                &host,
                |e| matches!(e, NetEvent::RoomTxCommitted { id:702,phase:q,.. } if *q==phase),
            ) else {
                unreachable!()
            };
            host.ack_room_tx(seq);
            host.finish_structure();
        }
        let (_, _, _, denied) = handshake_room_with_axis(port, 2, old_gen, true, true, true, Some(1));
        assert_eq!(denied["t"], "Denied", "{denied}");
        assert!(denied["reason"].as_str().unwrap().contains("升级"), "{denied}");
    }
}

#[test]
fn m308_v1_arriving_while_owner_checks_axis_aborts_only_the_uncommitted_move() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{
        refs::Axis,
        room_tx::{AxisPermutePatch, RoomTxPatch},
    };
    let _env = crate::test_env::TestEnv::new("m308-axis-race");
    let (host, port) = tests::host_for_test(1, "Host", "doc", "test-pw");
    let mut wb = Workbook::new_blank();
    wb.fixture_sheet_mut(0).set(
        0,
        3,
        Cell { value: Value::Number(0.), formula: Some("=SUM(A2:A3)".into()) },
    );
    let mut peer = sheetcore::sync::Peer::new(host.site);
    peer.seed_workbook(&wb);
    host.seed_snapshot(
        &peer,
        &wb,
        Cursor {
            site: host.site,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    let p = Arc::new(RoomTxPatch::AxisPermute(
        AxisPermutePatch::from_drop(&wb, 0, Axis::Row, 2, 1, 11).unwrap(),
    ));
    assert_eq!(p.required_axis_version(), 2);
    host.request_room_tx(703, CellShiftPhase::Forward, p.clone()).unwrap();
    let NetEvent::CheckRoomTx { reply, .. } =
        wait_event(&host, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
    else {
        unreachable!()
    };
    let (r, w, _, ok) = handshake_room_with_axis(port, 2, 14, true, true, true, Some(1));
    assert_eq!(ok["t"], "Welcome");
    wait_event(&host, |e| matches!(e, NetEvent::PeerJoined(2, ..)));
    reply.send(Ok(p)).unwrap();
    let e = wait_event(&host, |e| {
        matches!(e, NetEvent::RoomTxCommitted { id: 703, .. } | NetEvent::StructuralRejected(_))
    });
    assert!(matches!(e,NetEvent::StructuralRejected(ref msg) if msg.contains("升级")));
    host.finish_structure();
    assert!(!host.pending_structure());
    drop((r, w));
    wait_event(&host, |e| matches!(e, NetEvent::PeerLeft(2)));
    let (_, _, _, ok) = handshake_room_with_axis(port, 3, 14, true, true, true, Some(1));
    assert_eq!(ok["t"], "Welcome", "a rejection must not raise the journal minimum");
}
