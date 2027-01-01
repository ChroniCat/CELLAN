//! Comprehensive multi-peer TCP room tests for Collaborative Canvas Objects
//! (introduced in Protocol Gen 5, active through current `PROTOCOL_GEN_CURRENT`):
//! Shapes/TextBoxes, Regular Charts + `OoxmlChartSaveReceipt`, Floating Pictures,
//! atomic Picture-to-Cell embed (`_xlfn.DISPIMG`), Undo/Redo, CAS/Lock/Protection arbitration,
//! late-join & delta reconnect, clean reopen takeover, `PROTOCOL_GEN_CURRENT <-> PROTOCOL_GEN_MIN_SUPPORTED` interop,
//! and BIFF8 `.xls` safety.

use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use sheetcore::canvas_sync::{CanvasPatchError, ChartDepthChange};
use sheetcore::cell_images::CellImage;
use sheetcore::charts::{Chart, ChartKind};
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::pic::Picture;
use sheetcore::protection::SheetProtection;
use sheetcore::sync::{CellShiftPhase, Peer};
use sheetcore::textbox::{ShapeArrowEnd, ShapeLineDash, TextBox};
use sheetcore::tx::CanvasObjectsPatch;

use crate::{SheetApp, net, session_lock};

// Valid 1x1 RGBA solid-red PNG (verified decodable by `image::load_from_memory`).
const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0,
    0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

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

fn make_chart_workbook() -> Workbook {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.name = "Report".into();
    sh.set(0, 0, cell_text("Month"));
    sh.set(0, 1, cell_text("Revenue"));
    sh.set(1, 0, cell_text("Jan"));
    sh.set(1, 1, cell_num(120.0));
    sh.set(2, 0, cell_text("Feb"));
    sh.set(2, 1, cell_num(180.0));
    sh.set(3, 0, cell_text("Mar"));
    sh.set(3, 1, cell_num(240.0));
    wb.dirty = false;
    wb
}

fn make_app_with_wb(wb: Workbook, name: &str) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.my_name = name.into();
    app.wb = wb;
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app
}

fn join_invite_guest(
    site: u32,
    name: &str,
    addr: &str,
    pw: &str,
    doc_title: &str,
) -> Box<SheetApp> {
    let mut guest = make_app_with_wb(Workbook::new_blank(), name);
    guest.dialogs.collab_chart_app.join_addr = addr.into();
    guest.doc.collab.room_password = pw.into();
    let net = net::join(site, name.into(), doc_title.into(), addr, pw.into())
        .expect("join invite guest");
    net.enable_fast_snapshot_handoff_with_styles(&guest.wb.styles);
    guest.doc.collab.peer = Some(Peer::new(site));
    guest.doc.collab.peers_list = vec![(site, name.into(), (site % 7) as u8)];
    guest.undo.set_site(site);
    guest.net = Some(net);
    guest
}

/// Joins as a client of this protocol generation that does not know the optional versions added
/// since (`chart_filter_version`, `cell_float_version`), and returns the host's answer.
fn join_as_older_client(addr: &str, pw: &str, doc: &str, site: u32) -> (std::net::TcpStream, serde_json::Value) {
    let stream = std::net::TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut w = stream.try_clone().unwrap();
    let mut r = BufReader::new(stream.try_clone().unwrap());
    let mut ch_line = String::new();
    r.read_line(&mut ch_line).unwrap();
    let ch: serde_json::Value = serde_json::from_str(ch_line.trim()).unwrap();
    let salt = sheetcore::wire::b64_decode(ch["salt"].as_str().unwrap()).unwrap();
    let room_salt = sheetcore::wire::b64_decode(ch["room_salt"].as_str().unwrap()).unwrap();
    let rk = sheetcore::wire::RoomKey::derive(pw, &room_salt);
    let mut sess = sheetcore::wire::Session::client_side(&rk, &salt);
    let hello = json!({
        "t": "Hello", "site": site, "name": format!("Older-{site}"), "doc": doc,
        "proof": rk.proof(ch["nonce"].as_u64().unwrap()), "auth": format!("older-{site}"),
        "protocol_gen": sheetcore::sync::PROTOCOL_GEN_CURRENT,
        "min_protocol_gen": sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
        "style_wire_version": sheetcore::sync::STYLE_WIRE_VERSION,
        "axis_structural_version": sheetcore::sync::AXIS_STRUCTURAL_VERSION,
        "base_hash": "", "reorder_tx": true, "cell_shifts_v2": true, "room_tx": true,
        "full_tx_overlay": true, "conditional_paste": true, "table_image_sync": true,
        "overlay_unicode_labels": true, "pivot_sync": true, "validation_sync": true,
        "table_filter_sync": true, "sort_permutation": true, "palette_styles": true,
        "binary_v3": false, "compact_v3": false
    });
    let mut sealed = sess.seal(&hello.to_string());
    sealed.push('\n');
    w.write_all(sealed.as_bytes()).unwrap();
    w.flush().unwrap();
    let mut resp_line = String::new();
    r.read_line(&mut resp_line).unwrap();
    let resp = serde_json::from_str(&sess.open(resp_line.trim()).unwrap()).unwrap();
    (stream, resp)
}

fn poll_until(
    apps: &mut [&mut SheetApp],
    desc: &str,
    mut cond: impl FnMut(&mut [&mut SheetApp]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        for app in apps.iter_mut() {
            app.poll_net();
            app.poll_save();
        }
        if cond(apps) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for: {desc}; statuses={:?}",
            apps.iter().map(|a| a.status.as_str()).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn make_picture(part: &str, name: &str, rect: (u32, u32, u32, u32)) -> Picture {
    Picture {
        part: part.into(),
        name: name.into(),
        rect,
        off: [0, 0, 120_000, 120_000],
        data: Some(Arc::new(PNG_1X1.to_vec())),
        ..Default::default()
    }
}

#[test]
fn collab_canvas_shapes_full_matrix_undo_redo_cas_prot_and_xlsx_roundtrip() {
    let env = crate::test_env::TestEnv::new("collab-canvas-shapes-matrix");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let shared_path = env.path("shapes_room.xlsx");
    sheetcore::xlsx::save_atomic(&shared_path, &make_chart_workbook()).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");

    // Disk-backed GuestA (via lock card) + Invite-code GuestB (blank workbook)
    let mut guest_a = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "GuestA");
    guest_a.join_lock(&info);
    let mut guest_b = join_invite_guest(3, "GuestB", &info.host, &info.secret, "shapes_room.xlsx");

    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "initial join for GuestA & GuestB",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
        },
    );

    // 1. Host creates a WPS Star12->Star8 shape parsed from OOXML drawing XML (with imported_guides),
    //    plus arrows, dash, rotation, and fill.
    let parsed_star = sheetcore::textbox::parse_drawing(
        r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><xdr:twoCellAnchor><xdr:from><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>5</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>5</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:sp><xdr:nvSpPr><xdr:cNvPr id="77" name="StarBadge"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr><a:prstGeom prst="star12"><a:avLst><a:gd name="adj" fmla="val 38000"/></a:avLst></a:prstGeom></xdr:spPr></xdr:sp><xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>"#,
    );
    let mut star_tb = parsed_star.into_iter().next().expect("parsed star12 shape");
    assert!(star_tb.imported_guides.is_some(), "fixture should carry imported_guides");
    let expected_kind = star_tb.kind;
    let mut after_tbs = host.wb.sheet(0).textboxes.clone();
    let shape1_id = sheetcore::textbox::next_stable_textbox_id(&after_tbs);
    star_tb.id = shape1_id;
    star_tb.name = "StarBadge".into();
    star_tb.text = "重点指标".into();
    star_tb.bold = true;
    star_tb.fill = Some([255, 220, 80]);
    star_tb.line = Some([40, 80, 160]);
    star_tb.line_dash = ShapeLineDash::Dash;
    star_tb.head_arrow = ShapeArrowEnd::Triangle;
    star_tb.rot_deg = 22.5;
    after_tbs.push(star_tb);
    let p1 = CanvasObjectsPatch::prepare_textboxes(&host.wb, 0, &after_tbs, "插入星形").unwrap();
    host.submit_canvas_objects_in_room(p1).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "host shape1 converges on all peers",
        |p| p.iter().all(|a| a.wb.sheet(0).textboxes.len() == 1),
    );
    for peer in [&host, &guest_a, &guest_b] {
        let tb = &peer.wb.sheet(0).textboxes[0];
        assert_eq!(tb.id, shape1_id);
        assert_eq!(tb.kind, expected_kind);
        assert_eq!(tb.text, "重点指标");
        assert_eq!(tb.rot_deg, 22.5);
        assert_eq!(tb.line_dash, ShapeLineDash::Dash);
        assert_eq!(tb.head_arrow, ShapeArrowEnd::Triangle);
        assert!(tb.imported_guides.is_some(), "imported_guides must survive wire sync");
    }

    // 2. GuestA edits text, rotates, and duplicates shape1; Host's local undo stack is NOT cleared!
    assert_eq!(host.undo.depth().0, 1, "host must keep its shape creation undo entry");
    let stale_before_edit = guest_b.wb.clone();
    let mut ga_tbs = guest_a.wb.sheet(0).textboxes.clone();
    ga_tbs[0].text = "访客A已修订".into();
    ga_tbs[0].rot_deg = 45.0;
    let mut dup = ga_tbs[0].clone();
    dup.id = sheetcore::textbox::next_stable_textbox_id(&ga_tbs);
    dup.name = "StarBadgeCopy".into();
    dup.from = (6, 0, 1, 0);
    dup.to = (9, 0, 5, 0);
    ga_tbs.push(dup);
    // Z-order swap: move duplicate behind original.
    ga_tbs.swap(0, 1);
    let p2 = CanvasObjectsPatch::prepare_textboxes(&guest_a.wb, 0, &ga_tbs, "修订并复制形状").unwrap();
    guest_a.submit_canvas_objects_in_room(p2).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "guest_a edit+duplicate+zorder converges",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).textboxes.len() == 2
                    && a.wb.sheet(0).textboxes[0].name == "StarBadgeCopy"
                    && a.wb.sheet(0).textboxes[1].text == "访客A已修订"
            })
        },
    );
    assert_eq!(
        host.undo.depth().0,
        1,
        "remote canvas object edit must NOT clear host's local undo stack"
    );

    // 3. Stale CAS conflict refusal: patch prepared against stale_before_edit is rejected cleanly.
    let mut stale_after = stale_before_edit.sheet(0).textboxes.clone();
    stale_after[0].text = "过期修改".into();
    let stale_patch =
        CanvasObjectsPatch::prepare_textboxes(&stale_before_edit, 0, &stale_after, "过期形状修改")
            .unwrap();
    let host_check = host.check_room_tx(
        3,
        CellShiftPhase::Forward,
        &sheetcore::room_tx::RoomTxPatch::CanvasObjects(stale_patch),
    );
    assert!(
        host_check.is_err(),
        "host CAS must reject stale CanvasObjectsPatch"
    );

    // 4. GuestA Undo -> Redo converges cleanly across all 3 peers.
    assert!(guest_a.apply_undo(false), "guest_a undo should dispatch room replay");
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "guest_a undo converges to 1 original shape",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).textboxes.len() == 1 && a.wb.sheet(0).textboxes[0].text == "重点指标"
            })
        },
    );
    assert!(guest_a.apply_undo(true), "guest_a redo should dispatch room replay");
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "guest_a redo converges back to 2 shapes",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).textboxes.len() == 2
                    && a.wb.sheet(0).textboxes[1].text == "访客A已修订"
            })
        },
    );

    // 5. Sheet protection (`ProtOp::EditObjects = false`) refuses both local prepare and host check.
    let mut prot = SheetProtection::default();
    prot.sheet = true;
    prot.perms.edit_objects = false;
    host.wb.sheet_mut(0).protection = Some(prot.clone());
    let mut blocked_tbs = guest_a.wb.sheet(0).textboxes.clone();
    blocked_tbs[0].text = "受保护修改".into();
    let blocked_patch =
        CanvasObjectsPatch::prepare_textboxes(&guest_a.wb, 0, &blocked_tbs, "受保护修改").unwrap();
    let prot_err = host
        .check_room_tx(
            2,
            CellShiftPhase::Forward,
            &sheetcore::room_tx::RoomTxPatch::CanvasObjects(blocked_patch),
        )
        .expect_err("ProtOp::EditObjects must reject remote canvas object mutation");
    assert!(prot_err.contains("受保护"), "unexpected error: {prot_err}");
    assert_eq!(
        CanvasObjectsPatch::prepare_textboxes(&host.wb, 0, &blocked_tbs, "本地受保护"),
        Err(CanvasPatchError::ProtectedSheet)
    );
    host.wb.sheet_mut(0).protection = None;

    // 6. Late joiners (invite blank GuestC + disk-backed GuestD) AND delta reconnect (GuestA) converge!
    let mut guest_c = join_invite_guest(4, "GuestC", &info.host, &info.secret, "shapes_room.xlsx");
    let mut guest_d = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "GuestD");
    guest_d.join_lock(&info);
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b, &mut guest_c, &mut guest_d],
        "late joiners GuestC & GuestD converge on 2 shapes",
        |p| {
            p[3].doc.collab.joined_doc
                && !p[3].doc.collab.in_snapshot
                && p[4].doc.collab.joined_doc
                && !p[4].doc.collab.in_snapshot
                && p[3].wb.sheet(0).textboxes.len() == 2
                && p[4].wb.sheet(0).textboxes.len() == 2
        },
    );

    // Disconnect GuestA, host adds shape3 while GuestA is offline, GuestA reconnects via delta resume.
    guest_a.net.as_ref().unwrap().request_snapshot_resync();
    let mut host_tbs3 = host.wb.sheet(0).textboxes.clone();
    let id3 = sheetcore::textbox::next_stable_textbox_id(&host_tbs3);
    host_tbs3.push(TextBox {
        id: id3,
        name: "OfflineDeltaShape".into(),
        text: "断线期间新增".into(),
        ..Default::default()
    });
    let p3 = CanvasObjectsPatch::prepare_textboxes(&host.wb, 0, &host_tbs3, "新增第3个形状").unwrap();
    host.submit_canvas_objects_in_room(p3).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b, &mut guest_c, &mut guest_d],
        "all peers including reconnecting GuestA converge to 3 shapes",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).textboxes.len() == 3
                    && a.wb.sheet(0).textboxes[2].text == "断线期间新增"
            })
        },
    );

    // 7. Delegated save from GuestA -> Host saves `.xlsx` -> GuestA dirty clears -> reopen verifies!
    assert!(
        guest_a.host_receipt_covers_workbook(),
        "GuestA must be covered by host receipt after collaborative shape mutations"
    );
    guest_a.save(false);
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b, &mut guest_c, &mut guest_d],
        "delegated save clears dirty on host & GuestA",
        |p| !p[0].wb.dirty && !p[1].wb.dirty && !p[1].wb.sheet(0).textboxes_dirty,
    );
    let reopened = sheetcore::xlsx::load(&shared_path).expect("reload saved shapes xlsx");
    assert_eq!(reopened.sheet(0).textboxes.len(), 3);
    assert_eq!(reopened.sheet(0).textboxes[1].text, "访客A已修订");
    assert_eq!(reopened.sheet(0).textboxes[2].text, "断线期间新增");

    guest_d.leave_session();
    guest_c.leave_session();
    guest_b.leave_session();
    guest_a.leave_session();
    host.leave_session();
}

#[test]
fn collab_canvas_charts_delegated_save_ooxml_receipt_post_save_delete_undo_and_failover() {
    let env = crate::test_env::TestEnv::new("collab-canvas-charts-ooxml-receipt");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let shared_path = env.path("charts_room.xlsx");
    let mut seed_wb = make_chart_workbook();
    let initial_chart = sheetcore::chart_write::chart_from_selection(
        seed_wb.sheet(0),
        &seed_wb.sheet(0).name,
        (0, 0, 3, 1),
        "初始营收图",
        ChartKind::Column,
    );
    seed_wb.sheet_mut(0).charts.push(initial_chart);
    seed_wb.sheet_mut(0).charts_dirty = true;
    sheetcore::xlsx::save_atomic(&shared_path, &seed_wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Host");
    assert_eq!(host.wb.sheet(0).charts.len(), 1);
    assert!(!host.wb.sheet(0).charts[0].part.is_empty());
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");

    let mut guest_a = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "GuestA");
    guest_a.join_lock(&info);
    let mut guest_b = join_invite_guest(3, "GuestB", &info.host, &info.secret, "charts_room.xlsx");

    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "invite GuestB receives initial regular chart with no collab_skipped_charts notice",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
                && p[2].wb.sheet(0).charts.len() == 1
        },
    );
    assert_ne!(
        guest_b.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("collab_skipped_charts"),
        "Gen 5 invite guest must receive regular charts without skipped-chart warning"
    );

    // 1. GuestA inserts a NEW regular chart (`part == ""`, `drawing == ""`).
    let mut new_chart = sheetcore::chart_write::chart_from_selection(
        guest_a.wb.sheet(0),
        &guest_a.wb.sheet(0).name,
        (0, 0, 3, 1),
        "访客新增折线图",
        ChartKind::Line,
    );
    new_chart.anchor = (2, 4, 14, 10);
    let mut after_charts = guest_a.wb.sheet(0).charts.to_vec();
    after_charts.push(new_chart);
    let deleted_unchanged = guest_a.wb.sheet(0).deleted_charts.clone();
    let ins_patch = CanvasObjectsPatch::prepare_charts(
        &guest_a.wb,
        0,
        &after_charts,
        &deleted_unchanged,
        "插入折线图",
    )
    .unwrap();
    guest_a.submit_canvas_objects_in_room(ins_patch).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "new regular chart converges across all peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).charts.len() == 2
                    && a.wb.sheet(0).charts[1].title == "访客新增折线图"
            })
        },
    );
    assert!(guest_a.wb.sheet(0).charts[1].part.is_empty());
    assert!(
        guest_a.host_receipt_covers_workbook(),
        "GuestA must be covered for delegated save after inserting a chart"
    );

    // 2. Delegated Host Save: Host writes `.xlsx` and broadcasts `OoxmlChartSaveReceipt` in `Msg::Saved`!
    guest_a.save(false);
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "delegated save stamps persisted (part, drawing) onto GuestA & GuestB",
        |p| {
            !p[0].wb.dirty
                && !p[1].wb.dirty
                && !p[0].wb.sheet(0).charts[1].part.is_empty()
                && p[1].wb.sheet(0).charts[1].part == p[0].wb.sheet(0).charts[1].part
                && p[1].wb.sheet(0).charts[1].drawing == p[0].wb.sheet(0).charts[1].drawing
                && !p[1].wb.sheet(0).charts[1].content_dirty
                && p[2].wb.sheet(0).charts[1].part == p[0].wb.sheet(0).charts[1].part
        },
    );
    let persisted_part = host.wb.sheet(0).charts[1].part.clone();
    let persisted_drawing = host.wb.sheet(0).charts[1].drawing.clone();
    assert!(!persisted_part.is_empty() && !persisted_drawing.is_empty());
    assert!(guest_a.host_receipt_covers_workbook());

    // 3. Post-save edit + post-save delete + Undo -> Redo (zero duplication, zero resurrection!).
    let mut edited_charts = guest_a.wb.sheet(0).charts.to_vec();
    edited_charts[1].title = "保存后改名折线图".into();
    edited_charts[1].content_dirty = true;
    let edit_patch = CanvasObjectsPatch::prepare_charts(
        &guest_a.wb,
        0,
        &edited_charts,
        &guest_a.wb.sheet(0).deleted_charts,
        "修改图表标题",
    )
    .unwrap();
    guest_a.submit_canvas_objects_in_room(edit_patch).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "post-save chart edit converges",
        |p| p.iter().all(|a| a.wb.sheet(0).charts[1].title == "保存后改名折线图"),
    );

    // Delete the persisted second chart.
    let mut after_del = guest_a.wb.sheet(0).charts.to_vec();
    let removed = after_del.remove(1);
    let mut deleted_after = guest_a.wb.sheet(0).deleted_charts.clone();
    deleted_after.push((removed.drawing.clone(), removed.part.clone()));
    let del_patch = CanvasObjectsPatch::prepare_charts(
        &guest_a.wb,
        0,
        &after_del,
        &deleted_after,
        "删除图表",
    )
    .unwrap();
    guest_a.submit_canvas_objects_in_room(del_patch).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "post-save chart delete records deleted_charts on all peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).charts.len() == 1
                    && a.wb
                        .sheet(0)
                        .deleted_charts
                        .contains(&(persisted_drawing.clone(), persisted_part.clone()))
            })
        },
    );

    // Undo delete -> restores chart with its persisted (part, drawing) and clears deleted_charts!
    assert!(guest_a.apply_undo(false));
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "undo post-save chart delete restores persisted part without duplication",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).charts.len() == 2
                    && a.wb.sheet(0).charts[1].part == persisted_part
                    && a.wb.sheet(0).deleted_charts.is_empty()
            })
        },
    );

    // Redo delete -> removes chart again and restores deleted_charts entry!
    assert!(guest_a.apply_undo(true));
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "redo post-save chart delete removes chart again",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).charts.len() == 1
                    && a.wb
                        .sheet(0)
                        .deleted_charts
                        .contains(&(persisted_drawing.clone(), persisted_part.clone()))
            })
        },
    );

    // 4. Second delegated save persists the deletion & purges `deleted_charts` on BOTH Host and GuestA!
    guest_a.save(false);
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "second delegated save purges deleted_charts and clears dirty",
        |p| {
            !p[0].wb.dirty
                && !p[1].wb.dirty
                && p[0].wb.sheet(0).deleted_charts.is_empty()
                && p[1].wb.sheet(0).deleted_charts.is_empty()
        },
    );
    let reopened = sheetcore::xlsx::load(&shared_path).expect("reload after chart deletion");
    assert_eq!(
        reopened.sheet(0).charts.len(),
        1,
        "deleted chart must NOT resurrect in saved .xlsx"
    );
    assert_eq!(reopened.sheet(0).charts[0].title, "初始营收图");

    // 5. Clean-leave reopen takeover: all peers leave cleanly, GuestA starts a fresh host session
    //    with its local workbook, edits the surviving chart, and saves `.xlsx` with zero duplicates.
    //    (True online `promote_to_host` failover without leaving/saving is covered in
    //    `sheet_filter_room_tests::m5p3d2_693_online_promote_to_host_failover_preserves_unsaved_filter_chart_hidden_rows_and_subtotal`.)
    guest_b.leave_session();
    host.leave_session();
    guest_a.leave_session();
    guest_a.start_host();
    let mut failover_charts = guest_a.wb.sheet(0).charts.to_vec();
    failover_charts[0].title = "接管后更新营收图".into();
    failover_charts[0].content_dirty = true;
    let fo_patch = CanvasObjectsPatch::prepare_charts(
        &guest_a.wb,
        0,
        &failover_charts,
        &guest_a.wb.sheet(0).deleted_charts,
        "接管后编辑图表",
    )
    .unwrap();
    guest_a.submit_canvas_objects_in_room(fo_patch).unwrap();
    poll_until(
        &mut [&mut guest_a],
        "new host commits chart edit after failover",
        |p| p[0].wb.sheet(0).charts[0].title == "接管后更新营收图",
    );
    assert!(
        guest_a.wb.dirty && guest_a.wb.sheet(0).charts_dirty && guest_a.wb.sheet(0).charts[0].content_dirty,
        "after failover edit: dirty={} charts_dirty={} content_dirty={} part={:?} status={}",
        guest_a.wb.dirty,
        guest_a.wb.sheet(0).charts_dirty,
        guest_a.wb.sheet(0).charts[0].content_dirty,
        guest_a.wb.sheet(0).charts[0].part,
        guest_a.status,
    );
    guest_a.save(false);
    poll_until(&mut [&mut guest_a], "new host saves .xlsx", |p| {
        p[0].tasks.saving.is_none() && !p[0].wb.dirty
    });
    assert!(
        !guest_a.doc.load.notice.as_ref().is_some_and(|n| n.tag == Some("save_err")),
        "failover save must not fail: status={} notice={:?}",
        guest_a.status,
        guest_a.doc.load.notice
    );
    let reopened_failover = sheetcore::xlsx::load(&shared_path).expect("reload after failover save");
    assert_eq!(reopened_failover.sheet(0).charts.len(), 1);
    assert_eq!(
        reopened_failover.sheet(0).charts[0].title,
        "接管后更新营收图",
        "status={} path={:?} part={:?} drawing={:?}",
        guest_a.status,
        guest_a.wb.path,
        guest_a.wb.sheet(0).charts[0].part,
        guest_a.wb.sheet(0).charts[0].drawing,
    );

    guest_a.leave_session();
}

#[test]
fn collab_canvas_pictures_zero_byte_metadata_combined_delete_embed_dispimg_and_limits() {
    let env = crate::test_env::TestEnv::new("collab-canvas-pics-embed");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let shared_path = env.path("pics_room.xlsx");
    let mut seed_wb = make_chart_workbook();
    let mut ch = Chart::default();
    ch.title = "DepthChart".into();
    ch.anchor = (2, 4, 12, 9);
    ch.picture_depth = 1;
    seed_wb.sheet_mut(0).charts.push(ch);
    seed_wb.sheet_mut(0).charts_dirty = true;
    sheetcore::xlsx::save_atomic(&shared_path, &seed_wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Host");
    host.wb.sheet_mut(0).charts[0].picture_depth = 1;
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");

    let mut guest_a = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "GuestA");
    guest_a.join_lock(&info);
    let mut guest_b = join_invite_guest(3, "GuestB", &info.host, &info.secret, "pics_room.xlsx");
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "initial join for picture room",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
        },
    );

    // 1. Oversized single floating picture (> 8 MiB) is rejected upfront.
    let huge_pic = Picture {
        part: "xl/media/huge.png".into(),
        name: "Huge".into(),
        rect: (1, 1, 5, 5),
        data: Some(Arc::new(vec![0u8; sheetcore::canvas_sync::MAX_CANVAS_PICTURE_BYTES + 1])),
        ..Default::default()
    };
    assert!(matches!(
        CanvasObjectsPatch::prepare_pictures(&guest_a.wb, 0, &[huge_pic], vec![], "超大图片"),
        Err(CanvasPatchError::PictureTooLarge { .. })
    ));

    // 2. GuestA inserts 2 floating pictures + 1 textbox in one atomic combined patch.
    let pic0 = make_picture("xl/media/logo0.png", "Logo0", (1, 1, 4, 4));
    let pic1 = make_picture("xl/media/logo1.png", "Logo1", (6, 1, 9, 4));
    let tb0 = TextBox {
        id: 101,
        name: "CaptionBox".into(),
        text: "图注".into(),
        ..Default::default()
    };
    let ins_patch = CanvasObjectsPatch::prepare_pictures_and_textboxes(
        &guest_a.wb,
        0,
        &[pic0.clone(), pic1.clone()],
        vec![],
        &[tb0],
        "插入图片与图注",
    )
    .unwrap();
    assert_eq!(ins_patch.picture_assets.len(), 2);
    guest_a.submit_canvas_objects_in_room(ins_patch).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "2 pictures + 1 textbox converge with bytes",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).pictures.len() == 2
                    && a.wb.sheet(0).pictures[0].data.as_deref() == Some(&PNG_1X1.to_vec())
                    && a.wb.sheet(0).pictures[1].data.as_deref() == Some(&PNG_1X1.to_vec())
                    && a.wb.sheet(0).textboxes.len() == 1
            })
        },
    );

    // 3. Pure metadata edit (move/resize/crop/rotate/z-order) carries ZERO image bytes on wire!
    let mut moved_pics = guest_a.wb.sheet(0).pictures.clone();
    moved_pics[0].rect = (2, 2, 5, 5);
    moved_pics[0].crop = [0.05, 0.05, 0.1, 0.1];
    moved_pics[0].rot_deg = 15.0;
    moved_pics.swap(0, 1);
    let meta_patch =
        CanvasObjectsPatch::prepare_pictures(&guest_a.wb, 0, &moved_pics, vec![], "移动旋转图片")
            .unwrap();
    assert!(
        meta_patch.picture_assets.is_empty(),
        "pure metadata edit must transmit 0 picture bytes on the wire"
    );
    guest_a.submit_canvas_objects_in_room(meta_patch).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "zero-byte metadata edit converges keeping intact PNG bytes",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).pictures.len() == 2
                    && a.wb.sheet(0).pictures[0].part == "xl/media/logo1.png"
                    && a.wb.sheet(0).pictures[1].part == "xl/media/logo0.png"
                    && a.wb.sheet(0).pictures[1].rot_deg == 15.0
                    && a.wb.sheet(0).pictures[1].data.as_deref() == Some(&PNG_1X1.to_vec())
            })
        },
    );

    // 4. Atomic combined delete (pic[0] + textbox[0] + chart.picture_depth 1 -> 0), then Undo -> Redo.
    let mut pics_after_del = guest_a.wb.sheet(0).pictures.clone();
    pics_after_del.remove(0);
    let chart_part = guest_a.wb.sheet(0).charts[0].part.clone();
    let comb_del = CanvasObjectsPatch::prepare_pictures_and_textboxes(
        &guest_a.wb,
        0,
        &pics_after_del,
        vec![ChartDepthChange {
            chart_index: 0,
            chart_part,
            before_depth: Some(1),
            after_depth: Some(0),
        }],
        &[],
        "删除选中图片与形状",
    )
    .unwrap();
    guest_a.submit_canvas_objects_in_room(comb_del).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "combined delete converges across all peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).pictures.len() == 1
                    && a.wb.sheet(0).textboxes.is_empty()
                    && a.wb.sheet(0).charts[0].picture_depth == 0
            })
        },
    );

    // Undo restores deleted picture (with PNG bytes on invite GuestB!), textbox, and chart.picture_depth == 1!
    assert!(guest_a.apply_undo(false));
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "undo combined delete restores pic bytes, textbox, and chart.picture_depth",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).pictures.len() == 2
                    && a.wb.sheet(0).pictures[0].data.as_deref() == Some(&PNG_1X1.to_vec())
                    && a.wb.sheet(0).textboxes.len() == 1
                    && a.wb.sheet(0).charts[0].picture_depth == 1
            })
        },
    );
    assert!(guest_a.apply_undo(true));
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "redo combined delete removes pic0 + textbox again",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).pictures.len() == 1
                    && a.wb.sheet(0).textboxes.is_empty()
                    && a.wb.sheet(0).charts[0].picture_depth == 0
            })
        },
    );

    // 5. Atomic `pic_embed_in_cell` (`_xlfn.DISPIMG`): lock conflict refusal, then commit + Undo + Redo + `.xlsx` roundtrip!
    let embed_asset = CellImage {
        data: Arc::new(PNG_1X1.to_vec()),
        width: 1,
        height: 1,
        ext: "png".into(),
        alt: "Logo0".into(),
    };
    let image_id = "ID_EMBED_LOGO0".to_string();
    let embed_patch = CanvasObjectsPatch::prepare_embed_picture_to_cell(
        &guest_a.wb,
        0,
        0,
        (2, 2),
        image_id.clone(),
        embed_asset,
        "图片嵌入单元格",
    )
    .unwrap();

    // Host holds edit lock on C3 (2, 2) -> GuestA embed request must be rejected cleanly both
    // by local preflight (when lock is known locally) AND by host arbitration (lock race)!
    host.sel = (2, 2);
    host.sel_end = (2, 2);
    host.begin_edit(Some("占用中".into()));
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "host edit lock on C3 propagates to host & guest_a",
        |p| {
            p[0].doc.collab.locks.is_locked_by_other(0, 2, 2, 2)
                && p[1].doc.collab.locks.is_locked_by_other(0, 2, 2, 2)
        },
    );
    let local_err = guest_a
        .submit_canvas_objects_in_room(embed_patch.clone())
        .expect_err("guest_a local preflight must reject embed onto locked C3");
    assert!(
        local_err.contains("其他成员编辑") || local_err.contains("正在编辑"),
        "unexpected local lock error: {local_err}"
    );
    // Simulate lock race where guest_a hasn't received the lock packet yet -> host still rejects!
    guest_a.doc.collab.locks = sheetcore::sync::LockTable::default();
    guest_a.submit_canvas_objects_in_room(embed_patch.clone()).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "guest_a embed rejected by host arbitration while C3 is locked by host",
        |p| {
            !p[1].net.as_ref().unwrap().pending_structure()
                && (p[1].status.contains("其他成员编辑") || p[1].status.contains("正在编辑"))
        },
    );
    assert_eq!(host.wb.sheet(0).pictures.len(), 1);
    assert!(host.wb.sheet(0).get(2, 2).is_none());

    // Host cancels edit -> releases lock -> GuestA embed succeeds atomically on all peers!
    host.cancel_edit();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "host releases C3 lock",
        |p| !p[0].doc.collab.locks.is_locked_by_other(0, 2, 2, 2),
    );
    guest_a.submit_canvas_objects_in_room(embed_patch).unwrap();
    let expected_formula = format!("_xlfn.DISPIMG(\"{image_id}\",1)");
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "embed picture into C3 converges atomically on all peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).pictures.is_empty()
                    && a.wb.cell_images.contains_key(&image_id)
                    && a.wb
                        .sheet(0)
                        .get(2, 2)
                        .is_some_and(|c| c.formula.as_deref() == Some(expected_formula.as_str()))
            })
        },
    );

    // Undo embed -> floating picture restored WITH bytes, C3 restored empty, cell_images cleaned!
    assert!(guest_a.apply_undo(false));
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "undo embed restores floating picture bytes and clears C3",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).pictures.len() == 1
                    && a.wb.sheet(0).pictures[0].data.as_deref() == Some(&PNG_1X1.to_vec())
                    && a.wb
                        .sheet(0)
                        .get(2, 2)
                        .is_none_or(|c| c.formula.is_none() && c.value == Value::Empty)
                    && !a.wb.cell_images.contains_key(&image_id)
            })
        },
    );

    // Redo embed + delegated `.xlsx` save + disk reload roundtrip!
    assert!(guest_a.apply_undo(true));
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "redo embed restores DISPIMG on all peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).pictures.is_empty()
                    && a.wb.cell_images.contains_key(&image_id)
                    && a.wb
                        .sheet(0)
                        .get(2, 2)
                        .is_some_and(|c| c.formula.as_deref() == Some(expected_formula.as_str()))
            })
        },
    );
    guest_a.save(false);
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "delegated save after embed completes cleanly",
        |p| !p[0].wb.dirty && !p[1].wb.dirty,
    );
    let reopened = sheetcore::xlsx::load(&shared_path).expect("reload embedded dispimg xlsx");
    assert!(reopened.sheet(0).pictures.is_empty());
    assert!(reopened.cell_images.contains_key(&image_id));
    assert!(
        reopened
            .sheet(0)
            .get(2, 2)
            .is_some_and(|c| c.formula.as_deref().is_some_and(|f| {
                sheetcore::cell_images::resolve(&reopened, 0, 2, 2, f)
                    .is_some_and(|spec| !spec.remote && spec.source == image_id)
            })),
        "reopened C3 must resolve to embedded DISPIMG {image_id:?}, got {:?}",
        reopened.sheet(0).get(2, 2)
    );

    guest_b.leave_session();
    guest_a.leave_session();
    host.leave_session();
}

#[test]
fn collab_canvas_gen5_gen4_interop_and_biff8_fail_closed_safety() {
    let env = crate::test_env::TestEnv::new("collab-canvas-gen5-gen4-biff8");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // --- Part A: current (`PROTOCOL_GEN_CURRENT`) <-> N-1 (`PROTOCOL_GEN_MIN_SUPPORTED`) interop gate ---
    let xlsx_path = env.path("interop.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &make_chart_workbook()).unwrap();
    let mut host = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&xlsx_path).expect("host lock card");
    let mut guest5 = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Guest5");
    guest5.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest5], "guest5 joins", |p| {
        p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot
    });
    assert!(host.net.as_ref().unwrap().supports_canvas_object_tx());

    let port = host.net.as_ref().unwrap().port;
    let pw = info.secret.clone();
    let handshake_peer = move |site: u32, proto_gen: u16, table_filter_sync: bool| {
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut r = BufReader::new(stream.try_clone().unwrap());
        let mut ch_line = String::new();
        r.read_line(&mut ch_line).unwrap();
        let ch: serde_json::Value = serde_json::from_str(ch_line.trim()).unwrap();
        let salt = sheetcore::wire::b64_decode(ch["salt"].as_str().unwrap()).unwrap();
        let room_salt = sheetcore::wire::b64_decode(ch["room_salt"].as_str().unwrap()).unwrap();
        let rk = sheetcore::wire::RoomKey::derive(&pw, &room_salt);
        let mut sess = sheetcore::wire::Session::client_side(&rk, &salt);
        let hello = json!({
            "t": "Hello", "site": site, "name": format!("Gen{proto_gen}Peer{site}"), "doc": "interop.xlsx",
            "proof": rk.proof(ch["nonce"].as_u64().unwrap()), "auth": format!("g{proto_gen}-{site}"),
            "protocol_gen": proto_gen,
            "min_protocol_gen": proto_gen - 1,
            "base_hash": "", "reorder_tx": true, "cell_shifts_v2": true, "room_tx": true,
            "full_tx_overlay": true, "conditional_paste": true, "table_image_sync": true,
            "overlay_unicode_labels": true, "pivot_sync": true, "validation_sync": true,
            "table_filter_sync": table_filter_sync, "sort_permutation": true, "palette_styles": true,
            "binary_v3": false, "compact_v3": false
        });
        let mut sealed = sess.seal(&hello.to_string());
        sealed.push('\n');
        w.write_all(sealed.as_bytes()).unwrap();
        w.flush().unwrap();
        let mut resp_line = String::new();
        r.read_line(&mut resp_line).unwrap();
        let resp: serde_json::Value =
            serde_json::from_str(&sess.open(resp_line.trim()).unwrap()).unwrap();
        (stream, resp)
    };

    // Retired generations (below `PROTOCOL_GEN_MIN_SUPPORTED`, including `min_gen - 1`) are denied at handshake.
    let min_gen = sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED;
    for generation in [4, 5, 6, min_gen - 1] {
        let jh = std::thread::spawn({
            let f = handshake_peer.clone();
            move || f(19, generation, true)
        });
        poll_until(&mut [&mut host, &mut guest5], "wait retired peer denial", |_| jh.is_finished());
        let (_, retired) = jh.join().unwrap();
        assert_eq!(retired["t"], "Denied", "{retired}");
        assert!(
            retired["reason"].as_str().unwrap_or("").contains("升级"),
            "expected upgrade guidance on Gen {generation} handshake denial: {retired}"
        );
    }

    // Missing `table_filter_sync` on an N-1 peer gates SheetFilter without disabling CanvasObjects.
    let jh = std::thread::spawn({
        let f = handshake_peer.clone();
        move || f(20, min_gen, false)
    });
    poll_until(&mut [&mut host, &mut guest5], "wait limited N-1 handshake", |_| jh.is_finished());
    let (limited_stream, welcome) = jh.join().unwrap();
    assert_eq!(welcome["t"], "Welcome", "{welcome}");
    poll_until(
        &mut [&mut host, &mut guest5],
        "host keeps canvas_object_tx enabled while gating sheet filter for limited N-1 peer",
        |p| {
            p[0].net.as_ref().unwrap().supports_canvas_object_tx()
                && !p[0].net.as_ref().unwrap().supports_sheet_filter_sync()
        },
    );

    let tb_patch = CanvasObjectsPatch::prepare_textboxes(
        &host.wb,
        0,
        &[TextBox {
            id: 1,
            name: "Box1".into(),
            text: "Hi".into(),
            ..Default::default()
        }],
        "插入形状",
    )
    .unwrap();
    // CanvasObjects commits cleanly with limited N-1 peer online!
    host.submit_canvas_objects_in_room(tb_patch).unwrap();
    poll_until(
        &mut [&mut host, &mut guest5],
        "canvas patch commits while limited N-1 peer is online",
        |p| p.iter().all(|a| a.wb.sheet(0).textboxes.len() == 1),
    );
    drop(limited_stream);
    poll_until(
        &mut [&mut host, &mut guest5],
        "host re-enables sheet_filter_sync after limited N-1 peer leaves",
        |p| p[0].net.as_ref().unwrap().supports_sheet_filter_sync(),
    );

    guest5.leave_session();
    host.leave_session();

    // --- Part B: BIFF8 `.xls` fail-closed safety ---
    let xls_fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/office-compat/metadata.xls");
    let xls_path = env.path("legacy_canvas.xls");
    std::fs::copy(&xls_fixture, &xls_path).expect("copy real BIFF8 .xls fixture");
    let orig_bytes = std::fs::read(&xls_path).unwrap();
    let (xls_wb, _) = sheetcore::xlsx::load_diag(&xls_path).unwrap();
    assert!(xls_wb.biff8_source.is_some(), "fixture must load as BIFF8 .xls");

    let mut xls_host = make_app_with_wb(xls_wb, "XlsHost");
    xls_host.start_host();
    let xls_info = session_lock::read(&xls_path).expect("xls host lock card");
    let (xls_guest_wb, _) = sheetcore::xlsx::load_diag(&xls_path).unwrap();
    let mut xls_guest = make_app_with_wb(xls_guest_wb, "XlsGuest");
    xls_guest.join_lock(&xls_info);
    poll_until(&mut [&mut xls_host, &mut xls_guest], "xls guest joins", |p| {
        p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot
    });

    let xls_tb_patch = CanvasObjectsPatch::prepare_textboxes(
        &xls_guest.wb,
        0,
        &[TextBox {
            id: 7,
            name: "XlsShape".into(),
            text: "BIFF8测试".into(),
            ..Default::default()
        }],
        "插入形状",
    )
    .unwrap();
    xls_guest.submit_canvas_objects_in_room(xls_tb_patch).unwrap();
    poll_until(
        &mut [&mut xls_host, &mut xls_guest],
        "xls shape patch converges in memory",
        |p| p.iter().all(|a| a.wb.sheet(0).textboxes.len() == 1),
    );

    // Host attempts in-place `.xls` save -> must FAIL CLOSED preserving original `.xls` bytes
    // and NOT clearing guest dirty via bogus `Biff8SaveReceipt`!
    xls_host.save(false);
    poll_until(
        &mut [&mut xls_host, &mut xls_guest],
        "xls host save finishes failing closed",
        |p| p[0].tasks.saving.is_none(),
    );
    assert_eq!(
        std::fs::read(&xls_path).unwrap(),
        orig_bytes,
        "BIFF8 .xls original bytes MUST remain untouched on canvas-object in-place save refusal"
    );
    assert!(
        xls_host.wb.dirty && xls_guest.wb.dirty,
        "dirty flags must remain true after fail-closed BIFF8 save refusal"
    );

    xls_guest.leave_session();
    xls_host.leave_session();
}

#[test]
fn collab_canvas_stale_watermark_ooxml_chart_receipt_preserves_content_dirty_for_failover() {
    let env = crate::test_env::TestEnv::new("collab-canvas-stale-wm-ooxml");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let shared_path = env.path("stale_chart_room.xlsx");
    sheetcore::xlsx::save_atomic(&shared_path, &make_chart_workbook()).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");

    let mut guest_a = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "GuestA");
    guest_a.join_lock(&info);
    let mut guest_b =
        join_invite_guest(3, "GuestB", &info.host, &info.secret, "stale_chart_room.xlsx");
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "initial join for stale-watermark chart receipt test",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
        },
    );

    // 1. GuestA creates a new regular chart (`part == ""`, `drawing == ""`).
    let mut new_chart = sheetcore::chart_write::chart_from_selection(
        guest_a.wb.sheet(0),
        &guest_a.wb.sheet(0).name,
        (0, 0, 3, 1),
        "初版折线图",
        ChartKind::Line,
    );
    new_chart.anchor = (2, 4, 14, 10);
    let ins_patch = CanvasObjectsPatch::prepare_charts(
        &guest_a.wb,
        0,
        &[new_chart],
        &[],
        "插入折线图",
    )
    .unwrap();
    guest_a.submit_canvas_objects_in_room(ins_patch).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "new chart converges before host starts save",
        |p| p.iter().all(|a| a.wb.sheet(0).charts.len() == 1),
    );
    assert!(guest_a.wb.sheet(0).charts[0].part.is_empty());

    // 2. Host snapshots save watermark `w1` & produces a real `OoxmlChartSaveReceipt` from disk save
    //    WITHOUT broadcasting `Msg::Saved` yet (simulating in-flight background host save).
    let stale_clock = host.doc.collab.peer.as_ref().map_or(0, |p| p.clock);
    let stale_cursor = host.net.as_ref().unwrap().current_watermark_cursor();
    let save_receipt = sheetcore::xlsx::save_atomic_with_receipt(&shared_path, &host.wb).unwrap();
    let mut host_snapshot_after_save = host.wb.clone();
    save_receipt.adopt_document(&mut host_snapshot_after_save, &shared_path, true);
    let ooxml_receipt = save_receipt
        .ooxml_chart_save_receipt(&host_snapshot_after_save)
        .expect("persisted new chart must emit OoxmlChartSaveReceipt");
    let assigned_part = ooxml_receipt.assigned_parts[0].2.clone();
    let assigned_drawing = ooxml_receipt.assigned_parts[0].3.clone();
    assert!(!assigned_part.is_empty() && !assigned_drawing.is_empty());

    // 3. Concurrent post-save edit arrives BEFORE the stale `Msg::Saved` reaches GuestA!
    let mut edited = guest_a.wb.sheet(0).charts.to_vec();
    edited[0].title = "并发新标题".into();
    edited[0].content_dirty = true;
    let edit_patch = CanvasObjectsPatch::prepare_charts(
        &guest_a.wb,
        0,
        &edited,
        &guest_a.wb.sheet(0).deleted_charts,
        "并发修改图表标题",
    )
    .unwrap();
    guest_a.submit_canvas_objects_in_room(edit_patch).unwrap();
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "concurrent post-save chart edit advances watermark beyond w1",
        |p| p.iter().all(|a| a.wb.sheet(0).charts[0].title == "并发新标题"),
    );
    assert!(guest_a.wb.sheet(0).charts[0].content_dirty);

    // 4. Now the stale-watermark `Msg::Saved` (`w1 < w2`) arrives on GuestA!
    //    It MUST backfill `(part, drawing)` AND keep `wb.dirty`, `charts_dirty`, AND `content_dirty == true`!
    host.net
        .as_ref()
        .unwrap()
        .notify_saved_receipt_with_receipts(stale_clock, stale_cursor, None, Some(ooxml_receipt));
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "stale Msg::Saved backfills (part, drawing) onto GuestA",
        |p| {
            p[1].wb.sheet(0).charts[0].part == assigned_part
                && p[1].wb.sheet(0).charts[0].drawing == assigned_drawing
        },
    );
    assert!(
        guest_a.wb.dirty,
        "stale watermark Msg::Saved must NOT clear guest wb.dirty"
    );
    assert!(
        guest_a.wb.sheet(0).charts_dirty,
        "stale watermark Msg::Saved must NOT clear guest charts_dirty"
    );
    assert!(
        guest_a.wb.sheet(0).charts[0].content_dirty,
        "stale watermark Msg::Saved must preserve content_dirty=true for concurrent post-save chart edit"
    );
    assert!(
        guest_a.host_receipt_covers_workbook(),
        "lockstep synced_structural_meta.charts must keep delegated save coverage intact"
    );

    // 5. Direct save-copy verification on GuestA and invite-code GuestB models:
    //    because `content_dirty` was preserved after stale-watermark `Msg::Saved`, writing out
    //    either guest's workbook via `save_atomic` persists `"并发新标题"` with zero duplicates!
    let guest_a_copy = env.path("guest_a_failover_copy.xlsx");
    sheetcore::xlsx::save_atomic(&guest_a_copy, &guest_a.wb).unwrap();
    let reloaded_a = sheetcore::xlsx::load(&guest_a_copy).unwrap();
    assert_eq!(reloaded_a.sheet(0).charts.len(), 1);
    assert_eq!(
        reloaded_a.sheet(0).charts[0].title,
        "并发新标题",
        "guest failover save must write concurrent post-save chart edit instead of dropping it"
    );

    let invite_copy = env.path("guest_b_invite_save_as.xlsx");
    sheetcore::xlsx::save_atomic(&invite_copy, &guest_b.wb).unwrap();
    let reloaded_b = sheetcore::xlsx::load(&invite_copy).unwrap();
    assert_eq!(reloaded_b.sheet(0).charts.len(), 1);
    assert_eq!(
        reloaded_b.sheet(0).charts[0].title,
        "并发新标题",
        "invite guest fresh_base Save As must preserve remote-persisted charts"
    );

    // 6. Fresh delegated save at current watermark clears dirty & charts_dirty cleanly on GuestA!
    save_receipt.adopt_document(&mut host.wb, &shared_path, true);
    host.wb.dirty = true;
    host.wb.sheet_mut(0).charts_dirty = true;
    host.wb.sheet_mut(0).charts[0].content_dirty = true;
    guest_a.save(false);
    poll_until(
        &mut [&mut host, &mut guest_a, &mut guest_b],
        "fresh delegated save clears dirty and charts_dirty on GuestA",
        |p| {
            p[0].tasks.saving.is_none()
                && !p[0].wb.dirty
                && !p[1].wb.dirty
                && !p[1].wb.sheet(0).charts_dirty
        },
    );
    let reloaded_shared = sheetcore::xlsx::load(&shared_path).unwrap();
    assert_eq!(reloaded_shared.sheet(0).charts.len(), 1);
    assert_eq!(reloaded_shared.sheet(0).charts[0].title, "并发新标题");

    guest_b.leave_session();
    guest_a.leave_session();
    host.leave_session();
}

#[test]
fn collab_goto_objects_mixed_delete_is_one_room_step_with_undo_redo_and_save() {
    let env = crate::test_env::TestEnv::new("collab-goto-objects-delete");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let shared_path = env.path("objects_room.xlsx");
    let mut seed_wb = make_chart_workbook();
    let chart = sheetcore::chart_write::chart_from_selection(
        seed_wb.sheet(0),
        &seed_wb.sheet(0).name,
        (0, 0, 3, 1),
        "营收",
        ChartKind::Column,
    );
    seed_wb.sheet_mut(0).charts.push(chart);
    seed_wb.sheet_mut(0).charts_dirty = true;
    sheetcore::xlsx::save_atomic(&shared_path, &seed_wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");
    let mut guest_a = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "GuestA");
    guest_a.join_lock(&info);
    let mut guest_b = join_invite_guest(3, "GuestB", &info.host, &info.secret, "objects_room.xlsx");
    poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], "initial join", |p| {
        p[1..].iter().all(|a| a.doc.collab.joined_doc && !a.doc.collab.in_snapshot)
            && p[2].wb.sheet(0).charts.len() == 1
    });
    let saved_chart = (
        host.wb.sheet(0).charts[0].drawing.clone(),
        host.wb.sheet(0).charts[0].part.clone(),
    );
    assert!(!saved_chart.1.is_empty());

    let ins = CanvasObjectsPatch::prepare_pictures_and_textboxes(
        &guest_a.wb,
        0,
        &[make_picture("xl/media/goto0.png", "Logo0", (6, 0, 8, 2))],
        vec![],
        &[TextBox { id: 7, name: "Note".into(), text: "备注".into(), ..Default::default() }],
        "插入图片与备注",
    )
    .unwrap();
    guest_a.submit_canvas_objects_in_room(ins).unwrap();
    let counts = |a: &SheetApp| {
        let sh = a.wb.sheet(0);
        (sh.charts.len(), sh.pictures.len(), sh.textboxes.len())
    };
    poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], "objects converge", |p| {
        p.iter().all(|a| counts(a) == (1, 1, 1))
    });

    // GuestA: Go To → Objects selects all three kinds, Delete removes them in ONE room tx.
    guest_a.select_special(crate::wps_menus::SpecialTarget::Objects);
    assert_eq!(
        guest_a.canvas_focus(),
        &crate::app_state::CanvasFocus::Objects { charts: vec![0], pictures: vec![0], shapes: vec![0] }
    );
    guest_a.delete_selected_canvas_objects();
    poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], "mixed delete converges", |p| {
        p.iter().all(|a| counts(a) == (0, 0, 0) && a.wb.sheet(0).deleted_charts.contains(&saved_chart))
    });
    assert_eq!(guest_a.canvas_focus(), &crate::app_state::CanvasFocus::Grid);

    // One room undo restores every object on every peer; redo removes them again.
    assert!(guest_a.apply_undo(false), "{}", guest_a.status);
    poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], "single undo restores all", |p| {
        p.iter().all(|a| {
            counts(a) == (1, 1, 1)
                && a.wb.sheet(0).textboxes[0].text == "备注"
                && a.wb.sheet(0).pictures[0].data.as_deref() == Some(&PNG_1X1.to_vec())
                && !a.wb.sheet(0).deleted_charts.contains(&saved_chart)
        })
    });
    assert!(guest_a.apply_undo(true), "{}", guest_a.status);
    poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], "redo deletes all again", |p| {
        p.iter().all(|a| counts(a) == (0, 0, 0))
    });

    // A peer whose sheet forbids object edits refuses before sending anything.
    assert!(guest_a.apply_undo(false), "{}", guest_a.status);
    poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], "restored before protection", |p| {
        p.iter().all(|a| counts(a) == (1, 1, 1))
    });
    let mut prot = SheetProtection::default();
    prot.sheet = true;
    prot.objects = true;
    prot.perms.edit_objects = false;
    guest_b.wb.sheet_mut(0).protection = Some(prot);
    guest_b.select_special(crate::wps_menus::SpecialTarget::Objects);
    guest_b.delete_selected_canvas_objects();
    assert!(!guest_b.net.as_ref().unwrap().pending_structure());
    guest_b.wb.sheet_mut(0).protection = None;
    assert_eq!(counts(&guest_b), (1, 1, 1));

    // Delete for real and save through the host: the reopened file has no objects left.
    guest_a.select_special(crate::wps_menus::SpecialTarget::Objects);
    guest_a.delete_selected_canvas_objects();
    poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], "final delete converges", |p| {
        p.iter().all(|a| counts(a) == (0, 0, 0))
    });
    guest_a.save(false);
    poll_until(&mut [&mut host, &mut guest_a, &mut guest_b], "delegated save finishes", |p| {
        !p[0].wb.dirty && !p[1].wb.dirty
    });
    let reopened = sheetcore::xlsx::load(&shared_path).unwrap();
    let sh = reopened.sheet(0);
    assert_eq!((sh.charts.len(), sh.pictures.len(), sh.textboxes.len()), (0, 0, 0));
    assert_eq!(sh.value(1, 1), Value::Number(120.0), "cells survive the object delete");

    guest_b.leave_session();
    guest_a.leave_session();
    host.leave_session();
}

#[test]
fn collab_canvas_chart_filter_sync_undo_redo_and_xlsx_roundtrip() {
    let env = crate::test_env::TestEnv::new("collab-canvas-chart-filter");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let shared_path = env.path("chart_filter_room.xlsx");
    let mut seed_wb = make_chart_workbook();
    {
        let sh = seed_wb.sheet_mut(0);
        sh.set(0, 2, cell_text("成本"));
        sh.set(1, 2, cell_num(70.0));
        sh.set(2, 2, cell_num(95.0));
        sh.set(3, 2, cell_num(110.0));
    }
    let ch = sheetcore::chart_engine::build_smart_chart(
        seed_wb.sheet(0),
        &seed_wb.sheet(0).name,
        (0, 0, 3, 2),
        "经营趋势",
        ChartKind::Line,
        false,
        Some(&seed_wb.styles),
        seed_wb.date_system,
    );
    {
        let sh = seed_wb.sheet_mut(0);
        sh.charts.push(ch);
        sh.charts_dirty = true;
    }
    sheetcore::xlsx::save_atomic(&shared_path, &seed_wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Guest");
    guest.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest], "guest joins chart filter room", |p| {
        p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot && p[1].wb.sheet(0).charts.len() == 1
    });

    // Guest applies category + series + name-mode filter via real ChartFilterDraft entrypoint.
    guest.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
    let mut draft = crate::chart_ui::ChartFilterDraft::from_chart(&guest.wb.sheet(0).charts[0]);
    draft.series_checked[1] = false;
    draft.set_cat_hidden(1, true);
    draft.cat_name_mode = sheetcore::charts::ChartNameSource::None;
    assert!(guest.apply_chart_filter_draft(0, &draft));
    poll_until(&mut [&mut host, &mut guest], "chart filter converges to host and guest", |p| {
        p.iter().all(|a| {
            let c = &a.wb.sheet(0).charts[0];
            c.hidden_categories == vec![1]
                && c.series[1].hidden
                && !c.series[0].hidden
                && c.cat_name_mode == sheetcore::charts::ChartNameSource::None
        })
    });

    // Undo and Redo converge cleanly across the room.
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(&mut [&mut host, &mut guest], "undo clears chart filter across room", |p| {
        p.iter().all(|a| !a.wb.sheet(0).charts[0].has_any_filter())
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    poll_until(&mut [&mut host, &mut guest], "redo reapplies chart filter across room", |p| {
        p.iter().all(|a| {
            let c = &a.wb.sheet(0).charts[0];
            c.hidden_categories == vec![1]
                && c.series[1].hidden
                && c.cat_name_mode == sheetcore::charts::ChartNameSource::None
        })
    });

    // Delegated save persists chart filter to disk and reloads cleanly.
    guest.save(false);
    poll_until(&mut [&mut host, &mut guest], "delegated save writes chart filter", |p| {
        !p[0].wb.dirty && !p[1].wb.dirty
    });
    let reopened = sheetcore::xlsx::load(&shared_path).unwrap();
    let rc = &reopened.sheet(0).charts[0];
    assert_eq!(rc.hidden_categories, vec![1]);
    assert!(rc.series[1].hidden);
    assert_eq!(rc.cat_name_mode, sheetcore::charts::ChartNameSource::None);

    guest.leave_session();
    host.leave_session();
}

/// Cell pictures move onto the sheet and leave their cells only when every member can follow.
#[test]
fn collab_cell_pictures_float_with_older_clients_around_and_for_late_joiners() {
    use crate::ctx_menu_ops::CtxAct;
    let env = crate::test_env::TestEnv::new("collab-cell-float-cap-gate");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("cell_float.xlsx");
    let mut wb = make_chart_workbook();
    let image = CellImage {
        data: Arc::new(PNG_1X1.to_vec()),
        width: 1,
        height: 1,
        ext: "png".into(),
        alt: "发票".into(),
    };
    for (row, id) in [(1, "ID_ONE"), (2, "ID_TWO")] {
        wb.cell_images.insert(id.into(), image.clone());
        let formula = Some(format!("=_xlfn.DISPIMG(\"{id}\",1)").into());
        wb.sheet_mut(0).set(row, 3, Cell { value: Value::Empty, formula });
    }
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let mut host = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap(), "Guest");
    guest.join_lock(&info);
    for app in [&mut host, &mut guest] {
        app.sel = (1, 3);
        app.sel_end = (1, 3);
    }
    let offers = |app: &SheetApp| {
        let rows = app.cell_ctx_menu_rows();
        [CtxAct::FloatCellImage, CtxAct::ExtractCellImageToFloating]
            .map(|act| rows.iter().any(|r| r.act == Some(act) && r.enabled))
    };
    poll_until(&mut [&mut host, &mut guest], "both offer to float the picture", |p| {
        p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot && p.iter().all(|a| offers(a) == [true; 2])
    });
    let join_older = |host: &mut SheetApp, guest: &mut SheetApp, site: u32| {
        let (addr, pw) = (info.host.clone(), info.secret.clone());
        let joining = std::thread::spawn(move || join_as_older_client(&addr, &pw, "cell_float.xlsx", site));
        poll_until(&mut [host, guest], "an older client joins", |_| joining.is_finished());
        let (stream, welcome) = joining.join().unwrap();
        assert_eq!(welcome["t"], "Welcome", "{welcome}");
        assert!(welcome.get("cell_float_version").is_none(), "{welcome}");
        poll_until(&mut [host, guest], "the host notices", |p| !p[0].can_float_cell_images());
        stream
    };
    let floating = |app: &SheetApp| {
        let sh = app.wb.sheet(0);
        (sh.pictures.len(), [1, 2].map(|row| sh.formula_of(row, 3).is_some()))
    };

    // 1. With an older client around, only the copy that keeps the cell is possible.
    let older = join_older(&mut host, &mut guest, 30);
    assert_eq!(offers(&host), [false, true]);
    let refused = host.cell_image_to_floating(0, &[(1, 3)], true).unwrap_err();
    assert!(refused.contains("旧版本") && refused.contains("提取为浮动图片"), "{refused}");
    guest.cell_image_to_floating(0, &[(1, 3)], true).unwrap();
    poll_until(&mut [&mut host, &mut guest], "the host refuses the guest too", |p| {
        !p[1].net.as_ref().unwrap().pending_structure() && p[1].status.contains("旧版本")
    });
    for app in [&host, &guest] {
        assert_eq!((floating(app), app.wb.cell_images.len()), ((0, [true; 2]), 2));
    }
    guest.cell_image_to_floating(0, &[(1, 3)], false).unwrap();
    poll_until(&mut [&mut host, &mut guest], "the copy arrives", |p| p.iter().all(|a| floating(a) == (1, [true; 2])));

    // 2. Everybody up to date: the picture moves.
    drop(older);
    poll_until(&mut [&mut host, &mut guest], "the older client left", |p| p[0].can_float_cell_images());
    assert_eq!(offers(&host), [true; 2]);
    guest.cell_image_to_floating(0, &[(1, 3)], true).unwrap();
    poll_until(&mut [&mut host, &mut guest], "the picture moves", |p| {
        p.iter().all(|a| floating(a) == (2, [false, true]) && a.wb.cell_images.len() == 1)
    });

    // 3. An older client may still join. Undo waits until it is gone.
    let older = join_older(&mut host, &mut guest, 31);
    guest.apply_undo(false);
    poll_until(&mut [&mut host, &mut guest], "the host refuses to undo", |p| {
        !p[1].net.as_ref().unwrap().pending_structure() && p[1].status.contains("旧版本")
    });
    assert_eq!([floating(&host), floating(&guest)], [(2, [false, true]); 2]);
    drop(older);
    poll_until(&mut [&mut host, &mut guest], "the older client left", |p| p[0].can_float_cell_images());
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(&mut [&mut host, &mut guest], "undo", |p| {
        p.iter().all(|a| floating(a) == (1, [true; 2]) && a.wb.cell_images.len() == 2)
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    poll_until(&mut [&mut host, &mut guest], "redo", |p| p.iter().all(|a| floating(a) == (2, [false, true])));

    // 4. Members who come later see the same, from their own file or from an invitation.
    let mut late = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap(), "Late");
    late.join_lock(&info);
    let mut invited = join_invite_guest(41, "Invited", &info.host, &info.secret, "cell_float.xlsx");
    poll_until(&mut [&mut host, &mut guest, &mut late, &mut invited], "late members catch up", |p| {
        p.iter().all(|a| {
            let bytes = |p: &Picture| p.data.as_ref().is_some_and(|d| ***d == *PNG_1X1);
            floating(a) == (2, [false, true]) && (a.wb.path.is_some() || a.wb.sheet(0).pictures.iter().all(bytes))
        })
    });
    invited.leave_session();
    late.leave_session();

    // 5. A member who opened the file after a save has the formulas in the file's spelling.
    host.pic_embed_in_cell(0);
    poll_until(&mut [&mut host, &mut guest], "a picture goes back into its cell", |p| {
        p.iter().all(|a| floating(a) == (1, [true; 2]))
    });
    host.save(false);
    poll_until(&mut [&mut host, &mut guest], "saved", |p| !p[0].wb.dirty && !p[1].wb.dirty);
    let mut later = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap(), "Later");
    later.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest, &mut later], "a member with the saved file joins", |p| {
        p[2].doc.collab.joined_doc && !p[2].doc.collab.in_snapshot
    });
    later.cell_image_to_floating(0, &[(1, 3)], true).unwrap();
    poll_until(&mut [&mut host, &mut guest, &mut later], "it moves the picture out again", |p| {
        p.iter().all(|a| floating(a) == (2, [false, true]))
    });
    for app in [&mut later, &mut guest, &mut host] {
        app.leave_session();
    }
}

#[test]
fn collab_chart_filter_capability_gate_blocks_mixed_version_and_late_legacy_join() {
    let env = crate::test_env::TestEnv::new("collab-chart-filter-cap-gate");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let shared_path = env.path("chart_filter_gate.xlsx");
    let mut seed_wb = make_chart_workbook();
    let ch = sheetcore::chart_engine::build_smart_chart(
        seed_wb.sheet(0),
        &seed_wb.sheet(0).name,
        (0, 0, 3, 1),
        "营收趋势",
        ChartKind::Column,
        false,
        Some(&seed_wb.styles),
        seed_wb.date_system,
    );
    {
        let sh = seed_wb.sheet_mut(0);
        sh.charts.push(ch);
        sh.charts_dirty = true;
    }
    sheetcore::xlsx::save_atomic(&shared_path, &seed_wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Guest");
    guest.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest], "modern guest joins", |p| {
        p[1].doc.collab.joined_doc
            && !p[1].doc.collab.in_snapshot
            && p[0].net.as_ref().unwrap().supports_chart_filter_sync()
            && p[1].net.as_ref().unwrap().supports_chart_filter_sync()
    });

    let handshake_without_chart_filter = {
        let (addr, pw) = (info.host.clone(), info.secret.clone());
        move |site: u32| join_as_older_client(&addr, &pw, "chart_filter_gate.xlsx", site)
    };

    // 1. Peer at current protocol gen omitting `chart_filter_version` joins an unfiltered room
    //    cleanly and drops room-wide `chart_filter_sync`.
    let jh = std::thread::spawn({
        let f = handshake_without_chart_filter.clone();
        move || f(30)
    });
    poll_until(&mut [&mut host, &mut guest], "wait peer without chart_filter_version", |_| jh.is_finished());
    let (legacy_stream, welcome) = jh.join().unwrap();
    assert_eq!(welcome["t"], "Welcome", "{welcome}");
    assert!(
        welcome.get("chart_filter_version").is_none(),
        "Welcome to legacy peer must omit chart_filter_version: {welcome}"
    );
    poll_until(&mut [&mut host, &mut guest], "host gates chart_filter_sync with legacy peer online", |p| {
        !p[0].net.as_ref().unwrap().supports_chart_filter_sync()
    });

    // 2. Host attempting to apply chart filter while legacy peer is online is refused cleanly.
    let mut filter_draft = crate::chart_ui::ChartFilterDraft::from_chart(&host.wb.sheet(0).charts[0]);
    filter_draft.set_cat_hidden(1, true);
    assert!(
        !host.apply_chart_filter_draft(0, &filter_draft),
        "host must refuse chart filter while legacy peer is present"
    );
    assert!(host.wb.sheet(0).charts[0].hidden_categories.is_empty());

    // 3. Modern guest submitting chart filter is rejected by Host without mutating or CAS divergence.
    let mut g_draft = crate::chart_ui::ChartFilterDraft::from_chart(&guest.wb.sheet(0).charts[0]);
    g_draft.set_cat_hidden(0, true);
    assert!(guest.apply_chart_filter_draft(0, &g_draft));
    poll_until(&mut [&mut host, &mut guest], "host rejects guest chart filter while legacy peer online", |p| {
        !p[1].net.as_ref().unwrap().pending_structure() && p[1].status.contains("图表筛选")
    });
    assert!(host.wb.sheet(0).charts[0].hidden_categories.is_empty());
    assert!(guest.wb.sheet(0).charts[0].hidden_categories.is_empty());

    // 4. Plain unfiltered chart edits (title change) STILL work while legacy peer is online!
    assert!(host.mutate_chart_at(0, "改图表标题", |c| {
        c.title = "兼容标题".into();
        true
    }));
    poll_until(&mut [&mut host, &mut guest], "unfiltered chart edit succeeds with legacy peer online", |p| {
        p.iter().all(|a| a.wb.sheet(0).charts[0].title == "兼容标题")
    });

    // 5. Once legacy peer leaves, chart filter commits cleanly across modern peers.
    drop(legacy_stream);
    poll_until(&mut [&mut host, &mut guest], "host restores chart_filter_sync after legacy leaves", |p| {
        p[0].net.as_ref().unwrap().supports_chart_filter_sync()
    });
    assert!(guest.apply_chart_filter_draft(0, &g_draft));
    poll_until(&mut [&mut host, &mut guest], "chart filter converges after legacy peer left", |p| {
        p.iter().all(|a| a.wb.sheet(0).charts[0].hidden_categories == vec![0])
    });

    // 6. Late-joining peer lacking `chart_filter_version` is DENIED once chart filter has been used!
    let jh_late = std::thread::spawn({
        let f = handshake_without_chart_filter.clone();
        move || f(31)
    });
    poll_until(&mut [&mut host, &mut guest], "wait late legacy denial", |_| jh_late.is_finished());
    let (_, denied) = jh_late.join().unwrap();
    assert_eq!(denied["t"], "Denied", "{denied}");
    assert!(
        denied["reason"].as_str().unwrap_or("").contains("图表筛选"),
        "expected chart filter upgrade denial, got {denied}"
    );

    guest.leave_session();
    host.leave_session();

    // 7. A fresh Host seeding a workbook that ALREADY has a filtered chart denies legacy join immediately.
    let prefiltered_path = env.path("prefiltered_gate.xlsx");
    let mut pre_wb = seed_wb.clone();
    pre_wb.sheet_mut(0).charts[0].hidden_categories = vec![1];
    pre_wb.sheet_mut(0).charts[0].content_dirty = true;
    sheetcore::xlsx::save_atomic(&prefiltered_path, &pre_wb).unwrap();

    let mut host2 = make_app_with_wb(sheetcore::xlsx::load(&prefiltered_path).unwrap(), "Host2");
    host2.start_host();
    let info2 = session_lock::read(&prefiltered_path).expect("host2 lock card");
    let addr2 = info2.host.clone();
    let pw2 = info2.secret.clone();
    let jh_pre = std::thread::spawn(move || {
        let stream = std::net::TcpStream::connect(&addr2).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut r = BufReader::new(stream.try_clone().unwrap());
        let mut ch_line = String::new();
        r.read_line(&mut ch_line).unwrap();
        let ch: serde_json::Value = serde_json::from_str(ch_line.trim()).unwrap();
        let salt = sheetcore::wire::b64_decode(ch["salt"].as_str().unwrap()).unwrap();
        let room_salt = sheetcore::wire::b64_decode(ch["room_salt"].as_str().unwrap()).unwrap();
        let rk = sheetcore::wire::RoomKey::derive(&pw2, &room_salt);
        let mut sess = sheetcore::wire::Session::client_side(&rk, &salt);
        let hello = json!({
            "t": "Hello", "site": 32, "name": "LegacyPre", "doc": "prefiltered_gate.xlsx",
            "proof": rk.proof(ch["nonce"].as_u64().unwrap()), "auth": "lg-pre",
            "protocol_gen": sheetcore::sync::PROTOCOL_GEN_CURRENT,
            "min_protocol_gen": sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            "style_wire_version": sheetcore::sync::STYLE_WIRE_VERSION,
            "axis_structural_version": sheetcore::sync::AXIS_STRUCTURAL_VERSION,
            "base_hash": "", "reorder_tx": true, "cell_shifts_v2": true, "room_tx": true,
            "full_tx_overlay": true, "conditional_paste": true, "table_image_sync": true,
            "overlay_unicode_labels": true, "pivot_sync": true, "validation_sync": true,
            "table_filter_sync": true, "sort_permutation": true, "palette_styles": true,
            "binary_v3": false, "compact_v3": false
        });
        let mut sealed = sess.seal(&hello.to_string());
        sealed.push('\n');
        w.write_all(sealed.as_bytes()).unwrap();
        w.flush().unwrap();
        let mut resp_line = String::new();
        r.read_line(&mut resp_line).unwrap();
        serde_json::from_str::<serde_json::Value>(&sess.open(resp_line.trim()).unwrap()).unwrap()
    });
    poll_until(&mut [&mut host2], "wait prefiltered overlay denial", |_| jh_pre.is_finished());
    let pre_denied = jh_pre.join().unwrap();
    assert_eq!(pre_denied["t"], "Denied", "{pre_denied}");
    assert!(
        pre_denied["reason"].as_str().unwrap_or("").contains("图表筛选"),
        "prefiltered workbook must deny legacy peer at intro: {pre_denied}"
    );
    host2.leave_session();
}

#[test]
fn collab_chart_filter_async_ui_defers_draft_and_status_until_host_confirm() {
    let env = crate::test_env::TestEnv::new("collab-chart-filter-async-ui");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);

    let shared_path = env.path("chart_filter_async_ui.xlsx");
    let mut seed_wb = make_chart_workbook();
    let ch = sheetcore::chart_engine::build_smart_chart(
        seed_wb.sheet(0),
        &seed_wb.sheet(0).name,
        (0, 0, 3, 1),
        "异步筛选",
        ChartKind::Line,
        false,
        Some(&seed_wb.styles),
        seed_wb.date_system,
    );
    {
        let sh = seed_wb.sheet_mut(0);
        sh.charts.push(ch);
        sh.charts_dirty = true;
    }
    sheetcore::xlsx::save_atomic(&shared_path, &seed_wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Guest");
    guest.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest], "guest joins async UI room", |p| {
        p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot && p[1].wb.sheet(0).charts.len() == 1
    });

    // 1. Open filter popover on guest, edit draft, submit apply_chart_filter_draft.
    guest.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
    assert!(guest.open_or_toggle_chart_popover(
        0,
        crate::chart_view::ChartSidePopoverKind::Filter,
        None
    ));
    let submitted_draft = {
        let pop = guest.chart_studio.active_popover.as_mut().expect("popover open");
        let crate::chart_ui::ChartPopoverBody::Filter(draft) = &mut pop.body else {
            panic!("expected Filter popover body");
        };
        draft.set_cat_hidden(1, true);
        draft.cat_name_mode = sheetcore::charts::ChartNameSource::None;
        draft.clone()
    };
    let doc_gen_before = guest.doc_gen;
    assert!(guest.apply_chart_filter_draft(0, &submitted_draft));

    // IMMEDIATELY after async collab submit (before Host confirms):
    assert_eq!(guest.doc_gen, doc_gen_before, "collab submit must not synchronously bump doc_gen");
    assert!(
        guest.wb.sheet(0).charts[0].hidden_categories.is_empty(),
        "local chart must remain unmutated until Host confirms"
    );
    assert!(
        guest.status.contains("正在同步"),
        "collab apply must display syncing status instead of premature local success, got: {}",
        guest.status
    );
    assert!(
        !guest.status.contains("已应用"),
        "collab apply must NOT claim local applied before Host confirmation: {}",
        guest.status
    );
    {
        let pop = guest.chart_studio.active_popover.as_ref().expect("popover stays open");
        let crate::chart_ui::ChartPopoverBody::Filter(draft) = &pop.body else {
            panic!("expected Filter body");
        };
        assert!(draft.hidden_categories.contains(&1), "pending draft must not be reset prematurely");
    }

    // Wait for Host confirmation; chart and open popover draft converge.
    poll_until(&mut [&mut host, &mut guest], "apply confirms across room", |p| {
        p.iter().all(|a| {
            let c = &a.wb.sheet(0).charts[0];
            c.hidden_categories == vec![1]
                && c.cat_name_mode == sheetcore::charts::ChartNameSource::None
        })
    });

    // 2. Switch popover tab to Names and call clear_chart_filter_at(0) in collab mode.
    {
        let pop = guest.chart_studio.active_popover.as_mut().expect("popover open");
        let crate::chart_ui::ChartPopoverBody::Filter(draft) = &mut pop.body else {
            panic!("expected Filter body");
        };
        draft.tab = 1; // Names tab
    }
    let gen_before_clear = guest.doc_gen;
    assert!(guest.clear_chart_filter_at(0));

    // IMMEDIATELY after async clear submit (before Host confirms):
    assert_eq!(guest.doc_gen, gen_before_clear);
    assert_eq!(
        guest.wb.sheet(0).charts[0].hidden_categories,
        vec![1],
        "chart must stay filtered until Host confirms clear"
    );
    assert!(
        guest.status.contains("正在同步清除"),
        "collab clear must show syncing status instead of premature local cleared: {}",
        guest.status
    );
    assert!(
        !guest.status.contains("已清除图表筛选"),
        "collab clear must NOT display false local cleared status: {}",
        guest.status
    );

    // Wait for Host confirmation; reconcile_canvas_ui_after_remote_mutation rebuilds draft and preserves tab.
    poll_until(&mut [&mut host, &mut guest], "clear confirms and updates open popover draft", |p| {
        p.iter().all(|a| !a.wb.sheet(0).charts[0].has_any_filter())
    });
    {
        let pop = guest.chart_studio.active_popover.as_ref().expect("popover still open");
        let crate::chart_ui::ChartPopoverBody::Filter(draft) = &pop.body else {
            panic!("expected Filter body");
        };
        assert!(
            draft.hidden_categories.is_empty()
                && draft.cat_name_mode == sheetcore::charts::ChartNameSource::Auto,
            "open popover draft must rebuild from confirmed cleared chart"
        );
        assert_eq!(
            draft.tab,
            1,
            "reconcile must preserve the active filter popover tab"
        );
    }

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_canvas_chart_free_size_mode_ratio_lock_undo_and_xlsx_roundtrip() {
    use sheetcore::charts::ChartPlacement;

    let env = crate::test_env::TestEnv::new("collab-canvas-chart-free-size");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let shared_path = env.path("chart_free_size_room.xlsx");
    let mut seed_wb = make_chart_workbook();
    let ch = sheetcore::chart_engine::build_smart_chart(
        seed_wb.sheet(0),
        &seed_wb.sheet(0).name,
        (0, 0, 3, 1),
        "自由尺寸协同",
        ChartKind::Column,
        false,
        Some(&seed_wb.styles),
        seed_wb.date_system,
    );
    assert_eq!(ch.placement, ChartPlacement::default_free());
    {
        let sh = seed_wb.sheet_mut(0);
        sh.charts.push(ch);
        sh.charts_dirty = true;
    }
    sheetcore::xlsx::save_atomic(&shared_path, &seed_wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Guest");
    guest.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest], "guest joins chart free-size room", |p| {
        p[1].doc.collab.joined_doc
            && !p[1].doc.collab.in_snapshot
            && p[1].wb.sheet(0).charts.len() == 1
            && p[1].wb.sheet(0).charts[0].placement == ChartPlacement::default_free()
    });

    // 1) Guest sets exact 12.00 × 9.00 cm (4:3) + locks aspect ratio; both peers converge.
    let target_w = ChartPlacement::cm_to_emu(12.0);
    let target_h = ChartPlacement::cm_to_emu(9.0);
    guest.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
    assert!(guest.set_chart_size_emu(0, target_w, target_h));
    poll_until(&mut [&mut host, &mut guest], "free size converges", |p| {
        p.iter().all(|a| {
            matches!(
                a.wb.sheet(0).charts[0].placement,
                ChartPlacement::FreeSize { width_emu, height_emu, .. }
                    if width_emu == target_w && height_emu == target_h
            )
        })
    });
    assert!(guest.set_chart_lock_aspect(0, true));
    poll_until(&mut [&mut host, &mut guest], "lock_aspect converges", |p| {
        p.iter().all(|a| a.wb.sheet(0).charts[0].lock_aspect)
    });

    // 2) Guest toggles to CellFit via ribbon helper, then undoes back to FreeSize 12×9 cm.
    assert!(guest.toggle_selected_chart_fit_to_cells());
    poll_until(&mut [&mut host, &mut guest], "CellFit mode converges", |p| {
        p.iter().all(|a| a.wb.sheet(0).charts[0].placement == ChartPlacement::CellFit)
    });
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(&mut [&mut host, &mut guest], "undo restores FreeSize 12x9 cm", |p| {
        p.iter().all(|a| {
            matches!(
                a.wb.sheet(0).charts[0].placement,
                ChartPlacement::FreeSize { width_emu, height_emu, .. }
                    if width_emu == target_w && height_emu == target_h
            ) && a.wb.sheet(0).charts[0].lock_aspect
        })
    });

    // 3) Delegated save persists oneCellAnchor + noChangeAspect=1 to disk and reloads cleanly.
    guest.save(false);
    poll_until(&mut [&mut host, &mut guest], "delegated save writes chart free size", |p| {
        !p[0].wb.dirty && !p[1].wb.dirty
    });
    let reopened = sheetcore::xlsx::load(&shared_path).unwrap();
    let rc = &reopened.sheet(0).charts[0];
    assert!(matches!(
        rc.placement,
        ChartPlacement::FreeSize { width_emu, height_emu, .. }
            if width_emu == target_w && height_emu == target_h
    ));
    assert!(rc.lock_aspect);

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_canvas_chart_surface_style_and_cross_sheet_move_undo_roundtrip() {
    let env = crate::test_env::TestEnv::new("collab-chart-surface-and-move");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let shared_path = env.path("shared_chart_move.xlsx");
    let mut seed = make_chart_workbook();
    seed.sheets.push(sheetcore::Sheet::new("Dashboard"));
    let ch = sheetcore::chart_engine::build_smart_chart(
        seed.sheet(0),
        &seed.sheet(0).name,
        (0, 0, 3, 1),
        "协作图表",
        ChartKind::Column,
        false,
        Some(&seed.styles),
        seed.date_system,
    );
    seed.sheet_mut(0).charts.push(ch);
    seed.sheet_mut(0).charts_dirty = true;
    sheetcore::xlsx::save_atomic(&shared_path, &seed).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "Guest");
    guest.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest], "guest joins chart move room", |p| {
        p[1].doc.collab.joined_doc
            && !p[1].doc.collab.in_snapshot
            && p[1].wb.sheets.len() == 2
            && p[1].wb.sheet(0).charts.len() == 1
    });

    // 1) Host updates card fill, outline color/weight, and font scale via chart context actions.
    use crate::chart_ctx_menu::ChartCtxAction as A;
    host.apply_chart_ctx_action(0, A::SetBgColor([15, 23, 42]));
    poll_until(&mut [&mut host, &mut guest], "bg_color converges", |p| {
        p.iter().all(|a| a.wb.sheet(0).charts[0].style.bg_color == Some([15, 23, 42]))
    });
    host.apply_chart_ctx_action(0, A::SetBorderColor([37, 99, 235]));
    poll_until(&mut [&mut host, &mut guest], "border_color converges", |p| {
        p.iter().all(|a| a.wb.sheet(0).charts[0].style.border_color == Some([37, 99, 235]))
    });
    host.apply_chart_ctx_action(0, A::SetBorderWidthPt(2.25));
    poll_until(&mut [&mut host, &mut guest], "border_width_pt converges", |p| {
        p.iter().all(|a| (a.wb.sheet(0).charts[0].style.border_width_pt - 2.25).abs() < 0.02)
    });
    host.apply_chart_ctx_action(0, A::SetFontScalePct(115));
    poll_until(&mut [&mut host, &mut guest], "font_scale_pct converges", |p| {
        p.iter().all(|a| a.wb.sheet(0).charts[0].style.effective_font_scale_pct() == 115)
    });

    // 2) Guest atomically moves chart from Report (0) to Dashboard (1), then undoes back to Report.
    guest.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
    assert!(guest.move_chart_to_sheet(0, 1));
    poll_until(&mut [&mut host, &mut guest], "cross-sheet move converges", |p| {
        p.iter().all(|a| a.wb.sheet(0).charts.is_empty() && a.wb.sheet(1).charts.len() == 1)
    });
    assert!(
        host.wb.sheet(1).charts[0].source_range.contains("'Report'!"),
        "moved chart must preserve source sheet qualification: {}",
        host.wb.sheet(1).charts[0].source_range
    );

    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(&mut [&mut host, &mut guest], "undo cross-sheet move converges", |p| {
        p.iter().all(|a| a.wb.sheet(0).charts.len() == 1 && a.wb.sheet(1).charts.is_empty())
    });

    // 3) Delegated save persists surface styling & font scale across reload.
    guest.save(false);
    poll_until(&mut [&mut host, &mut guest], "delegated save finishes", |p| {
        !p[0].wb.dirty && !p[1].wb.dirty
    });
    let reopened = sheetcore::xlsx::load(&shared_path).unwrap();
    let rc = &reopened.sheet(0).charts[0];
    assert_eq!(rc.style.bg_color, Some([15, 23, 42]));
    assert_eq!(rc.style.border_color, Some([37, 99, 235]));
    assert!((rc.style.border_width_pt - 2.25).abs() < 0.02);
    assert_eq!(rc.style.effective_font_scale_pct(), 115);

    guest.leave_session();
    host.leave_session();
}

mod owner_receipts {
    use super::*;
    use crate::{app_state::CanvasFocus, test_env::TestEnv};
    use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape, vec2};
    use sheetcore::xlsx;
    use std::path::{Path, PathBuf};

    mod m5p2c_heights;

    struct Client {
        a: Box<SheetApp>,
        ctx: egui::Context,
        time: f64,
        labels: Vec<(String, Pos2)>,
    }

    impl Client {
        fn new(book: Workbook, user: &str) -> Self {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut a = make_app_with_wb(book, user);
            a.app.prefs.lang = crate::i18n::AppLang::ZhCn as u8;
            crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
            a.app.prefs.name_onboarded = true;
            a.app.prefs.user_name = user.to_owned();
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.backup_enabled = false;
            a.app.prefs.local_history = false;
            a.print_studio.printers_requested = true;
            Self {
                a,
                ctx,
                time: 0.,
                labels: Vec::new(),
            }
        }

        fn tick(&mut self, events: Vec<Event>) {
            fn collect(s: &Shape, labels: &mut Vec<(String, Pos2)>) {
                match s {
                    Shape::Text(t) => {
                        labels.push((t.galley.text().into(), t.pos + t.galley.size() * 0.5))
                    }
                    Shape::Vec(v) => v.iter().for_each(|s| collect(s, labels)),
                    _ => {}
                }
            }
            self.time += 0.04;
            let modifiers = events
                .iter()
                .find_map(|e| match e {
                    Event::Key { modifiers, .. } => Some(*modifiers),
                    _ => None,
                })
                .unwrap_or_default();
            let input = egui::RawInput {
                time: Some(self.time),
                events,
                modifiers,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1760., 1240.))),
                ..Default::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            let out = self.ctx.run(input, |ctx| {
                eframe::App::update(&mut *self.a, ctx, &mut frame)
            });
            self.labels.clear();
            for s in &out.shapes {
                collect(&s.shape, &mut self.labels);
            }
        }

        fn button(&self, label: &str) -> Option<Pos2> {
            self.labels
                .iter()
                .rev()
                .find(|(s, _)| s == label)
                .map(|(_, pos)| *pos)
        }

        fn click(&mut self, pos: Pos2) {
            self.time += 0.6;
            self.tick(vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.tick(vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ]);
            }
        }

        fn key(&mut self, key: Key, ctrl: bool) -> bool {
            let mut saving = false;
            for pressed in [true, false] {
                self.tick(vec![Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed,
                    repeat: false,
                    modifiers: Modifiers {
                        ctrl,
                        command: ctrl,
                        ..Default::default()
                    },
                }]);
                saving |= self.a.has_pending_save();
            }
            saving
        }
    }

    struct Pair {
        h: Client,
        g: Client,
        path: PathBuf,
    }

    impl Pair {
        fn new(env: &TestEnv, tag: &str, book: Workbook) -> Self {
            env.sc("SC_AUTO_SHARE", "0");
            env.sc("SC_HOST_ADDR", "127.0.0.1");
            let path = env.path(&format!("{tag}.xlsx"));
            xlsx::save_atomic(&path, &book).unwrap();
            Self::open(path)
        }

        fn open(path: PathBuf) -> Self {
            let mut h = Client::new(xlsx::load(&path).unwrap(), "Host");
            let mut g = Client::new(xlsx::load(&path).unwrap(), "Guest");
            h.a.start_host();
            g.a.join_lock(&session_lock::read(&path).unwrap());
            let mut pair = Self { h, g, path };
            pair.wait("join", |_| true);
            pair
        }

        fn wait(&mut self, label: &str, ready: impl Fn(&Self) -> bool) {
            let until = Instant::now() + Duration::from_secs(20);
            let mut stable = 0;
            while stable < 5 {
                self.h.tick(vec![]);
                self.g.tick(vec![]);
                let idle = self.g.a.doc.collab.joined_doc
                    && [&self.h, &self.g].iter().all(|c| {
                        !c.a.doc.collab.in_snapshot
                            && !c.a.doc.collab.room_lost
                            && c.a.net.as_ref().is_some_and(|net| !net.pending_structure())
                            && !c.a.tasks.recalc_pending()
                            && !c.a.has_pending_save()
                    });
                if idle && ready(self) {
                    stable += 1;
                } else {
                    stable = 0;
                }
                assert!(
                    Instant::now() < until,
                    "{label}: {} / {}",
                    self.h.a.status,
                    self.g.a.status
                );
                std::thread::sleep(Duration::from_millis(6));
            }
        }

        fn guest_click(&mut self, label: &str) {
            self.wait(label, |p| p.g.button(label).is_some());
            let pos = self.g.button(label).unwrap();
            self.g.click(pos);
        }

        fn save(&mut self) -> Workbook {
            let changed = self.h.a.wb.dirty;
            let started = self.h.key(Key::S, true);
            self.wait("host Ctrl+S", |p| !p.h.a.wb.dirty);
            assert!(!changed || started, "host did not start saving");
            assert_eq!(self.h.a.wb.path.as_deref(), Some(self.path.as_path()));
            xlsx::load(&self.path).unwrap()
        }

        fn add_pictures(&mut self, pics: Vec<Picture>) {
            let count = pics.len();
            let patch =
                CanvasObjectsPatch::prepare_pictures(&self.h.a.wb, 0, &pics, vec![], "seed")
                    .unwrap();
            self.h.a.submit_canvas_objects_in_room(patch).unwrap();
            self.wait("pictures", |p| {
                [&p.h, &p.g].iter().all(|c| {
                    let sh = c.a.wb.sheet(0);
                    sh.pictures.len() == count
                        && sh
                            .pictures
                            .iter()
                            .all(|pic| c.a.wb.read_picture_bytes(pic).is_some())
                })
            });
        }
    }

    impl Drop for Pair {
        fn drop(&mut self) {
            self.g.a.leave_session();
            self.h.a.leave_session();
        }
    }

    fn png(path: &Path, red: u8) {
        image::RgbaImage::from_pixel(24, 12, image::Rgba([red, 35, 0, 255]))
            .save(path)
            .unwrap();
    }

    fn red(data: &[u8]) -> u8 {
        image::load_from_memory(data)
            .unwrap()
            .to_rgba8()
            .get_pixel(0, 0)
            .0[0]
    }

    fn anchors(book: &Workbook) -> Vec<(u32, u32)> {
        book.sheet(0)
            .pictures
            .iter()
            .map(|pic| (pic.rect.0, pic.rect.1))
            .collect()
    }

    fn viewer_index(app: &SheetApp) -> Option<usize> {
        use crate::cell_images::viewer::ImageViewerTarget;
        app.dialogs
            .data
            .image_viewer
            .as_ref()
            .map(|m| match &m.target {
                ImageViewerTarget::Floating {
                    sheet: 0, index, ..
                } => *index,
                _ => panic!("wrong viewer target"),
            })
    }

    #[test]
    fn identical_picture_copies_do_not_redirect_delete_or_viewer_after_resync() {
        let env = TestEnv::new("canvas-copy-resync");
        let _display_guard = env.chinese_controls();

        for mode in ["no-resync", "unique", "same", "viewer"] {
            let mut p = Pair::new(&env, mode, make_chart_workbook());
            let file = env.path("Icon.png");
            image::RgbaImage::from_pixel(56, 32, image::Rgba([77u8, 35, 0, 255]))
                .save(&file)
                .unwrap();
            assert_eq!(p.h.a.insert_picture_files_at(&[file], (10, 2)), 1);
            for (count, from) in [(1, 0), (2, usize::from(mode == "unique"))] {
                p.wait("duplicate", |p| {
                    [&p.h, &p.g]
                        .iter()
                        .all(|c| c.a.wb.sheet(0).pictures.len() == count)
                });
                p.h.a.pic_duplicate(from);
            }
            p.wait("third", |p| p.g.a.wb.sheet(0).pictures.len() == 3);
            let mut pics = p.h.a.wb.sheet(0).pictures.clone();
            for (idx, r, c) in [(1, 499, 2), (2, 11, 3)] {
                let (y0, x0, y1, x1) = pics[idx].rect;
                pics[idx].rect = (r, c, r + (y1 - y0), c + (x1 - x0));
            }
            assert!(
                p.h.a
                    .submit_pictures_patch_in_room("移动图片", pics, vec![])
            );
            let original = [(10, 2), (499, 2), (11, 3)];
            p.wait("anchors", |p| anchors(&p.g.a.wb) == original);
            let stored = p.save();
            let saved = &stored.sheet(0).pictures;
            assert_eq!(saved[1].part, saved[2].part);
            assert_eq!(saved[1].name == saved[2].name, mode != "unique");
            let path = p.path.clone();
            drop(p);
            let mut p = Pair::open(path);
            p.wait("rejoined", |p| anchors(&p.g.a.wb) == original);
            let hit = p.g.a.interaction.last_grid_hit.as_ref().unwrap();
            let (cols, rows) = p.g.a.view_axes();
            let base = hit.rect.min + hit.header - p.g.a.doc.view.scroll;
            let pos = base + vec2(cols.pos(3) + 28., rows.pos(11) + 16.);
            assert!(hit.rect.contains(pos) && base.y + rows.pos(499) > hit.rect.bottom());
            p.g.click(pos);
            assert_eq!(p.g.a.interaction.selected_picture(), Some(2));
            if mode == "viewer" {
                p.g.a.open_image_viewer_for_floating(0, 2, 0);
                p.wait("viewer", |p| viewer_index(&p.g.a) == Some(2));
            }
            if mode != "no-resync" {
                let before = p.g.a.net.as_ref().unwrap().connection_generation();
                p.g.a.resync_room_cell_shift();
                p.wait("new full snapshot", |p| {
                    p.g.a.net.as_ref().unwrap().connection_generation() != before
                        && !p.g.a.doc.collab.snapshot_is_delta
                });
            }
            assert_eq!(anchors(&p.g.a.wb), original);
            if mode == "viewer" {
                assert!(matches!(viewer_index(&p.g.a), None | Some(2)));
                if viewer_index(&p.g.a).is_some() {
                    p.g.key(Key::Escape, false);
                }
                p.wait("close viewer", |p| viewer_index(&p.g.a).is_none());
            }
            assert!(p.g.a.dialogs.data.image_viewer.is_none());
            if p.g.a.interaction.selected_picture().is_none() {
                assert!(matches!(mode, "same" | "viewer"));
                // A deliberately cleared ambiguous focus requires explicit reselection.
                p.g.click(pos);
            }
            let focused = p.g.a.interaction.selected_picture();
            p.g.key(Key::Delete, false);
            p.wait("delete", |p| {
                [&p.h, &p.g]
                    .iter()
                    .all(|c| c.a.wb.sheet(0).pictures.len() == 2)
            });
            let disk = p.save();
            for book in [&p.h.a.wb, &p.g.a.wb, &disk] {
                assert_eq!(
                    anchors(book),
                    [(10, 2), (499, 2)],
                    "{mode}: focus {focused:?}"
                );
                for pic in &book.sheet(0).pictures {
                    assert_eq!(red(&book.read_picture_bytes(pic).unwrap()), 77);
                }
            }
            assert_eq!(focused, Some(2));
        }
    }

    #[test]
    fn undo_reordering_remaps_the_complete_object_selection_before_delete() {
        let env = TestEnv::new("canvas-undo-focus");
        let _display_guard = env.chinese_controls();

        env.sc("SC_AUTO_SHARE", "0");
        for (kind, steps) in [
            ("shape", 0),
            ("shape", 1),
            ("multi", 1),
            ("multi", 2),
            ("picture", 0),
            ("picture", 1),
            ("picture", 2),
        ] {
            let path = env.path(&format!("{kind}-{steps}.xlsx"));
            xlsx::save_atomic(&path, &make_chart_workbook()).unwrap();
            let mut ui = Client::new(xlsx::load(&path).unwrap(), "Tester");
            let pic = kind == "picture";
            for i in 0..3 {
                if pic {
                    let file = env.path(&format!("Photo{i}.png"));
                    png(&file, (i * 30 + 20) as u8);
                    assert_eq!(
                        ui.a.insert_picture_files_at(
                            &[file],
                            (if i == 2 { 499 } else { 5 }, 1 + i as u32 * 2)
                        ),
                        1
                    );
                } else {
                    ui.a.tb_create(
                        50. + 160. * i as f32,
                        if i == 2 { 9800. } else { 120. },
                        105.,
                        68.,
                    );
                    let mut tb = ui.a.wb.sheet(0).textboxes[i].clone();
                    tb.text = format!("Box{i}");
                    ui.a.tb_commit(i, tb);
                }
            }
            for _ in 0..5 {
                ui.tick(vec![]);
            }
            let base = ui.a.undo.depth().0;
            if pic {
                ui.a.set_canvas_focus(CanvasFocus::Picture(0));
                ui.a.pic_zorder(0, true);
            } else {
                let (cols, rows) = ui.a.view_axes();
                assert!(ui.a.wb.sheet(0).textboxes[2].rect_px(&cols, &rows).1 > 1240.);
                ui.a.tb_select_single(Some(0));
                if kind == "multi" {
                    ui.a.tb_toggle_multi_select(1);
                }
                ui.a.ribbon_action("DrawBringFront", &ui.ctx);
            }
            ui.tick(vec![]);
            assert_eq!(ui.a.undo.depth(), (base + 1, 0));
            if steps > 0 {
                ui.key(Key::Z, true);
            }
            if steps == 2 {
                ui.key(Key::Y, true);
            }
            let sh = ui.a.wb.sheet(0);
            let mut focused = if pic {
                vec![
                    sh.pictures[ui.a.interaction.selected_picture().unwrap()]
                        .name
                        .clone(),
                ]
            } else {
                ui.a.interaction
                    .selected_shapes()
                    .iter()
                    .map(|&i| sh.textboxes[i].text.clone())
                    .collect()
            };
            focused.sort();
            let n = ui.a.undo.depth().0;
            ui.key(Key::Delete, false);
            assert_eq!(ui.a.undo.depth(), (n + 1, 0));
            assert!(ui.key(Key::S, true));
            let until = Instant::now() + Duration::from_secs(15);
            while ui.a.has_pending_save() || ui.a.wb.dirty {
                ui.tick(vec![]);
                assert!(Instant::now() < until, "{}", ui.a.status);
                std::thread::sleep(Duration::from_millis(5));
            }
            let disk = xlsx::load(&path).unwrap();
            for sh in [ui.a.wb.sheet(0), disk.sheet(0)] {
                if pic {
                    assert_eq!(
                        sh.pictures
                            .iter()
                            .map(|p| p.name.as_str())
                            .collect::<Vec<_>>(),
                        ["Photo1", "Photo2"]
                    );
                    assert_eq!(focused, ["Photo0"]);
                } else {
                    let left: Vec<_> = sh.textboxes.iter().map(|t| t.text.as_str()).collect();
                    if kind == "multi" {
                        assert_eq!(left, ["Box2"]);
                        assert_eq!(focused, ["Box0", "Box1"]);
                    } else {
                        assert_eq!(left, ["Box1", "Box2"]);
                        assert_eq!(focused, ["Box0"]);
                    }
                }
            }
        }
    }

    #[test]
    fn unchanged_title_or_textbox_confirmation_keeps_the_peers_new_properties() {
        let env = TestEnv::new("canvas-unchanged-remote");
        let _display_guard = env.chinese_controls();

        for title in [false, true] {
            for ok in [false, true] {
                let mut book = make_chart_workbook();
                let chart = sheetcore::chart_write::chart_from_selection(
                    book.sheet(0),
                    "Report",
                    (0, 0, 3, 1),
                    "Sales-2024",
                    ChartKind::Column,
                );
                book.sheet_mut(0).charts.push(chart);
                book.sheet_mut(0).charts_dirty = true;
                let mut p = Pair::new(&env, &format!("draft-{title}-{ok}"), book);
                let tb = TextBox {
                    id: 7,
                    name: "Note".into(),
                    text: "100 USD".into(),
                    ..Default::default()
                };
                let patch =
                    CanvasObjectsPatch::prepare_textboxes(&p.h.a.wb, 0, &[tb], "insert").unwrap();
                p.h.a.submit_canvas_objects_in_room(patch).unwrap();
                p.wait("textbox", |p| p.g.a.wb.sheet(0).textboxes.len() == 1);
                if title {
                    p.g.a.set_canvas_focus(CanvasFocus::Chart(0));
                    p.g.a.apply_chart_ctx_action(
                        0,
                        crate::chart_ctx_menu::ChartCtxAction::EditTitleModal,
                    );
                } else {
                    p.g.a.tb_select_single(Some(0));
                    p.g.a.ribbon_action("EditTextBox", &p.g.ctx);
                }
                p.wait("draft", |p| p.g.button("确定").is_some());
                if title {
                    assert!(p.g.a.chart_studio.inline_title_modal.is_some());
                    p.h.a.mutate_chart_at(0, "new year", |c| {
                        c.title = "Sales-2025".into();
                        true
                    });
                } else {
                    assert_eq!(
                        p.g.a
                            .dialogs
                            .collab_chart_app
                            .tb_dlg
                            .as_ref()
                            .unwrap()
                            .value
                            .text,
                        "100 USD"
                    );
                    let mut changed = p.h.a.wb.sheet(0).textboxes[0].clone();
                    changed.text = "200 USD".into();
                    changed.rot_deg = 15.;
                    p.h.a.tb_commit(0, changed);
                }
                let correct = |w: &Workbook| {
                    let s = w.sheet(0);
                    if title {
                        s.charts[0].title == "Sales-2025"
                    } else {
                        s.textboxes[0].text == "200 USD" && s.textboxes[0].rot_deg == 15.
                    }
                };
                p.wait("remote property", |p| {
                    correct(&p.h.a.wb) && correct(&p.g.a.wb)
                });
                let original = p.save();
                assert!(correct(&original));
                let history = p.g.a.undo.depth();
                p.guest_click(if ok { "确定" } else { "取消" });
                p.wait("closed", |p| {
                    p.g.a.chart_studio.inline_title_modal.is_none()
                        && p.g.a.dialogs.collab_chart_app.tb_dlg.is_none()
                });
                let disk = p.save();
                assert!(correct(&disk) && correct(&p.h.a.wb) && correct(&p.g.a.wb));
                assert_eq!(p.g.a.undo.depth(), history);
            }
        }
    }

    #[test]
    fn rotation_changes_gallery_order_without_changing_viewed_picture() {
        let env = TestEnv::new("canvas-rotating-viewer");
        let _display_guard = env.chinese_controls();

        let mut book = make_chart_workbook();
        book.sheets[0].rows.set_default(20.);
        let mut p = Pair::new(&env, "rotating", book);
        let mut pics = vec![
            make_picture("xl/media/first.png", "First", (10, 2, 11, 4)),
            make_picture("xl/media/second.png", "Second", (499, 2, 500, 4)),
            make_picture("xl/media/third.png", "Third", (11, 3, 12, 5)),
        ];
        for pic in &mut pics {
            pic.ext = "png".into();
        }
        p.add_pictures(pics);
        p.g.a.set_canvas_focus(CanvasFocus::Picture(2));
        p.g.a.open_image_viewer_for_floating(0, 2, 0);
        p.wait("viewer", |p| viewer_index(&p.g.a) == Some(2));
        let order = |p: &Pair| {
            p.g.a
                .dialogs
                .data
                .image_viewer
                .as_ref()
                .unwrap()
                .gallery
                .iter()
                .map(|v| v.sort_coord)
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&p), [(10, 2), (11, 3), (499, 2)]);
        p.g.key(Key::ArrowLeft, false);
        assert_eq!(viewer_index(&p.g.a), Some(0));
        p.g.key(Key::ArrowRight, false);
        assert_eq!(viewer_index(&p.g.a), Some(2));
        p.h.a.pic_rotate_90(2);
        p.wait("rotation", |p| p.g.a.wb.sheet(0).pictures[2].rot_deg == 90.);
        let sh = p.g.a.wb.sheet(0);
        assert_eq!(sh.pictures[2].shown_cells(sh), (7, 3, 15, 4));
        assert_eq!(viewer_index(&p.g.a), Some(2));
        assert_eq!(order(&p), [(7, 3), (10, 2), (499, 2)]);
        p.g.key(Key::ArrowRight, false);
        assert_eq!(viewer_index(&p.g.a), Some(0));
        p.g.key(Key::ArrowLeft, false);
        assert_eq!(viewer_index(&p.g.a), Some(2));
    }

    #[test]
    fn export_preview_keeps_filename_pixel_pairs_after_a_peer_changes_layer_order() {
        let env = TestEnv::new("image-preview-order");
        let _display_guard = env.chinese_controls();

        for mode in ["unchanged", "reordered", "renamed"] {
            let mut p = Pair::new(&env, mode, make_chart_workbook());
            let dest = env.path(&format!("out-{mode}"));
            std::fs::create_dir(&dest).unwrap();
            let mut pictures = Vec::new();
            for (row, color) in [(1, 60), (2, 210)] {
                let path = env.path(&format!("pic-{color}.png"));
                png(&path, color);
                let bytes = std::fs::read(path).unwrap();
                let mut pic = make_picture(
                    &sheetcore::pic_write::memory_part(&bytes, "png"),
                    &format!("img{color}"),
                    (row, 2, row, 3),
                );
                pic.data = Some(Arc::new(bytes));
                pic.ext = "png".into();
                pictures.push(pic);
            }
            p.add_pictures(pictures);
            p.g.a.ribbon_action("ExportSheetImages", &p.g.ctx);
            let dlg = p.g.a.dialogs.data.batch_image_tools.as_mut().unwrap();
            dlg.set_export_folder(dest.clone());
            dlg.export_opts.naming_cols = vec![0];
            dlg.export_opts.scope = sheetcore::image_batch::ExportScope::CurrentSheet;
            p.wait("Jan and Feb preview", |p| {
                p.g.button("Jan.png").is_some() && p.g.button("Feb.png").is_some()
            });
            let depth = p.g.a.undo.depth();
            if mode == "reordered" {
                p.h.a.pic_zorder(0, true);
                p.wait("layer order", |p| anchors(&p.g.a.wb) == [(2, 2), (1, 2)]);
            }
            let first = if mode == "renamed" {
                p.h.a.sel = (1, 0);
                p.h.a.sel_end = (1, 0);
                p.h.a.begin_edit(Some("April".into()));
                assert!(p.h.a.commit_edit(None));
                p.wait("new label", |p| p.g.button("April.png").is_some());
                "April.png"
            } else {
                "Jan.png"
            };
            p.guest_click("导出 2 张图片");
            p.wait("publication", |p| {
                p.g.labels.iter().any(|(s, _)| s.contains("成功导出 2 张"))
            });
            assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 2);
            for (file, pixel) in [(first, 60), ("Feb.png", 210)] {
                assert_eq!(
                    red(&std::fs::read(dest.join(file)).unwrap()),
                    pixel,
                    "{mode} {file}"
                );
            }
            assert_eq!(p.g.a.undo.depth(), depth);
        }
    }

    #[test]
    fn peer_number_format_replaces_the_match_preview_and_inserted_image() {
        let env = TestEnv::new("image-preview-format");
        let _display_guard = env.chinese_controls();

        for mode in ["same", "unrelated", "number-format"] {
            let mut book = make_chart_workbook();
            book.sheet_mut(0).set(1, 0, cell_num(7.));
            let mut p = Pair::new(&env, mode, book);
            let dir = env.path(&format!("match-{mode}"));
            std::fs::create_dir(&dir).unwrap();
            png(&dir.join("7.png"), 170);
            png(&dir.join("007.png"), 80);
            p.g.a.ribbon_action("BatchInsertCellImages", &p.g.ctx);
            let dlg = p.g.a.dialogs.data.batch_image_tools.as_mut().unwrap();
            dlg.set_match_folder(dir);
            dlg.match_opts.key_col = 0;
            dlg.match_opts.target_col = 2;
            dlg.match_opts.skip_header = true;
            dlg.match_opts.auto_fit_row_height = false;
            p.wait("7.png", |p| p.g.button("7.png").is_some());
            if mode != "same" {
                let col = u32::from(mode == "unrelated");
                p.h.a.sel = (1, col);
                p.h.a.sel_end = (1, col);
                p.h.a.apply_style(|s| s.format = "000".into());
                p.wait("format", |p| {
                    [&p.h, &p.g].iter().all(|c| {
                        let book = &c.a.wb;
                        book.styles.get(book.sheet(0).style_of(1, col)).format == "000"
                    })
                });
            }
            let changed = mode == "number-format";
            let name = if changed { "007.png" } else { "7.png" };
            p.wait(name, |p| p.g.button(name).is_some());
            let depth = p.g.a.undo.depth().0;
            p.guest_click("插入 1 张图片");
            p.wait("received", |p| {
                [&p.h, &p.g].iter().all(|c| {
                    c.a.wb.sheet(0).formula_of(1, 2).is_some() && !c.a.wb.cell_images.is_empty()
                })
            });
            let disk = p.save();
            for w in [&p.h.a.wb, &p.g.a.wb, &disk] {
                assert_eq!(w.display_cell(0, 1, 0), if changed { "007" } else { "7" });
                let f = w.sheet(0).formula_of(1, 2).unwrap();
                let src = sheetcore::cell_images::resolve(w, 0, 1, 2, f).unwrap();
                assert_eq!(
                    red(&w.cell_images[&src.source].data),
                    if changed { 80 } else { 170 }
                );
            }
            assert_eq!(p.g.a.undo.depth().0, depth + 1);
            p.g.key(Key::Escape, false);
            p.wait("closed", |p| p.g.a.dialogs.data.batch_image_tools.is_none());
            p.g.key(Key::Z, true);
            p.wait("undo", |p| {
                [&p.h, &p.g]
                    .iter()
                    .all(|c| c.a.wb.sheet(0).formula_of(1, 2).is_none())
            });
            p.g.key(Key::Y, true);
            p.wait("redo", |p| {
                [&p.h, &p.g]
                    .iter()
                    .all(|c| c.a.wb.sheet(0).formula_of(1, 2).is_some())
            });
        }
    }

    #[test]
    fn entire_workbook_batch_count_and_publication_cover_changed_background_sheet() {
        use crate::image_export::{BatchScope, ClarityTier, ImageExportMode, ImageExportOutcome};
        let env = TestEnv::new("output-book-count");
        let _display_guard = env.chinese_controls();

        let mut w = make_chart_workbook();
        let mut second = sheetcore::Sheet::new("Second");
        second.set(0, 0, cell_num(15.));
        w.sheets.push(second);
        let mut p = Pair::new(&env, "pages", w);
        let dest = env.path("pages-out");
        std::fs::create_dir(&dest).unwrap();
        p.g.a
            .open_image_export_dialog(Some(ImageExportMode::BatchPages));
        let panel =
            p.g.a
                .print_studio
                .image_export
                .as_mut()
                .unwrap()
                .panel
                .as_mut()
                .unwrap();
        panel.config.batch_scope = BatchScope::WholeWorkbook;
        panel.config.clarity = ClarityTier::X1;
        panel.batch_folder = Some(dest.clone());
        p.wait("initial pages", |p| p.g.button("批量导出 2 页").is_some());
        let initial_rev = p.g.a.wb.sheet(0).cell_revision();
        let depth = p.g.a.undo.depth();
        p.h.a.load_sheet_view(1);
        p.h.a.sel = (149, 0);
        p.h.a.sel_end = (149, 0);
        p.h.a.begin_edit(Some("300".into()));
        assert!(p.h.a.commit_edit(None));
        p.wait("peer A150", |p| {
            p.g.a.wb.sheet(1).value(149, 0) == Value::Number(300.)
        });
        assert_eq!(p.g.a.sheet_idx, 0);
        assert_eq!(p.g.a.wb.sheet(0).cell_revision(), initial_rev);
        let panel =
            p.g.a
                .print_studio
                .image_export
                .as_ref()
                .unwrap()
                .panel
                .as_ref()
                .unwrap();
        let view = crate::image_export::compute_export_estimate(
            &p.g.a.wb,
            0,
            &[],
            &panel.config,
            panel.batch_folder.as_deref(),
        );
        assert_eq!(view.batch_page_count, 3);
        let advertised =
            p.g.labels
                .iter()
                .find(|(s, _)| s.starts_with("批量导出 "))
                .unwrap()
                .clone();
        let displayed_three =
            p.g.labels
                .iter()
                .any(|(s, _)| s.contains("预估输出：共 3 页"));
        p.g.click(advertised.1);
        p.wait("complete", |p| {
            let panel =
                p.g.a
                    .print_studio
                    .image_export
                    .as_ref()
                    .unwrap()
                    .panel
                    .as_ref()
                    .unwrap();
            panel.job.is_none() && (panel.last_result.is_some() || !panel.error.is_empty())
        });
        let panel =
            p.g.a
                .print_studio
                .image_export
                .as_ref()
                .unwrap()
                .panel
                .as_ref()
                .unwrap();
        assert!(panel.error.is_empty());
        let Some(ImageExportOutcome::BatchFolder {
            folder,
            files,
            sheets,
            ..
        }) = &panel.last_result
        else {
            panic!("missing completed batch folder");
        };
        assert_eq!((*files, *sheets), (3, 2));
        assert!(folder.starts_with(&dest));
        let pages: Vec<_> = std::fs::read_dir(folder)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(pages.len(), 3);
        for path in pages {
            let (width, height) = image::image_dimensions(&path).unwrap();
            assert!(width > 0 && height > 0);
        }
        assert_eq!(advertised.0, "批量导出 3 页");
        assert!(displayed_three);
        assert_eq!(p.g.a.undo.depth(), depth);
    }

    fn verify_printed_total(book: &Workbook, path: &Path) {
        let pack = sheetcore::print::PdfFontPack {
            regular: sheetcore::pdf::Font::parse_static(crate::FONT_SANS).unwrap(),
            bold: Some(sheetcore::pdf::Font::parse_static(crate::FONT_SANS_BOLD).unwrap()),
            fallback: None,
            fallback_bold: None,
        };
        let count = sheetcore::print::export_pdf_sheet_with_pack(
            book,
            0,
            path,
            pack,
            book.path.as_deref(),
            None,
        )
        .unwrap();
        assert_eq!(count, 1);
        let data = std::fs::read(path).unwrap();
        let pdf =
            sheetcore::pdf_import::inspect_pdf(&data, &Default::default(), &Default::default())
                .unwrap();
        assert!(pdf.preview_rows.iter().any(|r| r.join("").contains("660")));
        assert!(
            pdf.preview_rows
                .iter()
                .any(|r| r.join("").contains("Total"))
        );
    }

    #[test]
    fn page_setup_confirmation_rebases_only_user_changes_on_the_new_peer_print_area() {
        let env = TestEnv::new("output-page-area");
        let _display_guard = env.chinese_controls();

        for mode in ["cancel", "confirm", "landscape"] {
            let mut book = make_chart_workbook();
            let sh = book.sheet_mut(0);
            sh.set(4, 0, cell_text("Total"));
            sh.set(4, 1, cell_num(660.));
            sh.set(5, 0, cell_text("Memo"));
            sh.page.print_area = Some((0, 0, 3, 1));
            let mut p = Pair::new(&env, mode, book);
            p.g.a.print_studio.printers_requested = true;
            p.g.a.open_page_setup();
            p.wait("setup", |p| {
                p.g.a.dialogs.page_setup.page_setup_open && p.g.button("确定").is_some()
            });
            assert_eq!(
                p.g.a.dialogs.page_setup.page_setup_draft.print_area,
                Some((0, 0, 3, 1))
            );
            let landscape = mode == "landscape";
            if landscape {
                p.guest_click("横向");
                assert!(p.g.a.dialogs.page_setup.page_setup_draft.landscape);
            }
            let end = if landscape { 5 } else { 4 };
            let area = Some((0, 0, end, 1));
            p.h.a.sel = (0, 0);
            p.h.a.sel_end = (end, 1);
            p.h.a.ribbon_action("PrintAreaSet", &p.h.ctx);
            p.wait("area", |p| {
                [&p.h, &p.g]
                    .iter()
                    .all(|c| c.a.wb.sheet(0).page.print_area == area)
            });
            let before = p.save();
            assert_eq!(before.sheet(0).page.print_area, area);
            verify_printed_total(&before, &env.path(&format!("{mode}-before.pdf")));
            let depth = p.g.a.undo.depth().0;
            p.guest_click(if mode == "cancel" { "取消" } else { "确定" });
            p.wait("close", |p| !p.g.a.dialogs.page_setup.page_setup_open);
            let after = p.save();
            for w in [&p.h.a.wb, &p.g.a.wb, &after] {
                assert_eq!(w.sheet(0).page.print_area, area, "{mode}");
                assert_eq!(w.sheet(0).page.landscape, landscape);
            }
            verify_printed_total(&after, &env.path(&format!("{mode}-after.pdf")));
            assert_eq!(p.g.a.undo.depth().0, depth + usize::from(landscape));
            if landscape {
                p.g.key(Key::Z, true);
                p.wait("undo orientation", |p| {
                    [&p.h, &p.g].iter().all(|c| !c.a.wb.sheet(0).page.landscape)
                });
                assert_eq!(p.h.a.wb.sheet(0).page.print_area, area);
                p.g.key(Key::Y, true);
                p.wait("redo orientation", |p| {
                    [&p.h, &p.g].iter().all(|c| c.a.wb.sheet(0).page.landscape)
                });
                assert_eq!(p.h.a.wb.sheet(0).page.print_area, area);
            }
        }
    }
}
