//! Comprehensive multi-peer, offline (`room_lost`), promotion, delegated-save,
//! and legacy-host compatibility tests for full pivot table collaboration sync.

use super::*;
use sheetcore::model::{Cell, Value};
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::{next_pivot_id, PivotRowKind, PivotSlicerSpec};
use sheetcore::pivot_multi::{AxisField, FilterField, ShowAs, ValueField};
use sheetcore::pivot_sync::pivots_digest;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod m4x17;
mod m5p2d_pivot_conflict;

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

fn make_sales_workbook() -> Workbook {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.name = "Data".into();
    sh.set(0, 0, cell_text("Region"));
    sh.set(0, 1, cell_text("Product"));
    sh.set(0, 2, cell_text("Amount"));
    sh.set(1, 0, cell_text("North"));
    sh.set(1, 1, cell_text("Widget"));
    sh.set(1, 2, cell_num(100.0));
    sh.set(2, 0, cell_text("South"));
    sh.set(2, 1, cell_text("Gadget"));
    sh.set(2, 2, cell_num(250.0));
    sh.set(3, 0, cell_text("North"));
    sh.set(3, 1, cell_text("Gadget"));
    sh.set(3, 2, cell_num(150.0));
    wb.dirty = false;
    wb
}

fn make_app_with_wb(wb: Workbook) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb = wb;
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app
}

fn poll_all(apps: &mut [&mut SheetApp], mut cond: impl FnMut(&mut [&mut SheetApp]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        for app in apps.iter_mut() {
            app.poll_net();
        }
        if cond(apps) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for peer convergence; statuses: {:?}",
            apps.iter().map(|a| a.status.as_str()).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn start_room_host(wb: Workbook, site: u32, name: &str, pw: &str) -> (Box<SheetApp>, String) {
    let mut host = make_app_with_wb(wb);
    host.app.my_name = name.into();
    host.doc.collab.room_password = pw.into();
    let title = host.wb.title();
    let mut peer = Peer::new(site);
    peer.seed_workbook(&host.wb);
    let session_id = crate::session_lock::new_session_id();
    let started_ms = crate::session_lock::now_ms();
    let net = net::host_auto_initialized(
        site,
        name.into(),
        title,
        pw.into(),
        session_id,
        started_ms,
        |n| {
            n.seed_snapshot(
                &peer,
                &host.wb,
                sheetcore::sync::Cursor {
                    sheet: 0,
                    site,
                    name: name.into(),
                    color: (site % 7) as u8,
                    row: 0,
                    col: 0,
                    end_row: Some(0),
                    end_col: Some(0),
                },
            );
        },
    )
    .expect("start test host");
    let addr = format!("127.0.0.1:{}", net.port);
    host.doc.collab.peer = Some(peer);
    host.doc.collab.peers_list = vec![(site, name.into(), (site % 7) as u8)];
    host.doc.collab.shift_intro.synced_pivots_digest = Some(pivots_digest(&host.wb));
    host.doc.collab.shift_intro.last_known_pivots_digest = Some(pivots_digest(&host.wb));
    host.undo.set_site(site);
    host.net = Some(net);
    host.poll_net(); // enables cell_shift_authority (`has_app = true`)
    (host, addr)
}

fn join_room_guest(
    wb: Workbook,
    site: u32,
    name: &str,
    addr: &str,
    pw: &str,
    doc_title: &str,
) -> Box<SheetApp> {
    let mut guest = make_app_with_wb(wb);
    guest.app.my_name = name.into();
    guest.dialogs.collab_chart_app.join_addr = addr.into();
    guest.doc.collab.room_password = pw.into();
    let net = net::join(site, name.into(), doc_title.into(), addr, pw.into())
        .expect("join test room");
    net.enable_fast_snapshot_handoff_with_styles(&guest.wb.styles);
    guest.doc.collab.peer = Some(Peer::new(site));
    guest.doc.collab.peers_list = vec![(site, name.into(), (site % 7) as u8)];
    guest.undo.set_site(site);
    guest.net = Some(net);
    guest
}

fn sheet_names(app: &SheetApp) -> Vec<String> {
    app.wb.sheets.iter().map(|s| s.name.clone()).collect()
}

fn create_pivot_via_wizard(
    app: &mut SheetApp,
    dest_new_sheet: bool,
    dest_cell: &str,
) -> u64 {
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (3, 2);
    app.open_pivot_create_wizard(None);
    let mut wiz = app
        .pivot_ui
        .create_wizard
        .take()
        .expect("wizard should open");
    wiz.source_text = "Data!A1:C4".into();
    wiz.dest_new_sheet = dest_new_sheet;
    if !dest_new_sheet {
        wiz.dest_cell_text = dest_cell.into();
    }
    let before_ids: Vec<u64> = app.wb.pivots.iter().map(|p| p.id).collect();
    app.try_create_pivot_from_plan(&wiz, None)
        .expect("pivot creation must succeed");
    let pid = app
        .wb
        .pivots
        .iter()
        .find(|p| !before_ids.contains(&p.id))
        .expect("new pivot created")
        .id;
    // Populate rows=[Region], values=[Sum(Amount)], filters=[Product] and commit via `commit_computed_pivot`.
    let idx = app.wb.pivots.iter().position(|p| p.id == pid).unwrap();
    app.wb.pivots[idx].spec.rows = vec![AxisField::plain(0)];
    app.wb.pivots[idx].spec.values = vec![ValueField {
        col: 2,
        agg: Agg::Sum,
        label: None,
        show_as: ShowAs::Normal,
        base: None,
    }];
    app.wb.pivots[idx].spec.filters = vec![FilterField {
        col: 1,
        keep: Vec::new(),
    }];
    app.wb.pivots[idx].options.calc_fields = vec![("DoubleAmt".into(), "Amount * 2".into())];
    app.wb.pivots[idx].ensure_ext_synced();
    assert!(app.recompute_pivot_by_id_checked(pid, "配置透视表字段", true));
    pid
}

fn assert_peers_converged(a: &SheetApp, b: &SheetApp, ctx_msg: &str) {
    assert_eq!(
        sheet_names(a),
        sheet_names(b),
        "{ctx_msg}: sheet names mismatch"
    );
    assert_eq!(
        pivots_digest(&a.wb),
        pivots_digest(&b.wb),
        "{ctx_msg}: pivots_digest mismatch"
    );
    assert_eq!(
        a.wb.pivots.len(),
        b.wb.pivots.len(),
        "{ctx_msg}: pivot count mismatch"
    );
    assert_eq!(
        a.wb.pivots_removed_parts, b.wb.pivots_removed_parts,
        "{ctx_msg}: pivots_removed_parts mismatch"
    );
    for (pa, pb) in a.wb.pivots.iter().zip(&b.wb.pivots) {
        assert_eq!(pa.name, pb.name, "{ctx_msg}: pivot name");
        assert_eq!(pa.target_sheet, pb.target_sheet, "{ctx_msg}: target_sheet");
        assert_eq!(pa.anchor, pb.anchor, "{ctx_msg}: anchor");
        assert_eq!(pa.rect, pb.rect, "{ctx_msg}: rect");
        assert_eq!(pa.spec, pb.spec, "{ctx_msg}: spec");
        // Verify rendered cell values across the entire pivot output rectangle match bit-for-bit.
        let sha = &a.wb.sheets[pa.target_sheet];
        let shb = &b.wb.sheets[pb.target_sheet];
        for r in pa.rect.0..=pa.rect.2 {
            for c in pa.rect.1..=pa.rect.3 {
                assert_eq!(
                    sha.value(r, c),
                    shb.value(r, c),
                    "{ctx_msg}: rendered cell ({},{},{}) mismatch",
                    pa.target_sheet,
                    r,
                    c
                );
            }
        }
    }
}

#[test]
fn pivot_collab_solo_auto_host_late_join_blank_and_disk_backed_guests() {
    let env = crate::test_env::TestEnv::new("pivot-collab-solo-late-join");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // Seed disk-backed workbook with a local chart on `Data` to test `preserve_local_extras`.
    let path = env.path("sales.xlsx");
    let mut base_wb = make_sales_workbook();
    base_wb.sheets[0].charts.push(sheetcore::charts::Chart {
        title: "LocalChart".into(),
        ..Default::default()
    });
    sheetcore::xlsx::save_atomic(&path, &base_wb).unwrap();

    let host_wb = sheetcore::xlsx::load(&path).unwrap();
    let (mut host, addr) = start_room_host(host_wb, 1, "Host", "pw");

    // Solo host creates pivot on existing sheet AND on a new sheet, plus deletes an imported pivot
    // to verify `pivots_removed_parts` syncs to late joiners!
    let _pid_same = create_pivot_via_wizard(&mut host, false, "E1");
    let _pid_new = create_pivot_via_wizard(&mut host, true, "");
    let pid_imported = create_pivot_via_wizard(&mut host, false, "J1");
    let imp_idx = host
        .wb
        .pivots
        .iter()
        .position(|p| p.id == pid_imported)
        .unwrap();
    host.wb.pivots[imp_idx].imported_part = Some("xl/pivotTables/pivotTable99.xml".into());
    host.delete_pivot_by_id(pid_imported);
    assert_eq!(host.wb.sheets.len(), 2);
    assert_eq!(host.wb.pivots.len(), 2);
    assert!(host
        .wb
        .pivots_removed_parts
        .contains(&"xl/pivotTables/pivotTable99.xml".to_string()));

    // 1) Late-joining BLANK guest (`wb.path == None`).
    let mut blank_guest = join_room_guest(
        Workbook::new_blank(),
        2,
        "BlankGuest",
        &addr,
        "pw",
        "sales.xlsx",
    );
    poll_all(&mut [&mut host, &mut blank_guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot
    });
    assert_peers_converged(&host, &blank_guest, "solo host vs blank late joiner");
    assert_eq!(blank_guest.wb.sheets[0].value(10, 0), Value::Empty);

    // 2) Late-joining DISK-BACKED guest (`wb.path == Some(path)`, starts with 1 sheet + LocalChart).
    let disk_wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(disk_wb.sheets.len(), 1);
    assert_eq!(disk_wb.sheets[0].charts.len(), 1);
    let mut disk_guest = join_room_guest(disk_wb, 3, "DiskGuest", &addr, "pw", "sales.xlsx");
    poll_all(&mut [&mut host, &mut disk_guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot
    });
    assert_peers_converged(&host, &disk_guest, "solo host vs disk-backed late joiner");
    assert_eq!(
        disk_guest.wb.sheets[0].charts.len(),
        1,
        "disk-backed guest must preserve local chart extras on original sheet"
    );
    assert_eq!(disk_guest.wb.sheets[0].charts[0].title, "LocalChart");
    assert!(
        disk_guest.host_receipt_covers_workbook(),
        "disk-backed late joiner with synced pivots must allow delegated save"
    );

    blank_guest.leave_session();
    disk_guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_multi_user_three_peers_full_matrix_and_undo_redo() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-3peer-matrix");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let mut guest_a = join_room_guest(Workbook::new_blank(), 2, "GuestA", &addr, "pw", "未命名");
    let mut guest_b = join_room_guest(Workbook::new_blank(), 3, "GuestB", &addr, "pw", "未命名");
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        apps[1].doc.collab.joined_doc
            && !apps[1].doc.collab.in_snapshot
            && apps[2].doc.collab.joined_doc
            && !apps[2].doc.collab.in_snapshot
    });

    // 1) Host creates Pivot 1 on existing sheet (`Data!E1`).
    let pid_host = create_pivot_via_wizard(&mut host, false, "E1");
    let target_digest = pivots_digest(&host.wb);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        pivots_digest(&apps[1].wb) == target_digest
            && pivots_digest(&apps[2].wb) == target_digest
    });
    assert_peers_converged(&host, &guest_a, "after host same-sheet create");
    assert_peers_converged(&host, &guest_b, "after host same-sheet create (B)");

    // 2) Guest A creates Pivot 2 on a NEW SHEET, then immediately runs rapid sequential ops (no self-fence!).
    let pid_guest_new = create_pivot_via_wizard(&mut guest_a, true, "");
    // Immediately attach a slicer and refresh on Guest A before waiting for acks.
    let sid = next_pivot_id();
    let idx_new = guest_a
        .wb
        .pivots
        .iter()
        .position(|p| p.id == pid_guest_new)
        .unwrap();
    guest_a.wb.pivots[idx_new].options.slicers.push(
        PivotSlicerSpec {
            id: sid,
            col: 0,
            title: "Region".into(),
            ..Default::default()
        },
    );
    assert!(guest_a.recompute_pivot_by_id_checked(pid_guest_new, "添加切片器并刷新", true));
    let expected_digest = pivots_digest(&guest_a.wb);
    let expected_sheets = sheet_names(&guest_a);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && sheet_names(apps[0]) == expected_sheets
            && sheet_names(apps[2]) == expected_sheets
            && pivots_digest(&apps[0].wb) == expected_digest
            && pivots_digest(&apps[2].wb) == expected_digest
    });
    assert_peers_converged(&host, &guest_a, "after guest new-sheet + rapid slicer");
    assert_peers_converged(&host, &guest_b, "after guest new-sheet + rapid slicer (B)");

    // 3) Guest B drills down on Pivot 1 -> inserts a detail sheet synced to all 3 peers!
    let (drill_sheet, drill_r, drill_c) = {
        let p = guest_b
            .wb
            .pivots
            .iter()
            .find(|p| p.id == pid_host)
            .unwrap();
        let rel_r = p
            .last_meta
            .row_kinds
            .iter()
            .position(|k| *k == PivotRowKind::Detail)
            .unwrap();
        (
            p.target_sheet,
            p.anchor.0 + rel_r as u32,
            p.anchor.1 + p.last_meta.row_label_cols,
        )
    };
    guest_b.sheet_idx = drill_sheet;
    guest_b.sel = (drill_r, drill_c);
    guest_b.sel_end = (drill_r, drill_c);
    let sheets_before_dd = guest_b.wb.sheets.len();
    assert!(guest_b.try_drill_down_pivot_at(drill_r, drill_c));
    assert_eq!(guest_b.wb.sheets.len(), sheets_before_dd + 1);
    let dd_sheets = sheet_names(&guest_b);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        apps[2].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && sheet_names(apps[0]) == dd_sheets
            && sheet_names(apps[1]) == dd_sheets
    });
    assert_peers_converged(&host, &guest_a, "after guest B drill-down");
    assert_peers_converged(&host, &guest_b, "after guest B drill-down (B)");

    // 4) Guest A lists calculated-field formulas (new sheet) -> all 3 peers converge!
    let idx_p1 = guest_a
        .wb
        .pivots
        .iter()
        .position(|p| p.id == pid_host)
        .unwrap();
    guest_a.sheet_idx = guest_a.wb.pivots[idx_p1].target_sheet;
    guest_a.sel = guest_a.wb.pivots[idx_p1].anchor;
    guest_a.sel_end = guest_a.sel;
    guest_a.pivot_ui.active_pivot_id = Some(pid_host);
    let sheets_before_lf = guest_a.wb.sheets.len();
    guest_a.pivot_list_formulas();
    assert_eq!(guest_a.wb.sheets.len(), sheets_before_lf + 1);
    let lf_sheets = sheet_names(&guest_a);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && sheet_names(apps[0]) == lf_sheets
            && sheet_names(apps[2]) == lf_sheets
    });
    assert_peers_converged(&host, &guest_b, "after guest A list formulas");

    // 5) Host shows report filter pages (multiple new sheets) -> Undo -> Redo -> all 3 peers converge!
    let sheets_before_fp = host.wb.sheets.len();
    let pages = host.show_pivot_filter_pages(pid_host, 1).unwrap();
    assert!(pages >= 2);
    assert_eq!(host.wb.sheets.len(), sheets_before_fp + pages);
    let fp_sheets = sheet_names(&host);
    let fp_digest = pivots_digest(&host.wb);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        sheet_names(apps[1]) == fp_sheets
            && sheet_names(apps[2]) == fp_sheets
            && pivots_digest(&apps[1].wb) == fp_digest
            && pivots_digest(&apps[2].wb) == fp_digest
    });
    assert_peers_converged(&host, &guest_a, "after host filter pages");

    // Host Undo of Filter Pages while current (removes multiple newly inserted sheets!) -> ALL 3 peers converge!
    assert!(
        host.apply_undo(false),
        "host undo of filter pages must succeed while current"
    );
    assert_eq!(host.wb.sheets.len(), sheets_before_fp);
    let host_undo_sheets = sheet_names(&host);
    let host_undo_digest = pivots_digest(&host.wb);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        sheet_names(apps[1]) == host_undo_sheets
            && sheet_names(apps[2]) == host_undo_sheets
            && pivots_digest(&apps[1].wb) == host_undo_digest
            && pivots_digest(&apps[2].wb) == host_undo_digest
    });
    assert_peers_converged(&host, &guest_a, "after host undo filter pages");
    assert_peers_converged(&host, &guest_b, "after host undo filter pages (B)");

    // Host Redo of Filter Pages -> ALL 3 peers converge!
    assert!(
        host.apply_undo(true),
        "host redo of filter pages must succeed while current"
    );
    assert_eq!(host.wb.sheets.len(), sheets_before_fp + pages);
    let host_redo_sheets = sheet_names(&host);
    let host_redo_digest = pivots_digest(&host.wb);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        sheet_names(apps[1]) == host_redo_sheets
            && sheet_names(apps[2]) == host_redo_sheets
            && pivots_digest(&apps[1].wb) == host_redo_digest
            && pivots_digest(&apps[2].wb) == host_redo_digest
    });
    assert_peers_converged(&host, &guest_a, "after host redo filter pages");

    // 6) Guest A moves Pivot 1 on existing sheet (`J1`), deletes Pivot 2 -> Undo -> Redo!
    let idx_p1 = guest_a
        .wb
        .pivots
        .iter()
        .position(|p| p.id == pid_host)
        .unwrap();
    guest_a.sheet_idx = guest_a.wb.pivots[idx_p1].target_sheet;
    guest_a.sel = guest_a.wb.pivots[idx_p1].anchor;
    guest_a.sel_end = guest_a.sel;
    guest_a.run_pivot_command("PivotMove");
    let mut move_wiz = guest_a.pivot_ui.create_wizard.take().unwrap();
    move_wiz.dest_new_sheet = false;
    move_wiz.dest_cell_text = "J1".into();
    guest_a.try_create_pivot_from_plan(&move_wiz, None).unwrap();
    let mv_digest = pivots_digest(&guest_a.wb);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && pivots_digest(&apps[0].wb) == mv_digest
            && pivots_digest(&apps[2].wb) == mv_digest
    });
    assert_peers_converged(&host, &guest_b, "after guest A move pivot");

    // Delete Pivot 2 on Guest A.
    guest_a.delete_pivot_by_id(pid_guest_new);
    let del_digest = pivots_digest(&guest_a.wb);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && pivots_digest(&apps[0].wb) == del_digest
            && pivots_digest(&apps[2].wb) == del_digest
    });
    assert!(!host.wb.pivots.iter().any(|p| p.id == pid_guest_new));
    assert_peers_converged(&host, &guest_b, "after guest A delete pivot");

    // Undo Delete Pivot 2 on Guest A -> Pivot 2 returns on ALL 3 peers!
    assert!(guest_a.apply_undo(false), "pivot delete undo must succeed");
    let undo_digest = pivots_digest(&guest_a.wb);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && pivots_digest(&apps[0].wb) == undo_digest
            && pivots_digest(&apps[2].wb) == undo_digest
    });
    assert!(host.wb.pivots.iter().any(|p| p.id == pid_guest_new));
    assert_peers_converged(&host, &guest_b, "after guest A undo delete pivot");

    // Redo Delete Pivot 2 on Guest A -> Pivot 2 removed again on ALL 3 peers!
    assert!(guest_a.apply_undo(true), "pivot delete redo must succeed");
    let redo_digest = pivots_digest(&guest_a.wb);
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && pivots_digest(&apps[0].wb) == redo_digest
            && pivots_digest(&apps[2].wb) == redo_digest
    });
    assert!(!host.wb.pivots.iter().any(|p| p.id == pid_guest_new));
    assert_peers_converged(&host, &guest_b, "after guest A redo delete pivot");

    // 7) Host's Filter Pages undo is now STALE after Guest A moved Pivot 1 & deleted Pivot 2:
    //    `apply_undo(false)` must refuse cleanly without clobbering peers or resurrecting Pivot 2!
    let sheets_before_stale = sheet_names(&host);
    let digest_before_stale = pivots_digest(&host.wb);
    assert!(
        !host.apply_undo(false),
        "stale multi-peer host pivot undo must be refused rather than clobbering guest edits"
    );
    assert_eq!(sheet_names(&host), sheets_before_stale);
    assert_eq!(pivots_digest(&host.wb), digest_before_stale);
    assert!(
        !host.wb.pivots.iter().any(|p| p.id == pid_guest_new),
        "refused stale undo must never resurrect deleted Pivot 2"
    );
    assert_peers_converged(&host, &guest_a, "after refused stale host undo");
    assert_peers_converged(&host, &guest_b, "after refused stale host undo (B)");

    guest_a.leave_session();
    guest_b.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_auto_refresh_host_broadcasts_with_zero_ping_pong() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-auto-refresh-no-pingpong");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let pid = create_pivot_via_wizard(&mut host, false, "E1");
    let idx = host.wb.pivots.iter().position(|p| p.id == pid).unwrap();
    host.wb.pivots[idx].options.auto_refresh = true;
    assert!(host.recompute_pivot_by_id_checked(pid, "启用自动刷新", true));

    let mut guest = join_room_guest(Workbook::new_blank(), 2, "Guest", &addr, "pw", "未命名");
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot
    });
    assert_peers_converged(&host, &guest, "initial auto-refresh join");

    // Edit source data cell Data!C2 (100 -> 500) on Guest and broadcast to Host.
    guest.wb.sheet_mut(0).set(1, 2, cell_num(500.0));
    guest.broadcast_cells(&[(0, 1, 2)]);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[0].wb.sheet(0).value(1, 2) == Value::Number(500.0)
    });

    // Connected `pivot_sync` guest MUST defer automatic refresh to Host.
    let guest_gen_before = guest.doc_gen;
    guest.tick_pivot_auto_refresh();
    assert_eq!(
        guest.doc_gen, guest_gen_before,
        "connected pivot_sync guest must defer auto-refresh to host"
    );

    // Host runs `tick_pivot_auto_refresh()` -> computes updated North=650 / GrandTotal=900 and broadcasts!
    host.tick_pivot_auto_refresh();
    let expected_digest = pivots_digest(&host.wb);
    // Find grand total values on host: Sum(Amount) = 900 at col rect.3 - 1, DoubleAmt = 1800 at col rect.3.
    let host_rect = host.wb.pivots[0].rect;
    assert_eq!(
        host.wb.sheet(0).value(host_rect.2, host_rect.3 - 1),
        Value::Number(900.0)
    );
    assert_eq!(
        host.wb.sheet(0).value(host_rect.2, host_rect.3),
        Value::Number(1800.0)
    );
    poll_all(&mut [&mut host, &mut guest], |apps| {
        pivots_digest(&apps[1].wb) == expected_digest
            && apps[1].wb.sheet(0).value(host_rect.2, host_rect.3 - 1) == Value::Number(900.0)
            && apps[1].wb.sheet(0).value(host_rect.2, host_rect.3) == Value::Number(1800.0)
    });
    assert_peers_converged(&host, &guest, "after host auto-refresh broadcast");

    // Subsequent 10 ticks on BOTH peers must produce ZERO additional refreshes / ping-pong!
    let host_gen_stable = host.doc_gen;
    let guest_gen_stable = guest.doc_gen;
    for _ in 0..10 {
        host.tick_pivot_auto_refresh();
        guest.tick_pivot_auto_refresh();
        host.poll_net();
        guest.poll_net();
    }
    assert_eq!(host.doc_gen, host_gen_stable, "host must not ping-pong");
    assert_eq!(guest.doc_gen, guest_gen_stable, "guest must not ping-pong");

    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_guest_delegated_save_covers_existing_and_new_sheet_pivots() {
    let env = crate::test_env::TestEnv::new("pivot-collab-delegated-save");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("shared_pivot.xlsx");
    sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap());
    host.app.my_name = "Host".into();
    host.start_host();
    let info = session_lock::read(&path).expect("host lock card");

    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap());
    guest.app.my_name = "Guest".into();
    guest.join_lock(&info);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot
    });

    // Guest creates Pivot 1 on existing sheet and Pivot 2 on a NEW SHEET.
    let _p1 = create_pivot_via_wizard(&mut guest, false, "E1");
    let _p2 = create_pivot_via_wizard(&mut guest, true, "");
    let expected_digest = pivots_digest(&guest.wb);
    let expected_sheets = sheet_names(&guest);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && sheet_names(apps[0]) == expected_sheets
            && pivots_digest(&apps[0].wb) == expected_digest
    });
    assert!(
        guest.host_receipt_covers_workbook(),
        "guest with confirmed existing-sheet & new-sheet pivots must pass host_receipt_covers_workbook()"
    );

    // Delegated save from Guest -> Host writes `.xlsx` -> Guest receives `Saved` and clears `dirty`!
    guest.save(false);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        // Pump host background save completion if spawned.
        apps[0].poll_save();
        !apps[1].wb.dirty && !apps[0].wb.dirty
    });

    let reloaded = sheetcore::xlsx::load(&path).expect("reload saved xlsx");
    assert_eq!(reloaded.sheets.len(), 2);
    assert_eq!(reloaded.pivots.len(), 2);

    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_concurrent_guest_conflict_linearizes_and_converges() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-concurrent-conflict");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let mut guest_a = join_room_guest(Workbook::new_blank(), 2, "GuestA", &addr, "pw", "未命名");
    let mut guest_b = join_room_guest(Workbook::new_blank(), 3, "GuestB", &addr, "pw", "未命名");
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        apps[1].doc.collab.joined_doc
            && !apps[1].doc.collab.in_snapshot
            && apps[2].doc.collab.joined_doc
            && !apps[2].doc.collab.in_snapshot
    });

    // Both Guest A and Guest B concurrently create pivots against the same empty-pivot base digest
    // BEFORE Host polls either request.
    let _pa = create_pivot_via_wizard(&mut guest_a, false, "E1");
    let _pb = create_pivot_via_wizard(&mut guest_b, false, "J1");

    // Resume polling on all 3 peers: Host commits one and rejects the stale competitor;
    // the rejected guest resyncs automatically and ALL 3 peers converge with 1 intact pivot!
    poll_all(&mut [&mut host, &mut guest_a, &mut guest_b], |apps| {
        apps[0].wb.pivots.len() == 1
            && !apps[1].doc.collab.in_snapshot
            && !apps[2].doc.collab.in_snapshot
            && apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && apps[2].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && pivots_digest(&apps[1].wb) == pivots_digest(&apps[0].wb)
            && pivots_digest(&apps[2].wb) == pivots_digest(&apps[0].wb)
    });
    assert_peers_converged(&host, &guest_a, "post-conflict convergence A");
    assert_peers_converged(&host, &guest_b, "post-conflict convergence B");

    guest_a.leave_session();
    guest_b.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_offline_room_lost_guest_reconnect_and_outbox_replay_converges() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-offline-reconnect");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let mut guest = join_room_guest(Workbook::new_blank(), 2, "Guest", &addr, "pw", "未命名");
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot
    });

    // Simulate network drop -> guest enters `room_lost = true`.
    guest
        .net
        .as_ref()
        .unwrap()
        .inject_event_for_test(net::NetEvent::Disconnected("网络闪断".into()));
    guest.poll_net();
    assert!(guest.doc.collab.room_lost);

    // While offline (`room_lost`), Guest creates Pivot 1 on existing sheet AND Pivot 2 on a NEW SHEET,
    // and runs local auto-refresh without restriction!
    let pid1 = create_pivot_via_wizard(&mut guest, false, "E1");
    let pid2 = create_pivot_via_wizard(&mut guest, true, "");
    let idx1 = guest.wb.pivots.iter().position(|p| p.id == pid1).unwrap();
    guest.wb.pivots[idx1].options.auto_refresh = true;
    guest.wb.sheet_mut(0).set(1, 2, cell_num(400.0));
    guest.tick_pivot_auto_refresh();
    let expected_rect = guest.wb.pivots[idx1].rect;
    assert_eq!(
        guest.wb.sheet(0).value(expected_rect.2, expected_rect.3 - 1),
        Value::Number(800.0),
        "offline room_lost guest must run auto-refresh locally"
    );
    assert_eq!(
        guest.wb.sheet(0).value(expected_rect.2, expected_rect.3),
        Value::Number(1600.0),
        "offline room_lost guest calc field must update locally"
    );
    assert!(
        guest.has_doc_rejoin_pivot_outbox(),
        "offline pivot edits must queue into rejoin_pivot_outbox"
    );
    assert_eq!(guest.wb.sheets.len(), 2);
    assert_eq!(guest.wb.pivots.len(), 2);

    // The host has a newer amount than the cached output in the guest's pivot outbox.
    host.wb.sheet_mut(0).set(1, 2, cell_num(500.0));
    host.broadcast_cells(&[(0, 1, 2)]);

    // Reconnect Guest to the SAME Host via a fresh client join (simulating recovery after outage).
    if let Some(old) = guest.net.take() {
        old.shutdown();
    }
    guest.stash_own_ops_for_rejoin();
    guest.doc.collab.room_lost = false;
    guest.doc.collab.joined_doc = false;
    guest.doc.collab.in_snapshot = false;
    let reconnected =
        net::join(20, "Guest".into(), "未命名".into(), &addr, "pw".into()).expect("reconnect");
    reconnected.enable_fast_snapshot_handoff_with_styles(&guest.wb.styles);
    guest.doc.collab.peer = Some(Peer::new(20));
    guest.net = Some(reconnected);

    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc
            && !apps[1].doc.collab.in_snapshot
            && apps[1].doc.collab.rejoin_pivot_outbox.is_empty()
            && apps[1].doc.collab.shift_intro.replay_pivot_queue.is_empty()
            && apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && apps[0].wb.pivots.len() == 2
            && apps[0].wb.sheets.len() == 2
            && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert!(host.wb.pivots.iter().any(|p| p.id == pid1));
    assert!(host.wb.pivots.iter().any(|p| p.id == pid2));
    assert_peers_converged(&host, &guest, "post-offline-reconnect convergence");
    host.tick_pivot_auto_refresh();
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps.iter().all(|app| {
            let p = app.wb.pivots.iter().find(|p| p.id == pid1).unwrap();
            app.wb.sheet(0).value(1, 2) == Value::Number(500.0)
                && app.wb.sheet(p.target_sheet).value(p.rect.2, p.rect.3 - 1) == Value::Number(900.0)
                && app.wb.sheet(p.target_sheet).value(p.rect.2, p.rect.3) == Value::Number(1800.0)
        })
    });
    assert_peers_converged(&host, &guest, "host recomputed offline totals");
    let stable_gen = host.doc_gen;
    host.tick_pivot_auto_refresh();
    assert_eq!(host.doc_gen, stable_gen, "replay refresh must be one-shot");

    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_offline_guest_promotes_to_host_and_late_joiner_receives_pivots() {
    let env = crate::test_env::TestEnv::new("pivot-collab-offline-promote");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let (mut orig_host, addr) = start_room_host(make_sales_workbook(), 1, "OrigHost", "pw");
    let mut guest = join_room_guest(Workbook::new_blank(), 2, "Guest", &addr, "pw", "未命名");
    poll_all(&mut [&mut orig_host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot
    });

    // Original host leaves; guest becomes `room_lost`.
    orig_host.leave_session();
    guest
        .net
        .as_ref()
        .unwrap()
        .inject_event_for_test(net::NetEvent::Disconnected("宿主已断开".into()));
    guest.poll_net();
    assert!(guest.doc.collab.room_lost);

    // Offline guest creates Pivot 1 (existing sheet) + Pivot 2 (new sheet).
    let _p1 = create_pivot_via_wizard(&mut guest, false, "E1");
    let _p2 = create_pivot_via_wizard(&mut guest, true, "");
    assert_eq!(guest.wb.sheets.len(), 2);
    assert_eq!(guest.wb.pivots.len(), 2);

    // Guest promotes to Host!
    guest.promote_to_host();
    assert!(
        guest.net.as_ref().is_some_and(|n| n.hosting),
        "guest promotion must succeed: {}",
        guest.status
    );
    let new_addr = format!("127.0.0.1:{}", guest.net.as_ref().unwrap().port);

    // Late joiner joins promoted host and receives ALL offline-created pivots & new sheet!
    let mut late = join_room_guest(
        Workbook::new_blank(),
        3,
        "LateJoiner",
        &new_addr,
        "pw",
        "未命名",
    );
    poll_all(&mut [&mut guest, &mut late], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot
    });
    assert_peers_converged(&guest, &late, "promoted host vs late joiner");

    late.leave_session();
    guest.leave_session();
}

#[test]
fn pivot_collab_legacy_host_without_pivot_sync_degrades_gracefully_and_tab_hygiene() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-legacy-host");

    // Spin up a real encrypted mock legacy host advertising `pivot_sync: false`.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen_tx, seen_rx) = std::sync::mpsc::channel::<sheetcore::sync::Msg>();
    let server = std::thread::spawn(move || {
        use sheetcore::sync::Msg;
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let salt_bytes = [7u8; 16];
        let room_salt_bytes = [9u8; 16];
        let nonce = 42u64;
        let challenge = serde_json::to_string(&Msg::ChallengeSalt {
            nonce,
            salt: sheetcore::wire::b64_encode(&salt_bytes),
            room_salt: sheetcore::wire::b64_encode(&room_salt_bytes),
            protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            min_protocol_gen: 1,
            room_tag: String::new(),
        })
        .unwrap();
        let _ = writeln!(stream, "{challenge}");
        let _ = stream.flush();

        let room = sheetcore::wire::RoomKey::derive("pw", &room_salt_bytes);
        let mut sess = sheetcore::wire::Session::host_side(&room, &salt_bytes);
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let plain = sess.open(line.trim()).expect("open Hello");
        let hello: Msg = serde_json::from_str(&plain).expect("parse Hello");
        assert!(
            matches!(hello, Msg::Hello { pivot_sync: true, .. }),
            "client must advertise pivot_sync: true in Hello"
        );
        let send = |s: &mut std::net::TcpStream, se: &mut sheetcore::wire::Session, m: &Msg| {
            let f = se.seal(&serde_json::to_string(m).unwrap());
            let _ = writeln!(s, "{f}");
            let _ = s.flush();
        };
        send(
            &mut stream,
            &mut sess,
            &Msg::Welcome {
                site: 2,
                doc: "未命名".into(),
                peers: vec![(1, "LegacyHost".into(), 1)],
                protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                min_protocol_gen: 1,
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
                pivot_sync: false, // Legacy host without PivotSync!
                validation_sync: true,
                table_filter_sync: true,
                sort_permutation: true,
                structural_ack: true,
                thread_changes: true,
                palette_styles: true,
                room_id: "legacy-room".into(),
                watermark: 1,
                structure_revision: 0,
                binary_v3: false,
                compact_v3: false,
                acked_op_ts: 0,
            },
        );
        send(&mut stream, &mut sess, &Msg::Snapshot { ops: Vec::new() });

        // Drain incoming degraded frames from guest until socket closes.
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Some(p) = sess.open(line.trim())
                        && let Ok(m) = serde_json::from_str::<Msg>(&p)
                    {
                        let _ = seen_tx.send(m);
                    }
                }
            }
        }
    });

    let addr = format!("127.0.0.1:{port}");
    let mut guest = join_room_guest(make_sales_workbook(), 2, "Guest", &addr, "pw", "未命名");
    let deadline = Instant::now() + Duration::from_secs(6);
    while !guest.doc.collab.joined_doc || guest.doc.collab.in_snapshot {
        guest.poll_net();
        assert!(Instant::now() < deadline, "legacy handshake timeout");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !guest.net.as_ref().unwrap().supports_pivot_sync(),
        "guest must detect legacy host (!pivot_sync)"
    );

    // Re-seed local source data (blank snapshot cleared cells on join).
    guest.wb = make_sales_workbook();

    // ZERO blocking on legacy host: same-sheet pivot, new-sheet pivot, local auto-refresh, undo/redo!
    let pid_same = create_pivot_via_wizard(&mut guest, false, "E1");
    let idx = guest.wb.pivots.iter().position(|p| p.id == pid_same).unwrap();
    guest.wb.pivots[idx].options.auto_refresh = true;
    guest.wb.sheet_mut(0).set(1, 2, cell_num(300.0));
    guest.tick_pivot_auto_refresh();
    let r = guest.wb.pivots[idx].rect;
    assert_eq!(
        guest.wb.sheet(0).value(r.2, r.3 - 1),
        Value::Number(700.0),
        "legacy host guest must still run auto-refresh locally"
    );
    assert_eq!(
        guest.wb.sheet(0).value(r.2, r.3),
        Value::Number(1400.0),
        "legacy host guest calc field must update locally"
    );
    let _pid_new = create_pivot_via_wizard(&mut guest, true, "");
    assert_eq!(guest.wb.sheets.len(), 2);
    assert!(guest.apply_undo(false), "undo must work on legacy host");
    assert!(guest.apply_undo(true), "redo must work on legacy host");

    // Verify legacy host received standard rendered cell Ops/StyleOps (and ZERO PivotSyncRequest frames!).
    let mut saw_cell_or_style = false;
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_deadline {
        match seen_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(sheetcore::sync::Msg::PivotSyncRequest { .. }) => {
                panic!("guest must never send PivotSyncRequest to a legacy !pivot_sync host");
            }
            Ok(
                sheetcore::sync::Msg::Op(_)
                | sheetcore::sync::Msg::Ops { .. }
                | sheetcore::sync::Msg::StyleOp { .. }
                | sheetcore::sync::Msg::StylePaletteOp { .. },
            ) => {
                saw_cell_or_style = true;
                break;
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert!(
        saw_cell_or_style,
        "legacy host must receive gracefully degraded cell/style updates for same-sheet pivot"
    );

    // Multi-tab hygiene: park tab, switch to new tab, switch back, verify pivot sync state preserved.
    let expected_digest = pivots_digest(&guest.wb);
    guest.doc.collab.shift_intro.synced_pivots_digest = Some(expected_digest);
    guest.open_in_new_tab(std::path::PathBuf::new());
    assert!(
        guest.doc.collab.shift_intro.synced_pivots_digest.is_none(),
        "new tab must not inherit previous tab's synced_pivots_digest"
    );
    guest.switch_tab(0);
    assert_eq!(
        guest.doc.collab.shift_intro.synced_pivots_digest,
        Some(expected_digest),
        "switching back must restore tab's synced_pivots_digest"
    );

    guest.leave_session();
    let _ = server.join();
}

#[test]
fn pivot_collab_new_sheet_undo_preserves_peer_input_outside_report() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-new-sheet-undo-peer-input");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let mut guest = join_room_guest(Workbook::new_blank(), 2, "Guest", &addr, "pw", "未命名");
    poll_all(&mut [&mut host, &mut guest], |a| a[1].doc.collab.joined_doc && !a[1].doc.collab.in_snapshot);

    host.sel = (0, 0);
    host.sel_end = (3, 2);
    host.open_pivot_create_wizard(None);
    let mut wizard = host.pivot_ui.create_wizard.take().unwrap();
    wizard.source_text = "Data!A1:C4".into();
    wizard.dest_new_sheet = true;
    host.try_create_pivot_from_plan(&wizard, None).unwrap();
    poll_all(&mut [&mut host, &mut guest], |a| {
        a[1].wb.sheets.len() == 2 && a[1].wb.pivots.len() == 1
    });

    // A guest undo prepared against this snapshot must also be rejected if it
    // reaches the host only after another participant has edited the new sheet.
    let (_, edit) = host.undo.peek_pivot_undo(false).unwrap();
    let mut after = host.wb.clone();
    after.sheets.remove(1);
    after.pivots.clear();
    let undo = Arc::new(sheetcore::pivot_sync::PivotSyncPatch::from_undo_edit(
        "撤销新建透视表", edit, &after, false,
    ));
    assert!(host.validate_pivot_sync_request(2, undo.clone()).is_ok());
    let mut legacy = undo.clone();
    Arc::make_mut(&mut legacy).removed_sheet_digests.clear();
    assert!(host.validate_pivot_sync_request(2, legacy).is_err());
    guest.wb.sheet_mut(1).set(99, 25, cell_num(777.0));
    guest.broadcast_cells(&[(1, 99, 25)]);
    poll_all(&mut [&mut host, &mut guest], |a| {
        a[0].wb.sheet(1).value(99, 25) == Value::Number(777.0)
    });
    assert!(host.validate_pivot_sync_request(2, undo).is_err());
    assert!(!host.apply_undo(false));
    assert!(host.undo.next_is_pivot(false));
    assert_eq!(host.wb.sheets.len(), 2);
    assert_eq!(host.wb.sheet(1).value(99, 25), Value::Number(777.0));
    assert_peers_converged(&host, &guest, "undo retained participant input");
    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_stale_multi_peer_undo_refused_without_clobbering_peer_pivots() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-stale-undo-refused");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let mut guest = join_room_guest(Workbook::new_blank(), 2, "Guest", &addr, "pw", "未命名");
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot && sheet_names(apps[1]) == sheet_names(apps[0])
    });

    // Host creates Pivot 1 on existing sheet; converges to Guest.
    let pid_host = create_pivot_via_wizard(&mut host, false, "E1");
    let d1 = pivots_digest(&host.wb);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        pivots_digest(&apps[1].wb) == d1
    });

    // Guest creates Pivot 2 on a new sheet; converges to Host.
    let pid_guest = create_pivot_via_wizard(&mut guest, true, "");
    let d2 = pivots_digest(&guest.wb);
    let s2 = sheet_names(&guest);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && pivots_digest(&apps[0].wb) == d2
            && sheet_names(apps[0]) == s2
    });

    // Host's top undo entry is stale (captured before Guest's Pivot 2 + new sheet).
    // Calling `host.apply_undo(false)` must refuse cleanly and preserve BOTH pivots & sheets.
    assert!(
        !host.apply_undo(false),
        "stale host pivot undo must be refused"
    );
    assert_eq!(pivots_digest(&host.wb), d2);
    assert_eq!(sheet_names(&host), s2);
    assert!(host.wb.pivots.iter().any(|p| p.id == pid_host));
    assert!(host.wb.pivots.iter().any(|p| p.id == pid_guest));
    assert!(
        host.undo.next_is_pivot(false),
        "refused stale undo must leave undo stack intact"
    );

    // Guest deletes Pivot 2, undoes delete (putting Delete Pivot 2 on Guest's redo stack),
    // then Host modifies Pivot 1 -> Guest's stale redo must also be refused cleanly!
    guest.delete_pivot_by_id(pid_guest);
    let d3 = pivots_digest(&guest.wb);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty() && pivots_digest(&apps[0].wb) == d3
    });
    assert!(guest.apply_undo(false), "fresh guest undo must succeed");
    let d4 = pivots_digest(&guest.wb);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty() && pivots_digest(&apps[0].wb) == d4
    });

    let hidx = host.wb.pivots.iter().position(|p| p.id == pid_host).unwrap();
    host.wb.pivots[hidx].options.banded_rows = !host.wb.pivots[hidx].options.banded_rows;
    assert!(host.recompute_pivot_by_id_checked(pid_host, "切换斑马纹", true));
    let d5 = pivots_digest(&host.wb);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        pivots_digest(&apps[1].wb) == d5
    });

    assert!(
        !guest.apply_undo(true),
        "stale guest pivot redo must be refused after peer mutated another pivot"
    );
    assert_eq!(pivots_digest(&guest.wb), d5);
    assert!(guest.wb.pivots.iter().any(|p| p.id == pid_guest));
    assert_peers_converged(&host, &guest, "after refused stale redo");

    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_removed_pivot_sheet_structural_tombstones_allow_late_join() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-struct-tombstone-late-join");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");

    // 1) Host creates a pivot on a NEW sheet (inserted at index 0 or 1).
    let pid = create_pivot_via_wizard(&mut host, true, "");
    assert_eq!(host.wb.sheets.len(), 2);
    let pivot_sheet = host
        .wb
        .pivots
        .iter()
        .find(|p| p.id == pid)
        .unwrap()
        .target_sheet;

    // 2) Execute a legacy `Msg::Structural` `InsertRows` on the newly created pivot sheet so host's
    //    `structs` log contains an entry referencing `pivot_sheet` (verifies Gen 5 / legacy tombstone path).
    host.sheet_idx = pivot_sheet;
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    let ins_op = sheetcore::structural::Structural::InsertRows { at: 0, n: 1 };
    sheetcore::structural::apply_structural_wb(&mut host.wb, pivot_sheet, &ins_op);
    assert!(host.net.as_ref().unwrap().broadcast_structural(pivot_sheet, &ins_op).is_ok());
    assert_eq!(host.net.as_ref().unwrap().structure_seen(), 1);

    // 3) Undo the structural op on local workbook? No — undo the NEW-SHEET pivot creation
    //    directly by creating a second new-sheet pivot, running `InsertRows` on that sheet,
    //    wait: `structural` pushed a structural undo entry above the pivot undo!
    //    Instead, remove that pivot sheet cleanly via a committed host `PivotSyncPatch`
    //    (exact same path as undoing a new-sheet pivot when another peer ran `InsertRows` on it!),
    //    which tombstones the `structs` entry to `usize::MAX`.
    let removed_sheet_idx = pivot_sheet;
    host.wb.sheets.remove(removed_sheet_idx);
    host.wb.pivots.retain(|p| p.target_sheet != removed_sheet_idx);
    for p in &mut host.wb.pivots {
        if p.target_sheet > removed_sheet_idx {
            p.target_sheet -= 1;
        }
    }
    host.sheet_idx = 0;
    let remove_patch = sheetcore::pivot_sync::PivotSyncPatch {
        label: "移除透视工作表".into(),
        removed_sheets: vec![removed_sheet_idx],
        pivots: host
            .wb
            .pivots
            .iter()
            .map(|p| sheetcore::pivot_sync::PortablePivotModel::from_model(p, &host.wb))
            .collect(),
        ..Default::default()
    };
    host.broadcast_pivot_sync(remove_patch, vec!["Data".into(), "透视表1".into()], true);
    assert_eq!(host.wb.sheets.len(), 1);
    let host_srev = host.net.as_ref().unwrap().structure_seen();
    assert_eq!(host_srev, 1);

    // 4) Late joiner joins AFTER host `structs` contains a `usize::MAX` tombstone!
    //    Must NOT fail `Msg::wire_valid()` or disconnect, and `structure_seen` must match host!
    let mut late = join_room_guest(Workbook::new_blank(), 2, "Late", &addr, "pw", "未命名");
    poll_all(&mut [&mut host, &mut late], |apps| {
        apps[1].doc.collab.joined_doc
            && !apps[1].doc.collab.in_snapshot
            && apps[1].net.as_ref().is_some_and(|n| n.structure_seen() == host_srev)
    });
    assert_eq!(sheet_names(&late), sheet_names(&host));

    // 5) Late joiner creates a new-sheet pivot right away -> passes host `revision == structs.len()`!
    let pid2 = create_pivot_via_wizard(&mut late, true, "");
    let d2 = pivots_digest(&late.wb);
    let s2 = sheet_names(&late);
    poll_all(&mut [&mut host, &mut late], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && pivots_digest(&apps[0].wb) == d2
            && sheet_names(apps[0]) == s2
    });
    assert!(host.wb.pivots.iter().any(|p| p.id == pid2));
    assert_peers_converged(&host, &late, "after late joiner pivot post-tombstone");

    late.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_disk_backed_guest_sheet_shrink_on_resync_clamps_sheet_idx() {
    let env = crate::test_env::TestEnv::new("pivot-collab-disk-guest-sheet-clamp");
    let xlsx_path = env.path("shared_sales.xlsx");
    let mut initial = make_sales_workbook();
    sheetcore::xlsx::save(&xlsx_path, &initial).expect("save fixture xlsx");
    initial.path = Some(xlsx_path.clone());
    initial.dirty = false;

    let (mut host, addr) = start_room_host(initial.clone(), 1, "Host", "pw");
    let mut guest_wb = sheetcore::xlsx::load(&xlsx_path).expect("load fixture xlsx");
    guest_wb.path = Some(xlsx_path.clone());
    guest_wb.dirty = false;
    let mut guest = join_room_guest(guest_wb, 2, "Guest", &addr, "pw", "shared_sales.xlsx");
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot && apps[1].wb.path.is_some()
    });

    // Advance host's pivot state WITHOUT letting guest poll yet so guest's optimistic
    // new-sheet pivot creation fails host's `base_pivots_digest` CAS and triggers full resync!
    let _host_pid = create_pivot_via_wizard(&mut host, false, "E1");
    let host_digest = pivots_digest(&host.wb);
    assert_eq!(host.wb.sheets.len(), 1);

    // Disk-backed guest optimistically creates a pivot on a NEW sheet (moving `guest.sheet_idx` to 1).
    let _guest_pid = create_pivot_via_wizard(&mut guest, true, "");
    assert_eq!(guest.wb.sheets.len(), 2);
    guest.sheet_idx = 1;
    assert_eq!(guest.sheet_idx, 1);

    // Poll until guest's request is rejected and resync shrinks `guest.wb.sheets` back to 1!
    poll_all(&mut [&mut host, &mut guest], |apps| {
        !apps[1].doc.collab.in_snapshot
            && apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && apps[1].wb.sheets.len() == 1
            && pivots_digest(&apps[1].wb) == host_digest
    });
    assert_eq!(
        guest.sheet_idx, 0,
        "disk-backed guest must clamp sheet_idx cleanly when resync shrinks wb.sheets"
    );
    // Must never panic when indexing active sheet after shrink!
    assert_eq!(guest.wb.sheet(guest.sheet_idx).name, "Data");
    assert_peers_converged(&host, &guest, "after disk-backed guest sheet shrink resync");

    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_delta_reconnect_rehydrates_pivots_and_avoids_spurious_autorefresh() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-delta-reconnect-rehydrate");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let pid = create_pivot_via_wizard(&mut host, false, "E1");
    let idx = host.wb.pivots.iter().position(|p| p.id == pid).unwrap();
    host.wb.pivots[idx].options.auto_refresh = true;
    assert!(host.recompute_pivot_by_id_checked(pid, "启用自动刷新", true));

    let mut guest = join_room_guest(Workbook::new_blank(), 2, "Guest", &addr, "pw", "未命名");
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc
            && !apps[1].doc.collab.in_snapshot
            && pivots_digest(&apps[1].wb) == pivots_digest(&apps[0].wb)
    });

    // Drop guest TCP socket so guest temporarily disconnects while host updates source + auto-refreshes.
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    poll_all(&mut [&mut host, &mut guest], |apps| apps[1].doc.collab.room_lost);

    // While guest is offline, host edits source amount C2: 100 -> 500 and runs auto-refresh.
    host.wb.sheet_mut(0).set(1, 2, cell_num(500.0));
    host.broadcast_cells(&[(0, 1, 2)]);
    host.tick_pivot_auto_refresh();
    let r = host.wb.pivots[0].rect;
    assert_eq!(host.wb.sheet(0).value(r.2, r.3 - 1), Value::Number(900.0));
    let expected_digest = pivots_digest(&host.wb);

    // Wait for guest's automatic delta reconnect to finish!
    poll_all(&mut [&mut host, &mut guest], |apps| {
        !apps[1].doc.collab.room_lost
            && !apps[1].doc.collab.in_snapshot
            && apps[1].doc.collab.joined_doc
            && pivots_digest(&apps[1].wb) == expected_digest
            && apps[1].wb.sheet(0).value(r.2, r.3 - 1) == Value::Number(900.0)
    });

    // Pivot metadata must be rehydrated against the post-delta cells (non-empty buttons/row_kinds),
    // and `tick_pivot_auto_refresh()` must NOT emit a spurious ping-pong `PivotSyncRequest`!
    assert!(
        !guest.wb.pivots[0].last_meta.row_kinds.is_empty(),
        "delta reconnect must rehydrate pivot metadata after delta cells arrive"
    );
    guest.tick_pivot_auto_refresh();
    assert!(
        guest.doc.collab.shift_intro.pending_pivot_sync.is_empty(),
        "delta reconnect must sync last_source_rev after delta_keys to avoid spurious auto-refresh"
    );
    assert_peers_converged(&host, &guest, "after delta reconnect rehydration");

    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_double_disconnect_preserves_inflight_outbox_replay_chain() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-double-disconnect-outbox");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let mut guest = join_room_guest(Workbook::new_blank(), 2, "Guest", &addr, "pw", "未命名");
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot && sheet_names(apps[1]) == sheet_names(apps[0])
    });

    // Disconnect #1: guest performs 2 sequential offline pivot mutations (new sheet + option update).
    guest.doc.collab.room_lost = true;
    let pid = create_pivot_via_wizard(&mut guest, true, "");
    let idx = guest.wb.pivots.iter().position(|p| p.id == pid).unwrap();
    guest.wb.pivots[idx].options.banded_rows = !guest.wb.pivots[idx].options.banded_rows;
    assert!(guest.recompute_pivot_by_id_checked(pid, "离线切换斑马纹", true));
    let expected_sheets = sheet_names(&guest);
    let expected_digest = pivots_digest(&guest.wb);
    assert!(
        guest.doc.collab.rejoin_pivot_outbox.len() >= 2,
        "offline guest must have queued multi-step pivot outbox"
    );
    let total_queued = guest.doc.collab.rejoin_pivot_outbox.len();

    // Simulate Reconnect #1 draining outbox into `replay_pivot_queue` and sending Op #1 in-flight
    // (`PendingPivotSync { already_local: false }`), THEN dropping connection #2 BEFORE Host commits Op #1!
    let drained = std::mem::take(&mut guest.doc.collab.rejoin_pivot_outbox);
    guest.doc.collab.shift_intro.replay_pivot_queue.extend(drained);
    let first = guest.doc.collab.shift_intro.replay_pivot_queue.pop_front().unwrap();
    let id = guest.doc.collab.shift_intro.alloc_pivot_sync_id();
    guest
        .doc.collab.shift_intro
        .pending_pivot_sync
        .push_back(crate::cell_shift::PendingPivotSync {
            external_history: None,
            id,
            already_local: false,
            base_sheet_names: first.base_sheet_names,
            after_sheet_names: first.after_sheet_names,
            patch: first.patch,
        });
    assert_eq!(guest.doc.collab.shift_intro.pending_pivot_sync.len(), 1);
    assert_eq!(guest.doc.collab.shift_intro.replay_pivot_queue.len(), total_queued - 1);

    // Disconnect #2 fires while Op #1 (`already_local == false`) is in-flight!
    guest.rescue_pending_pivot_sync_on_disconnect();
    assert!(guest.doc.collab.shift_intro.pending_pivot_sync.is_empty());
    assert!(guest.doc.collab.shift_intro.replay_pivot_queue.is_empty());
    assert_eq!(
        guest.doc.collab.rejoin_pivot_outbox.len(),
        total_queued,
        "rescue must preserve BOTH in-flight already_local==false replay AND remaining queued entries in order"
    );

    // Reconnect cleanly to Host -> entire rescued causal chain replays and converges bit-for-bit!
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    poll_all(&mut [&mut host, &mut guest], |apps| {
        !apps[1].doc.collab.room_lost
            && !apps[1].doc.collab.in_snapshot
            && apps[1].doc.collab.rejoin_pivot_outbox.is_empty()
            && apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && apps[1].doc.collab.shift_intro.replay_pivot_queue.is_empty()
            && sheet_names(apps[0]) == expected_sheets
            && pivots_digest(&apps[0].wb) == expected_digest
    });
    assert_peers_converged(&host, &guest, "after double-disconnect rescued outbox replay");

    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_protected_sheet_and_lock_validation_across_sheet_changes() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-prot-lock-sheet-remap");
    let (mut host, _addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let pid = create_pivot_via_wizard(&mut host, false, "E1");
    let orig_pivot = host.wb.pivots[0].clone();

    // Protect Sheet 0 ("Data") denying `ProtOp::PivotTables`.
    let mut prot = sheetcore::protection::SheetProtection::default();
    prot.sheet = true;
    prot.perms.pivot_tables = false;
    host.wb.sheets[0].protection = Some(prot);

    // Case A: Sheet-changing patch (`inserted_sheets` at index 0, shifting protected Data to index 1)
    // that also modifies/moves the pivot on protected Data -> MUST be rejected (not bypassed)!
    let mut moved_portable =
        sheetcore::pivot_sync::PortablePivotModel::from_model(&orig_pivot, &host.wb);
    moved_portable.target_sheet = 0; // moved onto inserted sheet 0, clearing old pivot on protected sheet 0!
    let prot_bypass_patch = Arc::new(sheetcore::pivot_sync::PivotSyncPatch {
        label: "越权移走受保护表上的透视表".into(),
        inserted_sheets: vec![sheetcore::pivot_sync::PortableNewSheet {
            index: 0,
            name: "PivotNew".into(),
            cells: Vec::new(),
            col_spans: Vec::new(),
            row_spans: Vec::new(),
            merges: Vec::new(),
            filter: None,
            freeze: None,
            show_gridlines: true,
            show_headings: true,
            tab_color: None,
            hidden: false,
        }],
        pivots: vec![moved_portable],
        ..Default::default()
    });
    let err = host
        .validate_pivot_sync_request(2, prot_bypass_patch)
        .expect_err("sheet-changing pivot patch touching protected existing sheet must be rejected");
    assert!(
        err.contains("保护"),
        "expected sheet protection rejection, got: {err}"
    );

    // Case B: Remove protection, hold a local edit lease on pre-change Sheet 0 cell (0, 5) (F1),
    // and validate a patch inserting sheet 0 (shifting Data to post-index 1) that writes cell (1, 0, 5).
    host.wb.sheets[0].protection = None;
    let now = host.lock_now();
    let _ = host.doc.collab.locks.request(0, 0, 5, 1, "Host", now);
    let lock_conflict_patch = Arc::new(sheetcore::pivot_sync::PivotSyncPatch {
        label: "跨表插入后写入被锁定的旧表单元格".into(),
        inserted_sheets: vec![sheetcore::pivot_sync::PortableNewSheet {
            index: 0,
            name: "PivotNew2".into(),
            cells: Vec::new(),
            col_spans: Vec::new(),
            row_spans: Vec::new(),
            merges: Vec::new(),
            filter: None,
            freeze: None,
            show_gridlines: true,
            show_headings: true,
            tab_color: None,
            hidden: false,
        }],
        cells: vec![sheetcore::pivot_sync::PivotCellPatch {
            sheet: 1, // post-insert index 1 maps back to pre-change Sheet 0!
            row: 0,
            col: 5,
            value: sheetcore::cell_shift_patch::ShiftValue {
                value: sheetcore::sync::ValueWire::Text("X".into()),
                formula: None,
            },
            style_idx: None,
        }],
        pivots: vec![{
            let mut p =
                sheetcore::pivot_sync::PortablePivotModel::from_model(&orig_pivot, &host.wb);
            p.target_sheet = 1;
            p
        }],
        ..Default::default()
    });
    let lock_err = host
        .validate_pivot_sync_request(2, lock_conflict_patch)
        .expect_err("post-insert cell index 1 must map back to locked pre-change sheet 0");
    assert!(
        lock_err.contains("F1") || lock_err.contains("其他成员编辑"),
        "expected edit lock conflict on F1, got: {lock_err}"
    );
    assert!(host.wb.pivots.iter().any(|p| p.id == pid));

    host.leave_session();
}

#[test]
fn pivot_collab_pivot_chart_edit_drag_reorder_delete_and_autorefresh_link_sync() {
    let env = crate::test_env::TestEnv::new("pivot-collab-pivot-chart-and-autorefresh");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let pid = create_pivot_via_wizard(&mut host, false, "E1");
    let p_anchor = host.wb.pivots[0].anchor;
    host.wb.pivots[0].options.auto_refresh = true;
    assert!(host.recompute_pivot_by_id_checked(pid, "启用自动刷新", true));

    // Insert a linked PivotChart AND a regular non-pivot Chart on Host.
    host.sheet_idx = 0;
    host.sel = p_anchor;
    host.sel_end = p_anchor;
    assert!(host.run_pivot_command("PivotChart"));
    poll_all(&mut [&mut host], |apps| apps[0].wb.sheet(0).charts.len() == 1);
    assert_eq!(host.wb.sheet(0).charts.len(), 1);
    assert!(!host.wb.sheet(0).charts[0].pivot_source.is_empty());

    let mut plain_chart = sheetcore::charts::Chart::default();
    plain_chart.title = "PlainChart".into();
    plain_chart.anchor = (18, 4, 28, 10);
    assert!(host.insert_chart_in_memory(plain_chart).is_some());
    poll_all(&mut [&mut host], |apps| apps[0].wb.sheet(0).charts.len() == 2);
    assert_eq!(host.wb.sheet(0).charts.len(), 2);

    // Save a disk-backed copy so Guest opens the same workbook with both charts present
    // (mirroring real shared-file collaboration where existing charts load from the file).
    let xlsx_path = env.path("pivot_chart_room.xlsx");
    sheetcore::xlsx::save(&xlsx_path, &host.wb).expect("save pivot chart fixture");
    let mut guest_wb = sheetcore::xlsx::load(&xlsx_path).expect("load pivot chart fixture");
    guest_wb.path = Some(xlsx_path.clone());
    guest_wb.dirty = false;
    // Align chart part/index with host so `PivotSyncPatch::linked_charts` updates the exact chart.
    let mut guest = join_room_guest(guest_wb, 2, "Guest", &addr, "pw", "pivot_chart_room.xlsx");
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc
            && !apps[1].doc.collab.in_snapshot
            && apps[1].wb.sheet(0).charts.len() == 2
            && pivots_digest(&apps[1].wb) == pivots_digest(&apps[0].wb)
    });
    // Ensure guest's PivotChart has the exact `pivot_source` link from host (in-memory link).
    guest.wb.sheet_mut(0).charts[0].pivot_source = host.wb.sheet(0).charts[0].pivot_source.clone();
    guest.wb.sheet_mut(0).charts[0].part = host.wb.sheet(0).charts[0].part.clone();

    // 1) Auto-refresh linked PivotChart sync: add a new Region row ("West", "Widget", 400.0)
    //    on Host -> expand source range -> auto-refresh (`record_undo == false`) -> Guest's
    //    linked PivotChart `source_range` and `series` must update to match Host!
    let range_before = guest.wb.sheet(0).charts[0].source_range.clone();
    host.wb.sheet_mut(0).set(4, 0, cell_text("West"));
    host.wb.sheet_mut(0).set(4, 1, cell_text("Widget"));
    host.wb.sheet_mut(0).set(4, 2, cell_num(400.0));
    host.wb.pivots[0].spec.source = (0, 0, 4, 2);
    host.broadcast_cells(&[(0, 4, 0), (0, 4, 1), (0, 4, 2)]);
    host.tick_pivot_auto_refresh();
    let expected_range = host.wb.sheet(0).charts[0].source_range.clone();
    let expected_series = host.wb.sheet(0).charts[0].series.clone();
    assert_ne!(
        expected_range, range_before,
        "host auto-refresh must expand linked PivotChart source_range"
    );
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].wb.sheet(0).charts[0].source_range == expected_range
            && apps[1].wb.sheet(0).charts[0].series == expected_series
    });

    // 2) Connected Guest (Gen 5): PivotChart (index 0) AND regular Chart (index 1) mutate,
    //    reorder, and drag ALL succeed via RoomTx and converge on both peers!
    assert!(
        guest.mutate_chart_at(0, "修改透视图标题", |ch| {
            ch.title = "GuestPivotTitle".into();
            true
        }),
        "connected guest must be able to mutate PivotChart"
    );
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[0].wb.sheet(0).charts[0].title == "GuestPivotTitle"
            && apps[1].wb.sheet(0).charts[0].title == "GuestPivotTitle"
    });
    assert!(
        guest.mutate_chart_at(1, "修改普通图表标题", |ch| {
            ch.title = "GuestPlainTitle".into();
            true
        }),
        "Gen 5 connected guest must be able to mutate regular chart via RoomTx"
    );
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[0].wb.sheet(0).charts[1].title == "GuestPlainTitle"
            && apps[1].wb.sheet(0).charts[1].title == "GuestPlainTitle"
    });
    // Reorder PivotChart to front (moves from idx 0 to idx 1).
    guest.reorder_chart(0, true);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        !apps[0].wb.sheet(0).charts[1].pivot_source.is_empty()
            && !apps[1].wb.sheet(0).charts[1].pivot_source.is_empty()
    });
    // Drag PivotChart on connected guest via `finish_chart_drag`.
    let old_anchor = guest.wb.sheet(0).charts[1].anchor;
    let old_placement = guest.wb.sheet(0).charts[1].placement;
    let uid_raw = guest.wb.sheet(0).charts[1].uid.raw();
    let new_anchor = (old_anchor.0 + 1, old_anchor.1 + 1, old_anchor.2 + 1, old_anchor.3 + 1);
    guest.bind_layout_drag();
    guest.finish_chart_drag(ChartDrag {
        idx: 1,
        mode: 0,
        start: egui::Pos2::ZERO,
        rect: (0.0, 0.0, 100.0, 100.0),
        anchor: old_anchor,
        placement: old_placement,
        lock_aspect: false,
        uid: uid_raw,
        preview: Some((new_anchor, old_placement)),
        hud_text: String::new(),
    });
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[0].wb.sheet(0).charts[1].anchor == new_anchor
            && apps[1].wb.sheet(0).charts[1].anchor == new_anchor
    });

    // 3) Offline (`room_lost`) Guest: PivotChart edit & delete STILL succeed, while sheet protection
    //    (`ProtOp::EditObjects` denied) is still respected!
    guest.doc.collab.room_lost = true;
    let mut prot = sheetcore::protection::SheetProtection::default();
    prot.sheet = true;
    prot.perms.edit_objects = false;
    guest.wb.sheets[0].protection = Some(prot);
    assert!(
        !guest.mutate_chart_at(1, "受保护修改透视图", |ch| {
            ch.title = "ShouldFail".into();
            true
        }),
        "ProtOp::EditObjects must still be enforced for PivotCharts"
    );
    guest.wb.sheets[0].protection = None;
    assert!(
        guest.mutate_chart_at(1, "离线修改透视图", |ch| {
            ch.title = "OfflinePivotTitle".into();
            true
        }),
        "room_lost guest must be able to mutate PivotChart"
    );
    guest.delete_chart_at(1);
    assert_eq!(
        guest.wb.sheet(0).charts.len(),
        1,
        "room_lost guest must be able to delete PivotChart"
    );
    assert!(
        guest.wb.sheet(0).charts[0].pivot_source.is_empty(),
        "remaining chart must be the non-pivot chart"
    );
    // Attempting to delete the regular non-pivot chart while `room_lost` remains blocked.
    guest.delete_chart_at(0);
    assert_eq!(
        guest.wb.sheet(0).charts.len(),
        1,
        "regular non-pivot chart must remain gated when room_lost"
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_enhanced_filter_and_more_sort_sync_to_peer_and_undo() {
    let env = crate::test_env::TestEnv::new("pivot-collab-filter-more-sort");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let pid = create_pivot_via_wizard(&mut host, false, "E1");
    let mut guest = join_room_guest(
        Workbook::new_blank(),
        2,
        "Guest",
        &addr,
        "pw",
        &host.wb.title(),
    );
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].wb.pivots.len() == 1 && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert_peers_converged(&host, &guest, "initial pivot sync");

    // 1) Host applies Value Filter on calculated field `DoubleAmt` (vi=1) + value sort via unified pivot tx
    host.capture_pivot_undo_before();
    host.wb.pivots[0].ensure_ext_synced();
    host.wb.pivots[0].options.row_ext[0].value_filter = Some((
        1,
        sheetcore::pivot_field_filter::PivotPredicate::new(
            sheetcore::sort_filter::CmpOp::Gt,
            "400",
        ),
    ));
    host.wb.pivots[0].options.row_ext[0].sort =
        sheetcore::pivot_engine::FieldSortMode::ValueDesc(1);
    assert!(host.recompute_pivot_by_id_checked(pid, "按计算字段值筛选并降序", true));
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].wb.pivots[0].options.row_ext[0].value_filter.is_some()
            && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert_peers_converged(&host, &guest, "after calc-field value filter and sort");

    // 2) Host switches to Manual sort order + Top-N filter and verifies peer converges
    host.capture_pivot_undo_before();
    host.wb.pivots[0].options.row_ext[0].value_filter = None;
    host.wb.pivots[0].options.row_ext[0].top_n = Some(
        sheetcore::pivot_engine::TopNFilter::items(
            sheetcore::pivot_engine::TopNKind::Top,
            1,
            1,
        ),
    );
    host.wb.pivots[0].options.row_ext[0].sort = sheetcore::pivot_engine::FieldSortMode::Manual;
    host.wb.pivots[0].options.row_ext[0].manual_order = vec!["South".into(), "North".into()];
    assert!(host.recompute_pivot_by_id_checked(pid, "前1项与手动排序", true));
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].wb.pivots[0].options.row_ext[0].sort
            == sheetcore::pivot_engine::FieldSortMode::Manual
            && apps[1].wb.pivots[0].options.row_ext[0].top_n.is_some()
            && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert_peers_converged(&host, &guest, "after top-n and manual sort");

    // 3) Host Undo reverts cleanly on both Host and Guest
    host.do_undo(false);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].wb.pivots[0].options.row_ext[0].top_n.is_none()
            && apps[1].wb.pivots[0].options.row_ext[0].value_filter.is_some()
            && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert_peers_converged(&host, &guest, "after undo of manual sort and top-n");

    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_filter_expand_collapse_and_header_subtotals_sync_and_undo() {
    let env = crate::test_env::TestEnv::new("pivot-collab-expand-collapse-subtotals");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // 3-level hierarchy workbook: Region -> Province -> City -> Amount
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.name = "Data".into();
    for (r, row) in [
        ["Region", "Province", "City", "Amount"],
        ["East", "ZJ", "HZ", "100"],
        ["East", "ZJ", "NB", "150"],
        ["East", "JS", "NJ", "200"],
        ["West", "SC", "CD", "80"],
    ]
    .into_iter()
    .enumerate()
    {
        for (c, v) in row.into_iter().enumerate() {
            let cell = if r > 0 && c == 3 {
                cell_num(v.parse::<f64>().unwrap())
            } else {
                cell_text(v)
            };
            sh.set(r as u32, c as u32, cell);
        }
    }
    wb.dirty = false;

    let (mut host, addr) = start_room_host(wb, 1, "Host", "pw");
    host.sheet_idx = 0;
    host.sel = (0, 0);
    host.sel_end = (4, 3);
    host.open_pivot_create_wizard(None);
    let mut wiz = host.pivot_ui.create_wizard.take().expect("wizard open");
    wiz.source_text = "Data!A1:D5".into();
    wiz.dest_new_sheet = false;
    wiz.dest_cell_text = "F1".into();
    host.try_create_pivot_from_plan(&wiz, None)
        .expect("create pivot");
    let pid = host.wb.pivots[0].id;
    host.wb.pivots[0].spec.rows = vec![
        AxisField::plain(0),
        AxisField::plain(1),
        AxisField::plain(2),
    ];
    host.wb.pivots[0].spec.values = vec![ValueField {
        col: 3,
        agg: Agg::Sum,
        label: None,
        show_as: ShowAs::Normal,
        base: None,
    }];
    host.wb.pivots[0].options.report_layout = sheetcore::pivot_engine::ReportLayout::Tabular;
    host.wb.pivots[0].ensure_ext_synced();
    assert!(host.recompute_pivot_by_id_checked(pid, "配置多级透视表", true));

    let mut guest = join_room_guest(
        Workbook::new_blank(),
        2,
        "Guest",
        &addr,
        "pw",
        &host.wb.title(),
    );
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].wb.pivots.len() == 1 && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert_peers_converged(&host, &guest, "initial multi-level pivot sync");

    // 1) Host triggers one-click collapse all (from filter popup) -> Guest converges across all levels
    host.pivot_expand_or_collapse_all_by_id(pid, true);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        !apps[1].wb.pivots[0].options.collapsed_rows.is_empty()
            && !apps[1].wb.pivots[0].options.row_ext[1]
                .collapsed_items
                .is_empty()
            && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert_peers_converged(&host, &guest, "after host one-click collapse all");

    // 2) Host expands to level 2 (Province) -> Guest converges (level 0 expanded, level 1 collapsed)
    host.pivot_expand_to_level_by_id(pid, true, 1);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].wb.pivots[0].options.collapsed_rows.is_empty()
            && !apps[1].wb.pivots[0].options.row_ext[1]
                .collapsed_items
                .is_empty()
            && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert_peers_converged(&host, &guest, "after host expand to level 2");

    // 3) Host applies custom multi-function subtotals [Sum, Avg] on Region header -> Guest converges
    let ctx = egui::Context::default();
    let reg_hdr = host.wb.pivots[0].anchor;
    host.sheet_idx = host.wb.pivots[0].target_sheet;
    host.sel = reg_hdr;
    host.sel_end = reg_hdr;
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *host, crate::CtxAct::PivotSubtotalCustomAgg(Agg::Sum), 0, &ctx);
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *host, crate::CtxAct::PivotSubtotalCustomAgg(Agg::Avg), 0, &ctx);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].wb.pivots[0].options.row_ext[0].effective_subtotal_mode()
            == sheetcore::pivot_engine::SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg])
            && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert_peers_converged(&host, &guest, "after host custom header subtotals");

    // 4) Host Undo reverts Avg subtotal cleanly on both peers
    host.do_undo(false);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].wb.pivots[0].options.row_ext[0].effective_subtotal_mode()
            == sheetcore::pivot_engine::SubtotalMode::Custom(vec![Agg::Sum])
            && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert_peers_converged(&host, &guest, "after host undo custom subtotal");

    // 5) Guest runs one-click expand all -> Host converges with all levels expanded
    guest.pivot_expand_or_collapse_all_by_id(pid, false);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[0].wb.pivots[0].options.collapsed_rows.is_empty()
            && apps[0].wb.pivots[0].options.row_ext[1]
                .collapsed_items
                .is_empty()
            && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
    });
    assert_peers_converged(&host, &guest, "after guest one-click expand all");

    guest.leave_session();
    host.leave_session();
}

/// Starts a disk-backed room on `path`, with one host and one guest sharing the file.
fn start_disk_room(path: &std::path::Path) -> (Box<SheetApp>, Box<SheetApp>) {
    let mut host = make_app_with_wb(sheetcore::xlsx::load(path).unwrap());
    host.app.my_name = "Host".into();
    host.start_host();
    let info = session_lock::read(path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(path).unwrap());
    guest.app.my_name = "Guest".into();
    guest.join_lock(&info);
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot
    });
    (host, guest)
}

/// Waits until every in-flight pivot request settled and both peers show the same pivots,
/// ignoring which package parts the last save assigned to them.
fn settle_pivots(host: &mut SheetApp, guest: &mut SheetApp, names: &[&str]) {
    let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    poll_all(&mut [host, guest], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && !apps[1].doc.collab.in_snapshot
            && apps.iter().all(|a| {
                a.wb.pivots.iter().map(|p| p.name.clone()).collect::<Vec<_>>() == names
            })
    });
}

/// Saves the shared file (the host writes it) and waits for both peers to become clean.
fn save_room(host: &mut SheetApp, guest: &mut SheetApp, from_guest: bool) {
    if from_guest {
        assert!(guest.host_receipt_covers_workbook(), "delegated save must be covered");
        guest.save(false);
    } else {
        host.save(false);
    }
    poll_all(&mut [host, guest], |apps| {
        apps[0].poll_save();
        !apps[0].wb.dirty && !apps[1].wb.dirty
    });
}

fn disk_pivot_names(path: &std::path::Path) -> Vec<String> {
    let wb = sheetcore::xlsx::load(path).expect("reload shared xlsx");
    wb.pivots.iter().map(|p| p.name.clone()).collect()
}

/// Creates a laid-out pivot (Region x Sum(Amount)) in a single undo step, the way the wizard does
/// when the user picks a suggested layout.
fn create_preset_pivot(app: &mut SheetApp, new_sheet: bool, cell: &str) -> (u64, String) {
    create_preset_pivot_with(app, new_sheet, cell, |_| {})
}

fn create_preset_pivot_with(
    app: &mut SheetApp,
    new_sheet: bool,
    cell: &str,
    adjust: impl FnOnce(&mut sheetcore::pivot_engine::PivotTableOptions),
) -> (u64, String) {
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (3, 2);
    app.open_pivot_create_wizard(None);
    let mut wiz = app.pivot_ui.create_wizard.take().expect("wizard should open");
    wiz.source_text = "Data!A1:C4".into();
    wiz.dest_new_sheet = new_sheet;
    wiz.dest_cell_text = cell.into();
    wiz.selected_preset = Some(0);
    adjust(&mut wiz.presets[0].options);
    let depth = app.wb.pivots.len();
    app.try_create_pivot_from_plan(&wiz, None).expect("pivot creation must succeed");
    assert_eq!(app.wb.pivots.len(), depth + 1);
    let pivot = app.wb.pivots.last().unwrap();
    assert!(!pivot.spec.values.is_empty(), "preset must lay out the pivot");
    (pivot.id, pivot.name.clone())
}

/// Undo and redo of a pivot created in the room must survive a save in between, whoever
/// created it and whoever saved, and the file must follow every step.
fn created_pivot_undo_redo_across_saves(tag: &str, by_guest: bool, new_sheet: bool) {
    let env = crate::test_env::TestEnv::new(tag);
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("room.xlsx");
    sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
    let (mut host, mut guest) = start_disk_room(&path);

    let actor = if by_guest { &mut guest } else { &mut host };
    let (_, name) = create_preset_pivot(actor, new_sheet, "E1");
    settle_pivots(&mut host, &mut guest, &[&name]);
    save_room(&mut host, &mut guest, by_guest);
    assert_eq!(disk_pivot_names(&path), [name.clone()]);

    for round in 0..2 {
        let actor = if by_guest { &mut guest } else { &mut host };
        assert!(actor.apply_undo(false), "round {round}: undo refused: {}", actor.status);
        settle_pivots(&mut host, &mut guest, &[]);
        save_room(&mut host, &mut guest, by_guest);
        assert!(disk_pivot_names(&path).is_empty(), "round {round}: undone pivot left on disk");

        let actor = if by_guest { &mut guest } else { &mut host };
        assert!(actor.apply_undo(true), "round {round}: redo refused: {}", actor.status);
        settle_pivots(&mut host, &mut guest, &[&name]);
        save_room(&mut host, &mut guest, by_guest);
        assert_eq!(disk_pivot_names(&path), [name.clone()], "round {round}: redo lost on save");
    }
    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_host_created_pivot_undo_redo_survives_saves() {
    created_pivot_undo_redo_across_saves("pivot-collab-save-undo-host", false, false);
}

#[test]
fn pivot_collab_guest_created_pivot_undo_redo_survives_delegated_saves() {
    created_pivot_undo_redo_across_saves("pivot-collab-save-undo-guest", true, false);
}

#[test]
fn pivot_collab_new_sheet_pivot_undo_redo_survives_saves() {
    created_pivot_undo_redo_across_saves("pivot-collab-save-undo-new-sheet", false, true);
}

/// Deleting a pivot that is already in the file, saving, then undoing must bring it back in the
/// room and in the file, and the redo must remove it from both again.
fn deleted_disk_pivot_undo_redo_across_saves(tag: &str, by_guest: bool) {
    let env = crate::test_env::TestEnv::new(tag);
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("room.xlsx");
    let mut author = make_app_with_wb(make_sales_workbook());
    let (_, name) = create_preset_pivot(&mut author, false, "E1");
    sheetcore::xlsx::save_atomic(&path, &author.wb).unwrap();
    let (mut host, mut guest) = start_disk_room(&path);

    let actor = if by_guest { &mut guest } else { &mut host };
    let pid = actor.wb.pivots[0].id;
    actor.delete_pivot_by_id(pid);
    settle_pivots(&mut host, &mut guest, &[]);
    save_room(&mut host, &mut guest, by_guest);
    assert!(disk_pivot_names(&path).is_empty());

    for round in 0..2 {
        let actor = if by_guest { &mut guest } else { &mut host };
        assert!(actor.apply_undo(false), "round {round}: undo refused: {}", actor.status);
        settle_pivots(&mut host, &mut guest, &[&name]);
        save_room(&mut host, &mut guest, by_guest);
        assert_eq!(disk_pivot_names(&path), [name.clone()], "round {round}: restored pivot lost");

        let actor = if by_guest { &mut guest } else { &mut host };
        assert!(actor.apply_undo(true), "round {round}: redo refused: {}", actor.status);
        settle_pivots(&mut host, &mut guest, &[]);
        save_room(&mut host, &mut guest, by_guest);
        assert!(disk_pivot_names(&path).is_empty(), "round {round}: deleted pivot left on disk");
    }
    guest.leave_session();
    host.leave_session();
}

#[test]
fn pivot_collab_host_deleted_disk_pivot_undo_redo_survives_saves() {
    deleted_disk_pivot_undo_redo_across_saves("pivot-collab-save-undelete-host", false);
}

#[test]
fn pivot_collab_guest_deleted_disk_pivot_undo_redo_survives_delegated_saves() {
    deleted_disk_pivot_undo_redo_across_saves("pivot-collab-save-undelete-guest", true);
}

/// A save must not hide a real concurrent change: the stale undo is still refused.
#[test]
fn pivot_collab_undo_after_save_still_refuses_a_peer_change() {
    let env = crate::test_env::TestEnv::new("pivot-collab-save-undo-conflict");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("room.xlsx");
    sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
    let (mut host, mut guest) = start_disk_room(&path);
    let (pid, name) = create_preset_pivot(&mut host, false, "E1");
    settle_pivots(&mut host, &mut guest, &[&name]);
    save_room(&mut host, &mut guest, false);

    let banded = !guest.wb.pivots[0].options.banded_rows;
    guest.wb.pivots[0].options.banded_rows = banded;
    assert!(guest.recompute_pivot_by_id_checked(pid, "切换斑马纹", true));
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && apps
                .iter()
                .all(|a| a.wb.pivots.len() == 1 && a.wb.pivots[0].options.banded_rows == banded)
    });
    for saved in [false, true] {
        if saved {
            host.save(false);
            poll_all(&mut [&mut host, &mut guest], |apps| {
                apps[0].poll_save();
                !apps[0].wb.dirty
            });
        }
        assert!(!host.apply_undo(false), "saved={saved}: stale undo must be refused");
        assert!(host.status.contains("已由其他成员更新"), "{}", host.status);
        assert_eq!(host.wb.pivots.len(), 1);
        assert_eq!(host.wb.pivots[0].options.banded_rows, banded);
        assert!(host.undo.next_is_pivot(false), "refusal must keep the undo step");
    }
    guest.leave_session();
    host.leave_session();
}

/// Toggles banded rows on the guest: a pivot rewrite which changes no column width.
fn restyle_from_guest(host: &mut SheetApp, guest: &mut SheetApp, pid: u64) {
    let banded = !guest.wb.pivots[0].options.banded_rows;
    guest.wb.pivots[0].options.banded_rows = banded;
    assert!(guest.recompute_pivot_by_id_checked(pid, "切换斑马纹", true));
    poll_all(&mut [host, guest], |apps| {
        apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && apps.iter().all(|a| a.wb.pivots[0].options.banded_rows == banded)
    });
}

/// A guest's pivot restyle reaches the file with the next room save, so the guest must stop
/// showing unsaved changes. A layout change the room never received must keep it unsaved.
#[test]
fn pivot_collab_guest_restyle_is_covered_by_room_saves() {
    let env = crate::test_env::TestEnv::new("pivot-collab-restyle-covered");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("room.xlsx");
    sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
    let (mut host, mut guest) = start_disk_room(&path);
    let (pid, name) = create_preset_pivot(&mut host, false, "E1");
    settle_pivots(&mut host, &mut guest, &[&name]);
    save_room(&mut host, &mut guest, false);

    for from_guest in [false, true] {
        restyle_from_guest(&mut host, &mut guest, pid);
        assert!(guest.wb.dirty);
        save_room(&mut host, &mut guest, from_guest);
        assert_eq!(
            sheetcore::xlsx::load(&path).unwrap().pivots[0].options.banded_rows,
            guest.wb.pivots[0].options.banded_rows,
            "from_guest={from_guest}: restyle must be in the file"
        );
    }

    guest.wb.sheet_mut(0).rows.set(20, 55.0);
    guest.wb.sheet_mut(0).layout_dirty = true;
    restyle_from_guest(&mut host, &mut guest, pid);
    assert!(
        !guest.host_receipt_covers_workbook(),
        "a row height the room never received must still count as unsaved"
    );
    guest.leave_session();
    host.leave_session();
}

/// Moving a report whose columns all have the default width changes no width either.
#[test]
fn pivot_collab_guest_move_without_widths_is_covered_by_room_saves() {
    let env = crate::test_env::TestEnv::new("pivot-collab-move-covered");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("room.xlsx");
    sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
    let (mut host, mut guest) = start_disk_room(&path);
    let (pid, name) =
        create_preset_pivot_with(&mut host, false, "E1", |options| options.autofit_cols = false);
    settle_pivots(&mut host, &mut guest, &[&name]);
    save_room(&mut host, &mut guest, false);

    for (cell, anchor, from_guest) in [("K1", (0, 10), false), ("E1", (0, 4), true)] {
        guest.open_pivot_create_wizard(None);
        let mut wiz = guest.pivot_ui.create_wizard.take().expect("wizard should open");
        wiz.moving = Some(pid);
        wiz.dest_new_sheet = false;
        wiz.dest_sheet_idx = 0;
        wiz.dest_cell_text = cell.into();
        guest.try_create_pivot_from_plan(&wiz, None).expect("move must succeed");
        poll_all(&mut [&mut host, &mut guest], |apps| {
            apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
                && apps.iter().all(|a| a.wb.pivots[0].anchor == anchor)
        });
        save_room(&mut host, &mut guest, from_guest);
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().pivots[0].anchor, anchor);
    }
    guest.leave_session();
    host.leave_session();
}

/// The state a row resize leaves on a guest when its message could not be sent: the edit counts
/// as shared, and only the layout mark tells that the room never received it.
fn unsent_row_height(guest: &mut SheetApp, row: u32) {
    let shared = guest.only_shared_cell_edits();
    let sheet = guest.wb.sheet_mut(0);
    sheet.rows.set(row, 55.0);
    sheet.layout_dirty = true;
    guest.wb.dirty = true;
    guest.doc_gen = guest.doc_gen.wrapping_add(1);
    if shared {
        guest.doc.collab.shared_cell_generation = Some((guest.doc_uid, guest.doc_gen));
    }
    assert!(!guest.host_receipt_covers_workbook());
}

/// A pivot edit which changes column widths, by anyone in the room, syncs those widths only.
/// It must not make a guest's unsent row height count as saved.
#[test]
fn pivot_collab_width_changes_do_not_hide_an_unsent_layout_edit() {
    let env = crate::test_env::TestEnv::new("pivot-collab-width-mask");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for (case, by_guest) in [("guest", true), ("host", false)] {
        let path = env.path(&format!("{case}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
        let (mut host, mut guest) = start_disk_room(&path);
        unsent_row_height(&mut guest, 20);

        let width_before = guest.wb.sheet(0).cols.size(4);
        let actor = if by_guest { &mut guest } else { &mut host };
        let (_, name) = create_preset_pivot(actor, false, "E1");
        settle_pivots(&mut host, &mut guest, &[&name]);
        assert_ne!(guest.wb.sheet(0).cols.size(4), width_before, "{case}: must widen a column");
        assert!(!guest.host_receipt_covers_workbook(), "{case}: creation hid the unsent edit");

        let actor = if by_guest { &mut guest } else { &mut host };
        assert!(actor.apply_undo(false), "{case}: undo refused: {}", actor.status);
        settle_pivots(&mut host, &mut guest, &[]);
        assert_eq!(guest.wb.sheet(0).cols.size(4), width_before);
        assert!(!guest.host_receipt_covers_workbook(), "{case}: undo hid the unsent edit");
        guest.leave_session();
        host.leave_session();
    }
}

/// Edits made while the host has not yet confirmed a width-changing pivot edit keep their own
/// layout state: what was sent counts as synced, what was not does not.
#[test]
fn pivot_collab_layout_edits_during_a_pending_width_change_keep_their_own_state() {
    let env = crate::test_env::TestEnv::new("pivot-collab-width-pending");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("room.xlsx");
    sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
    let (mut host, mut guest) = start_disk_room(&path);

    let (pid, name) = create_preset_pivot(&mut guest, false, "E1");
    assert!(!guest.doc.collab.shift_intro.pending_pivot_sync.is_empty());
    // A second width change on top of the unconfirmed one.
    guest.wb.pivots[0].spec.values[0].label = Some("一个明显更宽的销售金额合计标题".into());
    assert!(guest.recompute_pivot_by_id_checked(pid, "修改标题", true));
    settle_pivots(&mut host, &mut guest, &[&name]);
    save_room(&mut host, &mut guest, true);

    assert!(guest.apply_undo(false), "undo refused: {}", guest.status);
    guest.apply_row_heights_undoable(vec![(20, 48.0)], "调整行高".into());
    assert!(!guest.doc.collab.shift_intro.pending_pivot_sync.is_empty());
    settle_pivots(&mut host, &mut guest, &[&name]);
    assert_eq!(host.wb.sheet(0).rows.size(20), 48.0);
    assert!(guest.sheet_layout_is_synced(guest.wb.sheet(0)), "the room has the row height");

    guest.wb.pivots[0].spec.values[0].label = Some("另一个明显更宽更宽的销售金额合计标题文字".into());
    assert!(guest.recompute_pivot_by_id_checked(pid, "修改标题", true));
    assert!(!guest.doc.collab.shift_intro.pending_pivot_sync.is_empty());
    unsent_row_height(&mut guest, 21);
    settle_pivots(&mut host, &mut guest, &[&name]);
    assert!(
        !guest.sheet_layout_is_synced(guest.wb.sheet(0)),
        "confirming the width change hid an edit made after it"
    );
    guest.leave_session();
    host.leave_session();
}

/// Edits by either side while the host has not yet confirmed a guest's pivot edit reach the room
/// as usual. Once the pivot is confirmed too, the next save must cover all of them.
#[test]
fn pivot_collab_edits_during_a_pending_pivot_are_covered_by_room_saves() {
    let env = crate::test_env::TestEnv::new("pivot-collab-pending-edits");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("room.xlsx");
    sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
    let (mut host, mut guest) = start_disk_room(&path);

    // The guest resizes a row, then changes the pivot again.
    let (pid, name) = create_preset_pivot(&mut guest, false, "E1");
    guest.apply_row_heights_undoable(vec![(20, 48.0)], "调整行高".into());
    guest.wb.pivots[0].spec.values[0].label = Some("销售合计".into());
    assert!(guest.recompute_pivot_by_id_checked(pid, "修改标题", true));
    assert_eq!(guest.doc.collab.shift_intro.pending_pivot_sync.len(), 2);
    assert!(!guest.host_receipt_covers_workbook(), "the host has not confirmed the pivot");
    settle_pivots(&mut host, &mut guest, &[&name]);
    save_room(&mut host, &mut guest, true);
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert!((saved.sheet(0).rows.size(20) - 48.0).abs() < 1.0);
    assert_eq!(saved.pivots[0].spec.values[0].label.as_deref(), Some("销售合计"));

    // The host resizes a row while the guest's undo is on its way.
    assert!(guest.apply_undo(false), "undo refused: {}", guest.status);
    host.apply_row_heights_undoable(vec![(21, 52.0)], "调整行高".into());
    let mut early = false;
    poll_all(&mut [&mut host, &mut guest], |apps| {
        let waiting = !apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty();
        early |= waiting && apps[1].host_receipt_covers_workbook();
        !waiting && apps[1].wb.sheet(0).rows.size(21) == 52.0
    });
    assert!(!early, "an unconfirmed pivot edit counted as saved");
    save_room(&mut host, &mut guest, true);
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert!((saved.sheet(0).rows.size(21) - 52.0).abs() < 1.0);
    guest.leave_session();
    host.leave_session();
}

/// A pivot edit the host rejected, or which was still unconfirmed when the connection dropped or
/// the guest left, is not in the room. Later synced edits must not make it count as saved.
#[test]
fn pivot_collab_lost_pending_pivot_never_counts_as_saved() {
    let env = crate::test_env::TestEnv::new("pivot-collab-pending-lost");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for case in ["rejected", "disconnected", "left"] {
        let path = env.path(&format!("{case}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
        let (mut host, mut guest) = start_disk_room(&path);
        let (_, name) = create_preset_pivot(&mut guest, false, "E1");
        settle_pivots(&mut host, &mut guest, &[&name]);
        save_room(&mut host, &mut guest, true);

        assert!(guest.apply_undo(false), "{case}: undo refused: {}", guest.status);
        guest.apply_row_heights_undoable(vec![(20, 48.0)], "调整行高".into());
        assert!(!guest.host_receipt_covers_workbook(), "{case}: still unconfirmed");
        match case {
            "rejected" => {
                let id = guest.doc.collab.shift_intro.pending_pivot_sync[0].id;
                guest.handle_pivot_sync_rejected(id, "rejected".into());
            }
            "disconnected" => guest.rescue_pending_pivot_sync_on_disconnect(),
            _ => guest.leave_session(),
        }
        assert!(guest.doc.collab.shift_intro.pending_pivot_sync.is_empty());
        assert!(!guest.only_shared_cell_edits(), "{case}: the lost edit counted as shared");
        guest.promote_completed_outbox_delegated_coverage();
        assert!(!guest.host_receipt_covers_workbook(), "{case}: the lost edit counted as saved");
        guest.leave_session();
        host.leave_session();
    }
}

/// Copies the validated cell M31 to M33 through the clipboard commands users run.
fn paste_validated_cell(app: &mut SheetApp) {
    let ctx = eframe::egui::Context::default();
    app.sel = (30, 12);
    app.sel_end = (30, 12);
    app.clip_copy(false, &ctx);
    app.sel = (32, 12);
    app.sel_end = (32, 12);
    app.clip_paste(false, None);
}

/// A pasted block that carries validations can reach a guest while the guest's own pivot edit is
/// still waiting for the host. Once both are confirmed the next save must cover them. A paste by
/// the host lands while it checks the pivot edit, which must not get that edit rejected.
#[test]
fn pivot_collab_block_paste_during_a_pending_pivot_is_covered_by_room_saves() {
    let env = crate::test_env::TestEnv::new("pivot-collab-pending-paste");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let pasted = |a: &SheetApp| {
        a.wb.sheet(0).dv.iter().any(|d| {
            d.ranges.iter().any(|&(r0, c0, r1, c1)| {
                (r0..=r1).contains(&32) && (c0..=c1).contains(&12)
            })
        })
    };
    for case in ["guest pivot, guest paste", "guest paste, guest pivot", "guest pivot, host paste"] {
        let path = env.path(&format!("{}.xlsx", case.replace([' ', ','], "-")));
        let mut wb = make_sales_workbook();
        wb.sheet_mut(0).set(30, 12, cell_text("是"));
        wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(30, 12, 30, 12)],
            kind: sheetcore::dv::DvKind::List,
            f1: "\"是,否\"".into(),
            ..Default::default()
        });
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let (mut host, mut guest) = start_disk_room(&path);
        let (_, name) = create_preset_pivot(&mut guest, false, "E1");
        settle_pivots(&mut host, &mut guest, &[&name]);
        save_room(&mut host, &mut guest, true);

        let edit_pivot = |guest: &mut SheetApp| {
            guest.wb.pivots[0].spec.values[0].label = Some("销售合计".into());
            let pid = guest.wb.pivots[0].id;
            assert!(guest.recompute_pivot_by_id_checked(pid, "修改标题", true), "{case}");
            assert!(!guest.doc.collab.shift_intro.pending_pivot_sync.is_empty(), "{case}");
        };
        match case {
            "guest pivot, guest paste" => {
                edit_pivot(&mut guest);
                paste_validated_cell(&mut guest);
            }
            "guest paste, guest pivot" => {
                paste_validated_cell(&mut guest);
                edit_pivot(&mut guest);
            }
            _ => {
                edit_pivot(&mut guest);
                paste_validated_cell(&mut host);
            }
        }
        let mut early = false;
        poll_all(&mut [&mut host, &mut guest], |apps| {
            let waiting = !apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty();
            early |= waiting && apps[1].host_receipt_covers_workbook();
            !waiting && apps.iter().all(|a| pasted(a))
        });
        assert!(!early, "{case}: an unconfirmed pivot edit counted as saved");
        assert!(guest.host_receipt_covers_workbook(), "{case}: everything is in the room");
        save_room(&mut host, &mut guest, true);
        let saved = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap());
        assert!(pasted(&saved), "{case}: the pasted validation is on disk");
        assert_eq!(saved.wb.pivots[0].spec.values[0].label.as_deref(), Some("销售合计"), "{case}");
        guest.leave_session();
        host.leave_session();
    }
}

/// The host refuses a guest's pivot edit which conflicts with its own, and the guest falls back to
/// the room's workbook. The refused edit is gone then, so it must not keep the guest unsaved. Any
/// edit made after the refusal still does. The guest learns that its pivot edit did not go through.
#[test]
fn pivot_collab_rejected_pivot_edit_recovers_the_saved_state() {
    let env = crate::test_env::TestEnv::new("pivot-collab-rejected");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for case in ["label", "new pivot sheet", "unsent before", "unsent after"] {
        let path = env.path(&format!("{}.xlsx", case.replace(' ', "-")));
        sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
        let (mut host, mut guest) = start_disk_room(&path);
        let (pid, name) = create_preset_pivot(&mut guest, false, "E1");
        settle_pivots(&mut host, &mut guest, &[&name]);
        save_room(&mut host, &mut guest, true);

        if case == "unsent before" {
            unsent_row_height(&mut guest, 20);
        }
        let relabel = |app: &mut SheetApp, label: &str| {
            app.wb.pivots[0].spec.values[0].label = Some(label.into());
            assert!(app.recompute_pivot_by_id_checked(pid, "修改标题", true), "{case}");
        };
        if case == "new pivot sheet" {
            create_preset_pivot(&mut guest, true, "A1");
        } else {
            relabel(&mut guest, "访客标题");
        }
        relabel(&mut host, "主机标题");
        // A rejection can precede the host's competing patch in the same
        // batch. The digests then agree on the old connection, before the
        // full replacement has even started. Wait for Welcome and SnapshotDone.
        let original_connection = guest.doc.collab.media.conn_gen();
        assert!(original_connection > 0, "{case}");
        let mut early = false;
        poll_all(&mut [&mut host, &mut guest], |apps| {
            let refused = apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty();
            if case == "unsent after" && refused && !early {
                assert_eq!(apps[1].doc.collab.media.conn_gen(), original_connection, "{case}");
                early = true;
                unsent_row_height(apps[1], 20);
            }
            refused
                && apps[1].doc.collab.media.conn_gen() > original_connection
                && apps[1].doc.collab.joined_doc
                && !apps[1].doc.collab.in_snapshot
                && !apps[1].doc.collab.room_lost
                && pivots_digest(&apps[1].wb) == pivots_digest(&apps[0].wb)
                && apps[1].wb.sheets.len() == apps[0].wb.sheets.len()
        });
        assert_eq!(guest.wb.pivots[0].spec.values[0].label.as_deref(), Some("主机标题"), "{case}");
        assert_eq!(sheet_names(&guest), sheet_names(&host), "{case}");
        assert!(
            guest.doc.load.notice.iter().chain(&guest.doc.load.notice_queue).any(|n| n.tag == Some("collab_pivot_refused")),
            "{case}: the guest must learn that its edit was refused"
        );
        // The snapshot also replaces an unsent row height from before, so the books are equal.
        assert_eq!(guest.wb.sheet(0).rows.size(20), host.wb.sheet(0).rows.size(20), "{case}");
        if case == "unsent after" {
            assert!(!guest.host_receipt_covers_workbook(), "{case}: an edit after the refusal");
        } else {
            assert!(guest.host_receipt_covers_workbook(), "{case}: the refused edit is gone");
            save_room(&mut host, &mut guest, true);
            relabel(&mut guest, "再次修改");
            settle_pivots(&mut host, &mut guest, &[&name]);
            save_room(&mut host, &mut guest, true);
            let saved = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(saved.pivots[0].spec.values[0].label.as_deref(), Some("再次修改"), "{case}");
        }
        guest.leave_session();
        host.leave_session();
    }
}

#[test]
fn pivot_collab_long_names_and_duplicated_sheets_reach_every_peer() {
    let _env = crate::test_env::TestEnv::new("pivot-collab-long-names");
    let (mut host, addr) = start_room_host(make_sales_workbook(), 1, "Host", "pw");
    let mut guest = join_room_guest(Workbook::new_blank(), 2, "Guest", &addr, "pw", "未命名");
    poll_all(&mut [&mut host, &mut guest], |apps| {
        apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot
    });
    let settle = |host: &mut SheetApp, guest: &mut SheetApp| {
        poll_all(&mut [host, guest], |apps| {
            apps[1].doc.collab.shift_intro.pending_pivot_sync.is_empty()
                && !apps[1].doc.collab.in_snapshot
                && apps[0].wb.sheets.len() == apps[1].wb.sheets.len()
                && pivots_digest(&apps[0].wb) == pivots_digest(&apps[1].wb)
        });
    };
    let pid = create_pivot_via_wizard(&mut host, true, "");
    settle(&mut host, &mut guest);
    // 100 个汉字，超过原来 256 字节的上限。
    let long = "金额合计".repeat(25);
    let rename = |app: &mut SheetApp, name: &str| {
        app.capture_pivot_undo_before();
        let model = app.wb.pivots.iter_mut().find(|p| p.id == pid).unwrap();
        model.spec.values[0].label = Some(name.into());
        app.recompute_pivot_by_id(pid, "重命名值字段", true);
    };
    rename(&mut host, &long);
    settle(&mut host, &mut guest);
    assert_eq!(guest.wb.pivots[0].spec.values[0].label.as_deref(), Some(long.as_str()));
    assert_peers_converged(&host, &guest, "long value name");
    rename(&mut guest, &format!("{long}二"));
    settle(&mut host, &mut guest);
    assert!(host.wb.pivots[0].spec.values[0].label.as_deref().unwrap().ends_with('二'));

    let report = host.wb.pivots[0].target_sheet;
    host.duplicate_sheet(report);
    let sheets = host.wb.sheets.len() + 1;
    poll_all(&mut [&mut host, &mut guest], |apps| apps.iter().all(|app| app.wb.sheets.len() == sheets));
    settle(&mut host, &mut guest);
    assert_eq!(guest.wb.pivots.len(), 2);
    assert_peers_converged(&host, &guest, "duplicated report sheet");
    let copy = guest.wb.pivots[1].id;
    guest.capture_pivot_undo_before();
    guest.wb.pivots[1].options.row_ext[0].sort = sheetcore::pivot_engine::FieldSortMode::PinyinDesc;
    guest.recompute_pivot_by_id(copy, "排序", true);
    settle(&mut host, &mut guest);
    assert_eq!(host.wb.pivots[1].options.row_ext[0].sort, sheetcore::pivot_engine::FieldSortMode::PinyinDesc);
    assert_peers_converged(&host, &guest, "edit of the duplicated report");

    // 真正传不出去的内容要告诉作者。
    host.capture_pivot_undo_before();
    host.wb.pivots[0].options.alt_title = "长".repeat(40_000);
    let first = host.wb.pivots[0].id;
    host.recompute_pivot_by_id(first, "可选文字", true);
    assert!(host.doc.load.notice.as_ref().is_some_and(|n| n.tag == Some("collab_pivot_not_shared")));
    guest.leave_session();
    host.leave_session();
}

/// Rules on a second sheet that read the report's cell F2, or F2 moved to `cell`.
fn report_rules(cell: &str) -> (String, String, String) {
    (format!("=Data!{cell}>0"), format!("=Data!{cell}>1"), format!("Data!{cell}*2"))
}

fn with_report_rules(protected: bool) -> Workbook {
    let mut wb = make_sales_workbook();
    let (format, validation, column) = report_rules("$F$2");
    let mut sheet = sheetcore::Sheet::new("Rules");
    sheet.cf.dxfs.push(sheetcore::cf::Dxf { fill: Some([255, 220, 180]), ..Default::default() });
    sheet.cf.blocks.push(sheetcore::cf::CfBlock {
        ranges: vec![(0, 0, 0, 0)],
        rules: vec![sheetcore::cf::CfRule {
            priority: 1,
            stop: false,
            kind: sheetcore::cf::CfKind::Expr { formula: format, dxf: 0 },
        }],
        pivot: false,
    });
    sheet.dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(1, 0, 1, 0)],
        kind: sheetcore::dv::DvKind::Custom,
        f1: validation,
        ..Default::default()
    });
    sheet.set(5, 0, cell_text("Sum"));
    sheet.tables.push(sheetcore::table::Table {
        name: "T1".into(),
        display: "T1".into(),
        range: (5, 0, 7, 0),
        columns: vec!["Sum".into()],
        column_ids: vec![1],
        header_row: true,
        calculated_columns: [("Sum".to_string(), column)].into(),
        ..Default::default()
    });
    if protected {
        sheet.protection =
            Some(sheetcore::protection::SheetProtection::new_with_password("pw"));
    }
    wb.sheets.push(sheet);
    wb
}

fn rule_texts(wb: &Workbook) -> (String, String, String) {
    let sh = wb.sheets.iter().find(|s| s.name == "Rules").unwrap();
    let sheetcore::cf::CfKind::Expr { formula, .. } = &sh.cf.blocks[0].rules[0].kind else {
        panic!("rule kind changed")
    };
    let eq = |f: &str| format!("={}", f.trim_start_matches('='));
    (
        eq(formula),
        eq(&sh.dv[0].f1),
        sh.tables[0].calculated_columns["Sum"].trim_start_matches('=').to_owned(),
    )
}

/// Moves the report to `Data!cell`, or to a new sheet.
fn move_report(app: &mut SheetApp, pid: u64, cell: Option<&str>) -> Result<(), String> {
    app.open_pivot_create_wizard(None);
    let mut wiz = app.pivot_ui.create_wizard.take().expect("wizard should open");
    wiz.moving = Some(pid);
    wiz.dest_new_sheet = cell.is_none();
    wiz.dest_sheet_idx = 0;
    wiz.dest_cell_text = cell.unwrap_or("A3").into();
    app.try_create_pivot_from_plan(&wiz, None).map(|_| ())
}

fn rules_settled(apps: &[&mut SheetApp], texts: &(String, String, String)) -> bool {
    apps.iter().all(|a| {
        a.doc.collab.shift_intro.pending_pivot_sync.is_empty()
            && !a.doc.collab.in_snapshot
            && rule_texts(&a.wb) == *texts
    })
}

#[test]
fn v217_room_pivot_move_updates_rules_for_every_member() {
    let env = crate::test_env::TestEnv::new("v217-pivot-move-rules");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for (case, (by_guest, protected)) in
        [(true, true), (true, false), (false, true)].into_iter().enumerate()
    {
        let path = env.path(&format!("rules-{case}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &with_report_rules(protected)).unwrap();
        let (mut host, mut guest) = start_disk_room(&path);
        let (pid, name) =
            create_preset_pivot_with(&mut host, false, "E1", |o| o.autofit_cols = false);
        settle_pivots(&mut host, &mut guest, &[&name]);
        save_room(&mut host, &mut guest, false);
        let before = report_rules("$F$2");
        assert_eq!(rule_texts(&host.wb), before);

        let actor = if by_guest { &mut guest } else { &mut host };
        move_report(actor, pid, Some("K1")).expect("move");
        let after = report_rules("$L$2");
        for (step, texts) in [(None, &after), (Some(false), &before), (Some(true), &after)] {
            if let Some(redo) = step {
                let actor = if by_guest { &mut guest } else { &mut host };
                assert!(actor.apply_undo(redo), "case {case}: {}", actor.status);
            }
            poll_all(&mut [&mut host, &mut guest], |apps| rules_settled(apps, texts));
        }

        // Members who join later and the saved file have the same rules.
        let mut late = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap());
        late.app.my_name = "Late".into();
        late.join_lock(&session_lock::read(&path).unwrap());
        poll_all(&mut [&mut host, &mut guest, &mut late], |apps| {
            apps[2].doc.collab.joined_doc && rules_settled(apps, &after)
        });
        late.leave_session();
        save_room(&mut host, &mut guest, by_guest);
        assert_eq!(rule_texts(&sheetcore::xlsx::load(&path).unwrap()), after);

        // A new sheet shifts nothing here, but its name replaces the old one in every text.
        let actor = if by_guest { &mut guest } else { &mut host };
        move_report(actor, pid, None).expect("move to a new sheet");
        let on_new_sheet = rule_texts(&actor.wb);
        assert!(!on_new_sheet.0.contains("Data!"), "{on_new_sheet:?}");
        poll_all(&mut [&mut host, &mut guest], |apps| rules_settled(apps, &on_new_sheet));
        let actor = if by_guest { &mut guest } else { &mut host };
        assert!(actor.apply_undo(false), "case {case}: {}", actor.status);
        poll_all(&mut [&mut host, &mut guest], |apps| {
            rules_settled(apps, &after) && apps.iter().all(|a| a.wb.sheets.len() == 2)
        });
        guest.leave_session();
        host.leave_session();
    }
}

#[test]
fn v217_room_pivot_move_never_overwrites_rules_it_does_not_own() {
    let env = crate::test_env::TestEnv::new("v217-pivot-move-rules-refused");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("rules.xlsx");
    sheetcore::xlsx::save_atomic(&path, &with_report_rules(true)).unwrap();
    let (mut host, mut guest) = start_disk_room(&path);
    let (pid, name) = create_preset_pivot(&mut host, false, "E1");
    settle_pivots(&mut host, &mut guest, &[&name]);

    // The host only accepts texts that follow the report on a protected sheet.
    move_report(&mut guest, pid, Some("K1")).expect("move");
    let sent = guest.doc.collab.shift_intro.pending_pivot_sync.back().unwrap().patch.clone();
    assert!(host.validate_pivot_sync_request(guest.net.as_ref().unwrap().site, sent.clone()).is_ok());
    let mut forged = (*sent).clone();
    let rules = &mut forged.relocation.as_mut().unwrap().rules[0];
    rules.validations.as_mut().unwrap().1[0].f1 = "=TRUE".into();
    let refused = host.validate_pivot_sync_request(2, Arc::new(forged)).unwrap_err();
    assert!(refused.contains("保护"), "{refused}");
    poll_all(&mut [&mut host, &mut guest], |apps| rules_settled(apps, &report_rules("$L$2")));

    // Undo restores recorded rules, so it stops when somebody changed them.
    let own = guest.wb.sheets[1].dv.clone();
    guest.wb.sheets[1].dv[0].error_msg = "peer".into();
    assert!(!guest.apply_undo(false));
    assert!(guest.status.contains("已由其他成员更新"), "{}", guest.status);
    assert_eq!(guest.wb.sheets[1].dv[0].error_msg, "peer");
    guest.wb.sheets[1].dv = own;
    assert!(host.validate_pivot_sync_request(2, sent).is_err(), "stale rules");

    // An older version would drop the rules, so the report stays where it is.
    use sheetcore::sync::{PROTOCOL_GEN_PASTE_ARRAYS_LINKS, negotiate_with_current};
    let older = PROTOCOL_GEN_PASTE_ARRAYS_LINKS - 1;
    guest
        .net
        .as_ref()
        .unwrap()
        .set_protocol_negotiation_for_test(Some(negotiate_with_current(older, older - 1)));
    let depth = guest.undo.depth();
    let reason = move_report(&mut guest, pid, Some("P1")).unwrap_err();
    assert_eq!(reason, net::MOVED_RULES_NEED_UPGRADE);
    assert!(!guest.apply_undo(false));
    assert_eq!(guest.status, net::MOVED_RULES_NEED_UPGRADE);
    assert_eq!((guest.undo.depth(), guest.wb.pivots[0].anchor), (depth, (0, 10)));
    assert_eq!(rule_texts(&guest.wb), report_rules("$L$2"));
    guest.leave_session();
    host.leave_session();
}

#[test]
fn v217_offline_pivot_move_brings_its_rules_back_to_the_room() {
    let env = crate::test_env::TestEnv::new("v217-pivot-move-rules-offline");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for older in [false, true] {
        let path = env.path(&format!("rules-{older}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &with_report_rules(true)).unwrap();
        let (mut host, mut guest) = start_disk_room(&path);
        let (pid, name) = create_preset_pivot(&mut host, false, "E1");
        settle_pivots(&mut host, &mut guest, &[&name]);

        guest.doc.collab.room_lost = true;
        move_report(&mut guest, pid, Some("K1")).expect("move offline");
        assert_eq!(rule_texts(&guest.wb), report_rules("$L$2"));
        let queue = std::mem::take(&mut guest.doc.collab.rejoin_pivot_outbox);
        assert_eq!(queue.len(), 1);
        assert!(queue[0].patch.needs_moved_rules_gen13());

        if older {
            // The room's version dropped meanwhile: nothing is sent, and the member is told.
            guest.doc.collab.room_lost = false;
            use sheetcore::sync::{PROTOCOL_GEN_PASTE_ARRAYS_LINKS, negotiate_with_current};
            let gen12 = PROTOCOL_GEN_PASTE_ARRAYS_LINKS - 1;
            guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(Some(
                negotiate_with_current(gen12, gen12 - 1),
            ));
            let mut queue = queue;
            queue[0].base_sheet_names = sheet_names(&guest);
            guest.doc.collab.shift_intro.replay_pivot_queue.extend(queue);
            guest.pump_next_replay_pivot();
            assert!(guest.doc.collab.shift_intro.pending_pivot_sync.is_empty());
            assert_eq!(guest.status, net::MOVED_RULES_NEED_UPGRADE);
        } else {
            guest.doc.collab.rejoin_pivot_outbox = queue;
            guest.net.as_ref().unwrap().force_full_snapshot_on_reconnect();
            guest.net.as_ref().unwrap().disconnect_socket_for_test();
            poll_all(&mut [&mut host, &mut guest], |apps| {
                !apps[1].doc.collab.room_lost
                    && apps[1].doc.collab.rejoin_pivot_outbox.is_empty()
                    && apps[1].doc.collab.shift_intro.replay_pivot_queue.is_empty()
                    && rules_settled(apps, &report_rules("$L$2"))
                    && apps.iter().all(|a| a.wb.pivots[0].anchor == (0, 10))
            });
        }
        guest.leave_session();
        host.leave_session();
    }
}

/// A pivot edit without new sheets moves no cells, so edits made offline afterwards still fit.
#[test]
fn v217_pivot_commits_keep_offline_cell_edits_valid() {
    let env = crate::test_env::TestEnv::new("v217-pivot-then-offline-cells");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for by_guest in [false, true] {
        let path = env.path(&format!("cells-{by_guest}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
        let (mut host, mut guest) = start_disk_room(&path);
        let actor = if by_guest { &mut guest } else { &mut host };
        let (_, name) = create_preset_pivot(actor, false, "E1");
        settle_pivots(&mut host, &mut guest, &[&name]);

        guest
            .net
            .as_ref()
            .unwrap()
            .inject_event_for_test(net::NetEvent::Disconnected("网络闪断".into()));
        guest.poll_net();
        assert!(guest.doc.collab.room_lost);
        use sheetcore::tx::{CellBatchIntent, CellWrite};
        let edit = CellBatchIntent::new(0, vec![CellWrite::cell(20, 0, cell_num(7.0))]);
        assert!(guest.execute_cell_batch_edit(edit, "输入", (0, 20, 0)).is_ok());
        guest.net.as_ref().unwrap().disconnect_socket_for_test();
        poll_all(&mut [&mut host, &mut guest], |apps| {
            !apps[1].doc.collab.room_lost
                && !apps[1].doc.collab.in_snapshot
                && apps.iter().all(|a| a.wb.sheet(0).value(20, 0) == Value::Number(7.0))
        });
        assert!(guest.doc.collab.cancelled_offline_drafts.is_empty());
        guest.leave_session();
        host.leave_session();
    }
}

#[test]
fn pivot_made_in_the_room_is_saved_once_after_a_guest_takes_over() {
    for delete in [false, true] {
        let env = crate::test_env::TestEnv::new(if delete { "pivot-takeover-delete" } else { "pivot-takeover-once" });
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let path = env.path("room.xlsx");
        sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
        let (mut host, mut guest) = start_disk_room(&path);
        let (_, name) = create_preset_pivot(&mut host, false, "E1");
        settle_pivots(&mut host, &mut guest, &[&name]);
        save_room(&mut host, &mut guest, false);
        assert_eq!(disk_pivot_names(&path), [name.clone()]);
        host.leave_session();
        poll_all(&mut [&mut guest], |a| a[0].doc.collab.room_lost);
        guest.promote_to_host();
        assert!(guest.net.as_ref().is_some_and(|n| n.hosting), "{}", guest.status);
        if delete {
            guest.sheet_idx = 0;
            let id = guest.wb.pivots[0].id;
            guest.delete_pivot_by_id(id);
            assert!(guest.wb.pivots.is_empty());
        } else {
            guest.sel = (20, 0);
            guest.sel_end = (20, 0);
            guest.begin_edit(Some("5".into()));
            assert!(guest.commit_edit(None));
        }
        guest.save(false);
        poll_all(&mut [&mut guest], |a| { a[0].poll_save(); a[0].tasks.saving.is_none() && !a[0].wb.dirty });
        let want: Vec<String> = if delete { Vec::new() } else { vec![name] };
        assert_eq!(disk_pivot_names(&path), want, "delete={delete}");
        guest.leave_session();
    }
}

use crate::test_env::FixtureSheets as _;

#[test]
fn named_formulatext_updates_without_a_direct_reader() {
    let env = crate::test_env::TestEnv::new("named-formula-meta");
    env.sc("SC_AUTO_SHARE", "0");
    for branch in ["name", "indirect", "direct", "both", "unrelated"] {
        let mut w = Workbook::new_blank();
        w.fixture_sheet_mut(0).name = "Data".into();
        w.sheets.push(sheetcore::Sheet::new("NoReaders"));
        let hidden = w.styles.intern(sheetcore::style::CellStyle {
            hidden: true,
            ..Default::default()
        });
        let f = |s: &str| Cell {
            formula: Some(s.into()),
            value: Value::Empty,
        };
        w.fixture_sheet_mut(0).set(0, 1, f("=1+2"));
        w.fixture_sheet_mut(0).set_style(0, 1, hidden);
        w.names
            .push(("ExprText".into(), None, "FORMULATEXT(Data!$B$1)".into()));
        w.names.push(("NestedText".into(), None, "ExprText".into()));
        let reader = match branch {
            "direct" => "=IFERROR(LEN(FORMULATEXT(B1)),-1)",
            "indirect" => "=IFERROR(LEN(NestedText),-1)",
            _ => "=IFERROR(LEN(ExprText),-1)",
        };
        w.fixture_sheet_mut(0).set(0, 2, f(reader));
        w.fixture_sheet_mut(0).set(0, 3, f("=C1*10"));
        if branch == "both" {
            w.fixture_sheet_mut(0).set(0, 4, f("=LEN(FORMULATEXT(C1))"));
        }
        let mut a = make_app_with_wb(w);
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        a.recalc_all_and_deps_adaptive();
        let values = |w: &Workbook| [2, 3].map(|c| w.sheet(0).value(0, c));
        assert_eq!(values(&a.wb), [4., 40.].map(Value::Number));
        let sheet = usize::from(branch == "unrelated");
        // Protection changes do not enter the ordinary undo stack. Change it
        // explicitly in both directions via the same workbook command.
        let protection = Box::new(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        let depth = a.undo.depth();
        for (i, on) in [true, false, true].into_iter().enumerate() {
            let op = sheetcore::sync::SheetMetaKind::SheetProtection {
                before: (!on).then(|| protection.clone()),
                after: on.then(|| protection.clone()),
                before_ranges: Vec::new(),
                after_ranges: Vec::new(),
                password: None,
            };
            assert!(a.commit_peer_eq_meta(sheet, "设置工作表状态", op).unwrap());
            let start = Instant::now();
            while a.tasks.recalc_pending() || a.doc.calc.bg_recalc_rx.is_some() {
                a.poll_silent_recalc();
                a.start_silent_recalc(&egui::Context::default());
                assert!(start.elapsed() < Duration::from_secs(15));
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(a.undo.depth(), depth, "{branch}/{i}");
            assert_eq!(a.wb.sheet(sheet).protection.is_some(), on);
            let live = values(&a.wb);
            assert_eq!(
                live,
                (if on && sheet == 0 {
                    [-1., -10.]
                } else {
                    [4., 40.]
                })
                .map(Value::Number),
                "{branch}/{i}"
            );
            let mut forced = a.wb.clone();
            sheetcore::formula::recalc_all_force(&mut forced);
            assert_eq!(values(&forced), live);
            let path = env.path(&format!("formula-text-{branch}-{i}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            let mut reopened = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(values(&reopened), live);
            sheetcore::formula::recalc_all_force(&mut reopened);
            assert_eq!(values(&reopened), live);
        }
    }
}

#[cfg(test)]
mod m3x_e_cursor {
    use super::*;

    #[test]
    fn m3x706_a_late_join_must_see_both_remapped_selection_endpoints_before_a_resend() {
        use sheetcore::structural::Structural;
        let env = crate::test_env::TestEnv::new("m3x706");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        for rev in [false, true] {
            let path = env.path(&format!("selection-{rev}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
            let (mut h, mut g) = start_disk_room(&path);
            let site = g.net.as_ref().unwrap().site;
            let ((r, c), (er, ec)) = if rev { ((9, 7), (5, 3)) } else { ((5, 3), (9, 7)) };
            let send = |a: &SheetApp| {
                a.net.as_ref().unwrap().broadcast_cursor(sheetcore::sync::Cursor {
                    sheet: 0,
                    site,
                    name: "Guest".into(),
                    color: (site % 7) as u8,
                    row: a.sel.0,
                    col: a.sel.1,
                    end_row: Some(a.sel_end.0),
                    end_col: Some(a.sel_end.1),
                })
            };
            let remote = |a: &SheetApp| a.doc.collab.remote.get(&site).map(|v| (v.0, v.3, v.4, v.5, v.6));
            g.sheet_idx = 0;
            g.sel = (r, c);
            g.sel_end = (er, ec);
            g.doc.collab.last_cursor = Some((0, r, c, er, ec));
            send(&g);
            poll_all(&mut [&mut h, &mut g], |apps| remote(apps[0]) == Some((0, r, c, er, ec)));
            h.structural(Structural::InsertRows { at: 1, n: 2 });
            let want = Some((0, r + 2, c, er + 2, ec));
            poll_all(&mut [&mut h, &mut g], |apps| {
                remote(apps[0]) == want && apps[1].sel == (r + 2, c) && apps[1].sel_end == (er + 2, ec)
            });
            let mut j = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap());
            j.app.my_name = "Late".into();
            j.join_lock(&session_lock::read(&path).unwrap());
            poll_all(&mut [&mut h, &mut g, &mut j], |apps| {
                apps[2].doc.collab.joined_doc
                    && !apps[2].doc.collab.in_snapshot
                    && remote(apps[2]).is_some()
            });
            let initial = remote(&j);
            send(&g);
            poll_all(&mut [&mut h, &mut g, &mut j], |apps| {
                remote(apps[0]) == want && remote(apps[2]) == want
            });
            j.leave_session();
            g.leave_session();
            h.leave_session();
            assert_eq!(initial, want, "changed only by a later resend, reverse={rev}");
        }
    }
}

#[cfg(test)]
mod m3x_h_pivot {
    use super::*;

    fn settle_both(h: &mut SheetApp, g: &mut SheetApp) {
        let mut calm = 0;
        poll_all(&mut [h, g], |apps| {
            for a in apps.iter_mut() {
                a.drain_collab_outbox_frame();
                a.poll_save();
                a.poll_pivot_model_bg();
            }
            if apps.iter().all(|a| {
                a.tasks.saving.is_none()
                    && a.doc.collab.outbox.is_empty()
                    && a.doc.collab.shift_intro.pending_pivot_sync.is_empty()
                    && !a.doc.collab.in_snapshot
                    && a.net.as_ref().is_some_and(|n| n.is_live() && !n.pending_structure())
            }) {
                calm += 1;
            } else {
                calm = 0;
            }
            calm > 12
        });
    }
    #[test]
    fn m3x644_sheet_with_a_late_print_setting_is_no_longer_a_pristine_new_pivot() {
        let env = crate::test_env::TestEnv::new("m3x644");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        for (i, guest_created, change) in [(0, false, false), (1, false, true), (2, true, true)] {
            let path = env.path(&format!("paper-{i}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
            let (mut h, mut g) = start_disk_room(&path);
            let (_, name) = create_preset_pivot(if guest_created { &mut g } else { &mut h }, true, "A3");
            settle_pivots(&mut h, &mut g, &[&name]);
            settle_both(&mut h, &mut g);
            let was = h.wb.sheet(1).page.landscape;
            if change {
                let actor = if guest_created { &mut h } else { &mut g };
                actor.sheet_idx = 1;
                let mut page = actor.wb.capture_page_setup(1).unwrap();
                page.landscape = !was;
                actor.dialogs.page_setup.page_setup_draft = page;
                actor.apply_page_setup_draft().unwrap();
                settle_both(&mut h, &mut g);
            }
            let expected = was ^ change;
            for a in [&h, &g] {
                assert_eq!(a.wb.sheet(1).page.landscape, expected);
            }
            (if guest_created { &mut g } else { &mut h }).do_undo(false);
            settle_both(&mut h, &mut g);
            if change {
                for a in [&h, &g] {
                    assert_eq!(a.wb.sheets.len(), 2);
                    assert_eq!(a.wb.sheet(1).page.landscape, expected);
                }
            } else {
                for a in [&h, &g] {
                    assert_eq!(a.wb.sheets.len(), 1);
                }
                h.do_undo(true);
                settle_both(&mut h, &mut g);
            }
            h.save(false);
            settle_both(&mut h, &mut g);
            let re = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(re.sheets.len(), 2);
            assert_eq!(re.sheet(1).page.landscape, expected);
            g.leave_session();
            h.leave_session();
        }
    }
}

#[cfg(test)]
#[path = "m4x_11_pivots.rs"]
mod m4x_11;
#[cfg(test)]
mod m5p1_edit_pivot_rooms_tests;

#[cfg(test)]
mod m5p2d_qa_sheet;

#[cfg(test)]
mod m5p2d_sync;

#[cfg(test)]
mod m5p2d_edits_642;
