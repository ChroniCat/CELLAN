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

// TEST-ONLY. Compare both peers after delivery, including authors and empty A1.
fn expect_room_plain_note(
    host: &mut SheetApp,
    guest: &mut SheetApp,
    sheet: usize,
    note: Option<(&str, &str)>,
) {
    poll_until(&mut [host, guest], 8000, "A1 ordinary note", |peers| {
        peers.iter().all(|app| {
            let sh = app.wb.sheet(sheet);
            let key = CellRef::new(0, 0);
            !sh.threads.contains_key(&key)
                && sh.notes.get(&key).map(|n| (n.author.as_str(), n.text.as_str())) == note
        })
    });
}

#[test]
fn comments_batch_undo_preserves_later_note_and_redoes_only_unchanged_sheet() {
    use crate::test_env::{FixtureSheets as _, TestEnv};
    use sheetcore::{notes::Note, xlsx};

    let env = TestEnv::new("m2x04-note-batch-history");
    env.sc("SC_AUTO_SHARE", "0");
    let name = "batch564.xlsx";
    let path = env.path(name);
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("Other"));
    let at = CellRef::new(0, 0);
    for (si, text) in [(0, "first"), (1, "second")] {
        let sh = wb.fixture_sheet_mut(si);
        sh.set(0, 0, cell_num(42.));
        sh.notes.insert(at, Note {
            r: 0, c: 0, author: "seed".into(), text: text.into(),
        });
        sh.notes_dirty = true;
    }
    xlsx::save_atomic(&path, &wb).unwrap();
    let (mut host, mut guest, _) = connect_room(xlsx::load(&path).unwrap(), name, Some(path.clone()));
    for app in [&mut *host, &mut *guest] {
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.autorecover = false;
    }
    let check = expect_room_plain_note;
    check(&mut host, &mut guest, 0, Some(("seed", "first")));
    check(&mut host, &mut guest, 1, Some(("seed", "second")));
    let depth = host.undo.depth().0;
    assert_eq!(host.batch_delete_comments(&[(0, 0, 0), (1, 0, 0)], "batch"), 2);
    assert_eq!(host.undo.depth(), (depth + 1, 0));
    check(&mut host, &mut guest, 0, None);
    check(&mut host, &mut guest, 1, None);
    assert!(guest.set_comment_cell(0, 0, 0, "later", Some("G"), false).unwrap());
    let later = Some(("G", "later"));
    check(&mut host, &mut guest, 0, later);
    // Partial history reports false with a skip. Only the unaffected page is reversible.
    assert!(!crate::structural_ops::apply_undo(&mut *host, false));
    assert!(host.status.contains("已跳过"), "{}", host.status);
    assert_eq!(host.undo.depth(), (depth, 1));
    check(&mut host, &mut guest, 1, Some(("seed", "second")));
    check(&mut host, &mut guest, 0, later);

    // A deliberate new delete makes the old first-page source match again. The skipped
    // entry must stay out of redo/undo. Retaining that history would resurrect "first".
    assert_eq!(guest.batch_delete_comments(&[(0, 0, 0)], "remove later"), 1);
    check(&mut host, &mut guest, 0, None);
    assert!(crate::structural_ops::apply_undo(&mut *host, true));
    check(&mut host, &mut guest, 1, None);
    assert!(crate::structural_ops::apply_undo(&mut *host, false));
    check(&mut host, &mut guest, 1, Some(("seed", "second")));
    check(&mut host, &mut guest, 0, None);
    host.save(false);
    assert!(host.has_pending_save());
    poll_until(&mut [&mut host, &mut guest], 8000, "batch persisted", |p| {
        !p[0].has_pending_save() && !p[0].wb.dirty
    });
    let saved = xlsx::load(&path).unwrap();
    assert!(!saved.sheet(0).notes.contains_key(&at));
    assert_eq!(saved.sheet(1).notes[&at].text, "second");
    for sh in &saved.sheets {
        assert_eq!(sh.value(0, 0), Value::Number(42.));
    }
    host.leave_session();
    guest.leave_session();
}

#[test]
fn ordinary_note_history_checks_body_author_and_absence_then_allows_fresh_edit() {
    use crate::test_env::TestEnv;
    let env = TestEnv::new("m2x04-note-single-history");
    env.sc("SC_AUTO_SHARE", "0");
    let (mut host, mut guest, _) = connect_room(Workbook::new_blank(), "plain368.xlsx", None);
    for app in [&mut *host, &mut *guest] {
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.autorecover = false;
    }
    let check = expect_room_plain_note;
    let reject = |app: &mut SheetApp, redo| {
        let stamp = |a: &SheetApp| {
            let sh = a.wb.sheet(0);
            (a.doc_gen, a.wb.dirty, sh.notes_dirty, sh.display_style_revision())
        };
        let before = stamp(app);
        assert!(!crate::structural_ops::apply_undo(app, redo));
        assert!(app.status.contains("已跳过"), "{}", app.status);
        assert_eq!(stamp(app), before);
        assert_eq!(app.undo.depth().1, 0);
    };
    // Creation on an empty cell, followed by a peer editing only the body.
    check(&mut host, &mut guest, 0, None);
    assert!(guest.set_comment_cell(0, 0, 0, "old", Some("G"), false).unwrap());
    check(&mut host, &mut guest, 0, Some(("G", "old")));
    assert!(host.set_comment_cell(0, 0, 0, "new", Some("G"), false).unwrap());
    check(&mut host, &mut guest, 0, Some(("G", "new")));
    reject(&mut guest, false);
    check(&mut host, &mut guest, 0, Some(("G", "new")));

    // Retry as an explicit edit from the new baseline. Both directions are legal.
    assert!(guest.set_comment_cell(0, 0, 0, "mine", Some("G"), false).unwrap());
    check(&mut host, &mut guest, 0, Some(("G", "mine")));
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    check(&mut host, &mut guest, 0, Some(("G", "new")));
    assert!(crate::structural_ops::apply_undo(&mut *guest, true));
    check(&mut host, &mut guest, 0, Some(("G", "mine")));
    assert!(host.set_comment_cell(0, 0, 0, "mine", Some("H"), false).unwrap());
    check(&mut host, &mut guest, 0, Some(("H", "mine")));
    reject(&mut guest, false);
    check(&mut host, &mut guest, 0, Some(("H", "mine")));

    assert_eq!(host.batch_delete_comments(&[(0, 0, 0)], "remove"), 1);
    check(&mut host, &mut guest, 0, None);
    assert!(guest.set_comment_cell(0, 0, 0, "fresh", Some("G"), false).unwrap());
    check(&mut host, &mut guest, 0, Some(("G", "fresh")));
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    check(&mut host, &mut guest, 0, None);
    assert!(crate::structural_ops::apply_undo(&mut *guest, true));
    check(&mut host, &mut guest, 0, Some(("G", "fresh")));
    assert!(crate::structural_ops::apply_undo(&mut *guest, false));
    check(&mut host, &mut guest, 0, None);
    assert!(host.set_comment_cell(0, 0, 0, "post", Some("H"), false).unwrap());
    check(&mut host, &mut guest, 0, Some(("H", "post")));
    reject(&mut guest, true);
    check(&mut host, &mut guest, 0, Some(("H", "post")));
    host.leave_session();
    guest.leave_session();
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

mod native_copy_tests;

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

mod native_guard_tests;

pub(super) fn connect_room(
    wb: Workbook,
    doc_title: &str,
    guest_shared_path: Option<std::path::PathBuf>,
) -> (Box<SheetApp>, Box<SheetApp>, u16) {
    let (mut host, mut guest, port) = begin_room(wb, doc_title, guest_shared_path, false);
    wait_for_room(&mut host, &mut guest);
    (host, guest, port)
}

fn connect_native_room(
    wb: Workbook,
    title: &str,
    peer_file: Option<std::path::PathBuf>,
) -> (Box<SheetApp>, Box<SheetApp>, u16) {
    let (mut h, mut g, port) = begin_native_room(wb, title, peer_file);
    wait_for_room(&mut h, &mut g);
    (h, g, port)
}

fn begin_native_room(
    wb: Workbook,
    title: &str,
    peer_file: Option<std::path::PathBuf>,
) -> (Box<SheetApp>, Box<SheetApp>, u16) {
    begin_room(wb, title, peer_file, true)
}

fn begin_room(
    wb: Workbook,
    doc_title: &str,
    guest_shared_path: Option<std::path::PathBuf>,
    prepared: bool,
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
        if prepared {
            // Match the ordinary background open before joining a shared workbook.
            guest
                .wb
                .shared_disk_digest_for_current_path()
                .expect("retained file");
        }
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
    if prepared {
        guest.net.as_ref().unwrap().enable_fast_snapshot_handoff_with_styles(&guest.wb.styles);
    }
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.doc.collab.in_snapshot = true;
    guest.undo.set_site(2);
    (host,guest,port)
}

fn wait_for_room(host: &mut SheetApp, guest: &mut SheetApp) {
    poll_until(
        &mut [host,guest],
        8000,
        "guest joins room and completes initial snapshot",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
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
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "retired member denied",
        |_| joining.is_finished(),
    );
    let (_, _, reply) = joining.join().unwrap();
    assert_eq!(reply["t"], "Denied", "{reply}");
    assert!(reply["reason"].as_str().unwrap().contains("升级"));
    let joining = std::thread::spawn(move || handshake_peer(port, "room_break.xlsx", 8,
        sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED, true));
    poll_until(&mut [&mut host, &mut guest], 6000, "minimum member joins", |_| joining.is_finished());
    let (_stream,_session,welcome) = joining.join().unwrap();
    assert_eq!(welcome["t"],"Welcome","{welcome}");
    assert!(host.net.as_ref().unwrap().supports_paste_arrays_links());
    // Gen12 no longer negotiates. Keep the refusal path under an explicit
    // historical roster fixture after the real minimum-generation handshake above.
    host.net
        .as_ref()
        .unwrap()
        .simulate_retired_reader_for_test(8, sheetcore::sync::PROTOCOL_GEN_PASTE_ARRAYS_LINKS - 1);
    assert!(!host.net.as_ref().unwrap().supports_paste_arrays_links());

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

#[cfg(test)]
mod merge_source_menu {
    use super::{Sheet, SheetApp, Workbook, cell_num, cell_text, connect_room};
    use crate::test_env::TestEnv;
    use eframe::egui::{self, Context, Event, Modifiers, Pos2};
    use sheetcore::xlsx;
    use std::time::{Duration, Instant};

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Case {
        Lookup,
        Split,
        Pay,
    }
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Stage {
        Baseline,
        Changed,
        Reopen,
    }

    fn fill(s: &mut Sheet, rows: &[&[&str]]) {
        for (r, row) in rows.iter().enumerate() {
            for (c, t) in row.iter().enumerate().filter(|(_, t)| !t.is_empty()) {
                let cell = t
                    .parse::<f64>()
                    .map(cell_num)
                    .unwrap_or_else(|_| cell_text(t));
                s.set(r as u32, c as u32, cell);
            }
        }
    }
    fn fixture(c: Case) -> Workbook {
        let mut w = Workbook::new_blank();
        match c {
            Case::Lookup => {
                w.sheets.push(Sheet::new("Source"));
                fill(w.sheet_mut(0), &[&["编号", "部门"], &["1"], &["2"]]);
                fill(w.sheet_mut(1), &[&["编号", "部门"], &["1", "研发"], &["2"]]);
                w.sheet_mut(1).merge_range(1, 1, 2, 1);
            }
            Case::Split => {
                fill(
                    w.sheet_mut(0),
                    &[&["部门", "金额"], &["甲", "1"], &["", "2"], &["乙", "3"]],
                );
                w.sheet_mut(0).merge_range(1, 0, 2, 0);
            }
            Case::Pay => {
                fill(
                    w.sheet_mut(0),
                    &[
                        &[
                            "编号", "姓名", "金额", "类别", "补助", "绩效", "实发", "其他",
                        ],
                        &["1", "甲", "10", "常规", "2", "300", "312", "是"],
                        &["2", "乙", "20", "常规", "3", "400", "423", "否"],
                    ],
                );
            }
        }
        w
    }
    fn row(w: &Workbook, si: usize, r: u32, count: u32) -> String {
        (0..count)
            .map(|c| w.display_cell(si, r, c))
            .collect::<Vec<_>>()
            .join("|")
    }
    fn source(w: &Workbook, c: Case) -> String {
        match c {
            Case::Lookup => format!(
                "merged={} Source.B2/B3={:?}",
                !w.sheet(1).merges.is_empty(),
                [w.display_cell(1, 1, 1), w.display_cell(1, 2, 1)]
            ),
            Case::Split => format!(
                "merged={} A2/A3={:?} amounts={:?}",
                !w.sheet(0).merges.is_empty(),
                [w.display_cell(0, 1, 0), w.display_cell(0, 2, 0)],
                [1, 2, 3].map(|r| w.display_cell(0, r, 1))
            ),
            Case::Pay => row(w, 0, 0, 9),
        }
    }
    fn output(w: &Workbook, c: Case) -> String {
        match c {
            Case::Lookup => format!(
                "target.B2/B3={:?}",
                [w.display_cell(0, 1, 1), w.display_cell(0, 2, 1)]
            ),
            Case::Split => (1..w.sheets.len())
                .map(|si| {
                    let amounts = (1..=3)
                        .map(|r| w.display_cell(si, r, 1))
                        .filter(|v| !v.is_empty())
                        .collect::<Vec<_>>();
                    format!("{}={:?}", w.sheet(si).name, amounts)
                })
                .collect::<Vec<_>>()
                .join(","),
            Case::Pay => (1..w.sheets.len())
                .map(|si| {
                    format!(
                        "{} header={} first={} second={}",
                        w.sheet(si).name,
                        row(w, si, 0, 7),
                        row(w, si, 1, 7),
                        row(w, si, 4, 7)
                    )
                })
                .collect::<Vec<_>>()
                .join(","),
        }
    }
    fn ready(w: &Workbook, c: Case) -> bool {
        match c {
            Case::Lookup => w.display_cell(0, 1, 1) == "研发",
            Case::Split => w.sheets.len() >= 3,
            Case::Pay => w.sheets.len() >= 2,
        }
    }
    fn status(a: &SheetApp) -> String {
        if a.status.contains(['\\', '/', ':']) || a.status.len() > 180 {
            "omitted".into()
        } else {
            a.status.clone()
        }
    }
    type Labels = Vec<(String, Pos2)>;
    struct Client {
        a: Box<SheetApp>,
        ctx: Context,
    }
    impl Client {
        fn init(mut a: Box<SheetApp>) -> Self {
            let ctx = Context::default();
            crate::install_fonts(&ctx);
            crate::ui_kit::apply_theme(&ctx);
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.local_history = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            Self { a, ctx }
        }
        fn frame(&mut self, events: Vec<Event>) -> Labels {
            let mods = events
                .iter()
                .find_map(|e| match e {
                    Event::Key { modifiers, .. } => Some(*modifiers),
                    _ => None,
                })
                .unwrap_or_default();
            let input = egui::RawInput {
                events,
                modifiers: mods,
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(1450., 1050.),
                )),
                ..Default::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            let out = self.ctx.run(input, |ctx| {
                eframe::App::update(&mut *self.a, ctx, &mut frame)
            });
            fn collect(s: &egui::Shape, clip: egui::Rect, to: &mut Labels) {
                match s {
                    egui::Shape::Text(t) => {
                        let p = t.galley.rect.translate(t.pos.to_vec2()).center();
                        if clip.contains(p) {
                            to.push((t.galley.text().to_owned(), p));
                        }
                    }
                    egui::Shape::Vec(v) => {
                        for x in v {
                            collect(x, clip, to)
                        }
                    }
                    _ => {}
                }
            }
            let mut out_text = vec![];
            for c in &out.shapes {
                collect(&c.shape, c.clip_rect, &mut out_text);
            }
            out_text
        }
        fn goto(&mut self, range: &str) {
            self.a.editor.name_buf = range.into();
            self.a.goto_name();
        }
        fn ribbon(&mut self, cmd: &str) {
            self.a.ribbon_action(cmd, &self.ctx);
        }
    }

    // D is the person with an open dialog. P makes the intervening change.
    struct Pair {
        d: Client,
        p: Client,
    }
    impl Pair {
        fn step(&mut self, dialog: bool, ev: Vec<Event>) -> Labels {
            let (actor, other) = if dialog {
                (&mut self.d, &mut self.p)
            } else {
                (&mut self.p, &mut self.d)
            };
            let drawn = actor.frame(ev);
            other.frame(vec![]);
            drawn
        }
        fn pump(&mut self, frames: usize) {
            for _ in 0..frames {
                self.step(true, vec![]);
                std::thread::sleep(Duration::from_millis(12));
            }
        }
        fn stable(&mut self, pred: impl Fn(&SheetApp, &SheetApp) -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(4);
            let mut count = 0;
            while Instant::now() < deadline {
                self.pump(1);
                let (d, p) = (&self.d.a, &self.p.a);
                if [d, p].iter().all(|a| {
                    a.net.as_ref().is_some_and(|n| !n.pending_structure())
                        && a.doc.collab.joined_doc
                }) && pred(d, p)
                {
                    count += 1;
                } else {
                    count = 0;
                }
                if count >= 5 {
                    return true;
                }
            }
            false
        }
        fn click(&mut self, label: &str) {
            self.click_for(true, label)
        }
        fn click_for(&mut self, dialog: bool, label: &str) {
            self.pump(3);
            let labels = self.step(dialog, vec![]);
            let pos = labels
                .iter()
                .rev()
                .find(|(s, _)| s == label)
                .unwrap_or_else(|| {
                    panic!(
                        "button {label} missing, status {} labels={:?}",
                        status(if dialog { &self.d.a } else { &self.p.a }),
                        brief(&labels)
                    )
                })
                .1;
            self.step(dialog, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.step(
                    dialog,
                    vec![
                        Event::PointerMoved(pos),
                        Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Modifiers::NONE,
                        },
                    ],
                );
            }
            self.step(dialog, vec![Event::PointerGone]);
        }
        fn action(&mut self, c: Case) -> (String, String) {
            for _ in 0..80 {
                self.pump(1);
                let labels = self.step(true, vec![]);
                let exact = |t: &str| match c {
                    Case::Lookup => t.starts_with("填写 ") && t.ends_with(" 格"),
                    Case::Split => t.starts_with("拆成 ") && t.ends_with(" 张表"),
                    Case::Pay => t.starts_with("生成 ") && t.ends_with(" 条工资条"),
                };
                if let Some((s, _)) = labels.iter().rev().find(|(s, _)| exact(s)) {
                    return (s.clone(), brief(&labels));
                }
            }
            let labels = self.step(true, vec![]);
            panic!(
                "{c:?} no action status={} labels={}",
                status(&self.d.a),
                brief(&labels)
            );
        }
        fn uncheck_perf(&mut self, shifted: bool) -> String {
            self.click("选择输出列（已选 8/8）");
            let target = if shifted {
                "G · 绩效"
            } else {
                "F · 绩效"
            };
            self.pump(4);
            for _ in 0..6 {
                let labels = self.step(true, vec![]);
                if labels.iter().any(|(s, _)| s == target) {
                    break;
                }
                let pos = labels
                    .iter()
                    .find(|(s, _)| {
                        [
                            "A · 编号",
                            "B · 姓名",
                            "C · 金额",
                            "D · 金额",
                            "D · 类别",
                            "E · 类别",
                            "E · 补助",
                            "F · 补助",
                        ]
                        .contains(&s.as_str())
                    })
                    .unwrap_or_else(|| panic!("no list row {}", brief(&labels)))
                    .1;
                self.step(true, vec![Event::PointerMoved(pos)]);
                self.step(
                    true,
                    vec![
                        Event::PointerMoved(pos),
                        Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: egui::vec2(0., -85.),
                            modifiers: Modifiers::NONE,
                        },
                    ],
                );
                self.pump(10);
            }
            self.click(target);
            self.click("收起列选择（已选 7/8）");
            target.into()
        }
        fn show(&mut self, c: Case, shifted: bool) -> String {
            self.d.goto("A1");
            self.pump(2);
            if !self.step(true, vec![]).iter().any(|(s, _)| {
                matches!(s.as_str(), "多表与重组" | "多表重组")
            }) {
                self.click("数据");
                self.pump(3);
            }
            let controls = self.step(true, vec![]);
            let group = controls
                .iter()
                .find(|(s, _)| matches!(s.as_str(), "多表与重组" | "多表重组"))
                .expect("data tools ribbon menu")
                .0
                .clone();
            self.click(&group);
            self.pump(3);
            let controls = self.step(true, vec![]);
            let expected = match c {
                Case::Lookup => "查找录入",
                Case::Split => "按列拆分",
                Case::Pay => "生成工资条",
            };
            let item = controls
                .iter()
                .rev()
                .find(|(s, _)| s.trim_end_matches('…').trim_end_matches('.') == expected)
                .expect("entry in data tools popup")
                .0
                .clone();
            self.click(&item);
            println!("qvonline9menu: menu clicks 数据 -> {group} -> {item}");
            self.pump(6);
            assert!(self.d.a.dialogs.data.wps_data_dialog.is_some());
            let mut excluded = String::new();
            if c == Case::Pay {
                self.action(c);
                excluded = self.uncheck_perf(shifted);
            }
            let (action, notes) = self.action(c);
            format!("button={action:?} unchecked={excluded:?} {notes}")
        }
        fn intervene(&mut self, c: Case) -> bool {
            if c == Case::Lookup {
                self.p.a.activate_sheet_tab(1);
                self.pump(2);
            }
            self.p.goto(match c {
                Case::Lookup => "B2:B3",
                Case::Split => "A2:A3",
                Case::Pay => "C1",
            });
            self.pump(3);
            self.p.ribbon(if c == Case::Pay {
                "InsertColumn"
            } else {
                "UnmergeCells"
            });
            self.stable(|d, p| {
                [d, p].iter().all(|a| match c {
                    Case::Lookup => a.wb.sheet(1).merges.is_empty(),
                    Case::Split => a.wb.sheet(0).merges.is_empty(),
                    Case::Pay => {
                        a.wb.display_cell(0, 0, 6) == "绩效"
                            && a.wb.display_cell(0, 0, 2).is_empty()
                    }
                })
            })
        }
    }
    fn brief(v: &Labels) -> String {
        v.iter()
            .map(|(s, _)| s.as_str())
            .filter(|s| {
                s.len() < 166
                    && [
                        "填写 ",
                        "拆成 ",
                        "生成 ",
                        "已排除",
                        "已选 ",
                        "绩效",
                        "补助",
                        "· 编号",
                        "· 姓名",
                        "· 金额",
                        "· 类别",
                        "请先",
                        "无法",
                        "失败",
                        "不支持",
                        "正在",
                        "先选择",
                        "不能",
                        "请选择",
                        "请勾选",
                        "没有可",
                        "共 ",
                        "已匹配",
                    ]
                    .iter()
                    .any(|key| s.contains(key))
            })
            .filter(|s| !s.contains('\\'))
            .collect::<Vec<_>>()
            .join(";")
    }
    fn exercise(c: Case, dialog_host: bool, stage: Stage) {
        let env = TestEnv::new("qvonline9menu");
        let _display_guard = env.chinese_controls();
        env.sc("SC_AUTO_SHARE", "0");
        assert!(!sheetcore::office_compat::enabled());
        for k in ["TEMP", "TMP", "LOCALAPPDATA"] {
            assert!(std::path::PathBuf::from(std::env::var_os(k).unwrap()).starts_with(env.root()));
        }
        let path = env.path("local-test.xlsx");
        xlsx::save_atomic(&path, &fixture(c)).unwrap();
        let seed = xlsx::load(&path).unwrap();
        let baseline = source(&seed, c);
        let (h, g, _) = connect_room(seed, "local-test.xlsx", Some(path.clone()));
        let (d, p) = if dialog_host { (h, g) } else { (g, h) };
        let mut pair = Pair {
            d: Client::init(d),
            p: Client::init(p),
        };
        let tag = format!(
            "{c:?} dialog={} stage={stage:?}",
            if dialog_host { "host" } else { "guest" }
        );
        assert_eq!(source(&pair.d.a.wb, c), baseline);
        assert_eq!(source(&pair.p.a.wb, c), baseline);
        println!("qvonline9menu: {tag} initial_both={baseline}");
        pair.pump(5);
        let before = pair.show(c, false);
        assert!(before.contains(if c == Case::Lookup {
            "填写 2 格"
        } else {
            "拆成 2 张表"
        }));
        println!("qvonline9menu: {tag} first_preview {before}");
        let delivered = if stage == Stage::Baseline {
            pair.pump(6);
            true
        } else {
            pair.intervene(c)
        };
        let after = source(&pair.d.a.wb, c);
        let open = pair.d.a.dialogs.data.wps_data_dialog.is_some();
        println!(
            "qvonline9menu: {tag} delivered={delivered} open={open} D={after} P={} peer_status={:?}",
            source(&pair.p.a.wb, c),
            status(&pair.p.a)
        );
        assert!(delivered && open);
        assert_eq!(after, source(&pair.p.a.wb, c));
        if stage == Stage::Reopen {
            pair.click("取消");
            pair.pump(2);
            assert!(pair.d.a.dialogs.data.wps_data_dialog.is_none());
            let renewed = pair.show(c, true);
            println!("qvonline9menu: {tag} new_preview {renewed}");
        }
        pair.pump(5);
        let (button, notes) = pair.action(c);
        println!("qvonline9menu: {tag} click={button:?} {notes}");
        let merged = stage == Stage::Baseline;
        assert_eq!(
            button.as_str(),
            match (c, merged) {
                (Case::Lookup, true) => "填写 2 格",
                (Case::Lookup, false) => "填写 1 格",
                (Case::Split, true) => "拆成 2 张表",
                (Case::Split, false) => "拆成 3 张表",
                _ => unreachable!(),
            }
        );
        pair.click(&button);
        let synced = pair.stable(|d, p| {
            d.dialogs.data.wps_data_dialog.is_none()
                && ready(&d.wb, c)
                && ready(&p.wb, c)
                && output(&d.wb, c) == output(&p.wb, c)
        });
        println!(
            "qvonline9menu: {tag} both_joined_equal={synced} D={} P={} D_status={:?}",
            output(&pair.d.a.wb, c),
            output(&pair.p.a.wb, c),
            status(&pair.d.a)
        );
        assert!(synced);
        let host = if dialog_host {
            &mut pair.d.a
        } else {
            &mut pair.p.a
        };
        assert_eq!(host.wb.path.as_deref(), Some(path.as_path()));
        host.save(false);
        let started = host.has_pending_save();
        let ended = pair.stable(|d, p| !d.has_pending_save() && !p.has_pending_save());
        let host = if dialog_host { &pair.d.a } else { &pair.p.a };
        let saved = xlsx::load(&path).unwrap();
        println!(
            "qvonline9menu: {tag} started={started} settled={ended} host_status={:?} source={} reopened={}",
            status(host),
            source(&saved, c),
            output(&saved, c)
        );
        assert!(started && ended);
        assert_eq!(source(&saved, c), after);
        assert_eq!(output(&saved, c), output(&host.wb, c));
        for w in [&pair.d.a.wb, &pair.p.a.wb, &saved] {
            check_results(w, c, merged);
        }
    }

    fn check_results(w: &Workbook, c: Case, merged: bool) {
        use sheetcore::Value;
        if c == Case::Lookup {
            assert_eq!(w.sheet(0).value(1, 1), Value::text("研发"));
            assert_eq!(
                w.sheet(0).value(2, 1),
                if merged {
                    Value::text("研发")
                } else {
                    Value::Empty
                }
            );
            assert_eq!(!w.sheet(1).merges.is_empty(), merged);
        } else {
            assert_eq!(!w.sheet(0).merges.is_empty(), merged);
            assert_eq!(w.sheets.len(), if merged { 3 } else { 4 });
            let amount = |name: &str, row: u32| {
                w.sheets
                    .iter()
                    .find(|s| s.name == name)
                    .unwrap()
                    .value(row, 1)
            };
            assert_eq!(amount("甲", 1), Value::Number(1.));
            assert_eq!(amount("乙", 1), Value::Number(3.));
            if merged {
                assert_eq!(amount("甲", 2), Value::Number(2.));
            } else {
                assert_eq!(amount("甲", 2), Value::Empty);
                assert_eq!(amount("空白", 1), Value::Number(2.));
            }
        }
    }
    fn matrix(c: Case) {
        for dialog_host in [false, true] {
            for stage in [Stage::Baseline, Stage::Changed, Stage::Reopen] {
                exercise(c, dialog_host, stage);
            }
        }
    }
    #[test]
    fn lookup_after_peer_unmerge_uses_one_current_cell() {
        matrix(Case::Lookup)
    }
    #[test]
    fn split_after_peer_unmerge_moves_two_to_blank_group() {
        matrix(Case::Split)
    }
}

#[cfg(test)]
mod pending_dialog_tests {
    use super::{Sheet, SheetApp, Workbook, cell_num, cell_text, connect_room};
    use crate::test_env::TestEnv;
    use eframe::egui::{self, Context, Event, Key, Modifiers, Pos2};
    use sheetcore::{
        cf::{CfBlock, CfKind, CfOp, CfRule, Dxf},
        xlsx,
    };
    use std::time::{Duration, Instant};

    #[derive(Debug, Copy, Clone, PartialEq)]
    enum Case {
        Rich,
        Cf,
        Rename,
    }

    fn fixture(case: Case) -> Workbook {
        let mut w = Workbook::new_blank();
        match case {
            Case::Rich => {
                w.sheet_mut(0).set(0, 1, cell_text("旧正文"));
            }
            Case::Cf => {
                let sh = w.sheet_mut(0);
                for col in 0u32..2 {
                    sh.set(0, col, cell_num(22.0));
                    sh.cf.dxfs.push(Dxf {
                        bold: col == 0,
                        italic: col == 1,
                        ..Default::default()
                    });
                    sh.cf.blocks.push(CfBlock {
                        ranges: vec![(0, col, 3, col)],
                        rules: vec![CfRule {
                            priority: col + 1,
                            stop: false,
                            kind: CfKind::CellIs {
                                op: CfOp::Greater,
                                a: (10 + col).to_string(),
                                b: String::new(),
                                dxf: col as usize,
                            },
                        }],
                        pivot: false,
                    });
                }
                sh.cf_dirty = true;
            }
            Case::Rename => {
                w.sheets[0].name = "甲".into();
                w.sheets.push(Sheet::new("乙"));
                w.sheet_mut(0).set(0, 0, cell_text("A"));
                w.sheet_mut(1).set(0, 0, cell_text("B"));
            }
        }
        w
    }
    fn state(w: &Workbook, case: Case) -> String {
        let sh = w.sheet(0);
        match case {
            Case::Rich => format!(
                "B1={} bold={}",
                w.display_cell(0, 0, 1),
                sh.rich
                    .get(&(0, 1))
                    .is_some_and(|runs| runs.iter().any(|r| r.bold))
            ),
            Case::Cf => sh
                .cf
                .blocks
                .iter()
                .flat_map(|block| {
                    block.rules.iter().map(|r| {
                        let range = crate::data_dialogs_ui::format_cf_union_ranges(&block.ranges);
                        match &r.kind {
                            CfKind::CellIs {
                                op: CfOp::Greater,
                                a,
                                ..
                            } => format!("{range}>{a}"),
                            _ => format!("{range} other"),
                        }
                    })
                })
                .collect::<Vec<_>>()
                .join(","),
            Case::Rename => w
                .sheets
                .iter()
                .enumerate()
                .map(|(i, s)| format!("{}({})", s.name, w.display_cell(i, 0, 0)))
                .collect::<Vec<_>>()
                .join(","),
        }
    }
    fn draft(a: &SheetApp, case: Case) -> Option<String> {
        let d = &a.dialogs.cell_sheet;
        match case {
            Case::Rich => d.rich_dlg.as_ref().map(|st| {
                format!(
                    "{} bold={}",
                    sheetcore::richtext::runs_text(&st.runs),
                    st.runs.iter().any(|r| r.bold)
                )
            }),
            Case::Cf => d
                .cf_rule_dlg
                .as_ref()
                .map(|st| format!("{:?} {}>{}", st.edit_target, st.sqref, st.v1)),
            Case::Rename => d
                .rename_sheet
                .as_ref()
                .map(|(id, n)| {
                    let i = a.wb.sheets.iter().position(|s| s.identity == *id).unwrap();
                    format!("index {i} name {n}")
                }),
        }
    }
    fn status(a: &SheetApp) -> String {
        if a.status.contains(['\\', '/', ':']) || a.status.len() > 180 {
            "omitted".into()
        } else {
            a.status.clone()
        }
    }
    type Labels = Vec<(String, Pos2)>;
    struct Client {
        a: Box<SheetApp>,
        ctx: Context,
    }
    impl Client {
        fn init(mut a: Box<SheetApp>) -> Self {
            a.app.prefs.name_onboarded = true;
            a.app.prefs.lang = crate::i18n::AppLang::ZhCn as u8;
            crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
            let ctx = Context::default();
            crate::install_fonts(&ctx);
            crate::ui_kit::apply_theme(&ctx);
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.local_history = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            Self { a, ctx }
        }
        fn frame(&mut self, events: Vec<Event>) -> Labels {
            let mods = events
                .iter()
                .find_map(|e| match e {
                    Event::Key { modifiers, .. } => Some(*modifiers),
                    _ => None,
                })
                .unwrap_or_default();
            let input = egui::RawInput {
                events,
                modifiers: mods,
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(1450., 960.),
                )),
                ..Default::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            let out = self.ctx.run(input, |ctx| {
                eframe::App::update(&mut *self.a, ctx, &mut frame)
            });
            fn collect(s: &egui::Shape, clip: egui::Rect, to: &mut Labels) {
                match s {
                    egui::Shape::Text(t) => {
                        let p = t.galley.rect.translate(t.pos.to_vec2()).center();
                        if clip.contains(p) {
                            to.push((t.galley.text().to_owned(), p));
                        }
                    }
                    egui::Shape::Vec(v) => {
                        for x in v {
                            collect(x, clip, to)
                        }
                    }
                    _ => {}
                }
            }
            let mut out_text = vec![];
            for c in &out.shapes {
                collect(&c.shape, c.clip_rect, &mut out_text);
            }
            out_text
        }
        fn goto(&mut self, range: &str) {
            self.a.editor.name_buf = range.into();
            self.a.goto_name();
        }
        fn ribbon(&mut self, cmd: &str) {
            self.a.ribbon_action(cmd, &self.ctx);
        }
    }

    // D is the person with an open dialog. P makes the intervening change.
    struct Pair {
        d: Client,
        p: Client,
    }
    impl Pair {
        fn step(&mut self, dialog: bool, ev: Vec<Event>) -> Labels {
            let (actor, other) = if dialog {
                (&mut self.d, &mut self.p)
            } else {
                (&mut self.p, &mut self.d)
            };
            let drawn = actor.frame(ev);
            other.frame(vec![]);
            drawn
        }
        fn pump(&mut self, frames: usize) {
            for _ in 0..frames {
                self.step(true, vec![]);
                std::thread::sleep(Duration::from_millis(12));
            }
        }
        fn stable(&mut self, pred: impl Fn(&SheetApp, &SheetApp) -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(4);
            let mut count = 0;
            while Instant::now() < deadline {
                self.pump(1);
                let (d, p) = (&self.d.a, &self.p.a);
                if [d, p].iter().all(|a| {
                    a.net.as_ref().is_some_and(|n| !n.pending_structure())
                        && a.doc.collab.joined_doc
                }) && pred(d, p)
                {
                    count += 1;
                } else {
                    count = 0;
                }
                if count >= 5 {
                    return true;
                }
            }
            false
        }
        fn click(&mut self, label: &str) {
            self.click_for(true, label)
        }
        fn click_for(&mut self, dialog: bool, label: &str) {
            self.pump(3);
            let labels = self.step(dialog, vec![]);
            let pos = labels
                .iter()
                .rev()
                .find(|(s, _)| s == label)
                .unwrap_or_else(|| {
                    panic!(
                        "button {label} missing, status {}",
                        status(if dialog { &self.d.a } else { &self.p.a })
                    )
                })
                .1;
            self.step(dialog, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.step(
                    dialog,
                    vec![
                        Event::PointerMoved(pos),
                        Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Modifiers::NONE,
                        },
                    ],
                );
            }
            self.step(dialog, vec![Event::PointerGone]);
        }
        fn key(&mut self, dialog: bool, key: Key, mods: Modifiers) {
            for pressed in [true, false] {
                self.step(
                    dialog,
                    vec![Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: if pressed { mods } else { Modifiers::NONE },
                    }],
                );
            }
        }
        fn replace_focus(&mut self, value: &str) {
            self.pump(3);
            self.key(true, Key::A, Modifiers::CTRL | Modifiers::COMMAND);
            self.step(true, vec![Event::Text(value.into())]);
            self.pump(2);
        }
        fn prepare(&mut self, case: Case) {
            self.pump(4);
            match case {
                Case::Rich => {
                    self.d.goto("B1");
                    self.pump(1);
                    self.d.ribbon("RichText");
                    self.pump(3);
                    assert_eq!(draft(&self.d.a, case).as_deref(), Some("旧正文 bold=false"));
                }
                Case::Cf => {
                    self.d.goto("A1");
                    self.d.ribbon("CFManager");
                    self.click("编辑");
                    self.replace_focus("77");
                    let st = self
                        .d
                        .a
                        .dialogs
                        .cell_sheet
                        .cf_rule_dlg
                        .as_ref()
                        .expect("rule editor");
                    assert_eq!(st.edit_target, Some((0, 0)));
                    assert_eq!(st.v1, "77");
                }
                Case::Rename => {
                    self.d.a.activate_sheet_tab(1);
                    self.pump(2);
                    self.d.ribbon("RenameCurrentSheet");
                    self.replace_focus("丙");
                    assert_eq!(draft(&self.d.a, case).as_deref(), Some("index 1 name 丙"));
                }
            }
        }
        fn intervene(&mut self, case: Case) -> bool {
            match case {
                Case::Rich => {
                    self.p.goto("B1");
                    self.pump(2);
                    self.step(false, vec![Event::Text("新正文".into())]);
                    self.pump(5);
                    self.key(false, Key::Enter, Modifiers::NONE);
                }
                Case::Cf => {
                    self.p.goto("A1:A4");
                    self.pump(2);
                    self.p.ribbon("CfClearSel");
                }
                Case::Rename => {
                    self.p.a.activate_sheet_tab(1);
                    self.pump(2);
                    self.p.ribbon("MoveCurrentSheet");
                    self.click_for(false, "移到「乙」之前");
                    self.click_for(false, "移到「甲」之前");
                    self.click_for(false, "确定");
                }
            }
            self.stable(|d, p| {
                [d, p].iter().all(|a| match case {
                    Case::Rich => a.wb.display_cell(0, 0, 1) == "新正文",
                    Case::Cf => {
                        a.wb.sheet(0).cf.blocks.len() == 1
                            && a.wb.sheet(0).cf.blocks[0].ranges == [(0, 1, 3, 1)]
                    }
                    Case::Rename => a.wb.sheet(0).name == "乙" && a.wb.sheet(1).name == "甲",
                })
            })
        }
    }
    struct Language(crate::i18n::AppLang);
    impl Drop for Language {
        fn drop(&mut self) {
            crate::i18n::set_current_lang(self.0);
        }
    }

    fn exercise(case: Case, dialog_host: bool, changed: bool, confirm: bool) {
        let env = TestEnv::new("peer-dialog-target");
        let _lang = Language(crate::i18n::current_lang());
        env.sc("SC_AUTO_SHARE", "0");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let path = env.path("dialog.xlsx");
        xlsx::save_atomic(&path, &fixture(case)).unwrap();
        let seed = xlsx::load(&path).unwrap();
        let (h, g, _) = connect_room(seed, "dialog.xlsx", Some(path.clone()));
        let (d, p) = if dialog_host { (h, g) } else { (g, h) };
        let mut pair = Pair {
            d: Client::init(d),
            p: Client::init(p),
        };
        pair.prepare(case);
        if changed {
            assert!(pair.intervene(case));
        }
        assert!(pair.p.a.editing.is_none());
        assert_eq!(state(&pair.d.a.wb, case), state(&pair.p.a.wb, case));
        if case == Case::Rich {
            pair.click("加粗");
            assert_eq!(draft(&pair.d.a, case).as_deref(), Some("旧正文 bold=true"));
        }
        let before = draft(&pair.d.a, case).expect("pending draft");
        let history = pair.d.a.undo.depth();
        pair.click(if confirm { "确定" } else { "取消" });
        let expected = match (case, changed, confirm) {
            (Case::Rename, false, true) => "甲(A),丙(B)",
            (Case::Rename, true, true) => "丙(B),甲(A)",
            (Case::Rename, true, false) => "乙(B),甲(A)",
            (Case::Cf, false, true) => "A1:A4>77,B1:B4>11",
            (Case::Cf, true, _) => "B1:B4>11",
            (Case::Rich, false, true) => "B1=旧正文 bold=true",
            (Case::Rich, true, _) => "B1=新正文 bold=false",
            _ => unreachable!(),
        };
        pair.pump(6);
        assert!(
            pair.stable(|d, p| [d, p].iter().all(|a| state(&a.wb, case) == expected)),
            "host_dialog={dialog_host} {case:?} {} vs {} want {expected}",
            state(&pair.d.a.wb, case),
            state(&pair.p.a.wb, case)
        );
        if changed && confirm && case != Case::Rename {
            let saved = draft(&pair.d.a, case).expect("retain the rejected draft for correction");
            if case == Case::Cf {
                assert!(saved.contains("A1:A4>77"));
            } else {
                assert_eq!(saved, before);
            }
            assert_eq!(pair.d.a.undo.depth(), history);
            pair.click("取消");
        }
        assert!(draft(&pair.d.a, case).is_none());
        let host = if dialog_host {
            &mut pair.d.a
        } else {
            &mut pair.p.a
        };
        assert_eq!(host.wb.path.as_deref(), Some(path.as_path()));
        host.save(false);
        assert!(host.has_pending_save());
        assert!(pair.stable(|d, p| !d.has_pending_save() && !p.has_pending_save()));
        assert_eq!(state(&xlsx::load(&path).unwrap(), case), expected);
        pair.d.a.leave_session();
        pair.p.a.leave_session();
    }

    fn matrix(case: Case) {
        for dialog_host in [false, true] {
            for (changed, confirm) in [(false, true), (true, false), (true, true)] {
                exercise(case, dialog_host, changed, confirm);
            }
        }
    }

    #[test]
    fn rename_after_peer_reorder_targets_the_original_sheet() {
        matrix(Case::Rename);
    }

    fn edge_pair(env: &TestEnv, wb: Workbook) -> Pair {
        env.sc("SC_AUTO_SHARE", "0");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let path = env.path("targets.xlsx");
        xlsx::save_atomic(&path, &wb).unwrap();
        let (host, guest, _) = connect_room(xlsx::load(&path).unwrap(), "targets.xlsx", Some(path));
        let mut pair = Pair { d: Client::init(guest), p: Client::init(host) };
        pair.pump(5);
        pair
    }

    #[test]
    fn session_edge_note_resolve_follows_a_moved_sheet_and_rejects_a_replaced_root() {
        let env = TestEnv::new("note-live-target");
        let _lang = Language(crate::i18n::current_lang());
        let mut pair = edge_pair(&env, fixture(Case::Rename));
        let key = sheetcore::CellRef::new(0, 0);
        for (si, body) in [(0, "first"), (1, "other")] {
            assert!(pair.p.a.set_comment_cell(si, 0, 0, body, None, true).unwrap());
        }
        assert!(pair.stable(|d, p| [d, p].iter().all(|a| {
            a.wb.sheets.iter().all(|s| s.threads.contains_key(&key))
        })));
        pair.d.a.open_note_editor(Some(&pair.d.ctx));
        pair.replace_focus("draft");
        let draft = |app: &SheetApp| app.dialogs.note.note_edit.as_ref().map(|v| v.2.clone());
        assert_eq!(draft(&pair.d.a).as_deref(), Some("draft"));
        assert!(pair.intervene(Case::Rename));
        pair.click("标记已解决");
        pair.pump(5);
        let resolved = |a: &SheetApp| [0, 1].map(|si| a.wb.sheet(si).threads[&key].resolved);
        assert_eq!(resolved(&pair.d.a), [false, true], "only the original sheet 甲 may change");
        assert!(pair.stable(|_, p| resolved(p) == [false, true]));
        assert_eq!(draft(&pair.d.a).as_deref(), Some("draft"));
        pair.click("重新打开");
        assert!(pair.stable(|d, p| [d, p].iter().all(|a| resolved(a) == [false, false])));
        assert!(pair.p.a.set_comment_cell(1, 0, 0, "replacement", None, true).unwrap());
        assert!(pair.stable(|d, _| d.wb.sheet(1).threads[&key].entries[0].text == "replacement"));
        let depth = pair.d.a.undo.depth();
        pair.click("标记已解决");
        pair.pump(6);
        assert_eq!(pair.d.a.undo.depth(), depth);
        assert_eq!(draft(&pair.d.a).as_deref(), Some("draft"));
        for a in [&pair.d.a, &pair.p.a] {
            assert_eq!(resolved(a), [false, false]);
            assert_eq!(a.wb.sheet(1).threads[&key].entries[0].text, "replacement");
        }
        pair.d.a.leave_session();
        pair.p.a.leave_session();
    }

    #[test]
    fn session_edge_deleted_sheet_keeps_the_note_draft_until_cancel() {
        let env = TestEnv::new("note-removed-target");
        let _lang = Language(crate::i18n::current_lang());
        let mut pair = edge_pair(&env, fixture(Case::Rename));
        pair.d.a.activate_sheet_tab(1);
        pair.pump(2);
        pair.d.a.open_note_editor(Some(&pair.d.ctx));
        pair.replace_focus("still needed");
        let held = || Some((0, 0, String::from("still needed")));
        assert_eq!(pair.d.a.dialogs.note.note_edit, held());
        pair.p.a.delete_sheet(1);
        pair.p.a.confirm_delete_sheet();
        assert!(pair.stable(|d, p| [d, p].iter().all(|a| a.wb.sheets.len() == 1)));
        assert_eq!(pair.d.a.dialogs.note.note_edit, held());
        let depth = pair.d.a.undo.depth();
        pair.key(true, Key::Enter, Modifiers::CTRL | Modifiers::COMMAND);
        pair.pump(4);
        assert_eq!(pair.d.a.dialogs.note.note_edit, held());
        assert_eq!(pair.d.a.undo.depth(), depth);
        assert!([&pair.d.a, &pair.p.a].iter().all(|a| a.wb.sheet(0).notes.is_empty()));
        pair.key(true, Key::Escape, Modifiers::NONE);
        assert!(pair.d.a.dialogs.note.note_edit.is_none());
        pair.d.a.leave_session();
        pair.p.a.leave_session();
    }

    #[test]
    fn session_edge_f5_history_keeps_identity_until_the_user_types() {
        let env = TestEnv::new("goto-live-target");
        let _lang = Language(crate::i18n::current_lang());
        for action in ["default", "quick", "typed", "removed"] {
            let mut wb = fixture(Case::Rename);
            wb.sheets.push(Sheet::new("临时"));
            wb.sheet_mut(2).set(0, 0, cell_text("C"));
            let mut pair = edge_pair(&env, wb);
            let first = pair.d.a.wb.sheet(0).identity;
            let other = pair.d.a.wb.sheet(1).identity;
            let third = pair.d.a.wb.sheet(2).identity;
            pair.d.a.goto_ref_from_dialog("乙!D4").unwrap();
            if action == "quick" {
                pair.d.a.goto_ref_from_dialog("B2").unwrap();
            }
            pair.key(true, Key::F5, Modifiers::NONE);
            pair.pump(3);
            if action == "quick" {
                pair.click("[历史] 甲!A1");
            }
            let reference = |a: &SheetApp| a.dialogs.cell_sheet.goto_dlg.as_ref().unwrap().target_ref.clone();
            assert_eq!(reference(&pair.d.a), "甲!A1");
            if action == "removed" {
                pair.p.a.delete_sheet(0);
                pair.p.a.confirm_delete_sheet();
                assert!(pair.stable(|d, p| [d, p].iter().all(|a| a.wb.sheets.len() == 2)));
            } else {
                assert!(pair.p.a.set_sheet_name(0, "原甲"));
                assert!(pair.stable(|d, p| [d, p].iter().all(|a| a.wb.sheet(0).name == "原甲")));
            }
            let last = pair.p.a.wb.sheets.len() - 1;
            assert!(pair.p.a.set_sheet_name(last, "甲"));
            assert!(pair.stable(|d, p| [d, p].iter().all(|a| a.wb.sheet(last).name == "甲")));
            if action == "typed" {
                pair.replace_focus("甲!B2");
                assert_eq!(reference(&pair.d.a), "甲!B2");
            }
            let depth = pair.d.a.undo.depth();
            pair.key(true, Key::Enter, Modifiers::NONE);
            pair.pump(2);
            let a = &pair.d.a;
            let expected = match action {
                "typed" => (third, (1, 1)),
                "removed" => (other, (3, 3)),
                _ => (first, (0, 0)),
            };
            assert_eq!((a.wb.sheet(a.sheet_idx).identity, a.sel), expected, "{action}");
            if action == "removed" {
                assert!(a.dialogs.cell_sheet.goto_dlg.as_ref().is_some_and(|st| !st.err.is_empty()));
            } else {
                assert!(a.dialogs.cell_sheet.goto_dlg.is_none());
            }
            assert_eq!(a.undo.depth(), depth);
            pair.d.a.leave_session();
            pair.p.a.leave_session();
        }
    }

    #[test]
    fn editor_does_not_replace_the_next_condition_after_peer_removal() {
        matrix(Case::Cf);
    }

    #[test]
    fn bold_only_draft_cannot_restore_text_replaced_by_a_peer() {
        matrix(Case::Rich);
    }
}

#[test]
fn in_flight_sheet_transfer_keeps_newer_source_content_on_confirm_or_reject() {
    use crate::doc_session::TabSlot;
    let env = crate::test_env::TestEnv::new("cross-tab-move-generation");
    env.sc("SC_AUTO_SHARE", "0");
    for (case, parked, edit, reject) in [
        ("clean", false, "", false),
        ("parked-clean", true, "", false),
        ("committed", false, "commit", false),
        ("draft", false, "draft", false),
        ("parked", true, "commit", false),
        ("rejected", true, "commit", true),
    ] {
        let mut src = Workbook::new_blank();
        src.sheets[0].name = "Ledger".into();
        src.sheet_mut(0).set(0, 0, cell_num(1.));
        src.sheets.push(Sheet::new("Keep"));
        let original_path = env.path(&format!("source-{case}.xlsx"));
        sheetcore::xlsx::save(&original_path, &src).unwrap();
        let mut a = make_app(sheetcore::xlsx::load(&original_path).unwrap(), "Mover");
        assert_eq!(a.wb.path.as_deref(), Some(original_path.as_path()));
        let uid = a.doc_uid;
        let source_tab = a.workspace.active_tab;
        let (mut host, mut guest, _) = connect_room(Workbook::new_blank(), "MoveTarget.xlsx", None);
        a.workspace.tabs.push(TabSlot::Parked(guest.park_current()));
        let target = a.workspace.tabs.len() - 1;
        if reject {
            host.wb.protection = Some(sheetcore::protection::WorkbookProtection {
                lock_structure: true,
                lock_windows: false,
                ..Default::default()
            });
        }
        assert!(
            crate::structural_ops::transfer_sheet_to_workbook(&mut *a, 0, target, false),
            "{}",
            a.status
        );
        assert!(
            matches!(&a.workspace.tabs[target],TabSlot::Parked(d) if d.state.collab.pending_transfer_move.is_some())
        );
        assert_eq!(a.wb.sheets[0].name, "Ledger");
        if !edit.is_empty() {
            a.sel = (0, 0);
            a.sel_end = a.sel;
            a.begin_edit(None);
            a.editing.as_mut().unwrap().buf = "88".into();
            if edit == "commit" {
                assert!(a.commit_edit(None));
            }
        }
        if parked {
            a.switch_tab(target);
            assert_ne!(a.doc_uid, uid);
        }
        poll_until(&mut [&mut host, &mut a], 10000, case, |peers| {
            let x = &peers[1];
            if parked {
                x.doc.collab.pending_transfer_move.is_none()
            } else {
                matches!(&x.workspace.tabs[target],TabSlot::Parked(d)if d.state.collab.pending_transfer_move.is_none())
            }
        });
        let check_target = |w: &Workbook| {
            assert_eq!(w.sheets.len(), if reject { 1 } else { 2 }, "{case}");
            if !reject {
                let moved = w.sheets.iter().find(|s| s.name == "Ledger").unwrap();
                assert_eq!(moved.value(0, 0), Value::Number(1.));
            }
        };
        check_target(&host.wb);
        if !edit.is_empty() && !reject {
            let status = a.status.to_lowercase();
            assert!(
                ["保留", "副本", "复制", "kept", "retained", "copied", "copy"]
                    .iter()
                    .any(|s| status.contains(*s)),
                "a partial move needs a notice, got {status}"
            );
        }
        if parked {
            check_target(&a.wb);
            a.switch_tab(source_tab);
        } else {
            let TabSlot::Parked(d) = &a.workspace.tabs[target] else {
                panic!()
            };
            check_target(&d.core.wb);
        }
        assert_eq!(a.doc_uid, uid);
        if edit == "draft" {
            assert_eq!(a.editing.as_ref().unwrap().buf, "88");
            assert!(a.commit_edit(None));
        }
        a.save(false);
        assert!(a.has_pending_save(), "{case}: {}", a.status);
        poll_until(&mut [&mut host, &mut a], 10000, "save source", |peers| {
            !peers[1].has_pending_save()
        });
        let reopened = sheetcore::xlsx::load(&original_path).unwrap();
        assert!(!a.wb.dirty, "{case}: {}", a.status);
        if edit.is_empty() {
            assert_eq!(reopened.sheets.len(), 1);
            assert_eq!(reopened.sheets[0].name, "Keep");
            assert_eq!(a.wb.sheets.len(), 1);
            assert_eq!(a.wb.sheets[0].name, "Keep");
        } else {
            assert_eq!(reopened.sheets.len(), 2);
            assert_eq!(reopened.sheets[0].name, "Ledger");
            assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(88.));
            assert!(a.editing.is_none());
            assert_eq!(a.wb.sheets.len(), 2, "{case} {}", a.status);
            assert_eq!(a.wb.sheets[0].name, "Ledger");
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(88.));
            let path = env.path(&format!("kept-{case}.xlsx"));
            sheetcore::xlsx::save(&path, &a.wb).unwrap();
            assert_eq!(
                sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
                Value::Number(88.)
            );
            a.do_undo(false);
            assert_eq!(a.wb.sheets.len(), 2);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(1.));
            a.do_undo(true);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(88.));
        }
        if case == "committed" {
            // Undo the destination insert on the client that submitted it.
            // A later redo must still carry the first snapshot, not the new 88.
            a.switch_tab(target);
            assert!(a.apply_undo(false), "{}", a.status);
            poll_until(&mut [&mut host, &mut a], 10000, "undo target", |peers| {
                peers.iter().all(|p| p.wb.sheets.len() == 1)
            });
            assert!(a.apply_undo(true), "{}", a.status);
            poll_until(&mut [&mut host, &mut a], 10000, "redo target", |peers| {
                peers.iter().all(|p| p.wb.sheets.len() == 2)
            });
            check_target(&a.wb);
            check_target(&host.wb);
            a.switch_tab(source_tab);
            assert_eq!(a.doc_uid, uid);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(88.));
        }
    }
}

mod native_room_tests;

#[test]
fn shared_cse_rejects_an_oversized_array_update_before_editing_either_peer() {
    use crate::test_env::FixtureSheets as _;
    let _env = crate::test_env::TestEnv::new("cse-metadata-limit");
    let (mut host, mut guest, _) = connect_room(Workbook::new_blank(), "limits.xlsx", None);
    let prior = (1..=10_000u32)
        .map(|r| (CellRef::new(r, 7), (r, 7, r, 7)))
        .collect::<Vec<_>>();
    for a in [&mut host, &mut guest] {
        let sh = a.wb.fixture_sheet_mut(0);
        sh.arrays = prior.clone();
        sh.set(0, 3, cell_num(100.0));
        sh.set(1, 3, cell_num(200.0));
        a.wb.dirty = false;
    }
    let gen_before = guest.doc_gen;
    guest.sel = (0, 3);
    guest.sel_end = (1, 3);
    let input = "=A1:A2+1";
    guest.editing = Some(EditState {
        buf: input.into(),
        spot: EditSpot::Grid,
        caret: input.len(),
        ..Default::default()
    });
    guest.editor.cse_pending = true;
    assert!(!guest.commit_edit(None), "{}", guest.status);
    assert!(guest.status.contains("单帧限制"), "{}", guest.status);
    assert_eq!(guest.editing.as_ref().unwrap().buf, input);
    assert_eq!(guest.doc_gen, gen_before);
    for a in [&host, &guest] {
        assert_eq!(a.undo.depth(), (0, 0));
        assert!(!a.wb.dirty);
        let sh = a.wb.sheet(0);
        assert_eq!(sh.arrays.len(), prior.len());
        assert_eq!(sh.arrays, prior);
        assert_eq!(sh.value(0, 3), Value::Number(100.0));
        assert_eq!(sh.value(1, 3), Value::Number(200.0));
    }
}

// Full TestEnv loopback acceptance. Adapted from qvonline12mark_peer_equality_b3_tests.rs.txt.
// Controls first. Each matrix stops at first failure. Do not count the other cases as executed.
#[cfg(test)]
mod m308_axis {
    use super::{Sheet, SheetApp, Workbook, cell_num, cell_text, connect_room, make_app};
    use crate::test_env::TestEnv;
    use eframe::egui::{self, Context, Event, Key, Modifiers, Pos2};
    use sheetcore::{
        fixups, formula,
        pivot::Agg,
        pivot_engine::PivotTableModel,
        pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
        xlsx,
    };
    use std::{
        collections::BTreeSet,
        path::Path,
        time::{Duration, Instant},
    };

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Case {
        Merge,
        Pivot,
        Range,
    }
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Actor {
        Guest,
        Host,
        Single,
    }

    fn fixture(c: Case) -> Workbook {
        let mut w = Workbook::new_blank();
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).name = "Data".into();
        w.sheets.push(Sheet::new("Report"));
        for r in 0..13 {
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).set(
                r,
                7,
                cell_num(1001. + r as f64),
            );
        }
        match c {
            Case::Merge => {
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).set(1, 0, cell_num(10.));
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).merge_range(1, 0, 2, 0);
            }
            Case::Range => {
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).set(1, 0, cell_num(10.));
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).set(2, 0, cell_num(20.));
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).set(3, 0, cell_num(100.));
                let mut d1 = cell_num(30.);
                d1.formula = Some("=SUM(A2:A3)".into());
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).set(0, 3, d1);
            }
            Case::Pivot => {
                for si in 0..2 {
                    let s = crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, si);
                    s.set(0, 0, cell_text("Group"));
                    s.set(0, 1, cell_text("Amount"));
                    s.set(1, 0, cell_text("A"));
                    s.set(2, 0, cell_text("B"));
                    s.set(1, 1, cell_num(10.));
                    s.set(2, 1, cell_num(20.));
                }
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 1).set(3, 1, cell_num(30.));
                let spec = PivotSpec2 {
                    source: (0, 0, 2, 1),
                    rows: vec![AxisField::plain(0)],
                    cols: Vec::new(),
                    values: vec![ValueField {
                        col: 1,
                        agg: Agg::Sum,
                        label: None,
                        show_as: ShowAs::Normal,
                        base: None,
                    }],
                    filters: Vec::new(),
                    layout: PivotLayout::default(),
                };
                let mut p = PivotTableModel::new(
                    "ReportPivot".into(),
                    "Data".into(),
                    Some(w.sheets[0].identity),
                    1,
                    (0, 0),
                    spec,
                );
                p.rect = (0, 0, 3, 1);
                p.last_meta.rect = p.rect;
                w.pivots.push(p);
            }
        }
        w
    }
    fn markers(w: &Workbook) -> Vec<u32> {
        (0..13).map(|r| w.display_cell(0, r, 7).parse::<u32>().unwrap()).collect()
    }
    fn state(w: &Workbook, c: Case) -> String {
        match c {
            Case::Merge => format!(
                "merges={} A2range={:?} A2={}",
                w.sheet(0).merges.len(),
                w.sheet(0).merge_at(1, 0),
                w.display_cell(0, 1, 0)
            ),
            Case::Range => format!(
                "A2/3/4/11={:?} D1={:?}:{}",
                [1, 2, 3, 10].map(|r| w.display_cell(0, r, 0)),
                w.sheet(0).formula_of(0, 3),
                w.display_cell(0, 0, 3)
            ),
            Case::Pivot => format!(
                "sourceB1..3={:?} pivots={} source={:?} removed={} ReportB4={}",
                [0, 1, 2].map(|r| w.display_cell(0, r, 1)),
                w.pivots.len(),
                w.pivots.first().map(|p| p.spec.source),
                w.pivots_removed_parts.len(),
                w.display_cell(1, 3, 1)
            ),
        }
    }
    fn xml(path: &Path, c: Case, part: &str) -> String {
        let s =
            String::from_utf8(fixups::read_part_file(path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
        match c {
            Case::Merge => format!("xmlA2:A3={}", s.contains("ref=\"A2:A3\"")),
            Case::Range => {
                format!("xmlD1={}", s.split_once("r=\"D1\"").unwrap().1.split_once("</c>").unwrap().0)
            }
            Case::Pivot => format!("samePivotPart={}", fixups::read_part_file(path, part).is_some()),
        }
    }
    fn short(s: &str) -> bool {
        !s.contains(['\\', '/', ':', '\n', '\r']) && s.len() < 244
    }
    fn status(a: &SheetApp) -> &str {
        if short(&a.status) { &a.status } else { "omitted" }
    }

    struct Client {
        a: Box<SheetApp>,
        ctx: Context,
        time: f64,
        paint: BTreeSet<String>,
    }
    impl Client {
        fn init(mut a: Box<SheetApp>) -> Self {
            let ctx = Context::default();
            crate::install_fonts(&ctx);
            crate::ui_kit::apply_theme(&ctx);
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.local_history = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            Self { a, ctx, time: 0., paint: Default::default() }
        }
        fn frame(&mut self, events: Vec<Event>, mods: Modifiers) {
            self.time += 0.035;
            let input = egui::RawInput {
                events,
                modifiers: mods,
                time: Some(self.time),
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(1450., 1050.))),
                ..Default::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            let out = self.ctx.run(input, |ctx| eframe::App::update(&mut *self.a, ctx, &mut frame));
            let cell = self.a.interaction.last_grid_hit.as_ref().map(|snap| {
                let (cols, rows) = self.a.view_axes();
                let pos = snap.rect.min + snap.header + egui::vec2(cols.pos(3), rows.pos(0))
                    - self.a.doc.view.scroll;
                egui::Rect::from_min_size(pos, egui::vec2(cols.size(3), rows.size(0)))
            });
            fn collect(
                s: &egui::Shape,
                clip: egui::Rect,
                paint: &mut BTreeSet<String>,
                status: &str,
                cell: Option<egui::Rect>,
            ) {
                match s {
                    egui::Shape::Text(t) => {
                        let p = t.galley.rect.translate(t.pos.to_vec2()).center();
                        let txt = t.galley.text().trim();
                        if clip.contains(p)
                            && cell.is_some_and(|r| r.contains(p))
                            && ["30", "130"].contains(&txt)
                        {
                            paint.insert(format!("D1={txt}"));
                        }
                        if clip.contains(p)
                            && short(txt)
                            && !txt.is_empty()
                            && (txt == status
                                || [
                                    "已把",
                                    "已移动",
                                    "已撤销",
                                    "已保存",
                                    "已移除",
                                    "透视表定义",
                                    "丢失",
                                    "等待主持人",
                                    "无法移动",
                                    "无法撤销",
                                    "正在保存",
                                    "正在移动",
                                    "提交移动",
                                    "已同步移动",
                                ]
                                .iter()
                                .any(|v| txt.contains(v)))
                        {
                            paint.insert(txt.to_string());
                        }
                    }
                    egui::Shape::Vec(v) => {
                        for x in v {
                            collect(x, clip, paint, status, cell)
                        }
                    }
                    _ => {}
                }
            }
            for c in &out.shapes {
                collect(&c.shape, c.clip_rect, &mut self.paint, status(&self.a), cell);
            }
        }
        fn row(&self, r: u32, part: f32) -> Pos2 {
            let snap = self.a.interaction.last_grid_hit.as_ref().unwrap();
            assert_eq!(snap.frozen, (0, 0));
            let (_, rows) = self.a.view_axes();
            let pos = egui::pos2(
                snap.rect.min.x + snap.header.x * 0.5,
                snap.rect.min.y + snap.header.y + rows.pos(r) + rows.size(r) * part
                    - self.a.doc.view.scroll.y,
            );
            assert!(snap.rect.contains(pos));
            pos
        }
        fn snapshot(&mut self, c: Case) -> String {
            let paint = std::mem::take(&mut self.paint);
            format!(
                "{} depth={:?} dirty={} status={:?} paint={paint:?}",
                state(&self.a.wb, c),
                self.a.undo.depth(),
                self.a.wb.dirty,
                status(&self.a)
            )
        }
    }
    struct Trial {
        actor: Client,
        peer: Option<Client>,
        guest: bool,
    }
    impl Trial {
        fn host(&self) -> &SheetApp {
            if self.guest { &self.peer.as_ref().unwrap().a } else { &self.actor.a }
        }
        fn step(&mut self, host_key: bool, events: Vec<Event>, mods: Modifiers) {
            if host_key && self.guest {
                self.peer.as_mut().unwrap().frame(events, mods);
                self.actor.frame(vec![], Modifiers::NONE);
            } else {
                self.actor.frame(events, mods);
                if let Some(other) = &mut self.peer {
                    other.frame(vec![], Modifiers::NONE);
                }
            }
        }
        fn idle(&mut self) {
            self.step(false, vec![], Modifiers::NONE);
            std::thread::sleep(Duration::from_millis(12));
        }
        fn stable(&mut self, ids: &[u32]) -> bool {
            let until = Instant::now() + Duration::from_secs(5);
            let mut n = 0;
            while Instant::now() < until {
                self.idle();
                let ready = std::iter::once(&self.actor).chain(self.peer.iter()).all(|x| {
                    let a = &x.a;
                    (if self.peer.is_some() {
                        a.net.as_ref().is_some_and(|net| !net.pending_structure())
                            && a.doc.collab.joined_doc
                            && !a.doc.collab.in_snapshot
                    } else {
                        a.net.is_none()
                    }) && !a.tasks.recalc_pending()
                        && !a.has_pending_save()
                        && markers(&a.wb) == ids
                });
                if ready {
                    n += 1;
                } else {
                    n = 0;
                }
                if n >= 6 {
                    return true;
                }
            }
            false
        }
        fn ptr(&mut self, pos: Pos2, pressed: Option<bool>, mods: Modifiers) {
            let mut ev = vec![Event::PointerMoved(pos)];
            if let Some(pressed) = pressed {
                ev.push(Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: mods,
                });
            }
            self.step(false, ev, mods);
        }
        fn key(&mut self, key: Key) -> bool {
            let mods = Modifiers { ctrl: true, command: true, ..Default::default() };
            let mut saving = false;
            for pressed in [true, false] {
                self.step(
                    key == Key::S,
                    vec![Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: mods }],
                    mods,
                );
                saving |= self.host().has_pending_save();
            }
            saving
        }
        fn stamp(&mut self, tag: &str) {
            let snap = self.actor.a.interaction.last_grid_hit.as_ref().unwrap();
            let (cols, rows) = self.actor.a.view_axes();
            let p = snap.rect.min
                + snap.header
                + egui::vec2(cols.pos(9) + cols.size(9) * 0.5, rows.pos(15) + rows.size(15) * 0.5)
                - self.actor.a.doc.view.scroll;
            assert!(snap.rect.contains(p));
            assert_eq!(self.actor.a.wb.display_cell(0, 15, 9), "");
            self.ptr(p, None, Modifiers::NONE);
            for down in [true, false] {
                self.ptr(p, Some(down), Modifiers::NONE);
            }
            assert_eq!(self.actor.a.sel_rect(), (15, 9, 15, 9));
            self.step(false, vec![Event::Text("2027".into())], Modifiers::NONE);
            for _ in 0..12 {
                self.idle();
            }
            for pressed in [true, false] {
                self.step(
                    false,
                    vec![Event::Key {
                        key: Key::Enter,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    }],
                    Modifiers::NONE,
                );
            }
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                self.idle();
                if std::iter::once(&self.actor)
                    .chain(self.peer.iter())
                    .all(|x| x.a.wb.display_cell(0, 15, 9) == "2027")
                {
                    println!("m308_axis: {tag} typed J16=2027 at {p:?} all endpoints");
                    return;
                }
            }
            panic!("{tag} no J16 marker status={}", status(&self.actor.a));
        }
        fn drag(&mut self, tag: &str, from: u32, n: u32, before: u32) {
            let p = self.actor.row(from, 0.5);
            self.ptr(p, None, Modifiers::NONE);
            self.ptr(p, Some(true), Modifiers::NONE);
            let end = self.actor.row(from + n - 1, 0.5);
            if n > 1 {
                self.ptr(end, None, Modifiers::NONE);
            }
            self.ptr(end, Some(false), Modifiers::NONE);
            for _ in 0..12 {
                self.idle();
            }
            let rect = self.actor.a.sel_rect();
            let start = self.actor.row(from, 0.5);
            let to = self.actor.row(before, 0.25);
            self.ptr(start, None, Modifiers::SHIFT);
            self.ptr(start, Some(true), Modifiers::SHIFT);
            let armed = self.actor.a.interaction.header_move;
            self.ptr(start + (to - start) * 0.45, None, Modifiers::SHIFT);
            let mid = self.actor.a.interaction.header_move;
            self.ptr(to, None, Modifiers::SHIFT);
            self.ptr(to, Some(false), Modifiers::SHIFT);
            println!(
                "m308_axis: {tag} header {p:?}..{end:?} selected={rect:?} shift={start:?} -> {to:?} armed={armed:?} mid={mid:?}"
            );
        }
        fn report(&mut self, tag: &str, c: Case, phase: &str, stable: bool) {
            let a = self.actor.snapshot(c);
            let b = self.peer.as_mut().map(|x| x.snapshot(c)).unwrap_or_else(|| "-".into());
            println!(
                "m308_axis: {tag} {phase} stable={stable} H={:?} actor {a} | peer {b}",
                markers(&self.actor.a.wb)
            );
        }
    }

    fn restored(w: &Workbook, c: Case) {
        let s = w.sheet(0);
        match c {
            Case::Merge => {
                assert_eq!(s.merge_at(1, 0), Some((1, 0, 2, 0)));
                assert_eq!(s.merges.len(), 1);
                assert_eq!(w.display_cell(0, 1, 0), "10");
            }
            Case::Range => {
                assert_eq!(s.formula_of(0, 3), Some("=SUM(A2:A3)"));
                assert_eq!(w.display_cell(0, 0, 3), "30");
                assert_eq!([1, 2, 3].map(|r| w.display_cell(0, r, 0)), ["10", "20", "100"]);
            }
            Case::Pivot => {
                assert_eq!(w.pivots.len(), 1, "report text does not prove the definition survived");
                let p = &w.pivots[0];
                assert_eq!(p.spec.source, (0, 0, 2, 1));
                assert_eq!(p.target_sheet, 1);
                assert_eq!([1, 2].map(|r| w.display_cell(0, r, 1)), ["10", "20"]);
                assert_eq!(w.display_cell(1, 3, 1), "30");
            }
        }
    }

    fn run(c: Case, actor: Actor, whole: bool) {
        let env = TestEnv::new("m308_axis");
        env.sc("SC_AUTO_SHARE", "0");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        assert!(!sheetcore::office_compat::enabled());
        for k in ["TEMP", "TMP", "LOCALAPPDATA"] {
            assert!(std::path::PathBuf::from(std::env::var_os(k).unwrap()).starts_with(env.root()));
        }
        let tag = format!("{c:?} {actor:?} {}", if whole { "whole" } else { "partial" });
        let path = env.path("axis.xlsx");
        xlsx::save_atomic(&path, &fixture(c)).unwrap();
        let orig = std::fs::read(&path).unwrap();
        let seed = xlsx::load(&path).unwrap();
        assert_eq!(seed.path.as_ref(), Some(&path));
        let part =
            if c == Case::Pivot { seed.pivots[0].imported_part.clone().unwrap() } else { String::new() };
        restored(&seed, c);
        let before = markers(&seed);
        let (from, n, drop) = match (c == Case::Pivot, whole) {
            (true, false) => (1, 1, 5),
            (true, true) => (0, 3, 7),
            (false, false) => (2, 1, 11),
            (false, true) => (1, 2, 12),
        };
        let mut moved = before.clone();
        let picked = moved.drain(from..from + n).collect::<Vec<_>>();
        moved.splice(drop - n..drop - n, picked);
        let (driver, peer) = if actor == Actor::Single {
            (make_app(seed, "Solo"), None)
        } else {
            let (h, g, _) = connect_room(seed, "axis.xlsx", Some(path.clone()));
            if actor == Actor::Guest { (g, Some(h)) } else { (h, Some(g)) }
        };
        let mut t = Trial {
            actor: Client::init(driver),
            peer: peer.map(Client::init),
            guest: actor == Actor::Guest,
        };
        let ok = t.stable(&before);
        t.report(&tag, c, &format!("initial {}", xml(&path, c, &part)), ok);
        assert!(ok);
        t.stamp(&tag);
        assert!(t.stable(&before));
        t.drag(&tag, from as u32, n as u32, drop as u32);
        let ok = t.stable(&moved);
        t.report(&tag, c, "move", ok);
        assert!(ok);
        t.key(Key::Z);
        let ok = t.stable(&before);
        t.report(&tag, c, "Ctrl+Z", ok);
        assert!(ok);
        assert_eq!(t.host().wb.path.as_ref(), Some(&path));
        // Give any automatic pivot refresh time before the ordinary save.
        let timeout = Instant::now() + Duration::from_millis(820);
        while Instant::now() < timeout {
            t.idle();
        }
        assert!(t.stable(&before));
        let unchanged_before = std::fs::read(&path).unwrap() == orig;
        let pending = t.key(Key::S);
        let idle = t.stable(&before);
        t.report(&tag, c, &format!("host Ctrl+S preBytesSame={unchanged_before} pending={pending}"), idle);
        assert!(idle);
        let same_path = t.host().wb.path.as_ref() == Some(&path);
        let changed = std::fs::read(&path).unwrap() != orig;
        let mut w = xlsx::load(&path).unwrap();
        let j = w.display_cell(0, 15, 9);
        assert!(unchanged_before && same_path && changed && j == "2027");
        let read = state(&w, c);
        let disk = w.clone(); // 13 rows, assertion only.
        let rows = markers(&w) == before;
        formula::recalc_all_force(&mut w); // Separate reloaded workbook only.
        println!(
            "m308_axis: {tag} samePath={same_path} changed={changed} diskJ16={j} rowsRestored={rows} {} reopened={read} forced={}",
            xml(&path, c, &part),
            state(&w, c)
        );
        assert!(rows);
        // Force the same red assertions on both endpoints and the actual saved workbook.
        // Remember J16 prevents an unchanged pre-move file from being accepted.
        for x in std::iter::once(&t.actor).chain(t.peer.iter()) {
            assert_eq!(x.a.wb.display_cell(0, 15, 9), "2027");
            restored(&x.a.wb, c);
        }
        restored(&disk, c);
        restored(&w, c);
        if c == Case::Range {
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).set(3, 0, cell_num(999.));
            formula::recalc_all_force(&mut w);
            assert_eq!(w.display_cell(0, 0, 3), "30");
        }
        if c == Case::Pivot {
            // Recalculate from the restored definition and fresh source values.
            // A static report retaining the old total cannot pass.
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).set(2, 1, cell_num(37.));
            let model = &w.pivots[0];
            assert_eq!(model.source_sheet, w.sheet(0).name);
            let calc = sheetcore::pivot_engine::compute_table(w.sheet(0), model);
            calc.check_capacity().unwrap();
            assert_eq!(calc.grid.rows.last().and_then(|r| r.last()), Some(&sheetcore::Value::Number(47.)));
        }
        if t.peer.is_some() {
            t.actor.a.leave_session();
        }
        if let Some(mut p) = t.peer.take() {
            p.a.leave_session();
        }
    }
    fn matrix(c: Case) {
        for a in [Actor::Single, Actor::Host, Actor::Guest] {
            for whole in [true, false] {
                run(c, a, whole);
            }
        }
    }
    #[test]
    fn m308_axis_restore_merge() {
        matrix(Case::Merge)
    }
    #[test]
    fn m308_axis_restore_pivot() {
        matrix(Case::Pivot)
    }
    #[test]
    fn m308_axis_restore_range() {
        matrix(Case::Range)
    }
}

// #337. Requires the shared m309_wait_pair helper below, also used by 09-H06-axis.
// It flushes outbound edits as well as consuming the actor's find scan.
fn m309_wait_pair(
    h: &mut SheetApp,
    g: &mut SheetApp,
    label: &str,
    mut ready: impl FnMut(&SheetApp, &SheetApp) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut calm = 0;
    loop {
        for a in [&mut *h, &mut *g] {
            a.drain_collab_outbox_frame();
            a.poll_net();
            a.poll_save();
            a.poll_audit_async();
        }
        let settled = [&*h, &*g].iter().all(|a| {
            a.doc.collab.joined_doc
                && !a.doc.collab.in_snapshot
                && a.net.as_ref().is_some_and(|n| !n.pending_structure())
                && a.doc.collab.outbox.is_empty()
                && !a.has_pending_save()
        });
        if settled && ready(h, g) {
            calm += 1;
        } else {
            calm = 0;
        }
        if calm >= 8 {
            return;
        }
        assert!(Instant::now() < deadline, "{label}: host={} guest={}", h.status, g.status);
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn m309_replace_case(size: u32, cse: bool, compete: bool) {
    let env = crate::test_env::TestEnv::new("m309-replace-atomic");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let mut w = Workbook::new_blank();
    w.path = Some(env.path("report.xlsx"));
    w.sheets.push(Sheet::new("Other"));
    crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).set(
        0,
        0,
        Cell { formula: Some("=\"old\"".into()), value: Value::text("old") },
    );
    if cse {
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0)
            .arrays
            .push((CellRef::new(0, 0), (0, 0, 0, 0)));
    }
    for r in 0..size {
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 1).set(r, 0, cell_text("old"));
    }
    let (mut host, mut guest, _) = connect_room(w, "report.xlsx", None);
    let check_block = |a: &SheetApp, s: &str| {
        let target = Value::text(s);
        assert_eq!(a.wb.sheets.len(), 2);
        for r in 0..size {
            assert_eq!(a.wb.sheet(1).value(r, 0), target, "Other!A{}", r + 1);
        }
    };
    for a in [&*host, &*guest] {
        check_block(a, "old");
        assert_eq!(a.wb.sheet(0).arrays.len(), cse as usize);
    }
    host.find.open = true;
    host.find.tab = 1;
    host.find.scope = 1;
    host.find.find = "old".into();
    host.find.replace = "new".into();
    host.find.whole_cell = true;
    host.find.in_formula = false;
    host.find.use_wildcards = false;
    host.find.replace_formula_results = true;
    host.replace_all();
    let mut confirmed = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    while host.find_jobs.find_scan.is_some() {
        if let Some(scan) = host.find_jobs.find_scan.as_mut() {
            if let Some((hits, impact)) = scan.formula_review() {
                assert_eq!((hits, impact.count), (size as usize + 1, 1));
                confirmed = true;
                scan.confirm_formula_review();
            }
        }
        host.poll_find_scan();
        for a in [&mut *host, &mut *guest] {
            a.drain_collab_outbox_frame();
            a.poll_net();
        }
        assert!(Instant::now() < deadline, "replace pending: {}", host.status);
        std::thread::sleep(Duration::from_millis(4));
    }
    m309_wait_pair(&mut host, &mut guest, "replacement reaches both peers", |h, g| {
        [h, g].iter().all(|a| {
            a.wb.sheet(1).value(size - 1, 0) == Value::text("new")
                && a.wb.sheet(0).value(0, 0) == Value::text("new")
                && a.wb.sheet(0).arrays.is_empty()
        })
    });
    assert!(confirmed, "formula-to-literal preview must have been accepted");
    for a in [&*host, &*guest] {
        check_block(a, "new");
    }
    assert_eq!(host.undo.depth(), (1, 0));
    if compete {
        guest.sel = (0, 0);
        guest.sel_end = guest.sel;
        guest.begin_edit(Some("other".into()));
        assert!(guest.commit_edit(None));
        m309_wait_pair(&mut host, &mut guest, "first sheet conflict", |h, g| {
            [h, g].iter().all(|a| a.wb.sheet(0).value(0, 0) == Value::text("other"))
        });
    }
    let stamp = |a: &SheetApp| (a.doc_gen, a.undo.depth(), a.wb.dirty, a.undo.top_undo_id());
    let before = [stamp(&host), stamp(&guest)];
    let ok = host.apply_undo(false);
    let reject = cse && compete;
    // apply_undo also returns false for an allowed partial skip of a normal cell.
    assert_eq!(ok, !compete, "{}", host.status);
    m309_wait_pair(&mut host, &mut guest, "undo drained", |_, g| {
        reject || g.wb.sheet(1).value(size - 1, 0) == Value::text("old")
    });
    for a in [&*host, &*guest] {
        check_block(a, if reject { "new" } else { "old" });
        let s = a.wb.sheet(0);
        assert_eq!(s.value(0, 0), Value::text(if compete { "other" } else { "old" }));
        assert_eq!(s.arrays.len(), (cse && !compete) as usize);
        assert_eq!(s.formula_of(0, 0).is_some(), !compete);
    }
    if reject {
        assert_eq!([stamp(&host), stamp(&guest)], before);
        assert_eq!(host.undo.depth(), (1, 0));
    } else {
        assert_eq!(host.undo.depth(), (0, 1));
    }
    guest.leave_session();
    host.leave_session();
}

#[test]
fn m309_replace_cow_refusal_does_not_revert_an_extra_sheet() {
    let t = sheetcore::undo::COW_BATCH_THRESHOLD as u32;
    // +1 on the first sheet. The last two sizes enter the CoW path; e-2/e-1 straddle async staging.
    let e = crate::find_navigation::ASYNC_REPLACE_THRESHOLD as u32;
    for n in [4, e - 2, e - 1, t - 1, t, t + 6] {
        m309_replace_case(n, true, true);
    }
}

#[test]
fn m309_replace_allows_plain_skips_and_clean_array_undo() {
    let t = sheetcore::undo::COW_BATCH_THRESHOLD as u32;
    m309_replace_case(t, true, false);
    m309_replace_case(t, false, true);
}

// #662 and #685. Only synthetic loopback clients. One helper for waiting and state checks.
fn m309_structural_redo(sub: bool, mode: &str) {
    use sheetcore::{sync::SheetMetaKind, xlsx};
    let env = crate::test_env::TestEnv::new("m309-redo-slice");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let name = format!("redo-{sub}-{mode}.xlsx");
    let path = env.path(&name);
    let mut w = Workbook::new_blank();
    let sh = crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0);
    sh.set(0, 0, cell_text("Dept"));
    sh.set(0, 1, cell_text("Amt"));
    for (r, label, n) in [(1, "North", 20.), (2, "North", 15.), (3, "South", 75.), (4, "West", 80.)] {
        sh.set(r, 0, cell_text(label));
        sh.set(r, 1, cell_num(n));
    }
    sh.set(9, 0, cell_text("Last"));
    if !sub && matches!(mode, "old-note" | "same-note") {
        sh.notes.insert(
            CellRef::new(2, 1),
            sheetcore::notes::Note { r: 2, c: 1, text: "first".into(), author: "H".into() },
        );
        sh.notes_dirty = true;
    }
    xlsx::save_atomic(&path, &w).unwrap();
    let (mut h, mut g, port) = connect_room(xlsx::load(&path).unwrap(), &name, Some(path.clone()));
    let before_delete = |w: &Workbook| {
        let s = w.sheet(0);
        if sub {
            s.value(3, 1) == Value::Number(35.) && s.formula_of(3, 1).is_some()
        } else {
            s.value(2, 1) == Value::Number(15.)
        }
    };
    let deleted = |w: &Workbook| w.sheet(0).value(if sub { 3 } else { 2 }, 1) == Value::Number(75.);
    if sub {
        h.subtotal_run_opts("A1:B4", "A", "B", SubFn::Sum, SubtotalOpts::default()).unwrap();
        m309_wait_pair(&mut h, &mut g, "subtotal", |a, b| before_delete(&a.wb) && before_delete(&b.wb));
        if mode == "same-note" {
            assert!(h.set_comment_cell(0, 3, 3, "first", Some("H"), false).unwrap());
            m309_wait_pair(&mut h, &mut g, "prior comment", |a, b| {
                [a, b].iter().all(|p| {
                    p.wb.sheet(0).notes.get(&CellRef::new(3, 3)).is_some_and(|n| n.text == "first")
                })
            });
        }
        h.subtotal_remove("A1:B7").unwrap();
    } else {
        h.structural(Structural::DeleteRows { at: 2, n: 1 });
    }
    m309_wait_pair(&mut h, &mut g, "delete", |a, b| deleted(&a.wb) && deleted(&b.wb));
    h.do_undo(false);
    m309_wait_pair(&mut h, &mut g, "first undo", |a, b| before_delete(&a.wb) && before_delete(&b.wb));
    let expected_depth = if sub { (1 + usize::from(mode == "same-note"), 1) } else { (0, 1) };
    assert_eq!(h.undo.depth(), expected_depth);
    let (row, col) = if mode == "outside" {
        (1, 3)
    } else if sub {
        (3, 3)
    } else {
        (2, 1)
    };
    let amount = if sub { 871. } else { 717. };
    let note_at = |w: &Workbook| w.sheet(0).notes.get(&CellRef::new(row, col)).map(|v| v.text.clone());
    if matches!(mode, "old-note" | "same-note") {
        for a in [&*h, &*g] {
            assert_eq!(note_at(&a.wb).as_deref(), Some("first"));
        }
    }
    match mode {
        "note" | "old-note" | "outside" => {
            assert!(g.set_comment_cell(0, row, col, "important", Some("Guest"), false).unwrap());
        }
        "number" => {
            g.sel = (row, col);
            g.sel_end = g.sel;
            g.begin_edit(Some(if sub { "871".into() } else { "717".into() }));
            assert!(g.commit_edit(None), "{}", g.status);
        }
        "link" => {
            // Same metadata commit as the link dialog. This is an inert local cell location.
            let target = "#Sheet1!A1".to_string();
            let new = sheetcore::hyperlinks::Hyperlink::retarget(None, &target, "Docs".into());
            let sheet = crate::test_env::FixtureSheets::fixture_sheet_mut(&mut g.wb, 0);
            sheet.hyperlinks.insert((row, col), new.clone());
            sheet.hyperlinks_dirty = true;
            let _ = g.commit_meta_tx(
                "插入超链接",
                (0, row, col),
                sheetcore::undo::MetaEdit {
                    sheet: 0,
                    hyperlinks: vec![((row, col), None, Some(new))],
                    ..Default::default()
                },
                sheetcore::tx::RecalcScope::None,
                false,
                vec![(
                    0,
                    SheetMetaKind::Hyperlink { row, col, target: Some(target), tooltip: "Docs".into() },
                )],
            );
        }
        "clean" | "same-note" => {}
        _ => unreachable!(),
    }
    let observed = |w: &Workbook| {
        let s = w.sheet(0);
        match mode {
            "clean" => true,
            "same-note" => {
                if deleted(w) {
                    note_at(w).is_none()
                } else {
                    note_at(w).as_deref() == Some("first")
                }
            }
            "number" => s.value(row, col) == Value::Number(amount),
            "link" => s
                .hyperlinks
                .get(&(row, col))
                .is_some_and(|l| l.location.trim_start_matches('#') == "Sheet1!A1"),
            _ => note_at(w).as_deref() == Some("important"),
        }
    };
    m309_wait_pair(&mut h, &mut g, "concurrent edit", |a, b| observed(&a.wb) && observed(&b.wb));
    let stamp = |a: &SheetApp| (a.undo.depth(), a.undo.top_undo_id(), a.doc_gen, a.wb.dirty);
    let history = [stamp(&h), stamp(&g)];
    let allow = matches!(mode, "outside" | "clean" | "same-note");
    assert!(h.undo.peek_room_tx_patch(true).is_some());
    let eligible = h.undo.room_shift_history_matches(&h.wb, true, false);
    h.do_undo(true);
    m309_wait_pair(&mut h, &mut g, "redo drained", |a, b| !allow || deleted(&a.wb) && deleted(&b.wb));
    assert_eq!(eligible, allow, "history guard on {mode}");
    if allow {
        for a in [&*h, &*g] {
            assert!(deleted(&a.wb) && observed(&a.wb));
        }
        h.do_undo(false);
        m309_wait_pair(&mut h, &mut g, "undo after redo", |a, b| {
            before_delete(&a.wb) && before_delete(&b.wb)
        });
    } else {
        // No second undo on rejection; for subtotal that would target an earlier action.
        assert_eq!([stamp(&h), stamp(&g)], history, "{mode}: {}", h.status);
    }
    let check = |w: &Workbook| {
        assert!(observed(w), "{mode} on {row}/{col}");
        if mode == "number" && !sub {
            assert_eq!(w.sheet(0).value(3, 1), Value::Number(75.));
        } else {
            assert!(before_delete(w));
        }
    };
    assert_eq!(h.undo.depth(), expected_depth);
    check(&h.wb);
    check(&g.wb);
    if matches!(mode, "link" | "note" | "same-note") {
        let mut late = join_late_current(port, &name, 4, "Late", &mut h);
        check(&late.wb);
        late.leave_session();
    }
    h.save(false);
    m309_wait_pair(&mut h, &mut g, "save", |a, _| !a.wb.dirty);
    let mut disk = xlsx::load(&path).unwrap();
    check(&disk);
    sheetcore::formula::recalc_all_force(&mut disk);
    check(&disk);
    g.leave_session();
    h.leave_session();
}

#[test]
fn m309_delete_redo_checks_both_old_and_new_notes() {
    for mode in ["clean", "same-note", "number", "outside", "note", "old-note"] {
        m309_structural_redo(false, mode);
    }
}
#[test]
fn m309_delete_redo_rechecks_the_member_link_and_late_snapshot() {
    m309_structural_redo(false, "link");
}
#[test]
fn m309_subtotal_redo_compares_the_deleted_row_beyond_the_result_columns() {
    for mode in ["clean", "same-note", "outside", "number", "note"] {
        m309_structural_redo(true, mode);
    }
}

// TEST-ONLY. At file scope near connect_room in collaboration/peer_equality_b3_tests.rs.
// Uses a fresh synthetic workbook and the existing room helper on 127.0.0.1.
#[test]
fn comments_fan_in_roundtrips_the_preexisting_anchor_through_one_room_undo() {
    use crate::test_env::{FixtureSheets as _, TestEnv};
    use sheetcore::{notes::Note, xlsx};
    let env = TestEnv::new("m2x04-b3-fan-in");
    env.sc("SC_AUTO_SHARE", "0");
    for guest_writes in [false, true] {
        crate::clear_test_clipboard();
        let ctx = egui::Context::default();
        let name = format!("merge598-{guest_writes}.xlsx");
        let path = env.path(&name);
        let mut book = Workbook::new_blank();
        let sh = book.fixture_sheet_mut(0);
        for &(r, c, text, v) in &[
            (0, 0, "first", 33.),
            (0, 1, "winner", 34.),
            (4, 0, "prior", 77.),
        ] {
            sh.set(r, c, cell_num(v));
            sh.notes.insert(
                CellRef::new(r, c),
                Note {
                    r,
                    c,
                    text: text.into(),
                    author: "demo".into(),
                },
            );
        }
        sh.notes_dirty = true;
        sh.merge_range(4, 0, 4, 1);
        xlsx::save_atomic(&path, &book).unwrap();
        let initial = xlsx::load(&path).unwrap();
        let (mut host, mut guest, _port) = connect_room(initial, &name, Some(path.clone()));
        let same = |b: &Workbook, text: &str| {
            let sh = b.sheet(0);
            let note = |r, c| {
                sh.notes
                    .get(&CellRef::new(r, c))
                    .map(|n| (n.r, n.c, n.text.as_str()))
            };
            note(4, 0) == Some((4, 0, text))
                && note(4, 1).is_none()
                && note(0, 0) == Some((0, 0, "first"))
                && note(0, 1) == Some((0, 1, "winner"))
                && sh.value(4, 0) == Value::Number(77.)
                && sh
                    .merges
                    .overlapping_rect(4, 0, 4, 1)
                    .into_iter()
                    .any(|r| r == (4, 0, 4, 1))
        };
        for app in [&mut *host, &mut *guest] {
            assert!(same(&app.wb, "prior"));
            assert!(app.net.as_ref().unwrap().supports_conditional_paste());
            app.app.autosave = false;
            app.app.prefs.backup_enabled = false;
            app.app.prefs.autorecover = false;
        }
        let writer = if guest_writes {
            &mut *guest
        } else {
            &mut *host
        };
        let before = writer.undo.depth().0;
        crate::cell_shift_band_tests::select(writer, (0, 0, 0, 1));
        writer.clip_copy(false, &ctx);
        let stamp = writer.clipboard.clip_stamp.clone();
        crate::cell_shift_band_tests::select(writer, (4, 0, 4, 1));
        writer.dialogs.cell_sheet.ps_kind = 8;
        writer.paste_special_apply_text(&ctx, stamp);
        poll_until(&mut [&mut host, &mut guest], 8000, "paste B1 as A5", |p| {
            p.iter().all(|a| same(&a.wb, "winner"))
        });
        let writer = if guest_writes {
            &mut *guest
        } else {
            &mut *host
        };
        assert_eq!(writer.undo.depth(), (before + 1, 0), "{}", writer.status);
        assert!(crate::structural_ops::apply_undo(writer, false));
        poll_until(
            &mut [&mut host, &mut guest],
            8000,
            "restore prior A5 once",
            |p| p.iter().all(|a| same(&a.wb, "prior")),
        );
        let writer = if guest_writes {
            &mut *guest
        } else {
            &mut *host
        };
        assert!(crate::structural_ops::apply_undo(writer, true));
        poll_until(&mut [&mut host, &mut guest], 8000, "redo B1 as A5", |p| {
            p.iter().all(|a| same(&a.wb, "winner"))
        });
        assert_eq!(host.wb.path.as_deref(), Some(path.as_path()));
        host.save(false);
        assert!(host.has_pending_save());
        poll_until(&mut [&mut host, &mut guest], 8000, "host persisted", |p| {
            !p[0].has_pending_save() && !p[0].wb.dirty
        });
        assert!(same(&xlsx::load(&path).unwrap(), "winner"));
        env.retain_xlsx(&format!("04-merge598-{guest_writes}"), &path);
        host.leave_session();
        guest.leave_session();
    }
}

#[cfg(test)]
mod m3x_e_flags {

    use super::*;
    use crate::test_env::{FixtureSheets as _, TestEnv};

    fn peers(w: Workbook, file: &str) -> (Box<SheetApp>, Box<SheetApp>) {
        let (mut h, mut g, _) = connect_room(w, file, None);
        for a in [&mut *h, &mut *g] {
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.backup_enabled = false;
        }
        (h, g)
    }
    fn both(h: &mut SheetApp, g: &mut SheetApp, label: &str, ready: impl Fn(&SheetApp) -> bool) {
        let until = Instant::now() + Duration::from_secs(15);
        let mut calm = 0;
        loop {
            for a in [&mut *h, &mut *g] {
                a.drain_collab_outbox_frame();
                a.poll_net();
                a.poll_save();
                a.poll_audit_async();
            }
            if [&*h, &*g].into_iter().all(|a| {
                a.doc.collab.joined_doc
                    && !a.doc.collab.in_snapshot
                    && a.net.as_ref().is_some_and(|n| !n.pending_structure())
                    && a.doc.collab.outbox.is_empty()
                    && ready(a)
            }) {
                calm += 1;
            } else {
                calm = 0;
            }
            if calm >= 14 {
                return;
            }
            assert!(Instant::now() < until, "{label} {} / {}", h.status, g.status);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn m3x723_deferred_flags_follow_only_the_shifted_coordinates() {
        use sheetcore::sync::SheetMetaKind;
        let env = TestEnv::new("m3x723");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        for (delay, whole) in [(false, false), (true, true), (true, false)] {
            let mut w = Workbook::new_blank();
            w.fixture_sheet_mut(0).set(1, 0, cell_num(27.));
            let (mut h, mut g) = peers(w, "ignored.xlsx");
            both(&mut h, &mut g, "seed", |a| a.wb.sheet(0).value(1, 0) == Value::Number(27.));
            if delay {
                g.doc.collab.outbox.begin_frame_window();
                g.doc
                    .collab
                    .outbox
                    .note_immediate_drain(crate::collab_outbox::COLLAB_OUTBOX_FRAME_BUDGET, Duration::ZERO);
            }
            g.commit_peer_eq_meta(
                0,
                "忽略错误",
                SheetMetaKind::IgnoredErrors(vec![(1, 0, true), (1, 1, true)]),
            )
            .unwrap();
            let flags = |a: &SheetApp| {
                let mut v = a.wb.sheet(0).ignored_errors.iter().copied().collect::<Vec<_>>();
                v.sort();
                v
            };
            assert_eq!(flags(&g), [(1, 0), (1, 1)]);
            if delay {
                assert!(g.doc.collab.outbox.pending_ops() > 0);
                assert!(flags(&h).is_empty());
            } else {
                both(&mut h, &mut g, "immediate", |a| flags(a) == [(1, 0), (1, 1)]);
            }
            h.sel = (1, 0);
            h.sel_end = h.sel;
            if whole {
                h.structural(Structural::InsertRows { at: 1, n: 1 });
            } else {
                h.shift_cells(true, false);
            }
            let until = Instant::now() + Duration::from_secs(10);
            while g.wb.sheet(0).value(2, 0) != Value::Number(27.) {
                h.poll_net();
                g.poll_net();
                assert!(Instant::now() < until, "{} / {}", h.status, g.status);
                std::thread::sleep(Duration::from_millis(5));
            }
            both(&mut h, &mut g, "settled", |a| {
                flags(a).len() == 2 && a.wb.sheet(0).value(2, 0) == Value::Number(27.)
            });
            let want = if whole { [(2, 0), (2, 1)] } else { [(1, 1), (2, 0)] };
            assert_eq!(flags(&h), want, "delay={delay}, whole={whole}");
            assert_eq!(flags(&g), want, "delay={delay}, whole={whole}");
            g.leave_session();
            h.leave_session();
        }
    }

    #[test]
    fn m3x338_room_rejects_a_second_merge_in_the_first_merge_then_accepts_an_adjacent_drop() {
        let env = TestEnv::new("m3x338-dual");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        for (rows, by_guest) in [(true, false), (true, true), (false, true)] {
            let mut w = Workbook::new_blank();
            let a = if rows { (1, 0, 3, 0) } else { (0, 1, 0, 3) };
            let b = if rows { (5, 0, 5, 1) } else { (0, 5, 1, 5) };
            let c = if rows { (4, 0, 4, 1) } else { (0, 4, 1, 4) };
            for (k, n) in [(a, 30.), (b, 45.)] {
                let sh = w.fixture_sheet_mut(0);
                sh.set(k.0, k.1, cell_num(n));
                sh.merge_range(k.0, k.1, k.2, k.3);
            }
            let title = format!("pair-{rows}-{by_guest}.xlsx");
            let (mut h, mut g) = peers(w, &title);
            let ready = |x: &SheetApp, k: (u32, u32, u32, u32)| {
                let sh = x.wb.sheet(0);
                sh.merges.len() == 2
                    && sh.merge_at(a.0, a.1) == Some(a)
                    && sh.merge_at(k.0, k.1) == Some(k)
                    && sh.value(a.0, a.1) == Value::Number(30.)
                    && sh.value(k.0, k.1) == Value::Number(45.)
            };
            both(&mut h, &mut g, "before move", |x| ready(x, b));
            let snap = |x: &SheetApp| (x.undo.depth(), x.doc_gen, x.wb.dirty);
            let prior = (snap(&h), snap(&g));
            let actor = if by_guest { &mut g } else { &mut h };
            actor.status.clear();
            assert!(!actor.move_axis_headers(rows, 5, 1, 2));
            assert!(!actor.status.is_empty());
            both(&mut h, &mut g, "no divergent move", |x| ready(x, b));
            assert_eq!((snap(&h), snap(&g)), prior);
            let actor = if by_guest { &mut g } else { &mut h };
            assert!(actor.move_axis_headers(rows, 5, 1, 4), "{}", actor.status);
            both(&mut h, &mut g, "adjacent", |x| ready(x, c));
            (if by_guest { &mut g } else { &mut h }).do_undo(false);
            both(&mut h, &mut g, "adjacent restored", |x| ready(x, b));
            g.leave_session();
            h.leave_session();
        }
    }
}

#[cfg(test)]
mod m3x_h_links {
    use super::*;
    use crate::test_env::{FixtureSheets as _, TestEnv};

    fn click_link_button(ctx: &egui::Context, app: &mut crate::SheetApp, label: &str) {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(t) => {
                    out.push((t.galley.text().to_owned(), t.pos + t.galley.size() * 0.5));
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let run = |app: &mut crate::SheetApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0))),
                events,
                ..Default::default()
            };
            let out = ctx.run(raw, |c| app.hyperlink_dialog(c));
            let mut seen = Vec::new();
            out.shapes.iter().for_each(|s| walk(&s.shape, &mut seen));
            seen
        };
        let _ = run(app, vec![]);
        let seen = run(app, vec![]);
        let pos = seen
            .iter()
            .rfind(|(t, _)| t == label)
            .unwrap_or_else(|| panic!("button `{label}` not found in {seen:?}"))
            .1;
        let _ = run(app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    }

    fn confirm(a: &mut SheetApp, ctx: &egui::Context) {
        click_link_button(ctx, a, crate::i18n::pick("确定", "OK"));
        assert!(a.dialogs.cell_sheet.hyper_dlg.is_none(), "{}", a.status);
    }
    #[test]
    fn m3x367_replaying_a_link_does_not_remove_the_edited_peer_target() {
        let env = TestEnv::new("m3x367");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        for late in [false, true] {
            let mut w = Workbook::new_blank();
            w.fixture_sheet_mut(0).set(0, 0, cell_num(5.));
            let (mut h, mut g, _) = connect_room(w, if late { "late.xlsx" } else { "control.xlsx" }, None);
            let write = |a: &mut SheetApp, s: &str| {
                a.sel = (0, 0);
                a.sel_end = a.sel;
                a.open_hyperlink_dialog();
                a.dialogs.cell_sheet.hyper_dlg.as_mut().unwrap().fields.0 = s.into();
                confirm(a, &ctx);
            };
            let synced = |h: &mut SheetApp, g: &mut SheetApp, expect: &str| {
                poll_until(&mut [h, g], 10000, "link state", |p| {
                    p.iter().all(|a| {
                        a.wb.sheet(0).hyperlinks.get(&(0, 0)).map_or("", |v| v.location.as_str()) == expect
                            && a.net.as_ref().is_some_and(|n| !n.pending_structure())
                    })
                })
            };
            write(&mut g, "#C3");
            synced(&mut h, &mut g, "C3");
            if late {
                write(&mut h, "#D4");
                synced(&mut h, &mut g, "D4");
            }
            g.do_undo(false);
            // Allow an asynchronous refusal to arrive, even if the expected graph has not changed.
            for _ in 0..32 {
                for a in [&mut *h, &mut *g] {
                    a.drain_collab_outbox_frame();
                    a.poll_net();
                }
                std::thread::sleep(Duration::from_millis(4));
            }
            synced(&mut h, &mut g, if late { "D4" } else { "" });
            if !late {
                g.do_undo(true);
                synced(&mut h, &mut g, "C3");
            }
            for a in [&mut *g, &mut *h] {
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(5.));
                a.leave_session();
            }
        }
    }
    #[test]
    fn m3x1038_editing_the_end_of_one_hyperlink_never_splits_the_anchor() {
        use sheetcore::hyperlinks::{Hyperlink, lookup};
        let env = TestEnv::new("m3x1038");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        let mut w = Workbook::new_blank();
        let sh = w.fixture_sheet_mut(0);
        sh.set(0, 0, cell_text("anchor"));
        sh.set(1, 1, cell_text("tail"));
        sh.hyperlinks
            .insert((0, 0), Hyperlink { location: "C3".into(), span: (1, 1), ..Default::default() });
        sh.hyperlinks_dirty = true;
        let p = env.path("span.xlsx");
        sheetcore::xlsx::save_atomic(&p, &w).unwrap();
        let mut a = make_app(sheetcore::xlsx::load(&p).unwrap(), "A");
        let before = a.undo.depth();
        a.sel = (1, 1);
        a.sel_end = a.sel;
        a.open_hyperlink_dialog();
        assert_eq!(a.dialogs.cell_sheet.hyper_dlg.as_ref().unwrap().fields.0, "#C3");
        confirm(&mut a, &ctx);
        assert_eq!(a.undo.depth(), before);
        assert_eq!(a.wb.sheet(0).hyperlinks.len(), 1);
        a.sel = (0, 0);
        a.sel_end = a.sel;
        a.open_hyperlink_dialog();
        a.dialogs.cell_sheet.hyper_dlg.as_mut().unwrap().fields.0 = "#E5".into();
        confirm(&mut a, &ctx);
        let p = env.path("updated.xlsx");
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        let re = sheetcore::xlsx::load(&p).unwrap();
        assert_eq!(re.sheet(0).hyperlinks.len(), 1);
        for (r, c) in [(0, 0), (1, 1)] {
            assert_eq!(lookup(&re.sheet(0).hyperlinks, r, c).unwrap().1.location, "E5");
        }
        assert_eq!(re.sheet(0).value(1, 1), Value::Text("tail".into()));
    }
    #[test]
    fn m3x1039_empty_target_link_and_title_are_one_step() {
        let _env = TestEnv::new("m3x1039");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        for existing in [true, false] {
            let mut w = Workbook::new_blank();
            if existing {
                w.fixture_sheet_mut(0).set(0, 0, cell_text("Go to C3"));
            }
            let mut a = make_app(w, "A");
            let before = a.undo.depth().0;
            a.open_hyperlink_dialog();
            a.dialogs.cell_sheet.hyper_dlg.as_mut().unwrap().fields =
                ("#C3".into(), "Go to C3".into(), String::new());
            confirm(&mut a, &ctx);
            let check = |a: &SheetApp| {
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Text("Go to C3".into()));
                assert_eq!(a.wb.sheet(0).hyperlinks[&(0, 0)].location, "C3");
            };
            check(&a);
            assert_eq!(a.undo.depth().0, before + 1);
            a.do_undo(false);
            assert!(a.wb.sheet(0).hyperlinks.is_empty());
            assert_eq!(
                a.wb.sheet(0).value(0, 0),
                if existing { Value::Text("Go to C3".into()) } else { Value::Empty }
            );
            a.do_undo(true);
            check(&a);
        }
    }
}

#[cfg(test)]
mod m3x_h_peers {

    use super::*;
    use crate::test_env::{FixtureSheets as _, TestEnv};

    fn peers(w: Workbook, file: &str) -> (Box<SheetApp>, Box<SheetApp>) {
        let (mut h, mut g, _) = connect_room(w, file, None);
        for a in [&mut *h, &mut *g] {
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.backup_enabled = false;
        }
        (h, g)
    }
    fn both(h: &mut SheetApp, g: &mut SheetApp, label: &str, ready: impl Fn(&SheetApp) -> bool) {
        let until = Instant::now() + Duration::from_secs(15);
        let mut calm = 0;
        loop {
            for a in [&mut *h, &mut *g] {
                a.drain_collab_outbox_frame();
                a.poll_net();
                a.poll_save();
                a.poll_audit_async();
            }
            if [&*h, &*g].into_iter().all(|a| {
                a.doc.collab.joined_doc
                    && !a.doc.collab.in_snapshot
                    && a.net.as_ref().is_some_and(|n| !n.pending_structure())
                    && a.doc.collab.outbox.is_empty()
                    && ready(a)
            }) {
                calm += 1;
            } else {
                calm = 0;
            }
            if calm >= 14 {
                return;
            }
            assert!(Instant::now() < until, "{label} {} / {}", h.status, g.status);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn edit(a: &mut SheetApp, r: u32, c: u32, v: &str) {
        a.sel = (r, c);
        a.sel_end = a.sel;
        a.begin_edit(Some(v.into()));
        assert!(a.commit_edit(None), "{}", a.status);
    }

    #[test]
    fn m3x195_records_inserted_in_a_room_reach_the_totals_on_both_peers() {
        let env = TestEnv::new("m3x195-room");
        env.sc("SC_AUTO_SHARE", "0");
        for (at, guest) in [(1u32, false), (5, true), (3, true)] {
            let mut seed = make_app(Workbook::new_blank(), "Seed");
            for (c, title) in ["Account", "Qty", "Amount", "Double"].into_iter().enumerate() {
                seed.wb.fixture_sheet_mut(0).set(0, c as u32, Cell { value: Value::text(title), formula: None });
            }
            for r in 1..=4u32 {
                let sh = seed.wb.fixture_sheet_mut(0);
                sh.set(r, 0, Cell { value: Value::text(format!("A{r}")), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(1.), formula: None });
                sh.set(r, 2, Cell { value: Value::Number(f64::from(r * 100)), formula: None });
                sh.set(r, 3, Cell { value: Value::Empty, formula: Some(format!("=C{}*2", r + 1).into()) });
            }
            seed.sel = (0, 0);
            seed.sel_end = (4, 3);
            seed.make_table();
            let name = seed.wb.sheet(0).tables[0].name.clone();
            seed.toggle_totals_row(&name);
            sheetcore::formula::recalc_all_force(&mut seed.wb);
            let (mut h, mut g) = peers(seed.wb.clone(), "TotalsRoom.xlsx");
            let grid = |a: &SheetApp| -> Vec<(Value, Option<String>)> {
                let sh = a.wb.sheet(0);
                (0..=8u32)
                    .flat_map(|r| (0..4u32).map(move |c| (r, c)))
                    .map(|(r, c)| (sh.value(r, c), sh.formula_of(r, c).map(str::to_owned)))
                    .collect()
            };
            let before = grid(&h);
            assert_eq!(h.wb.sheet(0).value(5, 2), Value::Number(1000.));

            let actor = if guest { &mut g } else { &mut h };
            actor.structural(Structural::InsertRows { at, n: 2 });
            both(&mut h, &mut g, "insert records", |a| a.wb.sheet(0).tables[0].range == (0, 0, 7, 3));
            assert_eq!(grid(&h), grid(&g), "row {at}");
            for (r, v) in [(at, "500"), (at + 1, "600")] {
                edit(if guest { &mut g } else { &mut h }, r, 2, v);
            }
            both(&mut h, &mut g, "new amounts", |a| a.wb.sheet(0).value(7, 2) == Value::Number(2100.));
            for a in [&h, &g] {
                let footer = a.wb.sheet(0).formula_of(7, 2).unwrap().replace('$', "");
                assert!(footer.contains("C2:C7"), "{footer}");
            }
            assert_eq!(grid(&h), grid(&g), "row {at}");
            for _ in 0..3 {
                (if guest { &mut g } else { &mut h }).do_undo(false);
                both(&mut h, &mut g, "undo", |_| true);
            }
            both(&mut h, &mut g, "original table", |a| a.wb.sheet(0).tables[0].range == (0, 0, 5, 3));
            assert_eq!(grid(&h), before, "row {at}");
            assert_eq!(grid(&g), before, "row {at}");
            g.leave_session();
            h.leave_session();
        }
    }
    #[test]
    fn m3x377_leaving_after_a_peer_rewrites_the_same_value_does_not_erase_their_paste() {
        let env = TestEnv::new("m3x377");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        for changed in [false, true] {
            let (mut h, mut g) =
                peers(Workbook::new_blank(), if changed { "late.xlsx" } else { "ordinary.xlsx" });
            g.sel = (4, 0);
            g.sel_end = g.sel;
            let mut draft = g.wb.clone();
            let sh = draft.fixture_sheet_mut(0);
            for (col, n) in [(0, 42.), (1, 43.)] {
                sh.set(4, col, cell_num(n));
            }
            assert!(g.submit_room_paste_draft(draft, false, false));
            let row = |a: &SheetApp| [a.wb.sheet(0).value(4, 0), a.wb.sheet(0).value(4, 1)];
            let pasted = || [Value::Number(42.), Value::Number(43.)];
            both(&mut h, &mut g, "conditional paste", |a| row(a) == pasted());
            let history = g.undo.depth();
            if changed {
                for (s, n) in [("45", 45.), ("42", 42.)] {
                    edit(&mut h, 4, 0, s);
                    both(&mut h, &mut g, "peer rewrite", |a| a.wb.sheet(0).value(4, 0) == Value::Number(n));
                    assert!(
                        g.doc
                            .collab
                            .peer
                            .as_ref()
                            .unwrap()
                            .cells
                            .get(&(0, 4, 0))
                            .is_some_and(|op| op.site == 1)
                    );
                }
                g.do_undo(false);
                both(&mut h, &mut g, "online refusal", |a| row(a) == pasted());
                assert_eq!(g.undo.depth(), history);
            }
            g.leave_session_at(None);
            assert!(g.net.is_none());
            g.do_undo(false);
            assert_eq!(row(&g), if changed { pasted() } else { [Value::Empty, Value::Empty] });
            assert_eq!(row(&h), pasted());
            h.leave_session();
        }
    }
    #[test]
    fn m3x391_wrap_history_cannot_revert_a_subsequent_explicit_height() {
        let env = TestEnv::new("m3x391");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let mut w = Workbook::new_blank();
        w.fixture_sheet_mut(0).set(2, 0, cell_text("协作端点击自动换行应一步撤销并同步行高至宿主端"));
        let (mut h, mut g) = peers(w, "height.xlsx");
        let before = g.wb.sheet(0).rows.size(2);
        let ctx = egui::Context::default();
        g.sel = (2, 0);
        g.sel_end = g.sel;
        g.ribbon_action("WrapText", &ctx);
        let size = |a: &SheetApp| a.wb.sheet(0).rows.size(2);
        let wrap = |a: &SheetApp| a.wb.styles.get(a.wb.sheet(0).style_of(2, 0)).wrap;
        both(&mut h, &mut g, "wrap", |a| wrap(a) && size(a) > before + 15.);
        h.apply_row_heights_undoable(vec![(2, 130.)], "manual".into());
        both(&mut h, &mut g, "manual", |a| (size(a) - 130.).abs() < 0.5);
        g.do_undo(false);
        both(&mut h, &mut g, "unwrap without restoring height", |a| {
            !wrap(a) && (size(a) - 130.).abs() < 0.5
        });
        h.apply_row_heights_undoable(vec![(2, 147.)], "manual2".into());
        both(&mut h, &mut g, "again", |a| (size(a) - 147.).abs() < 0.5);
        g.do_undo(true);
        both(&mut h, &mut g, "rewrap without replacing height", |a| {
            wrap(a) && (size(a) - 147.).abs() < 0.5
        });
        g.leave_session();
        h.leave_session();
    }
    #[test]
    fn m3x472_late_reference_to_displaced_cell_is_remapped_or_prevents_inverse() {
        let env = TestEnv::new("m3x472");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        for (link, orig, repaired) in [(false, "=2+3", "=2+3"), (true, "=A3", "=A2")] {
            let mut w = Workbook::new_blank();
            w.fixture_sheet_mut(0).set(1, 0, cell_num(1.));
            let (mut h, mut g) = peers(w, if link { "ref.xlsx" } else { "plain.xlsx" });
            h.sel = (1, 0);
            h.sel_end = h.sel;
            h.shift_cells(true, false);
            both(&mut h, &mut g, "insert", |a| a.wb.sheet(0).value(2, 0) == Value::Number(1.));
            edit(&mut g, 0, 3, orig);
            both(&mut h, &mut g, "fresh formula", |a| a.wb.sheet(0).formula_of(0, 3) == Some(orig));
            let before = h.undo.depth();
            h.do_undo(false);
            both(&mut h, &mut g, "inverse", |_| true);
            let undone = h.wb.sheet(0).value(1, 0) == Value::Number(1.);
            if !undone {
                assert!(link);
                assert_eq!(h.undo.depth(), before);
            }
            for a in [&mut *g, &mut *h] {
                sheetcore::formula::recalc_all_force(&mut a.wb);
                let sh = a.wb.sheet(0);
                assert_eq!(sh.formula_of(0, 3), Some(if undone { repaired } else { orig }));
                assert_eq!(sh.value(0, 3), Value::Number(if link { 1. } else { 5. }));
                assert_eq!(sh.value(if undone { 1 } else { 2 }, 0), Value::Number(1.));
                a.leave_session();
            }
        }
    }
    #[test]
    fn m3x653_later_structured_reference_survives_the_header_inverse() {
        use sheetcore::table_sync::{TableIntent, TablePatch};
        let env = TestEnv::new("m3x653");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        for late in [false, true] {
            let mut w = Workbook::new_blank();
            w.sheets.push(Sheet::new("Report"));
            let sh = w.fixture_sheet_mut(0);
            sh.set(0, 2, cell_text("Price"));
            sh.set(0, 3, cell_text("Item"));
            sh.set(1, 2, cell_num(10.));
            sh.set(2, 2, cell_num(20.));
            let patch = TablePatch::prepare(
                &w,
                &TableIntent::MakeTable {
                    sheet: 0,
                    range: (0, 2, 2, 3),
                    style_name: None,
                    paint_cells: false,
                },
            )
            .unwrap();
            assert!(patch.apply(&mut w, true));
            w.fixture_sheet_mut(1).set(0, 0, cell_formula("=SUM(Table1[Price])"));
            sheetcore::formula::recalc_all_force(&mut w);
            let p = env.path(if late { "table-late.xlsx" } else { "table.xlsx" });
            sheetcore::xlsx::save_atomic(&p, &w).unwrap();
            let (mut h, mut g, _) = connect_room(
                sheetcore::xlsx::load(&p).unwrap(),
                p.file_name().unwrap().to_str().unwrap(),
                Some(p.clone()),
            );
            let _pending = h
                .execute_table_intent(TableIntent::RenameColumn {
                    sheet: 0,
                    table_name: "Table1".into(),
                    col_index: 0,
                    new_name: "Cost".into(),
                    header_style: None,
                })
                .unwrap();
            both(&mut h, &mut g, "rename", |a| {
                a.wb.sheet(0).tables[0].columns[0] == "Cost"
                    && a.wb.sheet(1).formula_of(0, 0) == Some("=SUM(Table1[Cost])")
            });
            assert!(g.switch_sheet_view(1));
            edit(&mut g, 0, 1, if late { "=SUM(Table1[Cost])" } else { "=20+10" });
            both(&mut h, &mut g, "second formula", |a| a.wb.sheet(1).value(0, 1) == Value::Number(30.));
            let depth = h.undo.depth();
            h.do_undo(false);
            both(&mut h, &mut g, "inverse", |_| true);
            let name = h.wb.sheet(0).tables[0].columns[0].clone();
            if name == "Cost" {
                assert!(late);
                assert_eq!(h.undo.depth(), depth);
            } else {
                assert_eq!(name, "Price");
            }
            for a in [&mut *g, &mut *h] {
                sheetcore::formula::recalc_all_force(&mut a.wb);
                assert_eq!(a.wb.sheet(0).tables[0].columns[0], name);
                for c in [0, 1] {
                    let sh = a.wb.sheet(1);
                    assert_eq!(sh.value(0, c), Value::Number(30.));
                    if late || c == 0 {
                        assert!(sh.formula_of(0, c).unwrap().contains(&name));
                    }
                }
                a.leave_session();
            }
        }
    }

    fn try_remove_created_tab(mode: &str) {
        use sheetcore::tx::{PortableNewSheet, SheetTabOp};
        let env = TestEnv::new("m3x-tab");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let (mut h, mut g) = peers(Workbook::new_blank(), &format!("{mode}.xlsx"));
        let mut temp = Sheet::new("Temp");
        let k = CellRef::new(0, 0);
        if mode == "change" || mode == "add" {
            temp.notes.insert(
                k,
                sheetcore::notes::Note { r: 0, c: 0, author: "initial".into(), text: "original".into() },
            );
        }
        let op = SheetTabOp::Insert { index: 1, sheet: Box::new(PortableNewSheet::capture(&h.wb, &temp)) };
        h.submit_room_sheet_tab_ops(vec![op], Some("导入工作表")).unwrap();
        both(&mut h, &mut g, "new sheet", |a| a.wb.sheets.len() == 2 && a.wb.sheet(1).name == "Temp");
        if mode == "ref" {
            if g.sheet_idx != 0 {
                assert!(g.switch_sheet_view(0));
            }
            edit(&mut g, 0, 3, "=Temp!A1+8");
        } else if mode != "clean" {
            if g.sheet_idx != 1 {
                assert!(g.switch_sheet_view(1));
            }
            assert_eq!(g.wb.sheet(1).notes[&k].text, "original");
            assert!(
                g.set_comment_cell(1, 0, u32::from(mode == "add"), "changed", Some("peer"), false).unwrap()
            );
        }
        let current = |a: &SheetApp| {
            if a.wb.sheets.len() != 2 {
                return false;
            }
            match mode {
                "clean" => true,
                "ref" => {
                    a.wb.sheet(0).formula_of(0, 3) == Some("=Temp!A1+8")
                        && a.wb.sheet(0).value(0, 3) == Value::Number(8.)
                }
                _ => {
                    a.wb.sheet(1)
                        .notes
                        .get(&CellRef::new(0, u32::from(mode == "add")))
                        .is_some_and(|n| n.text == "changed" && n.author == "peer")
                }
            }
        };
        both(&mut h, &mut g, "peer input", current);
        let pre = h.undo.depth();
        assert!(pre.0 > 0);
        h.do_undo(false);
        if mode == "clean" {
            both(&mut h, &mut g, "legal undo", |a| a.wb.sheets.len() == 1);
            h.do_undo(true);
            both(&mut h, &mut g, "legal redo", current);
        } else {
            both(&mut h, &mut g, "reject delete", current);
            assert_eq!(h.undo.depth(), pre, "{}", h.status);
            h.do_undo(true);
            both(&mut h, &mut g, "rejected action must not become redo", current);
        }
        g.leave_session();
        h.leave_session();
    }
    #[test]
    fn m3x651_late_cross_sheet_reference_blocks_deleting_the_new_sheet() {
        try_remove_created_tab("clean");
        try_remove_created_tab("ref");
    }
    #[test]
    fn m3x652_same_count_modified_import_note_is_not_the_original() {
        try_remove_created_tab("add");
        try_remove_created_tab("change");
    }
    fn deleted_row(mode: &str) {
        use sheetcore::tx::DefinedNameIntent;
        let env = TestEnv::new("m3x-deleted");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let mut w = Workbook::new_blank();
        let sh = w.fixture_sheet_mut(0);
        for (r, n) in [(1, 20.), (2, 15.), (3, 75.), (4, 80.), (9, 100.)] {
            sh.set(r, 1, cell_num(n));
        }
        let ncols = match mode {
            "wide" => 128u32,
            "normal-edge" => 255,
            "batch-edge" => 256,
            "batch" => 257,
            _ => 1,
        };
        if mode == "style" || ncols > 1 {
            for c in 4..4 + ncols {
                sh.set(0, c, cell_formula("=B3"));
            }
        }
        if mode == "hidden" {
            sh.hidden_rows_user.insert(2);
        }
        if mode.starts_with("name") {
            w.names.push((
                "OldRange".into(),
                None,
                if mode == "name" { "Sheet1!$A$3".into() } else { "Sheet1!$A$2".into() },
            ));
        }
        sheetcore::formula::recalc_all_force(&mut w);
        let path = env.path(&format!("initial-{mode}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &w).unwrap();
        let (mut h, mut g, port) = connect_room(
            sheetcore::xlsx::load(&path).unwrap(),
            path.file_name().unwrap().to_str().unwrap(),
            Some(path.clone()),
        );
        for a in [&mut *h, &mut *g] {
            a.app.autosave = false;
        }
        h.structural(Structural::DeleteRows { at: 2, n: 1 });
        both(&mut h, &mut g, "delete row 3", |a| a.wb.sheet(0).value(2, 1) == Value::Number(75.));
        let yellow = |w: &Workbook| {
            (4..4 + ncols).all(|c| w.styles.get(w.sheet(0).style_of(0, c)).fill == Some([255, 255, 0]))
        };
        match mode {
            "style" | "wide" | "normal-edge" | "batch-edge" | "batch" => {
                g.sel = (0, 4);
                g.sel_end = (0, 3 + ncols);
                assert!(g.apply_style_xy(|s, _, _| s.fill = Some([255, 255, 0])));
                both(&mut h, &mut g, "survivor style", |a| yellow(&a.wb));
            }
            "name" | "nameok" => {
                g.submit_defined_name_intent(
                    DefinedNameIntent::Define {
                        name: "NewRange".into(),
                        scope: None,
                        formula: "Sheet1!$B$2".into(),
                    },
                    "定义名称",
                    (0, 1, 1),
                )
                .unwrap();
                both(&mut h, &mut g, "second name", |a| a.wb.names.iter().any(|t| t.0 == "NewRange"));
                edit(&mut g, 0, 5, "=NewRange*2");
                both(&mut h, &mut g, "named result", |a| a.wb.sheet(0).value(0, 5) == Value::Number(40.));
            }
            _ => {
                g.set_rows_hidden_undoable(6, 6, true);
                both(&mut h, &mut g, "second hidden row", |a| a.wb.sheet(0).hidden_rows_user.contains(&6));
            }
        }
        h.do_undo(false);
        both(&mut h, &mut g, "restore row 3", |a| a.wb.sheet(0).value(2, 1) == Value::Number(15.));
        let check = |w: &mut Workbook| {
            sheetcore::formula::recalc_all_force(w);
            let sh = w.sheet(0);
            match mode {
                "style" | "wide" | "normal-edge" | "batch-edge" | "batch" => {
                    assert!(yellow(w));
                    for c in 4..4 + ncols {
                        assert_eq!(sh.formula_of(0, c), Some("=B3"));
                        assert_eq!(sh.value(0, c), Value::Number(15.));
                    }
                }
                "name" | "nameok" => {
                    assert!(w.names.iter().any(|t| t.0 == "NewRange" && t.2.ends_with("$B$2")));
                    assert!(w.names.iter().any(|t| t.0 == "OldRange"
                        && t.2.ends_with(if mode == "name" { "$A$3" } else { "$A$2" })));
                    assert_eq!(sh.value(0, 5), Value::Number(40.));
                }
                _ => {
                    assert!(sh.hidden_rows_user.contains(&7));
                    assert!(!sh.hidden_rows_user.contains(&6));
                    assert_eq!(sh.hidden_rows_user.contains(&2), mode == "hidden");
                }
            }
        };
        check(&mut h.wb);
        check(&mut g.wb);
        let p = env.path(&format!("output-{mode}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &h.wb).unwrap();
        check(&mut sheetcore::xlsx::load(&p).unwrap());

        // A late join consumes host state after the first inverse, not the just-saved copy.
        // The source file and the explicit xlsx output have distinct paths.
        let title = path.file_name().unwrap().to_str().unwrap();
        let mut late = join_late_current(port, title, 3, "LatePeer", &mut h);
        check(&mut late.wb);
        h.do_undo(true);
        poll_until(
            &mut [&mut h, &mut g, &mut late],
            12000,
            "redo deletion with separate owner fields",
            |apps| {
                apps.iter().all(|a| {
                    a.wb.sheet(0).value(2, 1) == Value::Number(75.)
                        && a.net.as_ref().is_some_and(|n| !n.pending_structure())
                })
            },
        );
        for a in [&*h, &*g, &*late] {
            match mode {
                "style" | "wide" | "normal-edge" | "batch-edge" | "batch" => assert!(yellow(&a.wb)),
                "name" | "nameok" => {
                    assert!(a.wb.names.iter().any(|n| n.0 == "NewRange"));
                    assert_eq!(a.wb.sheet(0).value(0, 5), Value::Number(40.));
                }
                _ => assert!(a.wb.sheet(0).hidden_rows_user.contains(&6)),
            }
        }
        h.do_undo(false);
        poll_until(&mut [&mut h, &mut g, &mut late], 12000, "second inverse", |apps| {
            apps.iter().all(|a| {
                a.wb.sheet(0).value(2, 1) == Value::Number(15.)
                    && a.net.as_ref().is_some_and(|n| !n.pending_structure())
            })
        });
        for a in [&mut *h, &mut *g, &mut *late] {
            check(&mut a.wb);
        }
        late.leave_session();
        g.leave_session();
        h.leave_session();
    }
    #[test]
    fn m3x659_restored_formula_keeps_the_late_style_for_one_or_many_observers() {
        deleted_row("style");
        deleted_row("wide");
        for mode in ["normal-edge", "batch-edge", "batch"] {
            deleted_row(mode);
        }
    }
    #[test]
    fn m3x660_restoring_a_deleted_hidden_row_keeps_the_new_manual_hide() {
        deleted_row("visible");
        deleted_row("hidden");
    }
    #[test]
    fn m3x663_restoring_a_broken_name_keeps_the_later_name_and_amount() {
        deleted_row("nameok");
        deleted_row("name");
    }

    fn pivot_file(path: &std::path::Path, external: bool) {
        let f = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/pivot-review/native-pivot-controls.xlsx");
        std::fs::copy(f, path).unwrap();
        if external {
            sheetcore::patch::rewrite_zip_where(
                path,
                |part| part == "xl/pivotCache/pivotCacheDefinition1.xml",
                |_, data| {
                    let xml = String::from_utf8(data).unwrap();
                    let s = xml.find("<cacheSource ").unwrap();
                    let e = xml.find("</cacheSource>").unwrap() + 14;
                    format!(
                        "{}<cacheSource type=\"external\" connectionId=\"96\"/>{}",
                        &xml[..s],
                        &xml[e..]
                    )
                    .into_bytes()
                },
            )
            .unwrap();
        }
    }
    fn check_pivot(w: &Workbook, external: bool) {
        assert_eq!(w.external_pivots.len(), usize::from(external));
        assert_eq!(w.pivots.len(), usize::from(!external));
        assert_eq!(w.sheet(0).value(6, 2), Value::Number(20.));
        if external {
            assert_eq!(w.external_pivots[0].rect, (4, 1, 8, 5));
            assert!(w.external_pivots[0].contains(w.sheet(0).identity(), (6, 2)));
        }
    }
    #[test]
    fn m3x657_external_cache_deletion_restore_cannot_lose_the_object_on_both_peers() {
        let env = TestEnv::new("m3x657");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        for (tag, guest, save, at, n) in [
            ("slice", false, false, 5u32, 1u32),
            ("above", false, false, 1, 2),
            ("all", false, false, 4, 5),
            ("saved", true, true, 4, 5),
        ] {
            let path = env.path(&format!("{tag}.xlsx"));
            pivot_file(&path, true);
            let (mut h, mut g, _) = connect_room(
                sheetcore::xlsx::load(&path).unwrap(),
                path.file_name().unwrap().to_str().unwrap(),
                Some(path.clone()),
            );
            for a in [&mut *h, &mut *g] {
                a.app.autosave = false;
                check_pivot(&a.wb, true);
                assert!(a.external_pivot_at((6, 2)).is_some());
            }
            let actor = if guest { &mut g } else { &mut h };
            let stamp = (actor.doc_gen, actor.undo.depth(), actor.wb.dirty);
            actor.status.clear();
            actor.structural(Structural::DeleteRows { at, n });
            both(&mut h, &mut g, "proposal", |_| true);
            let actor = if guest { &mut g } else { &mut h };
            if actor.wb.external_pivots.first().is_some_and(|p| p.rect == (4, 1, 8, 5)) {
                assert_ne!(tag, "above");
                assert_eq!((actor.doc_gen, actor.undo.depth(), actor.wb.dirty), stamp);
                assert!(!actor.status.is_empty());
                for a in [&mut *g, &mut *h] {
                    check_pivot(&a.wb, true);
                    a.leave_session();
                }
                continue;
            }
            assert_ne!(tag, "slice");
            if tag != "above" {
                assert!(actor.wb.external_pivots.is_empty());
            }
            if save {
                h.save(false);
                both(&mut h, &mut g, "save deletion", |a| !a.has_pending_save());
                assert!(!h.wb.dirty);
                assert!(sheetcore::xlsx::load(&path).unwrap().external_pivots.is_empty());
            }
            (if guest { &mut g } else { &mut h }).do_undo(false);
            both(&mut h, &mut g, "restore", |a| a.wb.sheet(0).value(6, 2) == Value::Number(20.));
            for a in [&h, &g] {
                check_pivot(&a.wb, true);
                assert!(a.external_pivot_at((6, 2)).is_some());
            }
            if save {
                h.save(false);
                both(&mut h, &mut g, "save restored", |a| !a.has_pending_save());
                assert!(!h.wb.dirty);
                let w = sheetcore::xlsx::load(&path).unwrap();
                check_pivot(&w, true);
                for part in ["xl/pivotTables/pivotTable1.xml", "xl/pivotCache/pivotCacheDefinition1.xml"] {
                    assert!(sheetcore::fixups::read_part_file(&path, part).is_some(), "{part}");
                }
            }
            g.leave_session();
            h.leave_session();
        }
    }
    #[test]
    fn m3x1546_external_delete_and_ctrl_z_preserve_the_earlier_input() {
        let env = TestEnv::new("m3x1546");
        env.sc("SC_AUTO_SHARE", "0");
        let frame = |a: &mut SheetApp, ctx: &egui::Context, key: Option<egui::Key>| {
            let mut f = eframe::Frame::_new_kittest();
            let modifiers = if key == Some(egui::Key::Z) {
                egui::Modifiers::CTRL | egui::Modifiers::COMMAND
            } else {
                egui::Modifiers::NONE
            };
            let events = key
                .into_iter()
                .map(|key| egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                })
                .collect();
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1344., 830.))),
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(a, ctx, &mut f),
            );
        };

        for ext in [false, true] {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::font_defs());
            let path = env.path(&format!("input-{ext}.xlsx"));
            pivot_file(&path, ext);
            let mut a = make_app(sheetcore::xlsx::load(&path).unwrap(), "Tester");
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            a.app.prefs.backup_enabled = false;
            a.app.prefs.user_name = "Tester".into();
            a.app.prefs.name_onboarded = true;
            check_pivot(&a.wb, ext);
            for _ in 0..3 {
                frame(&mut a, &ctx, None);
            }
            edit(&mut a, 9, 11, "333");
            a.sel = (6, 2);
            a.sel_end = a.sel;
            frame(&mut a, &ctx, None);
            let prior = a.undo.depth().0;
            a.ribbon_action("PivotDelete", &ctx);
            frame(&mut a, &ctx, None);
            assert_eq!(a.wb.sheet(0).value(6, 2), Value::Empty);
            assert_eq!(a.undo.depth().0, prior + 1);
            frame(&mut a, &ctx, Some(egui::Key::Z));
            assert_eq!(a.wb.sheet(0).value(9, 11), Value::Number(333.));
            check_pivot(&a.wb, ext);
            let out = env.path(&format!("restored-{ext}.xlsx"));
            sheetcore::xlsx::save_atomic(&out, &a.wb).unwrap();
            let wb = sheetcore::xlsx::load(&out).unwrap();
            assert_eq!(wb.sheet(0).value(9, 11), Value::Number(333.));
            check_pivot(&wb, ext);
        }
    }
}

#[test]
fn parked_move_captures_computed_image_id_before_identity_renewal() {
    use crate::doc_session::TabSlot;
    use crate::test_env::{FixtureSheets, TestEnv};
    use sheetcore::{formula::recalc_all_force, cell_images::{CellImage,resolve}};
    let env=TestEnv::new("m3-computed-images");
    env.sc("SC_HOST_ADDR","127.0.0.1");
    env.sc("SC_AUTO_SHARE","0");
    let asset=|v:u8| CellImage { data:std::sync::Arc::new(vec![v;12]),ext:"png".into(),width:1,height:1,alt:v.to_string() };
    for conflict in [false,true] {
        let mut src=Workbook::new_blank();
        src.cell_images.insert("ID_A".into(),asset(32));
        src.cell_image_catalog.insert("ID_A".into());
        let sh=src.fixture_sheet_mut(0);
        sh.name="Source".into();
        sh.set(0,0,Cell { value:Value::text("ID_A"),formula:None });
        sh.set(0,1,cell_formula("=DISPIMG(A1,1)"));
        src.sheets.push(Sheet::new("Keep"));
        recalc_all_force(&mut src);
        let mut dst=Workbook::new_blank();
        if conflict {
            dst.cell_images.insert("ID_A".into(),asset(16));
            dst.cell_image_catalog.insert("ID_A".into());
        }
        let (mut h,mut guest,_) = connect_room(dst, "ImageOwner.xlsx",None);
        let mut a=make_app(src,"Mover");
        a.workspace.tabs.push(TabSlot::Parked(guest.park_current()));
        let i=a.workspace.tabs.len()-1;
        let ok=crate::structural_ops::transfer_sheet_to_workbook(&mut *a,0,i,false);
        assert_eq!(ok,!conflict,"{}",a.status);
        assert_eq!(a.wb.sheets.len(),2);
        if conflict {
            assert_eq!(h.wb.sheets.len(),1);
            assert!(a.status.contains("图片"));
            let TabSlot::Parked(t)=&a.workspace.tabs[i] else { panic!() };
            assert!(t.state.collab.pending_transfer_move.is_none());
            assert_eq!(t.core.wb.sheets.len(),1);
        } else {
            poll_until(&mut [&mut h,&mut a],10000,"image move",|p| {
                p[0].wb.sheets.len()==2 && p[1].wb.sheets.len()==1 &&
                matches!(&p[1].workspace.tabs[i],TabSlot::Parked(t) if t.state.collab.pending_transfer_move.is_none() && t.core.wb.sheets.len()==2)
            });
            let TabSlot::Parked(t)=&a.workspace.tabs[i] else { panic!() };
            for w in [&h.wb,&t.core.wb] {
                let f=w.sheet(1).formula_of(0,1).unwrap();
                let spec=resolve(w,1,0,1,f).unwrap();
                assert_eq!(w.cell_images[&spec.source],asset(32));
            }
        }
    }
}

fn transferred_self_reference(room: bool, copy: bool, title: &str) {
    use crate::doc_session::TabSlot;
    use crate::test_env::{FixtureSheets, TestEnv};
    use sheetcore::{formula::recalc_all_force, xlsx};
    let env = TestEnv::new("m3-self-reference");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_AUTO_SHARE", "0");
    let mut dst = Workbook::new_blank();
    dst.fixture_sheet_mut(0).name = title.into();
    dst.fixture_sheet_mut(0).set(0, 0, cell_num(99.));
    let mut src = Workbook::new_blank();
    let name = if title == "Ledger" { title.into() } else { format!("'{}'", title.replace('\'', "''")) };
    let original_formula = format!("={name}!A1");
    let sheet = src.fixture_sheet_mut(0);
    sheet.name = title.into();
    sheet.set(0, 0, cell_num(1.));
    sheet.set(0, 1, cell_formula(&original_formula));
    sheet.set(0, 2, cell_formula("=\"Ledger!A1\""));
    src.sheets.push(Sheet::new("Keep"));
    recalc_all_force(&mut src);
    assert_eq!(src.sheet(0).value(0,1), Value::Number(1.));
    let mut a = make_app(src, "Mover");
    let (mut host, mut target) = if room {
        let (h, g, _) = connect_room(dst, "Target.xlsx", None);
        (Some(h), g)
    } else {
        (None, make_app(dst, "Target"))
    };
    a.workspace.tabs.push(TabSlot::Parked(target.park_current()));
    let slot = a.workspace.tabs.len() - 1;
    assert!(crate::structural_ops::transfer_sheet_to_workbook(&mut *a, 0, slot, copy), "{}", a.status);
    if let Some(h) = &mut host {
        assert_eq!(a.wb.sheets.len(), 2);
        poll_until(&mut [h, &mut a], 10000, "renamed transfer", |p| {
            p[0].wb.sheets.len() == 2 && matches!(&p[1].workspace.tabs[slot],
                TabSlot::Parked(t) if t.core.wb.sheets.len() == 2 && t.state.collab.pending_transfer_move.is_none())
        });
    }
    assert_eq!(a.wb.sheets.len(), if copy { 2 } else { 1 });
    if copy {
        assert_eq!(a.wb.sheet(0).formula_of(0,1), Some(original_formula.as_str()));
    } else {
        assert_eq!(a.wb.sheet(0).name, "Keep");
    }
    let verify = |w: &Workbook| {
        assert_eq!(w.sheets.len(), 2);
        assert_eq!(w.sheet(0).value(0,0), Value::Number(99.));
        let placed = w.sheet(1);
        assert_eq!(placed.name, format!("{title} (2)"));
        assert_eq!(placed.value(0,0), Value::Number(1.));
        assert_eq!(placed.value(0,1), Value::Number(1.));
        assert!(placed.formula_of(0,1).is_some());
        assert_eq!(placed.value(0,2), Value::text("Ledger!A1"));
    };
    let inspect = |role: &str, w: &Workbook| {
        let mut independent = w.clone();
        recalc_all_force(&mut independent);
        let path = env.path(&format!("saved-{role}.xlsx"));
        xlsx::save_atomic(&path, &independent).unwrap();
        let mut restored = xlsx::load(&path).unwrap();
        verify(&independent);
        verify(&restored);
        recalc_all_force(&mut restored);
        verify(&restored);
        restored.fixture_sheet_mut(1).set(0,0,cell_num(73.));
        recalc_all_force(&mut restored);
        assert_eq!(restored.sheet(1).value(0,1), Value::Number(73.));
        assert_eq!(restored.sheet(0).value(0,0), Value::Number(99.));
    };
    let TabSlot::Parked(t) = &a.workspace.tabs[slot] else { panic!() };
    inspect("target", &t.core.wb);
    if let Some(h) = host { inspect("peer", &h.wb); }
}

#[test]
fn cross_book_transfer_renames_self_without_retargeting_a_string_literal() {
    for copy in [false, true] {
        for title in ["Ledger", "Q1 O'Brien"] {
            transferred_self_reference(false, copy, title);
        }
    }
}

#[test]
fn parked_room_transfer_commits_renamed_self_before_clearing_source() {
    for copy in [false, true] { transferred_self_reference(true, copy, "Ledger"); }
}

#[cfg(test)]
#[path = "m4x_11_external.rs"]
mod m4x_11;

#[cfg(test)]
mod m5p2d_sync;
