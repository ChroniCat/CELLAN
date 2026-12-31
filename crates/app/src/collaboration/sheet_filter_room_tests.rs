//! Comprehensive multi-peer TCP room tests for Collaborative Worksheet Filtering
//! (introduced in Protocol Gen 6, active through current `PROTOCOL_GEN_CURRENT`):
//! ordinary AutoFilter (enable/criteria/popup/right-click value & color/
//! AI `set_filter`/clear/disable/reapply), in-place Advanced Filter, host CAS conflict rollback,
//! `ProtOp::AutoFilter` protection, Undo/Redo, `SUBTOTAL`/`AGGREGATE` convergence,
//! coexistence with `TableFilter` & `hidden_rows_user`, late-join/reconnect/failover,
//! delegated save + `.xlsx` roundtrip, and `PROTOCOL_GEN_CURRENT <-> PROTOCOL_GEN_MIN_SUPPORTED` interop.

use std::io::{BufRead, BufReader, Write};
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::json;
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::protection::SheetProtection;
use sheetcore::sort_filter::Filter;
use sheetcore::style::CellStyle;
use sheetcore::sync::{Peer, SheetMetaKind};
use sheetcore::table::Table;

use crate::{AdvFilterDlg, FilterPopup, SheetApp, net, session_lock};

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

fn make_filter_workbook() -> Workbook {
    let mut wb = Workbook::new_blank();
    let red_fill = wb.styles.intern(CellStyle {
        fill: Some([255, 200, 200]),
        ..Default::default()
    });
    let blue_font = wb.styles.intern(CellStyle {
        color: [0, 80, 200],
        ..Default::default()
    });
    {
        let sh = &mut wb.sheets[0];
        sh.name = "Sales".into();
        // A1:C6 ordinary sales table (header row 0, data rows 1..=5)
        sh.set(0, 0, cell_text("Region"));
        sh.set(0, 1, cell_text("Amount"));
        sh.set(0, 2, cell_text("Status"));
        let rows = [
            ("East", 100.0, "Open"),
            ("West", 200.0, "Closed"),
            ("East", 300.0, "Open"),
            ("North", 400.0, "Open"),
            ("East", 500.0, "Closed"),
        ];
        for (i, (region, amt, status)) in rows.into_iter().enumerate() {
            let r = (i + 1) as u32;
            sh.set(r, 0, cell_text(region));
            sh.set(r, 1, cell_num(amt));
            sh.set(r, 2, cell_text(status));
        }
        // Highlight rows 1 & 3 with red fill on col 0, and rows 2 & 5 with blue font on col 2.
        sh.set_style(1, 0, red_fill);
        sh.set_style(3, 0, red_fill);
        sh.set_style(2, 2, blue_font);
        sh.set_style(5, 2, blue_font);
        // Row 7 (index 6) blank separator, Row 8 (index 7) manual hidden row, Row 9-10 (8-9) formulas
        sh.set(7, 0, cell_text("ManualHiddenRow"));
        sh.hidden_rows_user.insert(7);
        sh.set(8, 0, cell_text("Subtotal109"));
        sh.set(8, 1, cell_formula("=SUBTOTAL(109,B2:B6)"));
        sh.set(9, 0, cell_text("Aggregate9_5"));
        sh.set(9, 1, cell_formula("=AGGREGATE(9,5,B2:B6)"));
    }
    sheetcore::formula::recalc_all(&mut wb);
    wb.dirty = false;
    wb
}

fn make_app_with_wb(wb: Workbook, name: &str) -> Box<SheetApp> {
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

fn join_invite_guest(site: u32, name: &str, addr: &str, pw: &str, doc_title: &str) -> Box<SheetApp> {
    let mut guest = make_app_with_wb(Workbook::new_blank(), name);
    guest.net = Some(
        net::join(
            site,
            name.into(),
            doc_title.into(),
            addr,
            pw.into(),
        )
        .expect("join invite guest"),
    );
    guest.doc.collab.peer = Some(Peer::new(site));
    guest.doc.collab.in_snapshot = true;
    guest
}

fn poll_until(peers: &mut [&mut SheetApp], label: &str, pred: impl Fn(&[&mut SheetApp]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        for p in peers.iter_mut() {
            p.poll_net();
            p.poll_save();
        }
        if pred(peers) {
            return;
        }
        std::thread::sleep(Duration::from_millis(12));
    }
    for (i, p) in peers.iter().enumerate() {
        eprintln!(
            "[sheet_filter_room_tests] timeout `{label}` peer[{i}] status={:?} filter={:?} hidden={:?} subtotal={:?} agg={:?}",
            p.status,
            p.wb.sheet(0).filter,
            p.wb.sheet(0).hidden_rows.intervals(),
            p.wb.sheet(0).value(8, 1),
            p.wb.sheet(0).value(9, 1),
        );
    }
    panic!("timed out waiting for: {label}");
}

fn run_popup_frames(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1024.0, 720.0),
        )),
        events,
        ..Default::default()
    };
    let _ = ctx.run(input, |c| app.filter_dialog(c));
}

#[test]
fn collab_sheet_filter_guest_and_host_full_lifecycle_criteria_clear_disable_reapply_undo_redo_and_subtotal() {
    let env = crate::test_env::TestEnv::new("collab-sheet-filter-lifecycle");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xlsx_path = env.path("sales.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &make_filter_workbook()).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&xlsx_path).expect("host lock card");
    let mut g1 = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Guest1");
    g1.join_lock(&info);
    let mut g2 = join_invite_guest(
        3,
        "Guest2",
        &format!("127.0.0.1:{}", host.net.as_ref().unwrap().port),
        &info.secret,
        "sales.xlsx",
    );
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "all 3 peers join",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
                && p[1].net.as_ref().unwrap().supports_sheet_filter_sync()
                && p[2].net.as_ref().unwrap().supports_sheet_filter_sync()
        },
    );

    // 1. Guest1 enables ordinary AutoFilter (Ctrl+Shift+L / ribbon start_filter).
    g1.sel = (0, 0);
    g1.sel_end = (0, 0);
    g1.start_filter();
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest1 start_filter converges on all 3 peers",
        |p| {
            p.iter()
                .all(|a| a.wb.sheet(0).ordinary_filter().map(|f| f.range) == Some((0, 0, 5, 2)))
        },
    );

    // 2. Guest2 uses the real Filter Dropdown Popup (searching "East" + Enter) on col 0!
    // East rows: 1 (100), 3 (300), 5 (500) -> SUBTOTAL(109) = 900, AGGREGATE(9,5) = 900.
    let popup_ctx = egui::Context::default();
    g2.dialogs.data.filter_popup = FilterPopup::open_for_range(
        g2.wb.sheet(0),
        &g2.wb.styles,
        g2.wb.date_system,
        g2.doc_gen,
        (0, 0, 5, 2),
        0,
        egui::pos2(80.0, 60.0),
        Some(popup_ctx.clone()),
    );
    run_popup_frames(&mut g2, &popup_ctx, vec![]);
    run_popup_frames(&mut g2, &popup_ctx, vec![]);
    run_popup_frames(&mut g2, &popup_ctx, vec![egui::Event::Text("East".into())]);
    run_popup_frames(
        &mut g2,
        &popup_ctx,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert!(g2.dialogs.data.filter_popup.is_none());
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest2 popup filter East converges with SUBTOTAL/AGGREGATE = 900",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                sh.hidden_rows.contains(&2)
                    && sh.hidden_rows.contains(&4)
                    && !sh.hidden_rows.contains(&1)
                    && !sh.hidden_rows.contains(&3)
                    && !sh.hidden_rows.contains(&5)
                    && sh.hidden_rows_user.contains(&7)
                    && sh.value(8, 1) == Value::Number(900.0)
                    && sh.value(9, 1) == Value::Number(900.0)
            })
        },
    );

    // 3. Guest1 edits A2 (row 1, col 0) from "East" to "South", then Guest2 triggers Reapply Filter!
    g1.sel = (1, 0);
    g1.sel_end = (1, 0);
    g1.begin_edit(Some("South".into()));
    assert!(g1.commit_edit(None));
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "A2 edit to South reaches all peers",
        |p| p.iter().all(|a| a.wb.sheet(0).value(1, 0) == Value::Text("South".into())),
    );
    assert!(g2.reapply_filter(), "{}", g2.status);
    // Now only rows 3 (300) and 5 (500) match East -> SUBTOTAL = 800, row 1 now hidden!
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest2 reapply_filter hides row 1 and updates SUBTOTAL/AGGREGATE = 800 on all peers",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                sh.hidden_rows.contains(&1)
                    && sh.hidden_rows.contains(&2)
                    && sh.hidden_rows.contains(&4)
                    && !sh.hidden_rows.contains(&3)
                    && !sh.hidden_rows.contains(&5)
                    && sh.value(8, 1) == Value::Number(800.0)
                    && sh.value(9, 1) == Value::Number(800.0)
            })
        },
    );
    // Guest2 Undo reapply_filter restores row 1 visible & SUBTOTAL = 900 on all peers!
    assert!(g2.apply_undo(false), "{}", g2.status);
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "undo reapply_filter restores SUBTOTAL = 900 on all peers",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                !sh.hidden_rows.contains(&1)
                    && sh.hidden_rows.contains(&2)
                    && sh.value(8, 1) == Value::Number(900.0)
            })
        },
    );

    // Restore A2 = "East" so subsequent tests have clean baseline.
    g1.sel = (1, 0);
    g1.sel_end = (1, 0);
    g1.begin_edit(Some("East".into()));
    assert!(g1.commit_edit(None));
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "restore A2 = East",
        |p| p.iter().all(|a| a.wb.sheet(0).value(1, 0) == Value::Text("East".into())),
    );

    // 4. Guest1 right-click filter by fill color (row 1 col 0 = red fill -> rows 1 & 3 = 100 + 300 = 400).
    g1.sel = (1, 0);
    g1.sel_end = (1, 0);
    g1.filter_by_cell_fill_color();
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest1 filter_by_cell_fill_color converges with SUBTOTAL = 400",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                !sh.hidden_rows.contains(&1)
                    && !sh.hidden_rows.contains(&3)
                    && sh.hidden_rows.contains(&2)
                    && sh.hidden_rows.contains(&4)
                    && sh.hidden_rows.contains(&5)
                    && sh.value(8, 1) == Value::Number(400.0)
            })
        },
    );

    // 5. Guest1 clears filter criteria -> arrows stay, SUBTOTAL = 1500, manual hidden row 7 preserved.
    g1.sel = (0, 0);
    g1.sel_end = (0, 0);
    assert!(g1.clear_filter_criteria(), "{}", g1.status);
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest1 clear_filter_criteria converges with SUBTOTAL = 1500",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                sh.ordinary_filter().is_some_and(|f| !f.has_any_active())
                    && sh.hidden_rows.is_empty()
                    && sh.hidden_rows_user.contains(&7)
                    && sh.value(8, 1) == Value::Number(1500.0)
                    && sh.value(9, 1) == Value::Number(1500.0)
            })
        },
    );

    // 6. Guest2 right-click filter by font color (row 2 col 2 = blue font -> rows 2 & 5 = 200 + 500 = 700),
    //    then right-click filter by cell value (row 2 col 0 = "West" -> only row 2 = 200).
    g2.sel = (2, 2);
    g2.sel_end = (2, 2);
    g2.filter_by_cell_font_color();
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest2 filter_by_cell_font_color converges with SUBTOTAL = 700",
        |p| p.iter().all(|a| a.wb.sheet(0).value(8, 1) == Value::Number(700.0)),
    );
    g2.sel = (2, 0);
    g2.sel_end = (2, 0);
    g2.filter_by_cell_value();
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest2 filter_by_cell_value converges with SUBTOTAL = 200",
        |p| p.iter().all(|a| a.wb.sheet(0).value(8, 1) == Value::Number(200.0)),
    );

    // 7. Guest2 disables filter -> arrows removed, SUBTOTAL = 1500; Undo restores, Redo removes again.
    assert!(g2.disable_filter(), "{}", g2.status);
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest2 disable_filter removes arrows and restores SUBTOTAL = 1500",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().is_none()
                    && a.wb.sheet(0).hidden_rows.is_empty()
                    && a.wb.sheet(0).value(8, 1) == Value::Number(1500.0)
            })
        },
    );
    assert!(g2.apply_undo(false), "{}", g2.status);
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest2 undo disable_filter restores SUBTOTAL = 200",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().is_some()
                    && a.wb.sheet(0).value(8, 1) == Value::Number(200.0)
            })
        },
    );
    assert!(g2.apply_undo(true), "{}", g2.status);
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest2 redo disable_filter removes filter again",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().is_none()
                    && a.wb.sheet(0).value(8, 1) == Value::Number(1500.0)
            })
        },
    );

    // 8. Guest1 runs AI `set_filter` (values + compare + remove) without any guest restriction!
    let (_msg, res) = g1.ai_workbook_command(
        "set_filter",
        &json!({
            "sheet": "Sales",
            "range": "A1:C6",
            "operation": "compare",
            "column": "B",
            "operator": "greater_equal",
            "value": "300"
        }),
    );
    assert_eq!(res["ok"], true, "guest AI set_filter must succeed: {res}");
    // Rows >= 300: 300 + 400 + 500 = 1200.
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest1 AI set_filter compare >= 300 converges with SUBTOTAL = 1200",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().is_some()
                    && a.wb.sheet(0).value(8, 1) == Value::Number(1200.0)
                    && a.wb.sheet(0).hidden_rows_user.contains(&7)
            })
        },
    );
    assert!(g1.apply_undo(false), "{}", g1.status);
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest1 undo AI set_filter restores SUBTOTAL = 1500",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().is_none()
                    && a.wb.sheet(0).value(8, 1) == Value::Number(1500.0)
            })
        },
    );

    g2.leave_session();
    g1.leave_session();
    host.leave_session();
}

#[test]
fn collab_sheet_filter_cas_conflict_rollback_prot_denial_and_unsendable_oversize() {
    let env = crate::test_env::TestEnv::new("collab-sheet-filter-cas-prot");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xlsx_path = env.path("cas.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &make_filter_workbook()).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&xlsx_path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Guest");
    guest.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest], "guest joins", |p| {
        p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot
    });

    // Enable filter on both first so both share same baseline Filter(0,0,5,2).
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.start_filter();
    poll_until(&mut [&mut host, &mut guest], "initial filter enabled", |p| {
        p.iter().all(|a| a.wb.sheet(0).ordinary_filter().is_some())
    });

    // 1. Concurrent conflicting criteria on same ordinary filter before network delivery:
    //    Host filters Region = "East" (SUBTOTAL = 900); Guest filters Region = "West" (SUBTOTAL = 200).
    host.sel = (1, 0);
    host.sel_end = (1, 0);
    host.filter_by_cell_value();
    guest.sel = (2, 0);
    guest.sel_end = (2, 0);
    guest.filter_by_cell_value();
    poll_until(
        &mut [&mut host, &mut guest],
        "host wins CAS conflict and guest rolls back filter + SUBTOTAL = 900",
        |p| {
            p[0].wb.sheet(0).value(8, 1) == Value::Number(900.0)
                && p[1].wb.sheet(0).value(8, 1) == Value::Number(900.0)
                && p[1].wb.sheet(0).ordinary_filter() == p[0].wb.sheet(0).ordinary_filter()
                && p[1].status.contains("已恢复主持人")
        },
    );
    // Guest's stale undo must be refused cleanly by MetaEdit::filter_matches CAS!
    let depth = guest.undo.depth();
    assert!(!guest.apply_undo(false), "stale guest filter undo must be refused");
    assert_eq!(guest.undo.depth(), depth);
    assert_eq!(guest.wb.sheet(0).value(8, 1), Value::Number(900.0));

    // 2. Unsendable oversized criteria rolls back locally before recording undo history
    //    AND preserves pre-edit `filter_dirty` so delegated save coverage is never poisoned!
    guest.save(false);
    poll_until(
        &mut [&mut host, &mut guest],
        "save baseline so guest sheet filter_dirty is clean",
        |p| !p[0].wb.dirty && !p[1].wb.dirty && !p[1].wb.sheet(0).filter_dirty,
    );
    let top_before = guest.undo.top_undo_id();
    let mut huge = guest.wb.sheet(0).ordinary_filter().unwrap().clone();
    huge.allows.insert(
        0,
        ["x".repeat(sheetcore::sync::MAX_THREAD_ENTRY_TEXT_BYTES + 1)]
            .into_iter()
            .collect(),
    );
    let before_filter_dirty = guest.wb.sheet(0).filter_dirty;
    let (bf, bh, _) = guest.wb.apply_filter_for_range(0, (0, 0, 5, 2), Some(huge)).unwrap();
    assert!(
        !guest.record_filter_undo_for_range("超大筛选", bf, bh, before_filter_dirty, false, (0, 0, 5, 2)),
        "oversized SheetFilter must fail cleanly and roll back"
    );
    assert_eq!(guest.undo.top_undo_id(), top_before);
    assert!(
        !guest.wb.sheet(0).filter_dirty,
        "failed send rollback must restore clean filter_dirty"
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "failed send rollback on clean sheet must never poison delegated save coverage"
    );
    assert_eq!(
        guest.wb.sheet(0).ordinary_filter(),
        host.wb.sheet(0).ordinary_filter()
    );
    assert_eq!(guest.wb.sheet(0).value(8, 1), Value::Number(900.0));

    // 3. ProtOp::AutoFilter = false denies guest UI, AI, AND raw forged TCP SheetFilter!
    let prot = SheetProtection {
        sheet: true,
        ..Default::default()
    };
    host.wb.sheet_mut(0).protection = Some(prot.clone());
    guest.wb.sheet_mut(0).protection = Some(prot);
    let before_host_filter = host.wb.sheet(0).ordinary_filter().cloned();

    assert!(!guest.clear_filter_criteria(), "ProtOp::AutoFilter=false must block clear");
    assert!(!guest.disable_filter(), "ProtOp::AutoFilter=false must block disable");
    assert!(!guest.reapply_filter(), "ProtOp::AutoFilter=false must block reapply");
    let adv_res = guest.apply_adv_filter_dlg(&AdvFilterDlg {
        list_range: "A1:C6".into(),
        criteria_range: String::new(),
        copy_to: String::new(),
        in_place: true,
        unique_only: true,
        msg: String::new(),
    });
    assert!(adv_res.is_err(), "ProtOp::AutoFilter=false must block in-place Advanced Filter");
    let (_, ai_res) = guest.ai_workbook_command(
        "set_filter",
        &json!({"sheet": "Sales", "range": "A1:C6", "operation": "remove"}),
    );
    assert_eq!(ai_res["ok"], false, "ProtOp::AutoFilter=false must block AI set_filter");

    // Even a forged raw SheetMetaKind::SheetFilter sent over TCP by guest is rejected & corrected by host!
    let forged = SheetMetaKind::sheet_filter(before_host_filter.as_ref(), None);
    let _ = guest.wb.apply_ordinary_filter(0, None);
    assert!(guest.net.as_ref().unwrap().broadcast_sheet_meta(0, forged));
    poll_until(
        &mut [&mut host, &mut guest],
        "host rejects forged SheetFilter under ProtOp::AutoFilter=false and corrects guest",
        |p| {
            p[0].wb.sheet(0).ordinary_filter() == before_host_filter.as_ref()
                && p[1].wb.sheet(0).ordinary_filter() == before_host_filter.as_ref()
                && p[1].wb.sheet(0).value(8, 1) == Value::Number(900.0)
        },
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_in_place_advanced_filter_guest_sync_coexistence_with_table_filter_undo_and_clear() {
    let env = crate::test_env::TestEnv::new("collab-adv-filter-coexist");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let mut wb = make_filter_workbook();
    {
        let sh = &mut wb.sheets[0];
        // Criteria range E1:E2 -> Region = "East"
        sh.set(0, 4, cell_text("Region"));
        sh.set(1, 4, cell_text("East"));
        // Disjoint ListObject table in G1:H6 with active TableFilter hiding row 3 ("Skip")
        sh.set(0, 6, cell_text("Tag"));
        sh.set(0, 7, cell_text("Val"));
        for (i, (tag, v)) in [("Keep", 1.0), ("Keep", 2.0), ("Skip", 3.0), ("Keep", 4.0), ("Keep", 5.0)]
            .into_iter()
            .enumerate()
        {
            let r = (i + 1) as u32;
            sh.set(r, 6, cell_text(tag));
            sh.set(r, 7, cell_num(v));
        }
        let mut tbl_filter = Filter::new(0, 6, 5, 7);
        tbl_filter
            .allows
            .insert(6, ["Keep".to_string()].into_iter().collect());
        sh.tables.push(Table {
            name: "SideTable".into(),
            display: "SideTable".into(),
            range: (0, 6, 5, 7),
            columns: vec!["Tag".into(), "Val".into()],
            column_ids: vec![1, 2],
            filter: Some(Box::new(tbl_filter)),
            ..Default::default()
        });
        sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
    }
    sheetcore::formula::recalc_all(&mut wb);
    wb.dirty = false;
    let xlsx_path = env.path("adv_coexist.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&xlsx_path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Guest");
    guest.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest], "guest joins adv room", |p| {
        p[1].doc.collab.joined_doc
            && !p[1].doc.collab.in_snapshot
            && p[1].wb.sheet(0).hidden_rows.contains(&3)
    });

    // 1. Guest runs in-place Advanced Filter on A1:C6 with criteria E1:E2 (Region=East -> hides rows 2, 4).
    //    SideTable's TableFilter hides row 3! Union => rows {2, 3, 4} hidden; visible rows = 1 (100) & 5 (500) => SUBTOTAL = 600!
    let msg = guest
        .apply_adv_filter_dlg(&AdvFilterDlg {
            list_range: "A1:C6".into(),
            criteria_range: "E1:E2".into(),
            copy_to: String::new(),
            in_place: true,
            unique_only: false,
            msg: String::new(),
        })
        .expect("guest in-place Advanced Filter must succeed");
    assert!(msg.contains("3 / 5"), "unexpected adv filter msg: {msg}");
    poll_until(
        &mut [&mut host, &mut guest],
        "guest in-place Advanced Filter converges with TableFilter union + SUBTOTAL = 600",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                sh.ordinary_filter().is_none()
                    && sh.in_place_advanced_filter
                    && sh.hidden_rows.contains(&2)
                    && sh.hidden_rows.contains(&3)
                    && sh.hidden_rows.contains(&4)
                    && !sh.hidden_rows.contains(&1)
                    && !sh.hidden_rows.contains(&5)
                    && sh.hidden_rows_user.contains(&7)
                    && sh.filter_for_range((0, 6, 5, 7)).is_some_and(|f| f.has_any_active())
                    && sh.value(8, 1) == Value::Number(600.0)
                    && sh.value(9, 1) == Value::Number(600.0)
            })
        },
    );
    assert!(
        guest.host_receipt_covers_workbook(),
        "synced in-place Advanced Filter must remain covered for delegated save"
    );

    // 2. Guest clears in-place Advanced Filter (cursor outside SideTable) -> restores rows 2 & 4, keeps SideTable row 3 & manual row 7!
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    assert!(guest.clear_filter_criteria(), "{}", guest.status);
    // Visible rows in B2:B6: 1(100)+2(200)+4(400)+5(500) = 1200 (row 3 hidden by SideTable).
    poll_until(
        &mut [&mut host, &mut guest],
        "guest clear in-place Advanced Filter keeps SideTable row 3 & SUBTOTAL = 1200",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                !sh.hidden_rows.contains(&2)
                    && sh.hidden_rows.contains(&3)
                    && !sh.hidden_rows.contains(&4)
                    && sh.hidden_rows_user.contains(&7)
                    && sh.value(8, 1) == Value::Number(1200.0)
            })
        },
    );

    // 3. Guest Undo Clear -> re-hides {2, 3, 4} (SUBTOTAL = 600); Undo AdvFilter -> restores {3} (SUBTOTAL = 1200); Redo -> {2, 3, 4}.
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        "undo clear restores in-place Advanced Filter on both peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).hidden_rows.contains(&2)
                    && a.wb.sheet(0).hidden_rows.contains(&3)
                    && a.wb.sheet(0).hidden_rows.contains(&4)
                    && a.wb.sheet(0).value(8, 1) == Value::Number(600.0)
            })
        },
    );
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        "undo in-place Advanced Filter restores TableFilter-only hidden row 3",
        |p| {
            p.iter().all(|a| {
                !a.wb.sheet(0).hidden_rows.contains(&2)
                    && a.wb.sheet(0).hidden_rows.contains(&3)
                    && !a.wb.sheet(0).hidden_rows.contains(&4)
                    && a.wb.sheet(0).value(8, 1) == Value::Number(1200.0)
            })
        },
    );
    assert!(guest.apply_undo(true), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        "redo in-place Advanced Filter re-applies on both peers",
        |p| p.iter().all(|a| a.wb.sheet(0).value(8, 1) == Value::Number(600.0)),
    );

    // 4. Replacing an active in-place Advanced Filter with ordinary AutoFilter (`start_filter`),
    //    and Undoing restores the exact in-place Advanced Filter on BOTH peers (A1)!
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.start_filter();
    poll_until(
        &mut [&mut host, &mut guest],
        "guest start_filter replaces active in-place Advanced Filter on both peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().map(|f| f.range) == Some((0, 0, 5, 2))
                    && !a.wb.sheet(0).hidden_rows.contains(&2)
                    && a.wb.sheet(0).hidden_rows.contains(&3)
                    && !a.wb.sheet(0).hidden_rows.contains(&4)
                    && a.wb.sheet(0).value(8, 1) == Value::Number(1200.0)
            })
        },
    );
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        "undoing start_filter restores prior in-place Advanced Filter on both peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().is_none()
                    && a.wb.sheet(0).hidden_rows.contains(&2)
                    && a.wb.sheet(0).hidden_rows.contains(&3)
                    && a.wb.sheet(0).hidden_rows.contains(&4)
                    && a.wb.sheet(0).value(8, 1) == Value::Number(600.0)
            })
        },
    );

    // 5. Concurrent Host in-place Advanced Filter vs Guest stale `start_filter` (C2 CAS):
    //    First clear AdvFilter so both start with no AdvFilter & no ordinary filter.
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    assert!(guest.clear_filter_criteria(), "{}", guest.status);
    poll_until(
        &mut [&mut host, &mut guest],
        "clear AdvFilter before concurrent C2 CAS check",
        |p| p.iter().all(|a| !a.wb.has_in_place_advanced_filter(0)),
    );
    // Host runs in-place Advanced Filter while Guest concurrently runs `start_filter` (without delivery)!
    host.apply_adv_filter_dlg(&AdvFilterDlg {
        list_range: "A1:C6".into(),
        criteria_range: "E1:E2".into(),
        copy_to: String::new(),
        in_place: true,
        unique_only: false,
        msg: String::new(),
    })
    .unwrap();
    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.start_filter();
    poll_until(
        &mut [&mut host, &mut guest],
        "host in-place Advanced Filter wins CAS over concurrent guest start_filter",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().is_none()
                    && a.wb.sheet(0).hidden_rows.contains(&2)
                    && a.wb.sheet(0).hidden_rows.contains(&3)
                    && a.wb.sheet(0).hidden_rows.contains(&4)
                    && a.wb.sheet(0).value(8, 1) == Value::Number(600.0)
            }) && p[1].status.contains("已恢复主持人")
        },
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_sheet_filter_late_join_reconnect_failover_delegated_save_and_xlsx_roundtrip() {
    let env = crate::test_env::TestEnv::new("collab-sheet-filter-late-save");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xlsx_path = env.path("shared_filter.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &make_filter_workbook()).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&xlsx_path).expect("host lock card");
    let mut g1 = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Guest1");
    g1.join_lock(&info);
    poll_until(&mut [&mut host, &mut g1], "guest1 joins", |p| {
        p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot
    });

    // 1. Guest1 applies ordinary AutoFilter (filter by cell value "East" -> SUBTOTAL = 900).
    g1.sel = (1, 0);
    g1.sel_end = (1, 0);
    g1.filter_by_cell_value();
    poll_until(
        &mut [&mut host, &mut g1],
        "guest1 AutoFilter converges",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().is_some()
                    && a.wb.sheet(0).value(8, 1) == Value::Number(900.0)
            })
        },
    );
    assert!(
        g1.host_receipt_covers_workbook(),
        "guest1 synced ordinary AutoFilter must be covered for delegated save"
    );

    // 2. Late joiner (Guest2) joins -> converges exact filter, hidden_rows, manual hidden row, and SUBTOTAL = 900!
    let mut g2 = join_invite_guest(
        3,
        "LateGuest",
        &format!("127.0.0.1:{}", host.net.as_ref().unwrap().port),
        &info.secret,
        "shared_filter.xlsx",
    );
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "late joiner converges filter & SUBTOTAL = 900",
        |p| {
            p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
                && p[2].wb.sheet(0).ordinary_filter() == p[0].wb.sheet(0).ordinary_filter()
                && p[2].wb.sheet(0).hidden_rows == p[0].wb.sheet(0).hidden_rows
                && p[2].wb.sheet(0).hidden_rows_user.contains(&7)
                && p[2].wb.sheet(0).value(8, 1) == Value::Number(900.0)
        },
    );

    // 3. Delegated save: Guest1 requests host save -> host saves `.xlsx`, clears Guest1 dirty,
    //    and reloading `.xlsx` from disk preserves exact AutoFilter criteria & hidden_rows_user!
    g1.save(false);
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "delegated save completes and clears guest1 dirty",
        |p| !p[0].wb.dirty && !p[1].wb.dirty && p[1].doc.collab.delegated_save_pending.is_none(),
    );
    let mut reloaded = sheetcore::xlsx::load(&xlsx_path).unwrap();
    sheetcore::formula::recalc_all(&mut reloaded);
    let rsh = reloaded.sheet(0);
    assert_eq!(rsh.ordinary_filter(), host.wb.sheet(0).ordinary_filter());
    assert_eq!(rsh.hidden_rows, host.wb.sheet(0).hidden_rows);
    assert!(rsh.hidden_rows_user.contains(&7));
    assert_eq!(rsh.value(8, 1), Value::Number(900.0));

    // 4. Guest1 disconnects; Host disables filter & runs in-place Advanced Filter (unique only with criteria on Status="Closed" -> rows 2 & 5 = 700).
    //    Guest1 reconnects -> converges exact in-place Advanced Filter & SUBTOTAL = 700!
    g1.net.as_ref().unwrap().disconnect_socket_for_test();
    poll_until(&mut [&mut host, &mut g1, &mut g2], "guest1 room_lost", |p| {
        p[1].doc.collab.room_lost
    });
    host.sel = (0, 4);
    host.sel_end = (0, 4);
    host.begin_edit(Some("Status".into()));
    assert!(host.commit_edit(None));
    host.sel = (1, 4);
    host.sel_end = (1, 4);
    host.begin_edit(Some("Closed".into()));
    assert!(host.commit_edit(None));
    host.apply_adv_filter_dlg(&AdvFilterDlg {
        list_range: "A1:C6".into(),
        criteria_range: "E1:E2".into(),
        copy_to: String::new(),
        in_place: true,
        unique_only: false,
        msg: String::new(),
    })
    .unwrap();
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "guest1 reconnects and converges in-place Advanced Filter + SUBTOTAL = 700",
        |p| {
            !p[1].doc.collab.room_lost
                && p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p.iter().all(|a| {
                    a.wb.sheet(0).ordinary_filter().is_none()
                        && a.wb.sheet(0).hidden_rows.contains(&1)
                        && a.wb.sheet(0).hidden_rows.contains(&3)
                        && a.wb.sheet(0).hidden_rows.contains(&4)
                        && !a.wb.sheet(0).hidden_rows.contains(&2)
                        && !a.wb.sheet(0).hidden_rows.contains(&5)
                        && a.wb.sheet(0).hidden_rows_user.contains(&7)
                        && a.wb.sheet(0).value(8, 1) == Value::Number(700.0)
                })
        },
    );

    // Save in-place Advanced Filter to `.xlsx` and verify roundtrip!
    g1.save(false);
    poll_until(
        &mut [&mut host, &mut g1, &mut g2],
        "second delegated save for in-place Advanced Filter",
        |p| !p[0].wb.dirty && !p[1].wb.dirty && p[1].doc.collab.delegated_save_pending.is_none(),
    );
    let mut reloaded_adv = sheetcore::xlsx::load(&xlsx_path).unwrap();
    sheetcore::formula::recalc_all(&mut reloaded_adv);
    let rsh2 = reloaded_adv.sheet(0);
    assert!(rsh2.ordinary_filter().is_none());
    assert_eq!(rsh2.hidden_rows, host.wb.sheet(0).hidden_rows);
    assert!(rsh2.hidden_rows_user.contains(&7));
    assert_eq!(rsh2.value(8, 1), Value::Number(700.0));

    // 5. Clean-shutdown reopen from saved `.xlsx`: all peers leave cleanly, Guest1 starts a fresh
    //    host on the saved file, and Guest2 rejoins from disk and clears the in-place Advanced Filter.
    //    (True online `promote_to_host` failover with unsaved edits is verified separately by
    //    `m5p3d2_693_online_promote_to_host_failover_preserves_unsaved_filter_chart_hidden_rows_and_subtotal`.)
    host.leave_session();
    g2.leave_session();
    g1.leave_session();
    g1.start_host();
    let new_info = session_lock::read(&xlsx_path).expect("promoted host lock card");
    let mut g2_new = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Guest2Rejoined");
    g2_new.join_lock(&new_info);
    poll_until(
        &mut [&mut g1, &mut g2_new],
        "guest2 joins promoted host with in-place Advanced Filter intact",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[1].wb.sheet(0).hidden_rows == p[0].wb.sheet(0).hidden_rows
                && p[1].wb.sheet(0).value(8, 1) == Value::Number(700.0)
        },
    );
    g2_new.sel = (0, 0);
    g2_new.sel_end = (0, 0);
    assert!(g2_new.clear_filter_criteria(), "{}", g2_new.status);
    poll_until(
        &mut [&mut g1, &mut g2_new],
        "guest2 clears in-place Advanced Filter against promoted host -> SUBTOTAL = 1500",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).hidden_rows.is_empty()
                    && a.wb.sheet(0).hidden_rows_user.contains(&7)
                    && a.wb.sheet(0).value(8, 1) == Value::Number(1500.0)
            })
        },
    );

    g2_new.leave_session();
    g1.leave_session();
}

#[test]
fn collab_sheet_filter_gen6_gen5_interop_gates_live_edits_and_rejoin() {
    let env = crate::test_env::TestEnv::new("collab-sheet-filter-gen6-gen5");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xlsx_path = env.path("gen6_gen5.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &make_filter_workbook()).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Host6");
    host.start_host();
    let info = session_lock::read(&xlsx_path).expect("host lock card");
    let mut guest6 = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Guest6");
    guest6.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest6], "guest6 joins", |p| {
        p[1].doc.collab.joined_doc
            && !p[1].doc.collab.in_snapshot
            && p[0].net.as_ref().unwrap().supports_sheet_filter_sync()
    });

    let port = host.net.as_ref().unwrap().port;
    let pw = info.secret.clone();
    let handshake = move |site: u32, proto_gen: u16, table_filter_sync: bool| {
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
            "t": "Hello", "site": site, "name": format!("Gen{proto_gen}Peer{site}"), "doc": "gen6_gen5.xlsx",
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

    // 1. Even complete handshakes below `PROTOCOL_GEN_MIN_SUPPORTED` (including `min_gen - 1`)
    //    are outside the current `PROTOCOL_GEN_CURRENT / PROTOCOL_GEN_MIN_SUPPORTED` window.
    let min_gen = sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED;
    for generation in [4, 5, 6, 7, min_gen - 1] {
        let jh = std::thread::spawn({
            let f = handshake.clone();
            move || f(10, generation, true)
        });
        poll_until(&mut [&mut host, &mut guest6], "wait retired peer denial", |_| jh.is_finished());
        let (_, denied) = jh.join().unwrap();
        assert_eq!(denied["t"], "Denied", "{denied}");
        assert!(denied["reason"].as_str().unwrap_or("").contains("升级客户端"));
    }

    // 2. A regular `PROTOCOL_GEN_MIN_SUPPORTED` (N-1) member supports SheetFilter.
    //    A second N-1 peer without `table_filter_sync` gates SheetFilter without disabling CanvasObjects.
    let jh_full = std::thread::spawn({
        let f = handshake.clone();
        move || f(13, min_gen, true)
    });
    poll_until(&mut [&mut host, &mut guest6], "wait full N-1 peer join", |_| jh_full.is_finished());
    let (_min_gen_stream, full) = jh_full.join().unwrap();
    assert_eq!(full["t"], "Welcome", "{full}");
    assert!(host.net.as_ref().unwrap().supports_sheet_filter_sync());
    let jh = std::thread::spawn({
        let f = handshake.clone();
        move || f(11, min_gen, false)
    });
    poll_until(&mut [&mut host, &mut guest6], "wait limited N-1 peer join", |_| jh.is_finished());
    let (limited_stream, welcome) = jh.join().unwrap();
    assert_eq!(welcome["t"], "Welcome", "{welcome}");
    poll_until(
        &mut [&mut host, &mut guest6],
        "host gates SheetFilter while limited N-1 peer is online",
        |p| {
            let n = p[0].net.as_ref().unwrap();
            !n.supports_sheet_filter_sync() && n.supports_table_filters() && n.supports_canvas_object_tx()
        },
    );

    // Host local start_filter is blocked cleanly with upgrade message.
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.start_filter();
    assert!(host.wb.sheet(0).ordinary_filter().is_none());
    assert!(host.status.contains("升级"), "expected upgrade status on host: {}", host.status);

    // Guest6 start_filter sends request -> Host rejects and sends rollback correction.
    guest6.sel = (0, 0);
    guest6.sel_end = (0, 0);
    guest6.start_filter();
    poll_until(
        &mut [&mut host, &mut guest6],
        "guest6 sheet filter rolled back while limited N-1 peer is online",
        |p| p[1].wb.sheet(0).ordinary_filter().is_none() && p[1].status.contains("已恢复主持人"),
    );

    // 3. Limited N-1 peer leaves -> SheetFilter re-enables and Guest6 enables & filters cleanly!
    drop(limited_stream);
    poll_until(
        &mut [&mut host, &mut guest6],
        "host re-enables SheetFilter after limited N-1 peer leaves",
        |p| p[0].net.as_ref().unwrap().supports_sheet_filter_sync(),
    );
    guest6.sel = (1, 0);
    guest6.sel_end = (1, 0);
    guest6.filter_by_cell_value();
    poll_until(
        &mut [&mut host, &mut guest6],
        "guest6 filter_by_cell_value converges after limited N-1 peer leaves",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().is_some()
                    && a.wb.sheet(0).value(8, 1) == Value::Number(900.0)
            })
        },
    );

    // 4. Once the room has used SheetFilter, the limited N-1 peer must upgrade to rejoin.
    let jh_rejoin = std::thread::spawn(move || handshake(12, min_gen, false));
    poll_until(
        &mut [&mut host, &mut guest6],
        "wait limited N-1 rejoin denial",
        |_| jh_rejoin.is_finished(),
    );
    let (_, limited_denial) = jh_rejoin.join().unwrap();
    assert_eq!(limited_denial["t"], "Denied", "{limited_denial}");
    let reason = limited_denial["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("工作表筛选同步") && reason.contains("升级客户端"),
        "unexpected limited N-1 rejoin denial reason: {reason}"
    );

    guest6.leave_session();
    host.leave_session();
}

#[test]
fn m5p3d2_693_online_promote_to_host_failover_preserves_unsaved_filter_chart_hidden_rows_and_subtotal()
{
    let env = crate::test_env::TestEnv::new("m5p3d2-693-online-promote-failover");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xlsx_path = env.path("online_failover.xlsx");

    let mut seed_wb = make_filter_workbook();
    let mut summary = sheetcore::model::Sheet::new("Summary");
    summary.set(0, 0, cell_text("Dept"));
    summary.set(0, 1, cell_text("Cost"));
    for (idx, (dept, cost)) in [
        ("Ops", 100.0),
        ("Ops", 250.0),
        ("Sales", 400.0),
        ("Sales", 150.0),
    ]
    .into_iter()
    .enumerate()
    {
        let r = (idx + 1) as u32;
        summary.set(r, 0, cell_text(dept));
        summary.set(r, 1, cell_num(cost));
    }
    seed_wb.sheets.push(summary);
    sheetcore::formula::recalc_all(&mut seed_wb);
    seed_wb.dirty = false;
    sheetcore::xlsx::save_atomic(&xlsx_path, &seed_wb).unwrap();

    let ctx = egui::Context::default();
    let mut host = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "OrigHost");
    host.start_host();
    let info = session_lock::read(&xlsx_path).expect("initial host lock card");
    let orig_session = info.session.clone();

    let mut guest1 = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "SurvivorHost");
    guest1.join_lock(&info);
    let mut guest2 = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "SurvivorPeer");
    guest2.join_lock(&info);
    poll_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        "both surviving guests join initial room",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
        },
    );
    assert!(guest1.is_shared_client_source());
    assert!(guest2.is_shared_client_source());

    // 1. Unsaved ordinary AutoFilter on Sheet 0 ("East" -> SUBTOTAL(109, B2:B6) == 900).
    guest1.sheet_idx = 0;
    guest1.sel = (1, 0);
    guest1.sel_end = (1, 0);
    guest1.filter_by_cell_value();
    poll_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        "unsaved AutoFilter converges across all 3 peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).ordinary_filter().is_some()
                    && a.wb.sheet(0).value(8, 1) == Value::Number(900.0)
            })
        },
    );

    // 2. Unsaved Chart on Sheet 0.
    let chart = sheetcore::chart_engine::build_smart_chart(
        guest1.wb.sheet(0),
        &guest1.wb.sheet(0).name,
        (0, 0, 5, 1),
        "未保存营收图",
        sheetcore::charts::ChartKind::Column,
        false,
        Some(&guest1.wb.styles),
        guest1.wb.date_system,
    );
    let chart_patch = sheetcore::tx::CanvasObjectsPatch::prepare_charts(
        &guest1.wb,
        0,
        &[chart],
        &[],
        "插入未保存图表",
    )
    .expect("prepare chart patch");
    guest1
        .submit_canvas_objects_in_room(chart_patch)
        .expect("submit chart patch");
    poll_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        "unsaved chart converges across all 3 peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).charts.len() == 1
                    && a.wb.sheet(0).charts[0].title == "未保存营收图"
                    && !a.net.as_ref().unwrap().pending_structure()
            })
        },
    );

    // 3. Unsaved manually hidden row (row 6 in addition to pre-existing row 7) on Sheet 0.
    guest1.sheet_idx = 0;
    crate::structural_ops::set_rows_hidden_undoable(&mut *guest1, 6, 6, true);
    poll_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        "unsaved manual hidden row 6 converges across all 3 peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).hidden_rows_user.contains(&6)
                    && a.wb.sheet(0).hidden_rows_user.contains(&7)
            })
        },
    );

    // 4. Unsaved Subtotal outline edit on Sheet 1 ("Summary").
    host.execute_subtotal_intent(sheetcore::room_tx::SubtotalIntent::Apply {
        sheet: 1,
        region: (0, 0, 4, 1),
        key_col: 0,
        value_cols: vec![1],
        func: sheetcore::subtotal::SubFn::Sum,
        opts: sheetcore::subtotal::SubtotalOpts::default(),
    })
    .expect("submit subtotal intent");
    poll_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        "unsaved subtotal edit converges across all 3 peers",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(1).value(3, 1) == Value::Number(350.0)
                    && a.wb.sheet(1).value(6, 1) == Value::Number(550.0)
                    && a.wb.sheet(1).value(7, 1) == Value::Number(900.0)
                    && !a.net.as_ref().unwrap().pending_structure()
            })
        },
    );
    assert!(guest1.host_receipt_covers_workbook());
    assert!(guest2.host_receipt_covers_workbook());

    // Confirm none of the 4 edits were persisted to disk before the host disconnects.
    let pre_failover_disk = sheetcore::xlsx::load(&xlsx_path).unwrap();
    assert!(pre_failover_disk.sheet(0).ordinary_filter().is_none());
    assert!(pre_failover_disk.sheet(0).charts.is_empty());
    assert!(!pre_failover_disk.sheet(0).hidden_rows_user.contains(&6));
    assert_ne!(pre_failover_disk.sheet(1).value(7, 1), Value::Number(900.0));

    // 5. True online failover: original host disconnects abruptly WITHOUT saving.
    host.stop_host_heartbeat();
    host.net.take().expect("orig host net").shutdown();
    poll_until(
        &mut [&mut guest1, &mut guest2],
        "both surviving peers detect host loss",
        |p| p[0].doc.collab.room_lost && p[1].doc.collab.room_lost,
    );

    // Surviving peer guest1 promotes online via `promote_to_host()` without leaving or reloading.
    guest1.promote_to_host();
    let promote_deadline = Instant::now() + Duration::from_secs(10);
    while !guest1.net.as_ref().is_some_and(|n| n.hosting) {
        guest1.tick_session_monitor(&ctx);
        guest1.poll_net();
        assert!(
            Instant::now() < promote_deadline,
            "guest1 online promote_to_host did not complete: status={}",
            guest1.status
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    session_lock::flush_io_queue();
    session_lock::invalidate_read_cache(&xlsx_path);
    let promoted_session = guest1.net.as_ref().unwrap().session_id.clone();
    assert_ne!(
        promoted_session, orig_session,
        "promoted host must establish a new session id"
    );

    // Remaining surviving peer guest2 reconnects online to promoted host via failover discovery
    // without calling `leave_session()` or reloading from disk.
    guest2.doc.collab.auto_share = true;
    guest2.doc.collab.auto_tick = None;
    guest2.auto_discovery_tick();
    let rejoin_deadline = Instant::now() + Duration::from_secs(12);
    while !(guest2.doc.collab.joined_doc
        && !guest2.doc.collab.in_snapshot
        && !guest2.doc.collab.room_lost
        && guest2
            .net
            .as_ref()
            .is_some_and(|n| n.connected_room_id() == promoted_session))
    {
        guest1.poll_net();
        guest2.poll_net();
        if guest2.doc.collab.room_lost {
            session_lock::invalidate_read_cache(&xlsx_path);
            guest2.doc.collab.auto_tick = None;
            guest2.auto_discovery_tick();
        }
        assert!(
            Instant::now() < rejoin_deadline,
            "guest2 failed to reconnect to promoted host: g1_status={} g2_status={} lost={} joined={} snap={} room={:?}",
            guest1.status,
            guest2.status,
            guest2.doc.collab.room_lost,
            guest2.doc.collab.joined_doc,
            guest2.doc.collab.in_snapshot,
            guest2.net.as_ref().map(|n| n.connected_room_id()),
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Verify all 4 unsaved pre-failover states survived intact on BOTH promoted host and guest2.
    for (label, peer) in [("promoted_host", &guest1), ("reconnected_guest2", &guest2)] {
        let s0 = peer.wb.sheet(0);
        assert!(s0.ordinary_filter().is_some(), "{label}: filter lost after failover");
        assert_eq!(s0.value(8, 1), Value::Number(900.0), "{label}: SUBTOTAL mismatch");
        assert_eq!(s0.charts.len(), 1, "{label}: chart lost after failover");
        assert_eq!(s0.charts[0].title, "未保存营收图", "{label}: chart title mismatch");
        assert!(s0.hidden_rows_user.contains(&6), "{label}: manual hidden row 6 lost");
        assert!(s0.hidden_rows_user.contains(&7), "{label}: manual hidden row 7 lost");
        let s1 = peer.wb.sheet(1);
        assert_eq!(s1.value(3, 1), Value::Number(350.0), "{label}: Ops subtotal lost");
        assert_eq!(s1.value(6, 1), Value::Number(550.0), "{label}: Sales subtotal lost");
        assert_eq!(s1.value(7, 1), Value::Number(900.0), "{label}: Grand subtotal lost");
    }

    // 6. Post-failover live edit from guest2 + delegated save completes against promoted host!
    guest2.sheet_idx = 0;
    guest2.sel = (7, 1);
    guest2.sel_end = (7, 1);
    guest2.begin_edit(Some("post-failover-ok".into()));
    assert!(guest2.commit_edit(None), "{}", guest2.status);
    poll_until(
        &mut [&mut guest1, &mut guest2],
        "post-failover edit converges on promoted host",
        |p| {
            p.iter()
                .all(|a| a.wb.sheet(0).value(7, 1) == Value::Text("post-failover-ok".into()))
        },
    );
    assert!(guest2.host_receipt_covers_workbook());
    guest2.save(false);
    assert!(
        guest2.doc.collab.delegated_save_pending.is_some(),
        "guest2 must initiate delegated save to promoted host: status={}",
        guest2.status
    );
    poll_until(
        &mut [&mut guest1, &mut guest2],
        "delegated save against promoted host completes and clears dirty on both peers",
        |p| {
            !p[0].wb.dirty
                && p[0].tasks.saving.is_none()
                && !p[1].wb.dirty
                && p[1].doc.collab.delegated_save_pending.is_none()
        },
    );

    // 7. Reopen disk workbook and verify full parity with BOTH promoted host and guest2!
    let mut reopened = sheetcore::xlsx::load(&xlsx_path).expect("reopen after failover save");
    sheetcore::formula::recalc_all(&mut reopened);
    for (label, wb) in [
        ("promoted_host", &guest1.wb),
        ("reconnected_guest2", &guest2.wb),
    ] {
        assert_eq!(
            reopened.sheet(0).ordinary_filter(),
            wb.sheet(0).ordinary_filter(),
            "{label}: reopened filter mismatch"
        );
        assert_eq!(
            reopened.sheet(0).hidden_rows,
            wb.sheet(0).hidden_rows,
            "{label}: reopened filter hidden_rows mismatch"
        );
        assert_eq!(
            reopened.sheet(0).hidden_rows_user,
            wb.sheet(0).hidden_rows_user,
            "{label}: reopened hidden_rows_user mismatch"
        );
        assert_eq!(reopened.sheet(0).charts.len(), 1);
        assert_eq!(reopened.sheet(0).charts[0].title, "未保存营收图");
        assert_eq!(reopened.sheet(0).value(8, 1), Value::Number(900.0));
        assert_eq!(
            reopened.sheet(0).value(7, 1),
            Value::Text("post-failover-ok".into())
        );
        assert_eq!(reopened.sheet(1).value(3, 1), Value::Number(350.0));
        assert_eq!(reopened.sheet(1).value(6, 1), Value::Number(550.0));
        assert_eq!(reopened.sheet(1).value(7, 1), Value::Number(900.0));
        assert_eq!(
            reopened.sheet(1).formula_of(7, 1),
            wb.sheet(1).formula_of(7, 1),
            "{label}: reopened subtotal formula mismatch"
        );
    }

    guest2.leave_session();
    guest1.leave_session();
}

#[test]
fn collab_sheet_filter_hover_only_this_item_converges_and_undoes_across_peers() {
    let env = crate::test_env::TestEnv::new("collab-sheet-filter-hover-only");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xlsx_path = env.path("sales_only.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &make_filter_workbook()).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&xlsx_path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Guest");
    guest.join_lock(&info);
    poll_until(
        &mut [&mut host, &mut guest],
        "guest joins room",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[1].net.as_ref().unwrap().supports_sheet_filter_sync()
        },
    );

    guest.sel = (0, 0);
    guest.sel_end = (0, 0);
    guest.start_filter();
    poll_until(
        &mut [&mut host, &mut guest],
        "auto filter enabled on both peers",
        |p| p.iter().all(|a| a.wb.sheet(0).ordinary_filter().is_some()),
    );

    fn find_text_rect(
        shapes: &[egui::epaint::Shape],
        needle: &str,
        out: &mut Option<egui::Rect>,
    ) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Text(ts) => {
                    if ts.galley.job.text == needle && out.is_none() {
                        *out = Some(ts.visual_bounding_rect());
                    }
                }
                egui::epaint::Shape::Vec(inner) => find_text_rect(inner, needle, out),
                _ => {}
            }
        }
    }
    let locate = |out: &egui::FullOutput, needle: &str| -> Option<egui::Rect> {
        let mut found = None;
        for clipped in &out.shapes {
            find_text_rect(std::slice::from_ref(&clipped.shape), needle, &mut found);
            if found.is_some() {
                break;
            }
        }
        found
    };

    let popup_ctx = egui::Context::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
    let run = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
        popup_ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |c| app.filter_dialog(c),
        )
    };

    guest.dialogs.data.filter_popup = FilterPopup::open_for_range(
        guest.wb.sheet(0),
        &guest.wb.styles,
        guest.wb.date_system,
        guest.doc_gen,
        (0, 0, 5, 2),
        0,
        egui::pos2(80.0, 60.0),
        Some(popup_ctx.clone()),
    );
    let _ = run(&mut guest, vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))]);
    let out = run(&mut guest, vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))]);
    assert!(locate(&out, "仅筛选此项").is_none());
    let north_rect = locate(&out, "North").expect("North row");
    let out_hov = run(&mut guest, vec![egui::Event::PointerMoved(north_rect.center())]);
    let only_rect = locate(&out_hov, "仅筛选此项").expect("仅筛选此项 on North");
    let pos = only_rect.center();
    let _ = run(&mut guest, vec![egui::Event::PointerMoved(pos)]);
    let _ = run(
        &mut guest,
        vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    let _ = run(
        &mut guest,
        vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert!(guest.dialogs.data.filter_popup.is_none());

    // North is row 4 (Amount = 400). Both Host and Guest converge immediately!
    poll_until(
        &mut [&mut host, &mut guest],
        "guest hover 仅筛选此项 North converges on both peers",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                sh.hidden_rows.contains(&1)
                    && sh.hidden_rows.contains(&2)
                    && sh.hidden_rows.contains(&3)
                    && !sh.hidden_rows.contains(&4)
                    && sh.hidden_rows.contains(&5)
                    && sh.hidden_rows_user.contains(&7)
                    && sh.value(8, 1) == Value::Number(400.0)
            })
        },
    );

    // Guest undoes -> both peers converge back to unfiltered (SUBTOTAL = 1500).
    assert!(guest.apply_undo(false));
    poll_until(
        &mut [&mut host, &mut guest],
        "guest undo of 仅筛选此项 converges on both peers",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                sh.hidden_rows.is_empty()
                    && sh.hidden_rows_user.contains(&7)
                    && sh.value(8, 1) == Value::Number(1500.0)
            })
        },
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_sheet_filter_expanded_duplicates_user_hidden_and_color_clear_converge_and_undo() {
    let env = crate::test_env::TestEnv::new("collab-sheet-filter-dup-fix");
    let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xlsx_path = env.path("dup_collab.xlsx");
    let orange = [237, 125, 49];
    let mut wb = Workbook::new_blank();
    let orange_sid = wb.styles.intern(CellStyle {
        fill: Some(orange),
        ..Default::default()
    });
    {
        let sh = &mut wb.sheets[0];
        sh.name = "Receivable".into();
        sh.set(0, 0, cell_text("柜号"));
        sh.set(0, 1, cell_text("金额"));
        for (r, code, amt, colored) in [
            (1u32, "宝纺-BH849", 100.0, true),
            (2, "宝纺-BH849", 200.0, true),
            (3, "宝纺-BH910", 300.0, true), // single (also orange)
            (4, "三和-TH062", 400.0, false),
            (5, "三和-TH062", 500.0, false), // manually hidden in hidden_rows_user
        ] {
            sh.set(r, 0, cell_text(code));
            sh.set(r, 1, cell_num(amt));
            if colored {
                sh.set_style(r, 0, orange_sid);
            }
        }
        sh.hidden_rows_user.insert(5);
        sh.set(9, 0, cell_text("合计"));
        sh.set(9, 1, cell_formula("=SUBTOTAL(109,B2:B8)"));
        let mut f = Filter::new(0, 0, 5, 1);
        f.set_col_colors(0, vec![sheetcore::sort_filter::ColorFilter::Fill(Some(orange))]);
        sh.filter = Some(f);
    }
    let initial_hidden = wb.filtered_rows_for_sheet(0);
    wb.sheets[0].hidden_rows = initial_hidden;
    sheetcore::formula::recalc_all(&mut wb);
    sheetcore::xlsx::save_atomic(&xlsx_path, &wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Host");
    host.start_host();
    let info = session_lock::read(&xlsx_path).expect("host lock card");
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&xlsx_path).unwrap(), "Guest");
    guest.join_lock(&info);
    poll_until(
        &mut [&mut host, &mut guest],
        "host and guest join",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && p[1].net.as_ref().unwrap().supports_sheet_filter_sync()
        },
    );

    // Host appends two contiguous single rows (6 and 7) directly below filter.range.2 (5).
    for (r, code, amt) in [(6u32, "宝纺-BH911", "600"), (7, "宝纺-BH912", "700")] {
        host.sel = (r, 0);
        host.sel_end = (r, 0);
        host.begin_edit(Some(code.into()));
        assert!(host.commit_edit(None));
        host.sel = (r, 1);
        host.sel_end = (r, 1);
        host.begin_edit(Some(amt.into()));
        assert!(host.commit_edit(None));
    }
    poll_until(
        &mut [&mut host, &mut guest],
        "appended contiguous rows reach guest",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).value(6, 0) == Value::Text("宝纺-BH911".into())
                    && a.wb.sheet(0).value(7, 0) == Value::Text("宝纺-BH912".into())
            })
        },
    );

    fn find_text_rect(
        shapes: &[egui::epaint::Shape],
        needle: &str,
        out: &mut Option<egui::Rect>,
    ) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Text(ts) => {
                    if ts.galley.job.text == needle && out.is_none() {
                        *out = Some(ts.visual_bounding_rect());
                    }
                }
                egui::epaint::Shape::Vec(inner) => find_text_rect(inner, needle, out),
                _ => {}
            }
        }
    }
    let locate = |out: &egui::FullOutput, needle: &str| -> Option<egui::Rect> {
        let mut found = None;
        for clipped in &out.shapes {
            find_text_rect(std::slice::from_ref(&clipped.shape), needle, &mut found);
            if found.is_some() {
                break;
            }
        }
        found
    };
    let popup_ctx = egui::Context::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
    let run = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
        popup_ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |c| app.filter_dialog(c),
        )
    };
    let click = |app: &mut SheetApp, pos: egui::Pos2| {
        let _ = run(app, vec![egui::Event::PointerMoved(pos)]);
        let _ = run(
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        run(
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        )
    };

    // Guest opens FilterPopup -> sees expanded range (0..=7) and excludes hidden_rows_user row 5,
    // clicks 重复项 + 确定 -> clears stale color filter, expands filter.range, hides rows 3..=7!
    let range = guest.wb.sheet(0).ordinary_filter().unwrap().range;
    guest.dialogs.data.filter_popup = FilterPopup::open_for_range_in_workbook(
        &guest.wb,
        0,
        guest.doc_gen,
        range,
        0,
        egui::pos2(60.0, 60.0),
        Some(popup_ctx.clone()),
    );
    let _ = run(&mut guest, vec![]);
    let out = run(&mut guest, vec![]);
    let dup_rect = locate(&out, "重复项").expect("重复项 pill on guest");
    let out2 = click(&mut guest, dup_rect.center());
    let ok_rect = locate(&out2, "确定").expect("确定 button on guest");
    let _ = click(&mut guest, ok_rect.center());
    assert!(guest.dialogs.data.filter_popup.is_none());

    poll_until(
        &mut [&mut host, &mut guest],
        "expanded duplicates filter converges on host and guest",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                let Some(f) = sh.ordinary_filter() else { return false };
                f.range == (0, 0, 7, 1)
                    && f.color_filters.is_empty()
                    && f.multi_color_filters.is_empty()
                    && !sh.hidden_rows.contains(&1)
                    && !sh.hidden_rows.contains(&2)
                    && (3..=7).all(|r| sh.hidden_rows.contains(&r))
                    && sh.hidden_rows_user.contains(&5)
                    && sh.value(9, 1) == Value::Number(300.0)
            })
        },
    );

    // Guest undoes -> both peers roll back to original range (0,0,5,1) and orange color filter!
    assert!(guest.apply_undo(false));
    poll_until(
        &mut [&mut host, &mut guest],
        "guest undo restores original range and color filter on both peers",
        |p| {
            p.iter().all(|a| {
                let sh = a.wb.sheet(0);
                let Some(f) = sh.ordinary_filter() else { return false };
                f.range == (0, 0, 5, 1)
                    && f.col_colors(0) == vec![sheetcore::sort_filter::ColorFilter::Fill(Some(orange))]
                    && f.allows.is_empty()
                    && sh.hidden_rows_user.contains(&5)
            })
        },
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn gen14_ordinary_offline_filter_history_ends_at_host_start_and_room_redo_keeps_seconds() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::sort_filter::{DateClock, DateGroupItem};

    fn filter(app: &mut SheetApp, f: Filter) {
        let range = f.range;
        let dirty = app.wb.sheet(0).filter_dirty;
        let (before, hidden, _) = app.wb.apply_filter_for_range(0, range, Some(f)).unwrap();
        assert!(app.record_filter_undo_for_range(
            "Time filter", before, hidden, dirty, false, range), "{}", app.status);
    }
    fn at_expected_time(a: &SheetApp) -> bool {
        let sh = a.wb.sheet(0);
        sh.ordinary_filter().and_then(|f| f.date_groups.get(&2))
            .and_then(|v| v.first()).is_some_and(|g| g.clock == DateClock::Second(9, 0, 30))
            && !sh.hidden_rows.contains(&1)
            && (2..=5).all(|r| sh.hidden_rows.contains(&r))
            && sh.value(8, 1) == Value::Number(100.0)
    }
    let env = crate::test_env::TestEnv::new("m2-room-filter-time-host-start");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let file = env.path("time.xlsx");
    let mut wb = make_filter_workbook();
    let style = wb.styles.intern(CellStyle {
        format: "yyyy-mm-dd hh:mm:ss".into(), ..Default::default()
    });
    let sh = wb.fixture_sheet_mut(0);
    for (r, seconds) in [(1, 32430.0), (2, 32440.0), (3, 34200.0), (4, 54000.0), (5, 118830.0)] {
        sh.set(r, 2, cell_num(45292.0 + seconds / 86400.0));
        sh.set_style(r, 2, style);
    }
    sheetcore::xlsx::save_atomic(&file, &wb).unwrap();
    let mut host = make_app_with_wb(sheetcore::xlsx::load(&file).unwrap(), "TimeHost");
    let mut f = Filter::new(0, 0, 5, 2);
    f.date_groups.insert(2, vec![DateGroupItem {
        year: 2024, month: Some(1), day: Some(1), clock: DateClock::Second(9, 0, 30),
    }]);
    filter(&mut host, f.clone());
    assert!(at_expected_time(&host));
    assert!(host.apply_undo(false));
    assert!(host.undo.top_redo_id().is_some());
    assert!(host.wb.sheet(0).ordinary_filter().is_none());
    host.start_host();
    let info = session_lock::read(&file).expect("host lock card");
    assert!(host.net.as_ref().unwrap().supports_filter_time());
    assert!(host.undo.top_redo_id().is_none(), "do not carry an ordinary local step into a room");
    let wm = host.net.as_ref().unwrap().current_watermark_cursor().unwrap();
    assert!(!host.apply_undo(true));
    assert_eq!(host.net.as_ref().unwrap().current_watermark_cursor(), Some(wm));
    assert!(host.wb.sheet(0).ordinary_filter().is_none());

    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&file).unwrap(), "TimeGuest");
    guest.join_lock(&info);
    poll_until(&mut [&mut host, &mut guest], "both peers negotiated filter time", |p| {
        p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot
            && p.iter().all(|a| a.net.as_ref().is_some_and(|n| n.supports_filter_time()))
    });
    filter(&mut guest, f);
    poll_until(&mut [&mut host, &mut guest], "filter down to the second", |p| {
        p.iter().all(|a| at_expected_time(a))
    });
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_until(&mut [&mut host, &mut guest], "full day visible after undo", |p| {
        p.iter().all(|a| {
            let sh = a.wb.sheet(0);
            sh.ordinary_filter().is_none() && (1..=5).all(|r| !sh.hidden_rows.contains(&r))
                && sh.value(8, 1) == Value::Number(1500.0)
        })
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    poll_until(&mut [&mut host, &mut guest], "redo keeps second and subtotal", |p| {
        p.iter().all(|a| at_expected_time(a))
    });
}
