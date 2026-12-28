//! Comprehensive multi-peer TCP room tests for Batch 3 (Final Wave) of CELLAN Full Peer Equality
//! (Host == Guest) with current, minimum-supported and capability-limited participants.
//! 1. Reversible Whole-Row / Whole-Column Insert & Delete (`RoomTxPatch::AxisStructural`) + Undo/Redo + CAS + legacy fallback
//! 2. Collaborative Data Subtotal (`RoomTxPatch::Subtotal`): Apply / Replace / Remove + Undo/Redo + outline & page breaks + delegated save
//! 3. Transfer Sheet (Move / Copy) into Collaborating Background (Parked) Tab with zero data loss on target rejection
//! 4. Live sync for External Links (`wb.links`, `wb.links_removed`), External CSV Sources (`wb.sources`), and Legacy CSE Arrays (`sh.arrays`) + delegated save coverage (`doc_host_receipt_covers_workbook`).

use std::io::{BufRead, BufReader, Write};
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::json;
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::protection::SheetProtection;
use sheetcore::structural::Structural;
use sheetcore::subtotal::{SubFn, SubtotalOpts};
use sheetcore::sync::Peer;

use crate::{EditSpot, EditState, SheetApp, net};

fn cell_text(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn cell_num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn cell_formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

pub(super) fn make_app(wb: Workbook, name: &str) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.my_name = name.into();
    app.wb = wb;
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.recalc_all_and_deps_adaptive();
    app
}

pub(super) fn poll_until(
    peers: &mut [&mut SheetApp],
    timeout_ms: u64,
    label: &str,
    pred: impl Fn(&[&mut SheetApp]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        for p in peers.iter_mut() {
            p.poll_net();
            p.poll_audit_async();
            crate::doc_io::save::poll_save(*p);
        }
        if pred(peers) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for: {label}; statuses={:?}",
            peers.iter().map(|p| p.status.as_str()).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(12));
    }
}

pub(super) fn connect_room(
    wb: Workbook,
    doc_title: &str,
    guest_shared_path: Option<std::path::PathBuf>,
) -> (Box<SheetApp>, Box<SheetApp>, u16) {
    let mut host = make_app(wb, "Host");
    let (host_net, port) = net::host_for_test(1, "Host", doc_title, "b3pw");
    let mut host_peer = Peer::new(1);
    host_peer.seed_workbook(&host.wb);
    host_net.seed_snapshot(
        &host_peer,
        &host.wb,
        sheetcore::sync::Cursor {
            site: 1,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.net = Some(host_net);
    host.doc.collab.peer = Some(host_peer);
    host.doc.collab.joined_doc = true;
    host.undo.begin_host_history(1);

    let guest_wb = if let Some(p) = guest_shared_path.as_ref().filter(|p| p.exists()) {
        sheetcore::xlsx::load(p).unwrap_or_else(|_| Workbook::new_blank())
    } else {
        Workbook::new_blank()
    };
    let mut guest = make_app(guest_wb, "Guest");
    if let Some(p) = guest_shared_path {
        guest.wb.path = Some(p.clone());
        guest.doc.collab.shared_client_source = Some((guest.doc_uid, p));
    }
    guest.net = Some(
        net::join(
            2,
            "Guest".into(),
            doc_title.into(),
            &format!("127.0.0.1:{port}"),
            "b3pw".into(),
        )
        .expect("guest join"),
    );
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.doc.collab.in_snapshot = true;
    guest.undo.set_site(2);

    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest joins room and completes initial snapshot",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    (host, guest, port)
}

pub(super) fn join_late_current(port: u16, doc_title: &str, site: u32, name: &str, host: &mut SheetApp) -> Box<SheetApp> {
    let mut late = make_app(Workbook::new_blank(), name);
    late.net = Some(
        net::join(
            site,
            name.into(),
            doc_title.into(),
            &format!("127.0.0.1:{port}"),
            "b3pw".into(),
        )
        .expect("late current join"),
    );
    late.doc.collab.peer = Some(Peer::new(site));
    late.doc.collab.in_snapshot = true;
    late.undo.set_site(site);
    poll_until(
        &mut [host, &mut late],
        8000,
        "late current peer joins room",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    late
}

pub(super) fn handshake_peer(
    port: u16,
    doc_title: &str,
    site: u32,
    generation: u16,
    room_tx: bool,
) -> (std::net::TcpStream, sheetcore::wire::Session, serde_json::Value) {
    let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut w = stream.try_clone().unwrap();
    let mut r = BufReader::new(stream.try_clone().unwrap());
    let mut ch_line = String::new();
    r.read_line(&mut ch_line).unwrap();
    let ch: serde_json::Value = serde_json::from_str(ch_line.trim()).unwrap();
    let salt = sheetcore::wire::b64_decode(ch["salt"].as_str().unwrap()).unwrap();
    let room_salt = sheetcore::wire::b64_decode(ch["room_salt"].as_str().unwrap()).unwrap();
    let rk = sheetcore::wire::RoomKey::derive("b3pw", &room_salt);
    let mut sess = sheetcore::wire::Session::client_side(&rk, &salt);
    let hello = json!({
        "t": "Hello", "site": site, "name": format!("Gen{generation}Peer{site}"), "doc": doc_title,
        "proof": rk.proof(ch["nonce"].as_u64().unwrap()), "auth": format!("g{generation}-b3-{site}"),
        "protocol_gen": generation,
        "min_protocol_gen": generation - 1,
        "base_hash": "", "reorder_tx": true, "cell_shifts_v2": true, "room_tx": room_tx,
        "full_tx_overlay": true, "conditional_paste": true, "table_image_sync": true,
        "overlay_unicode_labels": true, "pivot_sync": true, "validation_sync": true,
        "table_filter_sync": true, "sort_permutation": true, "palette_styles": true,
        "binary_v3": false, "compact_v3": false
    });
    let mut sealed = sess.seal(&hello.to_string());
    sealed.push('\n');
    w.write_all(sealed.as_bytes()).unwrap();
    w.flush().unwrap();
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let plain = sess.open(line.trim()).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&plain).unwrap();
    (stream, sess, reply)
}

#[test]
fn b3_axis_structural_host_and_guest_undo_redo_convergence_and_delegated_save() {
    let env = crate::test_env::TestEnv::new("b3-axis-struct-undo");
    let path = env.path("b3_axis_struct.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    let bold_sid = {
        let mut st = wb.styles.get(0).clone();
        st.bold = true;
        wb.styles.intern(st)
    };
    let edge = sheetcore::style::Border { style: 2, color: [25, 100, 150] };
    let band_style = wb.styles.intern(sheetcore::style::CellStyle {
        border: [edge; 4], ..Default::default()
    });
    {
        let sh = wb.sheet_mut(0);
        sh.set_row_style_range(0, 1, band_style);
        sh.set(0, 0, cell_text("Item"));
        sh.set(0, 1, cell_text("Amt"));
        sh.set(1, 0, cell_text("A"));
        sh.set(1, 1, cell_num(10.0));
        sh.set(2, 0, cell_text("B"));
        sh.set(2, 1, cell_num(25.0));
        sh.set_style(2, 1, bold_sid);
        sh.rows.set(2, 30.0);
        sh.merges.push((4, 0, 4, 1));
    }
    wb.sheet_mut(1).set(0, 0, cell_formula("=Data!B3"));
    sheetcore::formula::recalc_all(&mut wb);
    sheetcore::xlsx::save(&path, &wb).expect("save seed xlsx");
    wb.path = Some(path.clone());
    wb.dirty = false;

    let (mut host, mut guest, port) = connect_room(wb, "b3_axis_struct.xlsx", Some(path.clone()));

    // 1. Guest inserts 2 rows at row 1 (0-based) -> Report!A1 shifts =Data!B3 -> =Data!B5.
    guest.sheet_idx = 0;
    crate::structural_ops::structural(&mut *guest, Structural::InsertRows { at: 1, n: 2 });
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest InsertRows converges on host & guest",
        |p| {
            p[0].wb.sheet(0).value(4, 1) == Value::Number(25.0)
                && p[1].wb.sheet(0).value(4, 1) == Value::Number(25.0)
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=Data!B5")
                && p[1].wb.sheet(1).formula_of(0, 0) == Some("=Data!B5")
        },
    );
    for app in [&guest, &host] {
        for row in 1..=2 {
            let sid = app.wb.sheet(0).style_of(row, 100);
            assert_eq!(app.wb.styles.get(sid).border, [edge; 4]);
        }
    }
    assert!(guest.host_receipt_covers_workbook(), "guest insert must remain covered for delegated save");

    // 2. Guest Undo restores row 2 & =Data!B3 on BOTH host and guest!
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest InsertRows Undo converges",
        |p| {
            p[0].wb.sheet(0).value(2, 1) == Value::Number(25.0)
                && p[1].wb.sheet(0).value(2, 1) == Value::Number(25.0)
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=Data!B3")
                && p[1].wb.sheet(1).formula_of(0, 0) == Some("=Data!B3")
        },
    );

    // 3. Guest Redo re-inserts the 2 rows cleanly!
    assert!(crate::structural_ops::apply_undo(&mut *guest, true));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest InsertRows Redo converges",
        |p| {
            p[0].wb.sheet(0).value(4, 1) == Value::Number(25.0)
                && p[1].wb.sheet(0).value(4, 1) == Value::Number(25.0)
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=Data!B5")
                && p[1].wb.sheet(1).formula_of(0, 0) == Some("=Data!B5")
        },
    );

    // 4. Host deletes row 4 (containing B=25, bold style, height=30, turning Report!A1 -> #REF!),
    //    then Host Undoes it -> restores B=25, bold style, height=30, AND =Data!B5 on BOTH!
    host.sheet_idx = 0;
    crate::structural_ops::structural(&mut *host, Structural::DeleteRows { at: 4, n: 1 });
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host DeleteRows converges",
        |p| {
            p[0].wb.sheet(0).value(4, 1) == Value::Empty
                && p[1].wb.sheet(0).value(4, 1) == Value::Empty
                && p[0].wb.sheet(1).formula_of(0, 0).is_some_and(|f| f.contains("#REF!"))
                && p[1].wb.sheet(1).formula_of(0, 0).is_some_and(|f| f.contains("#REF!"))
        },
    );
    assert!(crate::structural_ops::apply_undo(&mut *host, false));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host DeleteRows Undo restores cell, style, row height & cross-sheet formula",
        |p| {
            p[0].wb.sheet(0).value(4, 1) == Value::Number(25.0)
                && p[1].wb.sheet(0).value(4, 1) == Value::Number(25.0)
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=Data!B5")
                && p[1].wb.sheet(1).formula_of(0, 0) == Some("=Data!B5")
        },
    );
    assert!(guest.wb.styles.get(guest.wb.sheet(0).style_of(4, 1)).bold);
    assert!((guest.wb.sheet(0).rows.size(4) - 30.0).abs() < 0.01);

    // 5. Guest inserts & undoes a column cleanly (InsertCols + Undo).
    crate::structural_ops::structural(&mut *guest, Structural::InsertCols { at: 1, n: 1 });
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest InsertCols converges",
        |p| {
            p[0].wb.sheet(0).value(4, 2) == Value::Number(25.0)
                && p[1].wb.sheet(0).value(4, 2) == Value::Number(25.0)
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=Data!C5")
                && p[1].wb.sheet(1).formula_of(0, 0) == Some("=Data!C5")
        },
    );
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest InsertCols Undo converges",
        |p| {
            p[0].wb.sheet(0).value(4, 1) == Value::Number(25.0)
                && p[1].wb.sheet(0).value(4, 1) == Value::Number(25.0)
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=Data!B5")
                && p[1].wb.sheet(1).formula_of(0, 0) == Some("=Data!B5")
        },
    );
    assert!(guest.host_receipt_covers_workbook(), "delegated save coverage preserved across full undo/redo");

    // 6. Late current peer catches up cleanly via overlay.
    let late = join_late_current(port, "b3_axis_struct.xlsx", 3, "LatePeer", &mut host);
    for row in 1..=2 {
        let sid = late.wb.sheet(0).style_of(row, 100);
        assert_eq!(late.wb.styles.get(sid).border, [edge; 4], "late snapshot lost inserted row style");
    }
    assert_eq!(late.wb.sheet(0).value(4, 1), Value::Number(25.0));
    assert_eq!(late.wb.sheet(1).formula_of(0, 0), Some("=Data!B5"));
    assert_eq!(late.wb.sheet(0).merges.as_slice(), &[(6, 0, 6, 1)]);
}

#[test]
fn ribbon_axis_guest_delete_column_respects_leases_and_roundtrips_on_both_peers() {
    let _env = crate::test_env::TestEnv::new("ribbon-axis-room");
    let ctx = egui::Context::default();
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, cell_num(11.));
    wb.sheet_mut(0).set(1, 1, cell_num(22.));
    wb.sheet_mut(0).set(2, 2, cell_num(33.));
    let mut report = Sheet::new("Totals");
    report.set(0, 0, cell_formula("=Sheet1!C3"));
    wb.sheets.push(report);
    sheetcore::formula::recalc_all(&mut wb);
    let (mut host, mut guest, _) = connect_room(wb, "axis-selection.xlsx", None);
    host.sel = (1, 1);
    host.sel_end = host.sel;
    host.doc.collab.pending_edit = Some("editing".into());
    host.net.as_ref().unwrap().request_lock(0, 1, 1, "Host");
    poll_until(&mut [&mut host, &mut guest], 4000, "B2 leased", |p| {
        p[0].doc.collab.my_lock == Some((0, 1, 1)) && p[1].lock_holder_on(0, 1, 1).is_some()
    });
    guest.sel = (1, 1);
    guest.sel_end = guest.sel;
    guest.select_whole_col();
    let generation = guest.doc_gen;
    let history = guest.undo.depth();
    guest.ribbon_action("DeleteSelectedAxis", &ctx);
    assert!(guest.status.contains("正在编辑"), "{}", guest.status);
    assert_eq!(guest.doc_gen, generation);
    assert_eq!(guest.undo.depth(), history);
    assert!(!guest.net.as_ref().unwrap().pending_structure());
    assert_eq!(host.wb.sheet(0).value(1, 1), Value::Number(22.));
    host.cancel_edit();
    poll_until(&mut [&mut host, &mut guest], 4000, "B2 released", |p| p[1].doc.collab.locks.is_empty());
    guest.ribbon_action("DeleteSelectedAxis", &ctx);
    poll_until(&mut [&mut host, &mut guest], 6000, "column deletion converges", |p| {
        p.iter().all(|peer| peer.wb.sheet(0).value(0, 0) == Value::Number(11.)
            && peer.wb.sheet(0).value(2, 1) == Value::Number(33.)
            && peer.wb.sheet(1).formula_of(0, 0) == Some("=Sheet1!B3"))
            && !p[1].net.as_ref().unwrap().pending_structure()
    });
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    poll_until(&mut [&mut host, &mut guest], 6000, "column undo converges", |p| {
        p.iter().all(|peer| peer.wb.sheet(0).value(1, 1) == Value::Number(22.)
            && peer.wb.sheet(0).value(2, 2) == Value::Number(33.)
            && peer.wb.sheet(1).formula_of(0, 0) == Some("=Sheet1!C3"))
    });
}

#[test]
// Historical registration key retained in the mandatory integrity manifest.
fn b3_axis_structural_lease_protection_cas_and_gen5_fallback() {
    structural_leases_protection_and_capability_fallback();
}

fn structural_leases_protection_and_capability_fallback() {
    let _env = crate::test_env::TestEnv::new("b3-axis-struct-guards");
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, cell_text("Row1"));
        sh.set(1, 0, cell_text("Row2"));
        sh.set(2, 0, cell_text("Row3"));
    }
    let (mut host, mut guest, port) = connect_room(wb, "b3_axis_guards.xlsx", None);

    // 1. Active lease held by Host at A3 (row 2) rejects Guest InsertRows at row 1.
    host.sel = (2, 0);
    host.sel_end = (2, 0);
    host.doc.collab.pending_edit = Some("editing".into());
    host.net.as_ref().unwrap().request_lock(0, 2, 0, "Host");
    poll_until(
        &mut [&mut host, &mut guest],
        4000,
        "guest observes host lease at A3",
        |p| p[0].doc.collab.my_lock == Some((0, 2, 0)) && p[1].lock_holder_on(0, 2, 0).is_some(),
    );
    crate::structural_ops::structural(&mut *guest, Structural::InsertRows { at: 1, n: 1 });
    assert!(guest.status.contains("正在编辑"), "lease must block guest InsertRows: {}", guest.status);
    assert_eq!(host.wb.sheet(0).value(2, 0), Value::Text("Row3".into()));
    host.cancel_edit();
    poll_until(
        &mut [&mut host, &mut guest],
        4000,
        "guest observes host lease release",
        |p| p[1].doc.collab.locks.is_empty(),
    );

    // 2. Guest inserts 1 row at row 1 -> Host writes into the newly inserted row (1, 0) ->
    //    Guest Undo MUST be rejected (CAS + LWW guard) without wiping Host's cell!
    crate::structural_ops::structural(&mut *guest, Structural::InsertRows { at: 1, n: 1 });
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest InsertRows settles",
        |p| p[0].wb.sheet(0).value(3, 0) == Value::Text("Row3".into())
            && p[1].wb.sheet(0).value(3, 0) == Value::Text("Row3".into()),
    );
    host.wb.sheet_mut(0).set(1, 0, cell_text("HostEditedInInsertedRow"));
    host.broadcast_cells(&[(0, 1, 0)]);
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest receives host edit in inserted row",
        |p| p[1].wb.sheet(0).value(1, 0) == Value::Text("HostEditedInInsertedRow".into()),
    );
    let undo_accepted = crate::structural_ops::apply_undo(&mut *guest, false);
    if undo_accepted {
        poll_until(
            &mut [&mut host, &mut guest],
            4000,
            "host rejects undo because inserted row was edited",
            |p| !p[1].net.as_ref().unwrap().pending_structure(),
        );
    }
    assert_eq!(
        host.wb.sheet(0).value(1, 0),
        Value::Text("HostEditedInInsertedRow".into()),
        "Host's edit in inserted row must never be wiped by Guest Undo"
    );
    assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Text("HostEditedInInsertedRow".into()));

    // 3. Sheet protection (`ProtOp::InsertRows = false`) rejects InsertRows on both host and guest.
    let mut prot = SheetProtection::default();
    prot.sheet = true;
    prot.perms.insert_rows = false;
    host.commit_peer_eq_meta(
        0,
        "保护工作表",
        sheetcore::sync::SheetMetaKind::SheetProtection {
            before: None,
            after: Some(Box::new(prot)),
            before_ranges: Vec::new(),
            after_ranges: Vec::new(),
            password: None,
        },
    )
    .expect("apply sheet protection");
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest observes sheet protection",
        |p| p[1].wb.sheet(0).protection.as_ref().is_some_and(|pr| pr.sheet),
    );
    crate::structural_ops::structural(&mut *guest, Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Text("Row1".into()));

    // 4. A minimum-generation peer lacking RoomTx requires legacy Msg::Structural in a fresh room.
    let mut wb5 = Workbook::new_blank();
    wb5.sheet_mut(0).set(0, 0, cell_text("Top"));
    wb5.sheet_mut(0).set(1, 0, cell_text("Bot"));
    let (mut h5, mut g5, p5) = connect_room(wb5, "b3_limited_fallback.xlsx", None);
    let min_gen = sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED;
    eprintln!("current={} minimum={min_gen} retired={} RoomTx=both",
              sheetcore::sync::PROTOCOL_GEN_CURRENT, sheetcore::sync::PROTOCOL_GEN_PEER_EQ_META);
    let jh5 = std::thread::spawn(move || handshake_peer(p5, "b3_limited_fallback.xlsx", 3, min_gen, false));
    while !jh5.is_finished() {
        h5.poll_net();
        g5.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    let (_s5, _sess5, reply5) = jh5.join().unwrap();
    assert_eq!(reply5["t"], "Welcome", "fresh room must admit limited minimum-generation peer: {reply5}");
    poll_until(
        &mut [&mut h5, &mut g5],
        4000,
        "host registers limited minimum-generation peer in roster",
        |p| !p[0].net.as_ref().unwrap().supports_peer_eq_meta(),
    );
    crate::structural_ops::structural(&mut *h5, Structural::InsertRows { at: 1, n: 1 });
    poll_until(
        &mut [&mut h5, &mut g5],
        6000,
        "legacy Msg::Structural fallback converges with a limited minimum-generation peer",
        |p| p[0].wb.sheet(0).value(2, 0) == Value::Text("Bot".into())
            && p[1].wb.sheet(0).value(2, 0) == Value::Text("Bot".into()),
    );

    // 5. The limited peer cannot join a room that has already used AxisStructural.
    let jh_limited = std::thread::spawn(move || handshake_peer(port, "b3_axis_guards.xlsx", 5, min_gen, false));
    poll_until(&mut [&mut host, &mut guest], 6000, "limited peer refusal", |_| {
        jh_limited.is_finished()
    });
    let (_, _, limited) = jh_limited.join().unwrap();
    assert_eq!(limited["t"], "Denied", "{limited}");
    assert!(limited["reason"].as_str().unwrap_or("").contains("升级客户端"));
    let jh_rej = std::thread::spawn(move || handshake_peer(port, "b3_axis_guards.xlsx", 4, sheetcore::sync::PROTOCOL_GEN_PEER_EQ_META, true));
    while !jh_rej.is_finished() {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    let (_s_rej, _sess_rej, reply_rej) = jh_rej.join().unwrap();
    assert_eq!(reply_rej["t"], "Denied", "retired peer join must be rejected after AxisStructural: {reply_rej}");
    assert!(
        reply_rej["reason"].as_str().unwrap_or("").contains("升级"),
        "expected upgrade message: {reply_rej}"
    );
}

#[test]
fn b3_subtotal_host_and_guest_apply_replace_remove_undo_redo_and_xlsx() {
    let env = crate::test_env::TestEnv::new("b3-subtotal-collab");
    let path = env.path("b3_subtotal.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sales".into();
    wb.sheets.push(Sheet::new("Summary"));
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, cell_text("Dept"));
        sh.set(0, 1, cell_text("Amt"));
        sh.set(1, 0, cell_text("North"));
        sh.set(1, 1, cell_num(100.0));
        sh.set(2, 0, cell_text("North"));
        sh.set(2, 1, cell_num(50.0));
        sh.set(3, 0, cell_text("South"));
        sh.set(3, 1, cell_num(70.0));
    }
    wb.sheet_mut(1).set(0, 0, cell_formula("=Sales!B4"));
    sheetcore::formula::recalc_all(&mut wb);
    sheetcore::xlsx::save(&path, &wb).expect("save seed xlsx");
    wb.path = Some(path.clone());
    wb.dirty = false;

    let (mut host, mut guest, port) = connect_room(wb, "b3_subtotal.xlsx", Some(path.clone()));

    // 1. Guest runs Data Subtotal (Sum, with page_break_between_groups = true) — NO collab block!
    guest.sheet_idx = 0;
    let res = guest.subtotal_run_opts(
        "A1:B4",
        "A",
        "B",
        SubFn::Sum,
        SubtotalOpts {
            replace_existing: true,
            page_break_between_groups: true,
            summary_below: true,
        },
    );
    assert!(res.is_ok(), "guest subtotal must succeed in collab: {res:?}");
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest Subtotal converges on host & guest",
        |p| {
            p[0].wb.sheet(0).value(6, 0) == Value::Text("总计".into())
                && p[1].wb.sheet(0).value(6, 0) == Value::Text("总计".into())
                && p[0].wb.sheet(0).value(6, 1) == Value::Number(220.0)
                && p[1].wb.sheet(0).value(6, 1) == Value::Number(220.0)
        },
    );
    assert_eq!(host.wb.sheet(0).formula_of(3, 1), Some("=SUBTOTAL(9,B2:B3)"));
    assert_eq!(guest.wb.sheet(0).formula_of(3, 1), Some("=SUBTOTAL(9,B2:B3)"));
    assert_eq!(host.wb.sheet(0).row_levels.get(&1), Some(&1));
    assert_eq!(guest.wb.sheet(0).row_levels.get(&1), Some(&1));
    assert!(!host.wb.sheet(0).page.row_breaks.is_empty());
    assert_eq!(host.wb.sheet(0).page.row_breaks, guest.wb.sheet(0).page.row_breaks);
    assert_eq!(host.wb.sheet(1).formula_of(0, 0), Some("=Sales!B5"));
    assert_eq!(guest.wb.sheet(1).formula_of(0, 0), Some("=Sales!B5"));
    assert!(guest.host_receipt_covers_workbook(), "delegated save must cover subtotal layout + breaks + cells");

    // 2. Guest Undo restores exact pre-subtotal state on BOTH!
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest Subtotal Undo restores exact pre-subtotal state",
        |p| {
            p[0].wb.sheet(0).value(3, 0) == Value::Text("South".into())
                && p[1].wb.sheet(0).value(3, 0) == Value::Text("South".into())
                && p[0].wb.sheet(0).row_levels.is_empty()
                && p[1].wb.sheet(0).row_levels.is_empty()
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=Sales!B4")
                && p[1].wb.sheet(1).formula_of(0, 0) == Some("=Sales!B4")
        },
    );
    assert!(host.wb.sheet(0).page.row_breaks.is_empty());
    assert!(guest.wb.sheet(0).page.row_breaks.is_empty());

    // 3. Guest Redo restores subtotals cleanly!
    assert!(crate::structural_ops::apply_undo(&mut *guest, true));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest Subtotal Redo converges",
        |p| p[0].wb.sheet(0).value(6, 1) == Value::Number(220.0)
            && p[1].wb.sheet(0).value(6, 1) == Value::Number(220.0),
    );

    // 4. Host replaces existing subtotals with Average!
    host.sheet_idx = 0;
    let rep_res = host.subtotal_run_opts(
        "A1:B7",
        "A",
        "B",
        SubFn::Average,
        SubtotalOpts {
            replace_existing: true,
            page_break_between_groups: false,
            summary_below: true,
        },
    );
    assert!(rep_res.is_ok(), "host replace subtotal must succeed: {rep_res:?}");
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host replace subtotal with Average converges",
        |p| p[0].wb.sheet(0).formula_of(3, 1) == Some("=SUBTOTAL(1,B2:B3)")
            && p[1].wb.sheet(0).formula_of(3, 1) == Some("=SUBTOTAL(1,B2:B3)"),
    );
    assert_eq!(guest.wb.sheet(0).value(3, 1), Value::Number(75.0));

    // 5. Save & reload .xlsx preserves SUBTOTAL formulas & outline row_levels!
    let roundtrip_path = env.path("b3_subtotal_rt.xlsx");
    sheetcore::xlsx::save(&roundtrip_path, &host.wb).expect("save subtotal xlsx");
    let reloaded = sheetcore::xlsx::load(&roundtrip_path).expect("reload subtotal xlsx");
    assert_eq!(reloaded.sheet(0).formula_of(3, 1), Some("=SUBTOTAL(1,B2:B3)"));
    assert_eq!(reloaded.sheet(0).row_levels.get(&1), Some(&1));

    // 6. Guest runs Remove Subtotals (`subtotal_remove`) -> removes all subtotal rows & outline levels,
    //    and Guest Undo brings them back!
    let rem_res = guest.subtotal_remove("A1:B7");
    assert!(rem_res.is_ok(), "guest subtotal_remove must succeed: {rem_res:?}");
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest subtotal_remove converges",
        |p| {
            p[0].wb.sheet(0).value(3, 0) == Value::Text("South".into())
                && p[1].wb.sheet(0).value(3, 0) == Value::Text("South".into())
                && p[0].wb.sheet(0).row_levels.is_empty()
                && p[1].wb.sheet(0).row_levels.is_empty()
        },
    );
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest subtotal_remove Undo restores subtotals",
        |p| p[0].wb.sheet(0).formula_of(3, 1) == Some("=SUBTOTAL(1,B2:B3)")
            && p[1].wb.sheet(0).formula_of(3, 1) == Some("=SUBTOTAL(1,B2:B3)"),
    );

    // A current client gets the exact subtotal workbook. Limited and retired clients cannot join.
    let late = join_late_current(port, "b3_subtotal.xlsx", 3, "LateSub", &mut host);
    assert_eq!(late.wb.sheet(0).formula_of(3, 1), Some("=SUBTOTAL(1,B2:B3)"));
    assert_eq!(late.wb.sheet(0).row_levels.get(&1), Some(&1));
    let (_, _, limited) = handshake_peer(
        port,
        "b3_subtotal.xlsx",
        5,
        sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
        false,
    );
    assert_eq!(limited["t"], "Denied", "{limited}");
    assert!(limited["reason"].as_str().unwrap_or("").contains("升级客户端"));
    let (_s, _sess, err) = handshake_peer(port, "b3_subtotal.xlsx", 4, sheetcore::sync::PROTOCOL_GEN_PEER_EQ_META, true);
    assert_eq!(err["t"], "Denied", "retired peer join must be rejected after Subtotal: {err}");
    assert!(
        err["reason"].as_str().unwrap_or("").contains("升级"),
        "expected upgrade message: {err}"
    );
}

#[test]
fn b3_parked_collab_tab_sheet_transfer_copy_move_and_zero_data_loss_on_reject() {
    let _env = crate::test_env::TestEnv::new("b3-parked-transfer");

    // Target room hosted by `target_host`, joined by a guest that we will park inside `workspace_app`.
    let mut dst_wb = Workbook::new_blank();
    dst_wb.sheets[0].name = "TargetMain".into();
    dst_wb.sheet_mut(0).set(0, 0, cell_text("Existing"));
    let (mut target_host, target_guest, _port) = connect_room(dst_wb, "TargetCollab.xlsx", None);

    // Build `workspace_app` with active tab = SourceBook (3 sheets: Keep, MoveMe, StayOnReject)
    // and parked tab[1] = target_guest (live current collaborating tab!).
    let mut src_wb = Workbook::new_blank();
    src_wb.sheets[0].name = "Keep".into();
    src_wb.sheets.push(Sheet::new("MoveMe"));
    src_wb.sheets.push(Sheet::new("StayOnReject"));
    let bold_sid = {
        let mut st = src_wb.styles.get(0).clone();
        st.bold = true;
        src_wb.styles.intern(st)
    };
    src_wb.sheet_mut(1).set(0, 0, cell_text("TransferredValue"));
    src_wb.sheet_mut(1).set(0, 1, cell_num(42.0));
    src_wb.sheet_mut(1).set_style(0, 0, bold_sid);
    src_wb.sheet_mut(2).set(0, 0, cell_text("MustNeverBeLost"));
    let mut workspace = make_app(src_wb, "Mover");

    let mut parked_guest = target_guest;
    let parked_session = parked_guest.park_current();
    workspace
        .workspace
        .tabs
        .push(crate::doc_session::TabSlot::Parked(parked_session));
    let target_tab_idx = workspace.workspace.tabs.len() - 1;

    // 1. COPY sheet "MoveMe" to collaborating parked tab -> both TargetHost & parked tab receive it, source keeps it!
    assert!(
        crate::structural_ops::transfer_sheet_to_workbook(&mut *workspace, 1, target_tab_idx, true),
        "copy to parked collab tab must submit: {}",
        workspace.status
    );
    poll_until(
        &mut [&mut target_host, &mut workspace],
        6000,
        "copy to parked collab tab commits on TargetHost & parked tab",
        |p| p[0].wb.sheets.iter().any(|s| s.name == "MoveMe"),
    );
    let copied_idx = target_host
        .wb
        .sheets
        .iter()
        .position(|s| s.name == "MoveMe")
        .unwrap();
    assert_eq!(target_host.wb.sheet(copied_idx).value(0, 0), Value::Text("TransferredValue".into()));
    assert_eq!(target_host.wb.sheet(copied_idx).value(0, 1), Value::Number(42.0));
    assert!(target_host.wb.styles.get(target_host.wb.sheet(copied_idx).style_of(0, 0)).bold);
    assert!(workspace.wb.sheets.iter().any(|s| s.name == "MoveMe"), "Copy must keep source sheet");

    // 2. MOVE sheet "MoveMe" to collaborating parked tab:
    //    - Must disambiguate duplicate name to "MoveMe (2)"
    //    - Must NOT delete source sheet BEFORE target host confirms
    //    - Must delete source sheet ONLY AFTER target host confirms!
    assert!(
        crate::structural_ops::transfer_sheet_to_workbook(&mut *workspace, 1, target_tab_idx, false),
        "move to parked collab tab must submit: {}",
        workspace.status
    );
    assert!(
        workspace.wb.sheets.iter().any(|s| s.name == "MoveMe"),
        "source sheet MUST NOT be deleted before target room confirms!"
    );
    poll_until(
        &mut [&mut target_host, &mut workspace],
        6000,
        "move to parked collab tab commits on target and then removes source sheet",
        |p| {
            p[0].wb.sheets.iter().any(|s| s.name == "MoveMe (2)")
                && !p[1].wb.sheets.iter().any(|s| s.name == "MoveMe")
        },
    );
    assert_eq!(workspace.wb.sheets.len(), 2, "source should now have Keep + StayOnReject");

    // 3. ZERO DATA LOSS ON REJECTION: lock structure on TargetHost (live race where host has lock_structure),
    //    then attempt Move of "StayOnReject" -> rejected, source sheet MUST survive 100% intact!
    target_host.wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        lock_windows: false,
        ..Default::default()
    });
    // Force submission before guest sees lock_structure so host rejects the in-flight RoomTxRequest!
    let stay_idx = workspace
        .wb
        .sheets
        .iter()
        .position(|s| s.name == "StayOnReject")
        .unwrap();
    assert!(
        crate::structural_ops::transfer_sheet_to_workbook(
            &mut *workspace,
            stay_idx,
            target_tab_idx,
            false
        ),
        "move submits while target guest hasn't seen host's lock_structure yet"
    );
    poll_until(
        &mut [&mut target_host, &mut workspace],
        6000,
        "target host rejects transfer and workspace clears pending move without deleting source",
        |p| {
            matches!(
                &p[1].workspace.tabs[target_tab_idx],
                crate::doc_session::TabSlot::Parked(doc) if doc.state.collab.pending_transfer_move.is_none()
            ) && p[1].status.contains("原工作表已保留")
        },
    );
    assert!(
        workspace.wb.sheets.iter().any(|s| s.name == "StayOnReject"),
        "ZERO DATA LOSS: rejected Move MUST preserve StayOnReject in source workbook!"
    );
    assert!(!target_host.wb.sheets.iter().any(|s| s.name == "StayOnReject"));
}

#[test]
fn b3_external_links_live_sync_change_break_overlay_and_delegated_save() {
    let env = crate::test_env::TestEnv::new("b3-xlinks-collab");
    let path = env.path("b3_xlinks.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, cell_num(10.0));
    sheetcore::xlsx::save(&path, &wb).expect("save seed xlsx");
    wb.path = Some(path.clone());
    wb.dirty = false;

    let (mut host, mut guest, port) = connect_room(wb, "b3_xlinks.xlsx", Some(path.clone()));

    // 1. Guest registers an external link with cached value & syncs via ExternalLinks meta!
    let before_links = guest.wb.capture_external_links();
    let was_shared = guest.only_shared_cell_edits();
    let mut cache = std::collections::BTreeMap::new();
    cache.insert((0usize, 0u32, 0u32), Value::Number(88.5));
    guest.wb.links.push(sheetcore::xlinks::ExternalBook {
        index: 1,
        target: "Prices.xlsx".into(),
        abs: None,
        sheets: vec!["Prices".into()],
        cache: sheetcore::xlinks::ExternalCache::from_map(cache),
        defined_names: Vec::new(),
        part: "xl/externalLinks/externalLink1.xml".into(),
        refreshed: true,
    });
    guest.wb.sheet_mut(0).set(0, 1, cell_formula("=[1]Prices!A1"));
    guest.wb.dirty = true;
    guest.doc_gen = guest.doc_gen.wrapping_add(1);
    guest.broadcast_cells(&[(0, 0, 1)]);
    assert!(guest.sync_external_links_meta(before_links, was_shared));

    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host receives live ExternalLinks + formula from guest",
        |p| {
            p[0].wb.links.len() == 1
                && p[0].wb.links[0].target == "Prices.xlsx"
                && p[0].wb.sheet(0).value(0, 1) == Value::Number(88.5)
        },
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "synced ExternalLinks must be covered by doc_host_receipt_covers_workbook"
    );

    // 2. Late current peer receives ExternalLinks via CellShiftOverlay!
    let late = join_late_current(port, "b3_xlinks.xlsx", 3, "LateXlink", &mut host);
    assert_eq!(late.wb.links.len(), 1);
    assert_eq!(late.wb.links[0].target, "Prices.xlsx");

    // 3. Host breaks the external link (`wb.links_removed = true` + static value conversion) ->
    //    syncs live to Guest AND remains covered for delegated save!
    let h_before = host.wb.capture_external_links();
    let h_shared = host.only_shared_cell_edits();
    let converted = sheetcore::xlinks::break_link(&mut host.wb, 0);
    assert_eq!(converted, 1);
    host.wb.dirty = true;
    host.doc_gen = host.doc_gen.wrapping_add(1);
    host.broadcast_cells(&[(0, 0, 1)]);
    assert!(host.sync_external_links_meta(h_before, h_shared));

    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest receives live Break Link (links empty + links_removed = true + static value)",
        |p| {
            p[1].wb.links.is_empty()
                && p[1].wb.links_removed
                && p[1].wb.sheet(0).formula_of(0, 1).is_none()
                && p[1].wb.sheet(0).value(0, 1) == Value::Number(88.5)
        },
    );
    assert!(guest.host_receipt_covers_workbook());

    // 4. Unsynced local `wb.links_removed` mutation MUST fail `doc_host_receipt_covers_workbook`!
    let mut unsynced_wb = Workbook::new_blank();
    unsynced_wb.dirty = true;
    unsynced_wb.links_removed = true;
    let mut unsynced_collab = crate::doc_session::DocCollabState::new_blank();
    unsynced_collab.shared_cell_generation = Some((99, 1));
    assert!(
        !crate::collab_session::doc_host_receipt_covers_workbook(99, 1, &unsynced_wb, &unsynced_collab),
        "unsynced wb.links_removed=true must NOT pass delegated save receipt coverage"
    );
}

#[test]
fn room_break_link_refuses_names_and_rules_and_syncs_plain_formulas() {
    let env = crate::test_env::TestEnv::new("room-break-link");
    let path = env.path("room_break.xlsx");
    let mut wb = Workbook::new_blank();
    for (index, (target, value)) in [("A.xlsx", 100.0), ("B.xlsx", 200.0)].into_iter().enumerate() {
        let mut link = sheetcore::xlinks::ExternalBook {
            index: index + 1,
            target: target.into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        link.cache.insert((0, 0, 0), Value::Number(value));
        wb.links.push(link);
    }
    wb.sheet_mut(0).set(0, 0, cell_formula("=[1]Sheet1!A1"));
    wb.sheet_mut(0).set(0, 1, cell_formula("=[2]Sheet1!A1"));
    wb.names = vec![("Rate".into(), None, "=[2]Sheet1!A1".into())];
    sheetcore::formula::recalc_all_force(&mut wb);
    sheetcore::xlsx::save(&path, &wb).expect("save seed xlsx");
    let wb = sheetcore::xlsx::load(&path).expect("reload seed xlsx");
    assert_eq!(wb.links.len(), 2);

    let (mut host, mut guest, port) = connect_room(wb, "room_break.xlsx", Some(path.clone()));
    assert_eq!(guest.wb.links.len(), 2);
    let older = sheetcore::sync::PROTOCOL_GEN_PASTE_ARRAYS_LINKS - 1;
    let joining =
        std::thread::spawn(move || handshake_peer(port, "room_break.xlsx", 7, older, true));
    poll_until(&mut [&mut host, &mut guest], 6000, "older member joins", |p| {
        joining.is_finished() && !p[0].net.as_ref().unwrap().supports_paste_arrays_links()
    });
    let _older_member = joining.join().unwrap();

    // Breaking [1] renumbers the name on [2], which the older member would not receive.
    let names = host.wb.names.clone();
    assert!(host.execute_break_link_tx(0).is_none());
    assert_eq!(host.wb.links.len(), 2);
    assert_eq!(host.wb.names, names);
    assert_eq!(host.wb.sheet(0).formula_of(0, 0), Some("=[1]Sheet1!A1"));
    assert!(!host.status.is_empty());

    // Without such a name the break reaches the guest with the formulas renumbered.
    host.wb.names.clear();
    guest.wb.names.clear();
    assert!(host.execute_break_link_tx(0).is_some());
    poll_until(&mut [&mut host, &mut guest], 6000, "guest receives the broken link", |p| {
        p[1].wb.links.len() == 1
            && p[1].wb.links[0].target == "B.xlsx"
            && p[1].wb.sheet(0).formula_of(0, 0).is_none()
            && p[1].wb.sheet(0).formula_of(0, 1) == Some("=[1]Sheet1!A1")
    });

    host.do_undo(false);
    poll_until(&mut [&mut host, &mut guest], 6000, "guest receives the undone break", |p| {
        p[1].wb.links.len() == 2
            && p[1].wb.links[0].target == "A.xlsx"
            && p[1].wb.sheet(0).formula_of(0, 0) == Some("=[1]Sheet1!A1")
            && p[1].wb.sheet(0).formula_of(0, 1) == Some("=[2]Sheet1!A1")
    });
}

#[test]
fn b3_external_csv_sources_and_legacy_cse_arrays_live_sync_undo_redo() {
    let env = crate::test_env::TestEnv::new("b3-sources-arrays");
    let path = env.path("b3_src_arr.xlsx");
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, cell_num(2.0));
        sh.set(1, 0, cell_num(3.0));
        sh.set(0, 1, cell_num(10.0));
        sh.set(1, 1, cell_num(20.0));
    }
    sheetcore::xlsx::save(&path, &wb).expect("save seed xlsx");
    wb.path = Some(path.clone());
    wb.dirty = false;

    let (mut host, mut guest, port) = connect_room(wb, "b3_src_arr.xlsx", Some(path.clone()));

    // Internal range and CSE. The real CSV paths have a separate two-peer import test.
    let src = sheetcore::external::Source {
        name: "_sc_src_1".into(),
        kind: sheetcore::external::Kind::Internal {
            sheet: "Sheet1".into(),
            rect: (0, 0, 1, 1),
        },
        at: (5, 0),
        target_sheet: Some("Sheet1".into()),
        rows: 2,
        cols: 2,
        csv_opts: None,
    };
    let before_sources = guest.wb.capture_external_sources();
    let was_shared = guest.only_shared_cell_edits();
    let prior = guest.undo.top_undo_id();
    guest.wb.sources.push(src.clone());
    guest.wb.dirty = true;
    guest.doc_gen = guest.doc_gen.wrapping_add(1);
    guest.undo.record_link_registration(prior, (0, 5, 0), src.clone());
    assert!(guest.sync_external_sources_meta(before_sources, was_shared));

    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host receives live ExternalSources from guest",
        |p| p[0].wb.sources.len() == 1 && p[0].wb.sources[0].name == "_sc_src_1",
    );
    assert!(guest.host_receipt_covers_workbook(), "synced ExternalSources covered for delegated save");

    // Undo & Redo link registration syncs ExternalSources live across peers!
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host observes ExternalSources Undo",
        |p| p[0].wb.sources.is_empty() && p[1].wb.sources.is_empty(),
    );
    assert!(crate::structural_ops::apply_undo(&mut *guest, true));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host observes ExternalSources Redo",
        |p| p[0].wb.sources.len() == 1 && p[1].wb.sources.len() == 1,
    );

    // 2. Legacy CSE Array Formula (`Ctrl+Shift+Enter` across D1:D2):
    //    syncs anchor formula + cleared non-anchor + `sh.arrays` live to Host,
    //    passes delegated-save coverage, and converges on Undo/Redo!
    guest.sheet_idx = 0;
    guest.sel = (0, 3);
    guest.sel_end = (1, 3);
    guest.editing = Some(EditState {
        buf: "=A1:A2*B1:B2".into(),
        spot: EditSpot::Grid,
        caret: 12,
        ..Default::default()
    });
    guest.editor.cse_pending = true;
    assert!(guest.commit_edit(None), "guest CSE array commit must succeed");
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host receives live LegacyArrays + CSE formula & evaluated values",
        |p| {
            p[0].wb.sheet(0).arrays == vec![(CellRef::new(0, 3), (0, 3, 1, 3))]
                && p[1].wb.sheet(0).arrays == vec![(CellRef::new(0, 3), (0, 3, 1, 3))]
                && p[0].wb.sheet(0).value(0, 3) == Value::Number(20.0)
                && p[0].wb.sheet(0).value(1, 3) == Value::Number(60.0)
        },
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "synced CSE LegacyArrays must pass doc_host_receipt_covers_workbook"
    );

    // Re-editing the same CSE array in place (identical anchor & rect -> unchanged canonical arrays)
    // must keep `shared_cell_generation` covered so delegated host save is NOT falsely blocked!
    guest.sel = (0, 3);
    guest.sel_end = (1, 3);
    guest.editing = Some(EditState {
        buf: "=A1:A2*B1:B2+1".into(),
        spot: EditSpot::Grid,
        caret: 14,
        ..Default::default()
    });
    guest.editor.cse_pending = true;
    assert!(guest.commit_edit(None), "in-place CSE re-edit must succeed");
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host receives in-place CSE re-edit values",
        |p| {
            p[0].wb.sheet(0).value(0, 3) == Value::Number(21.0)
                && p[0].wb.sheet(0).value(1, 3) == Value::Number(61.0)
        },
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "in-place CSE re-edit with unchanged sh.arrays must stay covered for delegated host save"
    );

    // Undo in-place edit first so subsequent Undo removes sh.arrays cleanly.
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host observes in-place CSE edit Undo",
        |p| {
            p[0].wb.sheet(0).value(0, 3) == Value::Number(20.0)
                && p[0].wb.sheet(0).value(1, 3) == Value::Number(60.0)
        },
    );

    // Guest Undo removes `sh.arrays` on BOTH Host & Guest; Redo restores it on BOTH!
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host observes LegacyArrays Undo",
        |p| p[0].wb.sheet(0).arrays.is_empty() && p[1].wb.sheet(0).arrays.is_empty(),
    );
    assert!(crate::structural_ops::apply_undo(&mut *guest, true));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host observes LegacyArrays Redo",
        |p| {
            p[0].wb.sheet(0).arrays == vec![(CellRef::new(0, 3), (0, 3, 1, 3))]
                && p[1].wb.sheet(0).arrays == vec![(CellRef::new(0, 3), (0, 3, 1, 3))]
        },
    );

    // Late current peer receives both ExternalSources & LegacyArrays via overlay!
    let late = join_late_current(port, "b3_src_arr.xlsx", 3, "LateSrcArr", &mut host);
    assert_eq!(late.wb.sources.len(), 1);
    assert_eq!(late.wb.sheet(0).arrays, vec![(CellRef::new(0, 3), (0, 3, 1, 3))]);
}

#[test]
fn b3_subtotal_protection_leases_and_outbox_rebasing() {
    let _env = crate::test_env::TestEnv::new("b3-subtotal-guards-outbox");
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, cell_text("Group"));
        sh.set(0, 1, cell_text("Val"));
        sh.set(1, 0, cell_text("X"));
        sh.set(1, 1, cell_num(10.0));
        sh.set(2, 0, cell_text("Y"));
        sh.set(2, 1, cell_num(20.0));
        sh.set(5, 0, cell_text("Below"));
    }
    let (mut host, mut guest, _port) = connect_room(wb, "b3_subtotal_guards.xlsx", None);

    // 1. Active lease held by Host at row 2 rejects Guest Subtotal cleanly!
    host.sel = (2, 1);
    host.sel_end = (2, 1);
    host.doc.collab.pending_edit = Some("editing".into());
    host.net.as_ref().unwrap().request_lock(0, 2, 1, "Host");
    poll_until(
        &mut [&mut host, &mut guest],
        4000,
        "guest observes host lease at B3",
        |p| p[0].doc.collab.my_lock == Some((0, 2, 1)) && p[1].lock_holder_on(0, 2, 1).is_some(),
    );
    let lease_res = guest.subtotal_run_opts(
        "A1:B3",
        "A",
        "B",
        SubFn::Sum,
        SubtotalOpts::default(),
    );
    assert!(lease_res.is_err(), "active peer lease must reject Subtotal: {lease_res:?}");
    assert_eq!(host.wb.sheet(0).value(5, 0), Value::Text("Below".into()));
    host.cancel_edit();
    poll_until(
        &mut [&mut host, &mut guest],
        4000,
        "guest observes lease release",
        |p| p[1].doc.collab.locks.is_empty(),
    );

    // 2. Queued unsubmitted cell op in Guest's `CollabOutbox` below the subtotal region
    //    is rebased accurately when Host commits a Subtotal!
    let sid = guest.net.as_ref().unwrap().outbox_session_id();
    let op = std::sync::Arc::new(sheetcore::sync::Op {
        site: 2,
        sheet: 0,
        row: 5,
        col: 1,
        ts: 99,
        value: sheetcore::sync::ValueWire::Number(777.0),
        formula: Some(std::sync::Arc::from("=B3+1")),
    });
    guest.doc.collab.outbox.enqueue_cells(guest.doc_uid, &sid, vec![op]);
    let ok_res = host.subtotal_run_opts("A1:B3", "A", "B", SubFn::Sum, SubtotalOpts::default());
    assert!(ok_res.is_ok(), "host subtotal must succeed: {ok_res:?}");
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest applies host subtotal & rebases outbox",
        |p| p[1].wb.sheet(0).value(5, 0) == Value::Text("总计".into()),
    );
    // Row 5 ("Below") shifted down by 3 inserted rows -> row 8, and `=B3+1` (Y=20 at row 2)
    // shifted down by 1 inserted row (X subtotal at row 2) -> `=B4+1`!
    let mut drained = Vec::new();
    guest
        .doc
        .collab
        .outbox
        .drain_matching(guest.doc_uid, &sid, None, |payload| {
            drained.push(payload);
            Ok(())
        });
    assert_eq!(drained.len(), 1);
    let crate::collab_outbox::OutboxPayload::Cells(rebased_ops) = &drained[0] else {
        panic!("expected rebased cell op");
    };
    assert_eq!(rebased_ops[0].row, 8, "outbox cell row must shift by +3 subtotal rows");
    assert_eq!(rebased_ops[0].formula.as_deref(), Some("=B4+1"));

    // 3. Sheet protection (`ProtOp::DeleteRows = false`) blocks subtotal_remove cleanly!
    let mut prot = SheetProtection::default();
    prot.sheet = true;
    prot.perms.delete_rows = false;
    host.commit_peer_eq_meta(
        0,
        "保护工作表",
        sheetcore::sync::SheetMetaKind::SheetProtection {
            before: None,
            after: Some(Box::new(prot)),
            before_ranges: Vec::new(),
            after_ranges: Vec::new(),
            password: None,
        },
    )
    .expect("protect sheet");
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest observes protection",
        |p| p[1].wb.sheet(0).protection.as_ref().is_some_and(|pr| pr.sheet),
    );
    let rem_err = guest.subtotal_remove("A1:B6");
    assert!(rem_err.is_err(), "sheet protection must block subtotal_remove");
    assert_eq!(host.wb.sheet(0).value(5, 0), Value::Text("总计".into()));
}

#[test]
fn b3_two_csv_path_imports_and_cell_history_agree_across_peers() {
    let env = crate::test_env::TestEnv::new("b3-two-csv");
    let path = env.path("register.xlsx");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let a = env.path("north.csv");
    let b = env.path("south.csv");
    std::fs::write(&a, b"17,18\n").unwrap();
    std::fs::write(&b, b"27,28\n").unwrap();
    let mut wb = Workbook::new_blank();
    sheetcore::xlsx::save(&path, &wb).unwrap();
    wb.path = Some(path.clone());
    wb.dirty = false;
    let (mut host, mut guest, _) = connect_room(wb, "register.xlsx", Some(path));
    let has = |app: &SheetApp, r, file: &std::path::Path| {
        let stored = sheetcore::external::store_path(&app.wb, file);
        app.wb.sources.iter().any(|src| {
            src.at == (r, 0) && matches!(&src.kind, sheetcore::external::Kind::Csv {path, ..} if *path == stored)
        })
    };
    guest.sel = (5, 0);
    guest.sel_end = guest.sel;
    guest.import_csv_choice(&a, ',', false, None, '"', &[]);
    guest.finish_csv_probe();
    poll_until(&mut [&mut host, &mut guest], 6000, "north from guest", |p| {
        p.iter().all(|app| has(app, 5, &a) && app.wb.sheet(0).value(5, 1) == Value::Number(18.0))
    });
    host.sel = (7, 0);
    host.sel_end = host.sel;
    host.import_csv_choice(&b, ',', false, None, '"', &[]);
    host.finish_csv_probe();
    poll_until(&mut [&mut host, &mut guest], 6000, "south from host", |p| {
        p.iter().all(|app| app.wb.sources.len() == 2 && has(app, 5, &a) && has(app, 7, &b)
            && app.wb.sheet(0).value(7, 1) == Value::Number(28.0))
    });
    assert!(guest.host_receipt_covers_workbook());
    host.do_undo(false);
    poll_until(&mut [&mut host, &mut guest], 6000, "undo south cells", |p| {
        p.iter().all(|app| app.wb.sheet(0).value(7, 1) == Value::Empty
            && app.wb.sheet(0).value(5, 1) == Value::Number(18.0) && has(app, 5, &a))
            && p[0].wb.capture_external_sources() == p[1].wb.capture_external_sources()
    });
    host.do_undo(true);
    poll_until(&mut [&mut host, &mut guest], 6000, "redo south cells", |p| {
        p.iter().all(|app| app.wb.sheet(0).value(7, 1) == Value::Number(28.0)
            && has(app, 5, &a) && has(app, 7, &b))
    });
    // A rejected guest command must not leave either a new path or history.
    let old = guest.undo.depth();
    let sources = guest.wb.capture_external_sources();
    let entry = guest.doc_gen;
    guest.sel = (9, 0);
    guest.sel_end = guest.sel;
    guest.import_csv_choice(&env.path("absent.csv"), ',', false, None, '"', &[]);
    guest.finish_csv_probe();
    assert_eq!(guest.undo.depth(), old);
    assert_eq!(guest.doc_gen, entry);
    assert_eq!(guest.wb.capture_external_sources(), sources);
    assert_eq!(guest.wb.sheet(0).value(9, 0), Value::Empty);
}
