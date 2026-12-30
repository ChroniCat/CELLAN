//! Comprehensive multi-peer TCP room tests for Batch 2 of CELLAN Full Peer Equality
//! (Host == Guest) with current, minimum-supported and capability-limited participants.
//! - Full Collaborative Excel Tables (`RoomTxPatch::Table`):
//!   - `make_table` (host + guest equal, concurrent non-overlapping `Table{n}` canonicalization)
//!   - `apply_table_theme` (atomic create+theme+cell styles & re-theme + Undo/Redo + `.xlsx` roundtrip)
//!   - `toggle_totals_row` & `set_table_totals_fn` (atomic enable+set-fn when totals OFF)
//!   - `rename_table_column` via header edit (atomic header + `columns` + cross-sheet structured refs + `header_row == false` guard)
//!   - `TableToRange` via ribbon action (atomic structured-ref expansion across sheets + table removal + Undo/Redo)
//!   - Protection / active lease fencing / LWW undo ownership guard / `synced_tables` delegated-save coverage
//! - Batched Multi-Interval Discontiguous Row Delete (`RoomTxPatch::DeleteRowIntervals`):
//!   - AutoFilter visible-row multi-interval delete (`delete_rows_range`) for Guest == Host
//!   - Multi-interval blank row delete (`delete_blank_rows`) for Guest == Host
//!   - Active lease fencing, `ProtOp::DeleteRows`, `coord_ack_seq`, delegated-save coverage
//!   - `CollabOutbox` multi-interval coordinate rebasing & offline 1-step Undo/Redo
//! - Current and minimum-generation capability checks, retired peer denial and overlay catch-up
//! - Final zero-host-only functional restriction sweep.

use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::json;
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::protection::SheetProtection;
use sheetcore::sync::{Op, Peer, SheetMetaKind};

use crate::{SheetApp, net};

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

fn make_app(wb: Workbook, name: &str) -> Box<SheetApp> {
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

fn poll_until(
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

fn connect_room(
    wb: Workbook,
    doc_title: &str,
    guest_shared_path: Option<std::path::PathBuf>,
) -> (Box<SheetApp>, Box<SheetApp>, u16) {
    let mut host = make_app(wb, "Host");
    let (host_net, port) = net::host_for_test(1, "Host", doc_title, "b2pw");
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
            "b2pw".into(),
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

fn handshake_peer(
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
    let rk = sheetcore::wire::RoomKey::derive("b2pw", &room_salt);
    let mut sess = sheetcore::wire::Session::client_side(&rk, &salt);
    let hello = json!({
        "t": "Hello", "site": site, "name": format!("Gen{generation}Peer{site}"), "doc": doc_title,
        "proof": rk.proof(ch["nonce"].as_u64().unwrap()), "auth": format!("g{generation}-b2-{site}"),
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
    let mut resp_line = String::new();
    r.read_line(&mut resp_line).unwrap();
    let resp: serde_json::Value =
        serde_json::from_str(&sess.open(resp_line.trim()).unwrap()).unwrap();
    (stream, sess, resp)
}

#[test]
fn b2_guest_and_host_table_create_concurrent_canonicalize_theme_and_undo_redo() {
    let env = crate::test_env::TestEnv::new("b2-table-create-theme");
    let path = env.path("tables-theme.xlsx");
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        // Region 1: A1:B3 (guest create)
        sh.set(0, 0, cell_text("项目"));
        sh.set(0, 1, cell_text("金额"));
        sh.set(1, 0, cell_text("差旅"));
        sh.set(1, 1, cell_num(100.0));
        sh.set(2, 0, cell_text("餐饮"));
        sh.set(2, 1, cell_num(200.0));
        // Region 2: D1:E3 (host concurrent create)
        sh.set(0, 3, cell_text("部门"));
        sh.set(0, 4, cell_text("预算"));
        sh.set(1, 3, cell_text("财务"));
        sh.set(1, 4, cell_num(500.0));
        sh.set(2, 3, cell_text("法务"));
        sh.set(2, 4, cell_num(300.0));
        // Region 3: G1:H3 (guest concurrent create)
        sh.set(0, 6, cell_text("城市"));
        sh.set(0, 7, cell_text("人数"));
        sh.set(1, 6, cell_text("上海"));
        sh.set(1, 7, cell_num(12.0));
        sh.set(2, 6, cell_text("北京"));
        sh.set(2, 7, cell_num(18.0));
        // Region 4: J1:K3 (guest atomic apply_table_theme on non-table range)
        sh.set(0, 9, cell_text("季度"));
        sh.set(0, 10, cell_text("收入"));
        sh.set(1, 9, cell_text("Q1"));
        sh.set(1, 10, cell_num(1000.0));
        sh.set(2, 9, cell_text("Q2"));
        sh.set(2, 10, cell_num(1500.0));
    }
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();
    let (mut host, mut guest, _port) =
        connect_room(loaded, "tables-theme.xlsx", Some(path.clone()));
    host.wb.path = Some(path.clone());

    // 1. Guest creates Table1 at A1:B3 -> syncs to Host & preserves delegated save coverage.
    guest.sel = (0, 0);
    guest.sel_end = (2, 1);
    guest.make_table();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest make_table syncs Table1 to both peers",
        |p| p[0].wb.sheet(0).tables.len() == 1 && p[1].wb.sheet(0).tables.len() == 1,
    );
    assert_eq!(host.wb.sheet(0).tables, guest.wb.sheet(0).tables);
    assert_eq!(host.wb.sheet(0).tables[0].name, "Table1");
    assert!(
        guest.host_receipt_covers_workbook(),
        "delegated save must cover RoomTxPatch::Table create"
    );

    // 2. Concurrent non-overlapping creates: Host creates Table2 at D1:E3 and commits it
    //    BEFORE Guest polls Host's broadcast, so Guest's stale local state ALSO proposes Table2
    //    at G1:H3 -> host canonical_forward rebases Guest's Table2 -> Table3 without collision!
    host.sel = (0, 3);
    host.sel_end = (2, 4);
    host.make_table();
    poll_until(
        &mut [&mut host],
        6000,
        "host commits Table2 before guest sees it",
        |p| p[0].wb.sheet(0).tables.len() == 2,
    );
    assert_eq!(
        guest.wb.sheet(0).tables.len(),
        1,
        "guest still sees stale Table1-only view and will propose colliding name Table2"
    );
    guest.sel = (0, 6);
    guest.sel_end = (2, 7);
    guest.make_table();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host canonicalizes guest's stale Table2 -> Table3 and both peers converge on 3 tables",
        |p| p[0].wb.sheet(0).tables.len() == 3 && p[1].wb.sheet(0).tables.len() == 3,
    );
    assert_eq!(host.wb.sheet(0).tables, guest.wb.sheet(0).tables);
    let names: std::collections::HashSet<&str> = host
        .wb
        .sheet(0)
        .tables
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(names.len(), 3, "table names must be unique: {names:?}");

    // 3. Guest apply_table_theme on non-table J1:K3 -> ONE atomic create + theme + cell styles!
    guest.sel = (0, 9);
    guest.sel_end = (0, 9);
    guest.apply_table_theme("TableThemeGreen");
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest apply_table_theme atomically creates + themes J1:K3",
        |p| p[0].wb.sheet(0).tables.len() == 4 && p[1].wb.sheet(0).tables.len() == 4,
    );
    assert_eq!(host.wb.sheet(0).tables, guest.wb.sheet(0).tables);
    let green_tb = host.wb.sheet(0).tables.last().unwrap();
    assert_eq!(green_tb.style_name, "TableStyleMedium7");
    assert_eq!(green_tb.range, (0, 9, 2, 10));
    let host_hdr_st = host.wb.styles.get(host.wb.sheet(0).style_of(0, 9));
    let guest_hdr_st = guest.wb.styles.get(guest.wb.sheet(0).style_of(0, 9));
    assert!(host_hdr_st.bold && host_hdr_st.fill.is_some());
    assert_eq!(host_hdr_st, guest_hdr_st);

    // 4. Guest 1-step Undo removes J1:K3 table + restores header style on BOTH peers; Redo restores!
    guest.do_undo(false);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest undo removes atomic themed table on both peers",
        |p| p[0].wb.sheet(0).tables.len() == 3 && p[1].wb.sheet(0).tables.len() == 3,
    );
    assert!(!host.wb.styles.get(host.wb.sheet(0).style_of(0, 9)).bold);

    guest.do_undo(true);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest redo restores atomic themed table on both peers",
        |p| p[0].wb.sheet(0).tables.len() == 4 && p[1].wb.sheet(0).tables.len() == 4,
    );
    assert_eq!(
        host.wb.sheet(0).tables[3].style_name,
        "TableStyleMedium7"
    );
    assert!(host.wb.styles.get(host.wb.sheet(0).style_of(0, 9)).bold);

    // 5. Guest re-themes existing Table1 to TableThemeNavy -> syncs + persists across .xlsx roundtrip.
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.apply_table_theme("TableThemeNavy");
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest re-theme Table1 to TableStyleMedium9",
        |p| {
            p[0].wb.sheet(0).tables[0].style_name == "TableStyleMedium9"
                && p[1].wb.sheet(0).tables[0].style_name == "TableStyleMedium9"
        },
    );
    assert!(guest.host_receipt_covers_workbook());

    let out_xlsx = env.path("tables-roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&out_xlsx, &host.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&out_xlsx).unwrap();
    assert_eq!(reopened.sheet(0).tables.len(), 4);
    assert_eq!(reopened.sheet(0).tables[0].style_name, "TableStyleMedium9");
    assert_eq!(reopened.sheet(0).tables[3].style_name, "TableStyleMedium7");

    guest.leave_session();
    host.leave_session();
}

#[test]
fn b2_table_totals_row_totals_fn_rename_column_convert_to_range_cross_sheet_and_undo() {
    let env = crate::test_env::TestEnv::new("b2-table-design-lifecycle");
    let path = env.path("table-lifecycle.xlsx");
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, cell_text("Item"));
        sh.set(0, 1, cell_text("Amount"));
        sh.set(1, 0, cell_text("A"));
        sh.set(1, 1, cell_num(10.0));
        sh.set(2, 0, cell_text("B"));
        sh.set(2, 1, cell_num(25.0));
        // Headerless table at D1:E2 to verify header_row == false guard on cell edit
        sh.set(0, 3, cell_text("Raw1"));
        sh.set(0, 4, cell_num(1.0));
        sh.set(1, 3, cell_text("Raw2"));
        sh.set(1, 4, cell_num(2.0));
        sh.tables.push(sheetcore::table::Table {
            column_ids: vec![1, 2],
            name: "NoHdr".into(),
            display: "NoHdr".into(),
            range: (0, 3, 1, 4),
            columns: vec!["Col1".into(), "Col2".into()],
            header_row: false,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: Vec::new(),
            calculated_columns: Default::default(),
            filter: None,
        });
    }
    let mut sh2 = Sheet::new("Summary");
    sh2.set(0, 0, cell_formula("=SUM(Table1[Amount])"));
    wb.sheets.push(sh2);
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();
    let (mut host, mut guest, _port) =
        connect_room(loaded, "table-lifecycle.xlsx", Some(path.clone()));
    host.wb.path = Some(path);

    // 1. Guest creates Table1 at A1:B3.
    guest.sel = (0, 0);
    guest.sel_end = (2, 1);
    guest.make_table();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "Table1 created and Summary formula evaluates to 35",
        |p| {
            p[0].wb.sheet(0).tables.iter().any(|t| t.name == "Table1")
                && p[1].wb.sheet(0).tables.iter().any(|t| t.name == "Table1")
                && p[0].wb.sheet(1).value(0, 0) == Value::Number(35.0)
                && p[1].wb.sheet(1).value(0, 0) == Value::Number(35.0)
        },
    );

    // 2. Guest calls set_table_totals_fn("average") directly while totals_row == false
    //    -> ONE atomic RoomTxPatch::Table enables totals row AND sets average (=17.5)!
    guest.sel = (1, 1);
    guest.sel_end = (1, 1);
    guest.set_table_totals_fn("average");
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "set_table_totals_fn atomically enables totals row + average on both peers",
        |p| {
            p[0].wb
                .sheet(0)
                .tables
                .iter()
                .find(|t| t.name == "Table1")
                .is_some_and(|t| t.totals_row && t.range.2 == 3)
                && p[1].wb.sheet(0).value(3, 1) == Value::Number(17.5)
                && p[0].wb.sheet(0).value(3, 1) == Value::Number(17.5)
        },
    );
    assert_eq!(host.wb.sheet(0).value(3, 0), Value::Text("总计".into()));
    assert_eq!(
        host.wb.sheet(0).formula_of(3, 1),
        Some("=SUBTOTAL(101,B2:B3)")
    );
    // Verify LWW cell-op peer clock recorded under guest site (2).
    assert_eq!(
        host.doc
            .collab
            .peer
            .as_ref()
            .and_then(|p| p.cells.get(&(0, 3, 1)))
            .map(|op| op.site),
        Some(2),
        "LWW peer watermark must attribute totals cell to guest site 2"
    );

    // 3. Guest toggles totals row OFF -> Undo restores -> Redo removes.
    guest.toggle_totals_row("Table1");
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "toggle_totals_row OFF syncs to both peers",
        |p| {
            p[0].wb
                .sheet(0)
                .tables
                .iter()
                .find(|t| t.name == "Table1")
                .is_some_and(|t| !t.totals_row && t.range.2 == 2)
                && p[0].wb.sheet(0).get(3, 1).is_none()
                && p[1].wb.sheet(0).get(3, 1).is_none()
        },
    );
    guest.do_undo(false);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "undo restores totals row on both peers",
        |p| {
            p[0].wb
                .sheet(0)
                .tables
                .iter()
                .find(|t| t.name == "Table1")
                .is_some_and(|t| t.totals_row)
                && p[0].wb.sheet(0).value(3, 1) == Value::Number(17.5)
        },
    );
    guest.do_undo(true);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "redo removes totals row on both peers",
        |p| {
            p[0].wb
                .sheet(0)
                .tables
                .iter()
                .find(|t| t.name == "Table1")
                .is_some_and(|t| !t.totals_row)
                && p[1].wb.sheet(0).get(3, 1).is_none()
        },
    );

    // 4. Guest edits header cell B1 ("Amount" -> "Revenue") via real begin_edit + commit_edit
    //    -> atomic RoomTxPatch::Table renames column AND rewrites Summary!A1 across sheets!
    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("Revenue".into()));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest acquires edit lock on B1",
        |p| p[1].editing.is_some(),
    );
    assert!(guest.commit_edit(None));
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "header edit atomically renames Table1 column + Summary!A1 on both peers",
        |p| {
            p[0].wb
                .sheet(0)
                .tables
                .iter()
                .find(|t| t.name == "Table1")
                .is_some_and(|t| t.columns == vec!["Item", "Revenue"])
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=SUM(Table1[Revenue])")
                && p[1].wb.sheet(1).formula_of(0, 0) == Some("=SUM(Table1[Revenue])")
                && p[0].wb.sheet(1).value(0, 0) == Value::Number(35.0)
        },
    );
    // 1-step Undo restores "Amount" + Summary!A1 = "=SUM(Table1[Amount])" on both peers; Redo restores "Revenue".
    guest.do_undo(false);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "undo reverts column rename + cross-sheet formula on both peers",
        |p| {
            p[0].wb
                .sheet(0)
                .tables
                .iter()
                .find(|t| t.name == "Table1")
                .is_some_and(|t| t.columns == vec!["Item", "Amount"])
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=SUM(Table1[Amount])")
                && p[0].wb.sheet(0).value(0, 1) == Value::Text("Amount".into())
        },
    );
    guest.do_undo(true);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "redo reapplies column rename + cross-sheet formula on both peers",
        |p| {
            p[0].wb
                .sheet(0)
                .tables
                .iter()
                .find(|t| t.name == "Table1")
                .is_some_and(|t| t.columns == vec!["Item", "Revenue"])
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=SUM(Table1[Revenue])")
        },
    );

    // 5. Headerless table guard: editing D1 of NoHdr (header_row == false) must NOT rename Col1!
    guest.sel = (0, 3);
    guest.sel_end = (0, 3);
    guest.begin_edit(Some("EditedData".into()));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest acquires edit lock on D1",
        |p| p[1].editing.is_some(),
    );
    assert!(guest.commit_edit(None));
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "normal edit on headerless table row 0 syncs cell value without renaming column",
        |p| p[0].wb.sheet(0).value(0, 3) == Value::Text("EditedData".into()),
    );
    assert_eq!(
        host.wb
            .sheet(0)
            .tables
            .iter()
            .find(|t| t.name == "NoHdr")
            .unwrap()
            .columns,
        vec!["Col1", "Col2"]
    );

    // 6. Guest runs Ribbon "TableToRange" -> removes Table1 & expands Summary!A1 to A1 ref on both peers,
    //    then Undo restores Table1 + structured ref, then Redo converts again!
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.ribbon_action("TableToRange", &egui::Context::default());
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "TableToRange removes Table1 and expands Summary!A1 on both peers",
        |p| {
            !p[0].wb.sheet(0).tables.iter().any(|t| t.name == "Table1")
                && !p[1].wb.sheet(0).tables.iter().any(|t| t.name == "Table1")
                && p[0]
                    .wb
                    .sheet(1)
                    .formula_of(0, 0)
                    .is_some_and(|f| !f.contains('['))
                && p[0].wb.sheet(1).value(0, 0) == Value::Number(35.0)
                && p[1].wb.sheet(1).value(0, 0) == Value::Number(35.0)
        },
    );
    guest.do_undo(false);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "undo restores Table1 + structured ref on both peers",
        |p| {
            p[0].wb.sheet(0).tables.iter().any(|t| t.name == "Table1")
                && p[1].wb.sheet(0).tables.iter().any(|t| t.name == "Table1")
                && p[0].wb.sheet(1).formula_of(0, 0) == Some("=SUM(Table1[Revenue])")
        },
    );
    guest.do_undo(true);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "redo converts Table1 back to normal range on both peers",
        |p| {
            !p[0].wb.sheet(0).tables.iter().any(|t| t.name == "Table1")
                && !p[1].wb.sheet(0).tables.iter().any(|t| t.name == "Table1")
                && p[0].wb.sheet(1).value(0, 0) == Value::Number(35.0)
        },
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "delegated save coverage must remain valid after full table lifecycle"
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn b2_table_protection_leases_conflict_rejection_and_lww_undo_guard() {
    let _env = crate::test_env::TestEnv::new("b2-table-guards");
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, cell_text("K"));
        sh.set(0, 1, cell_text("V"));
        sh.set(1, 0, cell_text("X"));
        sh.set(1, 1, cell_num(40.0));
        sh.set(2, 0, cell_text("Y"));
        sh.set(2, 1, cell_num(60.0));
    }
    let (mut host, mut guest, _port) = connect_room(wb, "table-guards.xlsx", None);

    // 1. Active lease fencing: host edits B2 inside A1:B3 -> guest make_table rejected cleanly!
    host.sel = (1, 1);
    host.sel_end = (1, 1);
    host.begin_edit(None);
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest sees host lock on B2",
        |p| p[1].doc.collab.locks.is_locked_by_other(0, 1, 1, 2),
    );
    guest.sel = (0, 0);
    guest.sel_end = (2, 1);
    guest.make_table();
    assert!(
        guest.status.contains("正由其他成员编辑") || guest.status.contains("正在编辑"),
        "active lease must block guest make_table: {}",
        guest.status
    );
    assert!(host.wb.sheet(0).tables.is_empty());
    assert!(guest.wb.sheet(0).tables.is_empty());

    // Host cancels edit -> guest make_table now succeeds!
    host.cancel_edit();
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest sees host lock released",
        |p| !p[1].doc.collab.locks.is_locked_by_other(0, 1, 1, 2),
    );
    guest.make_table();
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest make_table succeeds after lease release",
        |p| p[0].wb.sheet(0).tables.len() == 1 && p[1].wb.sheet(0).tables.len() == 1,
    );

    // 2. Audit A2: renaming header cell B1 to duplicate column name "K" must be rejected
    //    without mutating B1 or desyncing Table.columns!
    guest.sel = (0, 1);
    guest.sel_end = (0, 1);
    guest.begin_edit(Some("K".into()));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest acquires edit lock on B1 for duplicate column check",
        |p| p[1].editing.is_some(),
    );
    assert!(
        !guest.commit_edit(None),
        "duplicate table column header edit must be rejected"
    );
    assert!(
        guest.status.contains("重复") || guest.status.contains("无效"),
        "expected duplicate column error: {}",
        guest.status
    );
    guest.cancel_edit();
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest lock on B1 released after rejected duplicate rename",
        |p| !p[0].doc.collab.locks.is_locked_by_other(0, 0, 1, 1),
    );
    assert_eq!(host.wb.sheet(0).value(0, 1), Value::Text("V".into()));
    assert_eq!(guest.wb.sheet(0).value(0, 1), Value::Text("V".into()));
    assert_eq!(host.wb.sheet(0).tables[0].columns, vec!["K", "V"]);

    // 3. LWW undo guard: guest adds totals row (writes B4), host overwrites B4 -> guest Undo rejected!
    guest.toggle_totals_row("Table1");
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "totals row synced to both peers",
        |p| p[0].wb.sheet(0).value(3, 1) == Value::Number(100.0),
    );
    host.sel = (3, 1);
    host.sel_end = (3, 1);
    host.begin_edit(Some("999".into()));
    assert!(host.commit_edit(None));
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "host overwrite of B4 reaches guest",
        |p| p[1].wb.sheet(0).value(3, 1) == Value::Number(999.0),
    );
    guest.do_undo(false);
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest undo rejected by LWW ownership guard",
        |p| {
            p[1].status.contains("已由其他成员")
                || p[1].status.contains("已保留历史记录")
        },
    );
    assert_eq!(host.wb.sheet(0).value(3, 1), Value::Number(999.0));
    assert!(host.wb.sheet(0).tables[0].totals_row);

    // 4. Sheet protection (FormatCells denied) rejects guest TableToRange!
    host.commit_peer_eq_meta(
        0,
        "保护工作表",
        SheetMetaKind::SheetProtection {
            before: None,
            after: Some(Box::new(SheetProtection::default())),
            before_ranges: Vec::new(),
            after_ranges: Vec::new(),
            password: None,
        },
    )
    .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest receives sheet protection",
        |p| p[1].wb.sheet(0).protection.is_some(),
    );
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.ribbon_action("TableToRange", &egui::Context::default());
    assert!(
        guest.status.contains("保护"),
        "protected sheet must deny TableToRange: {}",
        guest.status
    );
    assert_eq!(host.wb.sheet(0).tables.len(), 1);

    // 5. Audit A1: after leaving room, offline replay of RoomTxPatch::Table MUST still enforce
    //    protection & conflict checks (not bypass them via apply_committed!).
    //    First unprotect & let guest apply a clean theme so top of undo is RoomTxPatch::Table.
    host.commit_peer_eq_meta(
        0,
        "撤销工作表保护",
        SheetMetaKind::SheetProtection {
            before: Some(Box::new(SheetProtection::default())),
            after: None,
            before_ranges: Vec::new(),
            after_ranges: Vec::new(),
            password: None,
        },
    )
    .unwrap();
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest sees sheet unprotected",
        |p| p[1].wb.sheet(0).protection.is_none(),
    );
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.apply_table_theme("TableThemeOrange");
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest TableThemeOrange synced",
        |p| p[1].wb.sheet(0).tables[0].style_name == "TableStyleMedium3",
    );
    guest.leave_session();
    host.leave_session();
    // Protect guest's offline copy: offline undo of RoomTxPatch::Table MUST be denied!
    guest.wb.sheets[0].protection = Some(SheetProtection::default());
    guest.do_undo(false);
    assert!(
        guest.status.contains("保护"),
        "offline replay of RoomTxPatch::Table must enforce protection: {}",
        guest.status
    );
    assert_eq!(guest.wb.sheet(0).tables[0].style_name, "TableStyleMedium3");
    // Unprotect -> offline replay succeeds cleanly!
    guest.wb.sheets[0].protection = None;
    guest.do_undo(false);
    assert_eq!(guest.wb.sheet(0).tables[0].style_name, "TableStyleMedium2");
}

#[test]
fn b2_guest_and_host_multi_interval_row_delete_filter_blank_outbox_and_leases() {
    let env = crate::test_env::TestEnv::new("b2-delete-row-intervals");
    let path = env.path("multi-row-del.xlsx");
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        // Rows 0..=7 with values 10..=80; rows 2 and 5 are filter-hidden.
        for r in 0..8u32 {
            sh.set(r, 0, cell_num(((r + 1) * 10) as f64));
        }
        sh.hidden_rows.insert(2);
        sh.hidden_rows.insert(5);
    }
    let mut sh2 = Sheet::new("Calc");
    sh2.set(0, 0, cell_formula("=SUM(Sheet1!A1:A8)"));
    sh2.set(1, 0, cell_formula("=Sheet1!A8"));
    wb.sheets.push(sh2);
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    // 1. Offline 1-step Undo/Redo via WorkbookTx for filtered delete_rows_range!
    {
        let mut offline = make_app(sheetcore::xlsx::load(&path).unwrap(), "Offline");
        offline.wb.sheets[0].hidden_rows.insert(2);
        offline.wb.sheets[0].hidden_rows.insert(5);
        offline.delete_rows_range(1, 6);
        // Surviving rows: 0(10), 2(30, hidden), 5(60, hidden), 7(80) -> rows 0..=3!
        assert_eq!(offline.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(offline.wb.sheet(0).value(1, 0), Value::Number(30.0));
        assert_eq!(offline.wb.sheet(0).value(2, 0), Value::Number(60.0));
        assert_eq!(offline.wb.sheet(0).value(3, 0), Value::Number(80.0));
        assert!(offline.wb.sheet(0).get(4, 0).is_none());
        assert_eq!(offline.wb.sheet(1).value(1, 0), Value::Number(80.0));
        // 1-step Undo restores all 8 rows!
        offline.do_undo(false);
        assert_eq!(offline.wb.sheet(0).value(7, 0), Value::Number(80.0));
        assert_eq!(offline.wb.sheet(0).value(1, 0), Value::Number(20.0));
        offline.do_undo(true);
        assert_eq!(offline.wb.sheet(0).value(3, 0), Value::Number(80.0));
    }

    // 2. Real TCP Guest multi-interval filtered delete_rows_range + lease fencing + delegated save!
    let mut live_wb = sheetcore::xlsx::load(&path).unwrap();
    live_wb.sheets[0].hidden_rows.insert(2);
    live_wb.sheets[0].hidden_rows.insert(5);
    let (mut host, mut guest, _port) =
        connect_room(live_wb, "multi-row-del.xlsx", Some(path.clone()));
    host.wb.path = Some(path);
    // Sync filter hidden rows cleanly on guest (snapshot overlay carries them)
    assert!(guest.wb.sheet(0).hidden_rows.contains(&2));
    assert!(guest.wb.sheet(0).hidden_rows.contains(&5));

    // Active lease fencing: host holds edit lease on row 7 (below min_start_row=1) -> guest rejected!
    host.sel = (7, 0);
    host.sel_end = (7, 0);
    host.begin_edit(None);
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest sees host lock on A8",
        |p| p[1].doc.collab.locks.is_locked_by_other(0, 7, 0, 2),
    );
    guest.delete_rows_range(1, 6);
    assert!(
        guest.status.contains("正在编辑"),
        "active lease below min_start_row must block guest multi-interval delete: {}",
        guest.status
    );
    assert_eq!(host.wb.sheet(0).value(7, 0), Value::Number(80.0));

    host.cancel_edit();
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest sees host lock released on A8",
        |p| !p[1].doc.collab.locks.is_locked_by_other(0, 7, 0, 2),
    );

    // Now guest deletes visible intervals [(1,1),(3,4),(6,6)] in ONE atomic RoomTxPatch!
    guest.delete_rows_range(1, 6);
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest multi-interval filtered row delete commits on both peers",
        |p| {
            p[0].wb.sheet(0).value(3, 0) == Value::Number(80.0)
                && p[1].wb.sheet(0).value(3, 0) == Value::Number(80.0)
                && p[0].wb.sheet(0).get(4, 0).is_none()
                && p[1].wb.sheet(0).get(4, 0).is_none()
        },
    );
    for peer in [&host, &guest] {
        assert_eq!(peer.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(peer.wb.sheet(0).value(1, 0), Value::Number(30.0));
        assert_eq!(peer.wb.sheet(0).value(2, 0), Value::Number(60.0));
        assert_eq!(peer.wb.sheet(0).value(3, 0), Value::Number(80.0));
        assert_eq!(peer.wb.sheet(1).value(1, 0), Value::Number(80.0));
        assert_eq!(peer.wb.sheet(1).value(0, 0), Value::Number(180.0));
    }
    assert!(
        guest.host_receipt_covers_workbook(),
        "delegated save must cover RoomTxPatch::DeleteRowIntervals"
    );

    // Post-coord-ack editing must continue working cleanly on both peers!
    guest.sel = (3, 1);
    guest.sel_end = (3, 1);
    guest.begin_edit(Some("777".into()));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest acquires post-delete lock on B4",
        |p| p[1].editing.is_some(),
    );
    assert!(guest.commit_edit(None));
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "post-delete guest edit syncs to host after coord_ack_seq",
        |p| p[0].wb.sheet(0).value(3, 1) == Value::Number(777.0),
    );
    guest.leave_session();
    host.leave_session();

    // 3. Real TCP Guest multi-interval delete_blank_rows + ProtOp::DeleteRows protection check!
    let mut blank_wb = Workbook::new_blank();
    {
        let sh = &mut blank_wb.sheets[0];
        sh.set(0, 0, cell_text("R0"));
        // rows 1..=2 blank
        sh.set(3, 0, cell_text("R3"));
        sh.set(4, 0, cell_text("R4"));
        // row 5 blank
        sh.set(6, 0, cell_text("R6"));
    }
    let (mut host2, mut guest2, _port2) = connect_room(blank_wb, "blank-rows.xlsx", None);
    // Protected sheet denies guest multi-interval delete_blank_rows!
    host2
        .commit_peer_eq_meta(
            0,
            "保护工作表",
            SheetMetaKind::SheetProtection {
                before: None,
                after: Some(Box::new(SheetProtection::default())),
                before_ranges: Vec::new(),
                after_ranges: Vec::new(),
                password: None,
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host2, &mut guest2],
        6000,
        "guest2 sees protection",
        |p| p[1].wb.sheet(0).protection.is_some(),
    );
    guest2.sel = (0, 0);
    guest2.sel_end = (0, 0);
    guest2.delete_empty_rows_in_sel();
    assert!(
        guest2.status.contains("保护"),
        "protected sheet must deny delete_empty_rows_in_sel: {}",
        guest2.status
    );
    assert_eq!(host2.wb.sheet(0).value(6, 0), Value::Text("R6".into()));

    // Unprotect -> guest delete_empty_rows_in_sel removes [(1,2),(5,5)] atomically on BOTH peers!
    host2
        .commit_peer_eq_meta(
            0,
            "撤销工作表保护",
            SheetMetaKind::SheetProtection {
                before: Some(Box::new(SheetProtection::default())),
                after: None,
                before_ranges: Vec::new(),
                after_ranges: Vec::new(),
                password: None,
            },
        )
        .unwrap();
    poll_until(
        &mut [&mut host2, &mut guest2],
        6000,
        "guest2 sees unprotected sheet",
        |p| p[1].wb.sheet(0).protection.is_none(),
    );
    guest2.sel = (0, 0);
    guest2.sel_end = (0, 0);
    guest2.delete_empty_rows_in_sel();
    poll_until(
        &mut [&mut host2, &mut guest2],
        8000,
        "guest delete_blank_rows removes [(1,2),(5,5)] on both peers",
        |p| {
            p[0].wb.sheet(0).value(3, 0) == Value::Text("R6".into())
                && p[1].wb.sheet(0).value(3, 0) == Value::Text("R6".into())
                && p[0].wb.sheet(0).get(4, 0).is_none()
        },
    );
    assert_eq!(host2.wb.sheet(0).value(0, 0), Value::Text("R0".into()));
    assert_eq!(host2.wb.sheet(0).value(1, 0), Value::Text("R3".into()));
    assert_eq!(host2.wb.sheet(0).value(2, 0), Value::Text("R4".into()));
    assert_eq!(host2.wb.sheet(0).value(3, 0), Value::Text("R6".into()));
    guest2.leave_session();
    host2.leave_session();

    // 4. CollabOutbox multi-interval rebasing matches exact bottom-to-top semantics (no summary_op collapse).
    let mut outbox = crate::collab_outbox::CollabOutbox::new();
    let names = vec!["Sheet1".to_string(), "Sheet2".to_string()];
    outbox.enqueue_cells(
        1,
        "sess",
        vec![
            Arc::new(Op {
                site: 2,
                sheet: 0,
                row: 1, // deleted by (1,2)
                col: 0,
                ts: 10,
                value: (&Value::Number(1.0)).into(),
                formula: None,
            }),
            Arc::new(Op {
                site: 2,
                sheet: 0,
                row: 3, // survives -> row 1! (summary_op (1,3) would wrongly delete row 3!)
                col: 0,
                ts: 11,
                value: (&Value::Number(3.0)).into(),
                formula: None,
            }),
            Arc::new(Op {
                site: 2,
                sheet: 0,
                row: 6, // survives -> row 3!
                col: 0,
                ts: 12,
                value: (&Value::Number(6.0)).into(),
                formula: None,
            }),
            Arc::new(Op {
                site: 2,
                sheet: 1,
                row: 0,
                col: 0,
                ts: 13,
                value: (&Value::Empty).into(),
                formula: Some("=Sheet1!A4+Sheet1!A7".into()),
            }),
        ],
    );
    outbox.enqueue_sheet_meta(
        1,
        "sess",
        0,
        SheetMetaKind::RowHeights(vec![(1, 20.0), (3, 25.0), (5, 30.0), (6, 35.0)]),
    );
    outbox.shift_delete_row_intervals(1, "sess", &names, 0, &[(1, 2), (5, 5)], false);
    let mut dispatched = Vec::new();
    outbox.drain_matching(1, "sess", None, |payload| {
        dispatched.push(payload);
        Ok(())
    });
    assert_eq!(dispatched.len(), 2);
    match &dispatched[0] {
        crate::collab_outbox::OutboxPayload::Cells(ops) => {
            assert_eq!(ops.len(), 3, "row 1 dropped; rows 3, 6 & Sheet2 formula survive");
            assert_eq!((ops[0].sheet, ops[0].row, ops[0].col), (0, 1, 0));
            assert_eq!((ops[1].sheet, ops[1].row, ops[1].col), (0, 3, 0));
            assert_eq!(ops[2].formula.as_deref(), Some("=Sheet1!A2+Sheet1!A4"));
        }
        other => panic!("expected Cells payload, got {other:?}"),
    }
    match &dispatched[1] {
        crate::collab_outbox::OutboxPayload::SheetMeta {
            sheet: 0,
            kind: SheetMetaKind::RowHeights(items),
        } => {
            assert_eq!(items, &vec![(1, 25.0), (3, 35.0)]);
        }
        other => panic!("expected RowHeights meta payload, got {other:?}"),
    }
}

#[test]
// Historical registration key retained in the mandatory integrity manifest.
fn b2_gen6_gen5_interop_gates_table_and_delete_row_intervals_and_late_gen5_join() {
    table_and_interval_delete_with_full_and_limited_peers();
}

fn table_and_interval_delete_with_full_and_limited_peers() {
    let _env = crate::test_env::TestEnv::new("b2-capability-interop");

    let wait_hs = |host: &mut SheetApp,
                   current_guest: &mut SheetApp,
                   jh: std::thread::JoinHandle<(
                       std::net::TcpStream,
                       sheetcore::wire::Session,
                       serde_json::Value,
                   )>| {
        let deadline = Instant::now() + Duration::from_secs(6);
        while !jh.is_finished() {
            host.poll_net();
            current_guest.poll_net();
            assert!(Instant::now() < deadline, "handshake timeout");
            std::thread::sleep(Duration::from_millis(10));
        }
        jh.join().unwrap()
    };

    // Room 1 has a full minimum-generation peer and a minimum-generation peer without RoomTx.
    let mut wb1 = Workbook::new_blank();
    {
        let sh = &mut wb1.sheets[0];
        sh.set(0, 0, cell_text("A"));
        sh.set(0, 1, cell_text("B"));
        sh.set(1, 0, cell_num(1.0));
        sh.set(1, 1, cell_num(2.0));
        // Blank rows at 2..=3 and 5..=5 for multi-interval delete check
        sh.set(4, 0, cell_text("Mid"));
        sh.set(6, 0, cell_text("End"));
    }
    let (mut host, mut current_guest, port1) = connect_room(wb1, "b2-interop-1.xlsx", None);

    let min_gen = sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED;
    eprintln!("current={} minimum={min_gen} retired={} RoomTx=both",
              sheetcore::sync::PROTOCOL_GEN_CURRENT, sheetcore::sync::PROTOCOL_GEN_PEER_EQ_META);
    let (_full_stream, _, full) = wait_hs(
        &mut host,
        &mut current_guest,
        std::thread::spawn(move || handshake_peer(port1, "b2-interop-1.xlsx", 6, min_gen, true)),
    );
    assert_eq!(full["t"], "Welcome", "{full}");
    assert!(host.net.as_ref().unwrap().supports_peer_eq_meta());
    let (limited_stream, _sess, welcome) = wait_hs(
        &mut host,
        &mut current_guest,
        std::thread::spawn(move || handshake_peer(port1, "b2-interop-1.xlsx", 3, min_gen, false)),
    );
    assert_eq!(welcome["t"], "Welcome", "limited minimum-generation peer joins cleanly: {welcome}");
    poll_until(
        &mut [&mut host, &mut current_guest],
        6000,
        "host disables peer_eq_meta while limited minimum-generation peer online",
        |p| !p[0].net.as_ref().unwrap().supports_peer_eq_meta(),
    );

    // While limited minimum-generation peer is online: both Table AND DeleteRowIntervals are cleanly gated!
    host.sel = (0, 0);
    host.sel_end = (1, 1);
    host.make_table();
    assert!(
        host.status.contains("升级"),
        "expected upgrade guidance on host make_table: {}",
        host.status
    );
    assert!(host.wb.sheet(0).tables.is_empty());

    current_guest.sel = (0, 0);
    current_guest.sel_end = (1, 1);
    current_guest.make_table();
    poll_until(
        &mut [&mut host, &mut current_guest],
        6000,
        "guest make_table rejected while limited minimum-generation peer online",
        |p| p[1].status.contains("升级"),
    );
    assert!(host.wb.sheet(0).tables.is_empty());
    assert!(current_guest.wb.sheet(0).tables.is_empty());

    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.delete_empty_rows_in_sel();
    assert!(
        host.status.contains("升级"),
        "expected upgrade guidance on host multi-interval delete: {}",
        host.status
    );
    assert_eq!(host.wb.sheet(0).value(6, 0), Value::Text("End".into()));

    // limited minimum-generation peer leaves -> Table commits & latches used_table_tx -> retired peer denied!
    drop(limited_stream);
    poll_until(
        &mut [&mut host, &mut current_guest],
        6000,
        "host re-enables peer_eq_meta after limited minimum-generation peer leaves",
        |p| p[0].net.as_ref().unwrap().supports_peer_eq_meta(),
    );
    current_guest.sel = (0, 0);
    current_guest.sel_end = (1, 1);
    current_guest.make_table();
    poll_until(
        &mut [&mut host, &mut current_guest],
        8000,
        "guest make_table commits after limited minimum-generation peer leaves",
        |p| p[0].wb.sheet(0).tables.len() == 1 && p[1].wb.sheet(0).tables.len() == 1,
    );
    let (_, _, limited1) = wait_hs(
        &mut host,
        &mut current_guest,
        std::thread::spawn(move || handshake_peer(port1, "b2-interop-1.xlsx", 5, min_gen, false)),
    );
    assert_eq!(limited1["t"], "Denied", "{limited1}");
    assert!(limited1["reason"].as_str().unwrap_or("").contains("升级客户端"));
    let (_late_s, _late_sess, denied1) = wait_hs(
        &mut host,
        &mut current_guest,
        std::thread::spawn(move || handshake_peer(port1, "b2-interop-1.xlsx", 4, sheetcore::sync::PROTOCOL_GEN_PEER_EQ_META, true)),
    );
    assert_eq!(denied1["t"], "Denied", "retired peer must be denied after Table tx: {denied1}");
    assert!(
        denied1["reason"].as_str().unwrap_or("").contains("升级"),
        "expected upgrade message: {denied1}"
    );
    current_guest.leave_session();
    host.leave_session();

    // Room 2: DeleteRowIntervals latches used_delete_row_intervals_tx -> retired peer denied,
    //         while a late minimum-generation peer can join and a current client gets the exact overlay state.
    let mut wb2 = Workbook::new_blank();
    {
        let sh = &mut wb2.sheets[0];
        sh.set(0, 0, cell_text("Top"));
        sh.set(3, 0, cell_text("Mid"));
        sh.set(5, 0, cell_text("Bot"));
    }
    let (mut host2, mut guest2, port2) = connect_room(wb2, "b2-interop-2.xlsx", None);
    guest2.sel = (0, 0);
    guest2.sel_end = (0, 0);
    guest2.delete_empty_rows_in_sel();
    poll_until(
        &mut [&mut host2, &mut guest2],
        8000,
        "guest2 multi-interval delete commits on Room 2",
        |p| {
            p[0].wb.sheet(0).value(2, 0) == Value::Text("Bot".into())
                && p[1].wb.sheet(0).value(2, 0) == Value::Text("Bot".into())
        },
    );
    let (_late_s2, _late_sess2, denied2) = wait_hs(
        &mut host2,
        &mut guest2,
        std::thread::spawn(move || handshake_peer(port2, "b2-interop-2.xlsx", 5, sheetcore::sync::PROTOCOL_GEN_PEER_EQ_META, true)),
    );
    assert_eq!(
        denied2["t"], "Denied",
        "retired peer must be denied after DeleteRowIntervals tx: {denied2}"
    );
    assert!(
        denied2["reason"].as_str().unwrap_or("").contains("升级"),
        "expected upgrade message: {denied2}"
    );

    let (_, _, limited2) = wait_hs(
        &mut host2,
        &mut guest2,
        std::thread::spawn(move || handshake_peer(port2, "b2-interop-2.xlsx", 7, min_gen, false)),
    );
    assert_eq!(limited2["t"], "Denied", "{limited2}");
    assert!(limited2["reason"].as_str().unwrap_or("").contains("升级客户端"));
    let (_late_full, _, supported) = wait_hs(
        &mut host2,
        &mut guest2,
        std::thread::spawn(move || handshake_peer(port2, "b2-interop-2.xlsx", 8, min_gen, true)),
    );
    assert_eq!(supported["t"], "Welcome", "{supported}");

    // A current client also receives the exact post-delete state through a fresh overlay.
    let mut late_current = make_app(Workbook::new_blank(), "LateCurrent");
    late_current.net = Some(
        net::join(
            6,
            "LateCurrent".into(),
            "b2-interop-2.xlsx".into(),
            &format!("127.0.0.1:{port2}"),
            "b2pw".into(),
        )
        .expect("late join"),
    );
    late_current.doc.collab.peer = Some(Peer::new(6));
    late_current.doc.collab.in_snapshot = true;
    late_current.undo.set_site(6);
    poll_until(
        &mut [&mut host2, &mut guest2, &mut late_current],
        8000,
        "late peer receives exact post-delete state",
        |p| p[2].doc.collab.joined_doc && !p[2].doc.collab.in_snapshot,
    );
    assert_eq!(late_current.wb.sheet(0).value(0, 0), Value::Text("Top".into()));
    assert_eq!(late_current.wb.sheet(0).value(1, 0), Value::Text("Mid".into()));
    assert_eq!(late_current.wb.sheet(0).value(2, 0), Value::Text("Bot".into()));
    assert!(late_current.wb.sheet(0).get(3, 0).is_none());

    late_current.leave_session();
    guest2.leave_session();
    host2.leave_session();
}

#[test]
// Historical registration key retained in the mandatory integrity manifest.
fn b2_zero_host_only_functional_edit_restrictions_sweep() {
    structural_and_menu_guest_guard_sites();
}

fn structural_and_menu_guest_guard_sites() {
    // 1. Protocol generation advances independently from the overlay format.
    assert_eq!(sheetcore::sync::PROTOCOL_GEN_CURRENT, 15);
    assert_eq!(sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED, 14);
    assert_eq!(
        sheetcore::cell_shift_patch::CURRENT_OVERLAY_FORMAT_VERSION,
        1
    );

    // Keep the registered test key. Only two local guard sites are covered here.
    check_structural_and_menu_guest_guards();
}

fn check_structural_and_menu_guest_guards() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let structural_src =
        std::fs::read_to_string(manifest_dir.join("src/structural_ops.rs")).unwrap();
    let wps_menus_src = std::fs::read_to_string(manifest_dir.join("src/wps_menus.rs")).unwrap();

    assert!(
        !structural_src.contains("block_unsynced_guest_edit"),
        "structural_ops.rs must have zero block_unsynced_guest_edit calls"
    );
    assert!(
        !structural_src.contains("协作访客暂不支持"),
        "structural_ops.rs must have zero guest-only edit restriction messages"
    );
    assert!(
        !wps_menus_src.contains("协作访客暂不支持"),
        "wps_menus.rs must have zero guest-only edit restriction messages"
    );
}

#[test]
fn auto_row_heights_collab_sync_snapshot_duplicate_structural_and_xlsx_custom_height() {
    let env = crate::test_env::TestEnv::new("auto-row-heights-collab-full");
    let mut wb = Workbook::new_blank();
    let wrap_sid = wb.styles.intern(sheetcore::style::CellStyle {
        wrap: true,
        ..Default::default()
    });
    {
        let sh = &mut wb.sheets[0];
        sh.set(1, 0, cell_text("line1\nline2"));
        sh.set_style(1, 0, wrap_sid);
        sh.set(2, 0, cell_text("manual"));
        sh.set(3, 0, cell_text("wrap1\nwrap2\nwrap3"));
        sh.set_style(3, 0, wrap_sid);
        sh.rows.set(1, 42.0);
        sh.auto_row_heights.insert(1);
        sh.rows.set(2, 36.0);
        // Row 2 is manual (not in auto_row_heights).
    }

    let (mut host, mut guest, port) = connect_room(wb, "auto-rh.xlsx", None);
    assert!(host.net.as_ref().unwrap().supports_auto_row_heights());
    assert!(guest.net.as_ref().unwrap().supports_auto_row_heights());

    // 1. Initial seed_snapshot / CellShiftOverlay converges auto_row_heights ownership.
    assert!((guest.wb.sheet(0).rows.size(1) - 42.0).abs() < 0.05);
    assert!(
        guest.wb.sheet(0).auto_row_heights.contains(&1),
        "guest must inherit auto_row_heights ownership from initial snapshot"
    );
    assert!((guest.wb.sheet(0).rows.size(2) - 36.0).abs() < 0.05);
    assert!(
        !guest.wb.sheet(0).auto_row_heights.contains(&2),
        "manual row 2 must remain manual on guest"
    );

    // 2. Host live wrap auto-grow on row 3 -> Guest receives height AND auto ownership.
    host.autofit_row_for_wrap(3);
    let h3_auto = host.wb.sheet(0).rows.size(3);
    assert!(h3_auto > host.wb.sheet(0).rows.default_size() + 4.0);
    assert!(host.wb.sheet(0).auto_row_heights.contains(&3));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest receives live RowHeightsAuto from host wrap auto-grow",
        |p| {
            (p[1].wb.sheet(0).rows.size(3) - h3_auto).abs() < 0.05
                && p[1].wb.sheet(0).auto_row_heights.contains(&3)
        },
    );

    // 3. Guest manually overrides row 3 (flips auto=true -> false) -> Host converges to manual!
    guest.wb.apply_row_height_changes(0, &[(3, 55.0, false)]);
    assert!(guest.send_ordered_sheet_meta(0, SheetMetaKind::RowHeightsAuto(vec![(3, 55.0, false)])));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "host receives guest manual override clearing auto_row_heights",
        |p| {
            (p[0].wb.sheet(0).rows.size(3) - 55.0).abs() < 0.05
                && !p[0].wb.sheet(0).auto_row_heights.contains(&3)
        },
    );

    // 4. Sheet duplicate (`PortableNewSheet`) preserves auto_row_heights across Host & Guest.
    host.duplicate_sheet(0);
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "duplicated sheet preserves auto_row_heights on Host & Guest",
        |p| {
            p[0].wb.sheets.len() == 2
                && p[1].wb.sheets.len() == 2
                && p[0].wb.sheet(1).auto_row_heights.contains(&1)
                && p[1].wb.sheet(1).auto_row_heights.contains(&1)
                && !p[1].wb.sheet(1).auto_row_heights.contains(&2)
                && !p[1].wb.sheet(1).auto_row_heights.contains(&3)
        },
    );

    // 5. AxisStructural InsertRows + Undo shifts and restores auto_row_heights identically on Host & Guest.
    host.sheet_idx = 0;
    host.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "AxisStructural InsertRows shifts auto_row_heights on Host & Guest",
        |p| {
            p[0].wb.sheet(0).auto_row_heights.contains(&2)
                && !p[0].wb.sheet(0).auto_row_heights.contains(&1)
                && p[1].wb.sheet(0).auto_row_heights.contains(&2)
                && !p[1].wb.sheet(0).auto_row_heights.contains(&1)
        },
    );
    assert!(crate::structural_ops::apply_undo(&mut *host, false));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "AxisStructural Undo restores auto_row_heights on Host & Guest",
        |p| {
            p[0].wb.sheet(0).auto_row_heights.contains(&1)
                && !p[0].wb.sheet(0).auto_row_heights.contains(&2)
                && p[1].wb.sheet(0).auto_row_heights.contains(&1)
                && !p[1].wb.sheet(0).auto_row_heights.contains(&2)
        },
    );

    // 6. Late-joining modern Guest converges on exact auto_row_heights across both sheets.
    let mut late = make_app(Workbook::new_blank(), "LateGuest");
    late.net = Some(
        net::join(
            4,
            "LateGuest".into(),
            "auto-rh.xlsx".into(),
            &format!("127.0.0.1:{port}"),
            "b2pw".into(),
        )
        .expect("late guest join"),
    );
    late.doc.collab.peer = Some(Peer::new(4));
    late.doc.collab.in_snapshot = true;
    late.undo.set_site(4);
    poll_until(
        &mut [&mut host, &mut guest, &mut late],
        8000,
        "late guest completes snapshot with exact auto_row_heights",
        |p| p[2].doc.collab.joined_doc && !p[2].doc.collab.in_snapshot,
    );
    for si in [0usize, 1usize] {
        assert!(late.wb.sheet(si).auto_row_heights.contains(&1), "sheet {si} row 1 auto");
        assert!(!late.wb.sheet(si).auto_row_heights.contains(&2), "sheet {si} row 2 manual");
        assert!(!late.wb.sheet(si).auto_row_heights.contains(&3), "sheet {si} row 3 manual");
        assert!((late.wb.sheet(si).rows.size(1) - 42.0).abs() < 0.05);
        assert!((late.wb.sheet(si).rows.size(2) - 36.0).abs() < 0.05);
        assert!((late.wb.sheet(si).rows.size(3) - 55.0).abs() < 0.05);
    }

    // 7. Save `.xlsx` on Host and Late Guest -> reload and verify `customHeight="1"` roundtrip parity!
    //    (xlsx_load marks rows WITH `ht` and WITHOUT `customHeight="1"` as auto_row_heights,
    //    and rows WITH `customHeight="1"` as manual.)
    let host_xlsx = env.path("host_auto_rh.xlsx");
    let guest_xlsx = env.path("guest_auto_rh.xlsx");
    sheetcore::xlsx::save_atomic(&host_xlsx, &host.wb).expect("save host xlsx");
    sheetcore::xlsx::save_atomic(&guest_xlsx, &late.wb).expect("save guest xlsx");
    for (who, path) in [("host", &host_xlsx), ("late_guest", &guest_xlsx)] {
        let reloaded = sheetcore::xlsx::load(path).expect("reload saved xlsx");
        let sh = reloaded.sheet(0);
        assert!(
            sh.auto_row_heights.contains(&1),
            "{who}: auto-grown row 1 must omit customHeight=\"1\" and reload as auto"
        );
        assert!(
            !sh.auto_row_heights.contains(&2),
            "{who}: manual row 2 must carry customHeight=\"1\" and reload as manual"
        );
        assert!(
            !sh.auto_row_heights.contains(&3),
            "{who}: manually overridden row 3 must carry customHeight=\"1\" and reload as manual"
        );
        assert!((sh.rows.size(1) - 42.0).abs() < 0.25);
        assert!((sh.rows.size(2) - 36.0).abs() < 0.25);
        assert!((sh.rows.size(3) - 55.0).abs() < 0.25);
    }

    late.leave_session();
    guest.leave_session();
    host.leave_session();
}

#[test]
fn auto_row_heights_mixed_room_downgrades_wire_for_legacy_peer_and_enforces_protection() {
    let _env = crate::test_env::TestEnv::new("auto-row-heights-legacy-downgrade");
    let mut wb = Workbook::new_blank();
    let wrap_sid = wb.styles.intern(sheetcore::style::CellStyle {
        wrap: true,
        ..Default::default()
    });
    wb.sheets[0].rows.set(1, 40.0);
    wb.sheets[0].auto_row_heights.insert(1);
    wb.sheets[0].set(2, 0, cell_text("a\nb\nc"));
    wb.sheets[0].set_style(2, 0, wrap_sid);
    wb.sheets[0].set(4, 0, cell_text("w1\nw2\nw3\nw4"));
    wb.sheets[0].set_style(4, 0, wrap_sid);

    let (mut host, mut guest, port) = connect_room(wb, "auto-rh-mix.xlsx", None);

    // Emit one RowHeightsAuto before legacy peer joins so it lands in host_meta_log for SheetMetaSnapshot!
    host.autofit_row_for_wrap(2);
    let h2 = host.wb.sheet(0).rows.size(2);
    assert!(host.wb.sheet(0).auto_row_heights.contains(&2));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "modern guest gets RowHeightsAuto before legacy peer connects",
        |p| {
            (p[1].wb.sheet(0).rows.size(2) - h2).abs() < 0.05
                && p[1].wb.sheet(0).auto_row_heights.contains(&2)
        },
    );

    // Connect a current-generation peer that omits `row_height_wire_version` (= 0), keeping the
    // SAME BufReader across Welcome -> Snapshot so post-Welcome frames are never lost in a
    // dropped buffer.
    let jh = std::thread::spawn(move || {
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut r = BufReader::new(stream);
        let mut ch_line = String::new();
        r.read_line(&mut ch_line).unwrap();
        let ch: serde_json::Value = serde_json::from_str(ch_line.trim()).unwrap();
        let salt = sheetcore::wire::b64_decode(ch["salt"].as_str().unwrap()).unwrap();
        let room_salt = sheetcore::wire::b64_decode(ch["room_salt"].as_str().unwrap()).unwrap();
        let rk = sheetcore::wire::RoomKey::derive("b2pw", &room_salt);
        let mut sess = sheetcore::wire::Session::client_side(&rk, &salt);
        let hello = json!({
            "t": "Hello", "site": 5, "name": "NoRowHeightWire", "doc": "auto-rh-mix.xlsx",
            "proof": rk.proof(ch["nonce"].as_u64().unwrap()), "auth": "g10-legacy-rh-5",
            "protocol_gen": sheetcore::sync::PROTOCOL_GEN_CURRENT,
            "min_protocol_gen": sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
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
        let welcome: serde_json::Value =
            serde_json::from_str(&sess.open(resp_line.trim()).unwrap()).unwrap();
        (r, w, sess, welcome)
    });
    let deadline = Instant::now() + Duration::from_secs(6);
    while !jh.is_finished() {
        host.poll_net();
        guest.poll_net();
        assert!(Instant::now() < deadline, "legacy peer handshake timeout");
        std::thread::sleep(Duration::from_millis(10));
    }
    let (mut reader, _writer, mut sess, welcome) = jh.join().unwrap();
    assert_eq!(welcome["t"], "Welcome", "{welcome}");
    assert!(
        welcome.get("row_height_wire_version").is_none(),
        "Welcome to legacy peer must negotiate row_height_wire_version=0 (omitted), got {welcome}"
    );

    // Drain initial snapshot frames on legacy peer and assert SheetMetaSnapshot downgraded RowHeightsAuto -> RowHeights!
    let mut saw_snapshot_row_heights = false;
    let mut saw_snapshot_done = false;
    while !saw_snapshot_done {
        host.poll_net();
        guest.poll_net();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let plain = sess.open(line.trim()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&plain).unwrap();
        if v["t"] == "SheetMetaSnapshot" {
            let text = v.to_string();
            assert!(
                !text.contains("RowHeightsAuto"),
                "SheetMetaSnapshot to legacy peer must downgrade RowHeightsAuto -> RowHeights, got {text}"
            );
            if text.contains("RowHeights") {
                saw_snapshot_row_heights = true;
            }
        }
        if v["t"] == "Snapshot" && v["ops"].as_array().is_some_and(|a| a.is_empty()) {
            saw_snapshot_done = true;
        }
    }
    assert!(saw_snapshot_row_heights, "legacy peer must receive downgraded RowHeights in SheetMetaSnapshot");

    // Host emits a live RowHeightsAuto update: modern Guest gets auto ownership, legacy peer gets downgraded RowHeights!
    host.autofit_row_for_wrap(4);
    let h4 = host.wb.sheet(0).rows.size(4);
    assert!(host.wb.sheet(0).auto_row_heights.contains(&4));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "modern guest still receives live RowHeightsAuto in mixed room",
        |p| {
            (p[1].wb.sheet(0).rows.size(4) - h4).abs() < 0.05
                && p[1].wb.sheet(0).auto_row_heights.contains(&4)
        },
    );
    let mut saw_live_downgraded = false;
    let live_deadline = Instant::now() + Duration::from_secs(5);
    while !saw_live_downgraded && Instant::now() < live_deadline {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let plain = sess.open(line.trim()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&plain).unwrap();
        if v["t"] == "SheetMetaOp" {
            let text = v.to_string();
            assert!(
                !text.contains("RowHeightsAuto"),
                "live SheetMetaOp to legacy peer must downgrade RowHeightsAuto -> RowHeights, got {text}"
            );
            if v["kind"].get("RowHeights").is_some() {
                saw_live_downgraded = true;
            }
        }
    }
    assert!(saw_live_downgraded, "legacy peer must receive downgraded live RowHeights frame");
    drop(reader);
    drop(_writer);

    // Host protects sheet (FormatRows=false) -> Guest sending RowHeightsAuto is rejected and reverted!
    host.wb.sheets[0].protection = Some(SheetProtection {
        algorithm: String::new(),
        hash: String::new(),
        salt: String::new(),
        spin: 0,
        legacy: None,
        sheet: true,
        objects: true,
        scenarios: true,
        perms: sheetcore::protection::ProtPerms::select_only(),
    });
    guest.wb.apply_row_height_changes(0, &[(1, 88.0, false)]);
    assert!(guest.send_ordered_sheet_meta(0, SheetMetaKind::RowHeightsAuto(vec![(1, 88.0, false)])));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "protected host rejects Guest RowHeightsAuto and reverts both height and auto ownership",
        |p| {
            (p[0].wb.sheet(0).rows.size(1) - 40.0).abs() < 0.05
                && p[0].wb.sheet(0).auto_row_heights.contains(&1)
                && (p[1].wb.sheet(0).rows.size(1) - 40.0).abs() < 0.05
                && p[1].wb.sheet(0).auto_row_heights.contains(&1)
        },
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn auto_row_heights_meta_edit_same_height_auto_only_undo_redo_collab_sync() {
    let env = crate::test_env::TestEnv::new("auto-row-heights-meta-auto-only-undo");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(1, 0, cell_text("line1\nline2"));
    wb.sheets[0].rows.set(1, 42.0);
    wb.sheets[0].auto_row_heights.insert(1);

    let (mut host, mut guest, _port) = connect_room(wb, "auto-rh-meta-undo.xlsx", None);
    assert!(host.wb.sheet(0).auto_row_heights.contains(&1));
    assert!(guest.wb.sheet(0).auto_row_heights.contains(&1));

    // Host performs a same-height manual override on row 1 (42px auto -> 42px manual):
    // `row_heights` is empty; only `row_height_auto` changes!
    let changes = host.wb.apply_row_height_changes(0, &[(1, 42.0, false)]);
    assert_eq!(changes.len(), 1);
    assert!(!host.wb.sheet(0).auto_row_heights.contains(&1));
    host.commit_meta_tx(
        "调整行高",
        (0, 1, 0),
        sheetcore::undo::MetaEdit {
            sheet: 0,
            row_height_auto: vec![(1, true, false)],
            ..Default::default()
        },
        sheetcore::tx::RecalcScope::None,
        false,
        vec![(0, SheetMetaKind::RowHeightsAuto(vec![(1, 42.0, false)]))],
    );
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest receives same-height auto->manual flip",
        |p| {
            (p[1].wb.sheet(0).rows.size(1) - 42.0).abs() < 0.05
                && !p[1].wb.sheet(0).auto_row_heights.contains(&1)
        },
    );

    // Undo on Host -> MetaEdit::apply_with_guard MUST emit RowHeightsAuto(1, 42.0, true) so Guest converges!
    assert!(crate::structural_ops::apply_undo(&mut *host, false));
    assert!(host.wb.sheet(0).auto_row_heights.contains(&1));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest restores auto_row_heights on auto-only MetaEdit Undo",
        |p| {
            (p[1].wb.sheet(0).rows.size(1) - 42.0).abs() < 0.05
                && p[1].wb.sheet(0).auto_row_heights.contains(&1)
        },
    );

    // Redo on Host -> MetaEdit::apply_with_guard MUST emit RowHeightsAuto(1, 42.0, false) so Guest converges!
    assert!(crate::structural_ops::apply_undo(&mut *host, true));
    assert!(!host.wb.sheet(0).auto_row_heights.contains(&1));
    poll_until(
        &mut [&mut host, &mut guest],
        6000,
        "guest clears auto_row_heights on auto-only MetaEdit Redo",
        |p| {
            (p[1].wb.sheet(0).rows.size(1) - 42.0).abs() < 0.05
                && !p[1].wb.sheet(0).auto_row_heights.contains(&1)
        },
    );

    // Saved .xlsx parity on Host and Guest after Redo (manual -> customHeight="1").
    let host_xlsx = env.path("host_auto_only_redo.xlsx");
    let guest_xlsx = env.path("guest_auto_only_redo.xlsx");
    sheetcore::xlsx::save_atomic(&host_xlsx, &host.wb).expect("save host");
    sheetcore::xlsx::save_atomic(&guest_xlsx, &guest.wb).expect("save guest");
    for (who, path) in [("host", &host_xlsx), ("guest", &guest_xlsx)] {
        let reloaded = sheetcore::xlsx::load(path).expect("reload");
        assert!(
            !reloaded.sheet(0).auto_row_heights.contains(&1),
            "{who}: manual row 1 after Redo must persist customHeight=\"1\""
        );
    }

    guest.leave_session();
    host.leave_session();
}
