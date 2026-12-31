use crate::data_reorder::until;
use crate::test_env::TestEnv;
use crate::{ClearPart, HEAD_H, HEAD_W, SheetApp};
use eframe::egui;
use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
use sheetcore::cell_shift_patch::ConditionalPastePatch;
use sheetcore::pivot_engine::PivotTableModel;
use sheetcore::pivot_multi::{PivotLayout, PivotSpec2};
use sheetcore::protection::{ProtPerms, SheetProtection};
use sheetcore::richtext::RichRun;
use sheetcore::style::{Border, CellStyle};
use sheetcore::sync::{CellShiftPhase, Cursor, Peer};
use sheetcore::tx::RoomTxPatch;
use sheetcore::{Cell, CellRef, SheetVisibility, Value, Workbook};

pub(crate) fn collab_pair(env: &TestEnv, baseline: impl Fn(&mut Workbook)) -> (Box<SheetApp>, Box<SheetApp>) {
    let ctx = egui::Context::default();
    let mut host = SheetApp::new_with_context(&ctx, None);
    let mut guest = SheetApp::new_with_context(&ctx, None);
    host.wb.path = Some(env.path("host.xlsx"));
    guest.wb.path = Some(env.path("guest.xlsx"));
    baseline(&mut host.wb);
    let (net, port) = crate::net::host_for_test(1, "H", "doc", "edit-filter");
    let peer = Peer::new(1);
    net.seed_snapshot(
        &peer,
        &host.wb,
        Cursor {
            site: 1,
            name: "H".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.doc.collab.peer = Some(peer);
    host.net = Some(net);
    host.undo.set_site(1);
    guest.net = Some(
        crate::net::join(
            2,
            "G".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "edit-filter".into(),
        )
        .unwrap(),
    );
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.undo.set_site(2);
    until(&mut host, &mut guest, |_, g| {
        g.doc.collab.joined_doc && !g.doc.collab.in_snapshot
    });
    (host, guest)
}

fn text(s: &str) -> Cell {
    Cell {
        value: Value::text(s),
        formula: None,
    }
}

fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn formula(s: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(s.into()),
    }
}

fn run_grid_frame_mods(
    app: &mut SheetApp,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
    modifiers: egui::Modifiers,
) {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        modifiers,
        events,
        ..Default::default()
    };
    let _ = ctx.run(input, |ctx| {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
    });
}

fn run_grid_frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
    run_grid_frame_mods(app, ctx, events, egui::Modifiers::default());
}

fn click_pos_mods(
    app: &mut SheetApp,
    ctx: &egui::Context,
    pos: egui::Pos2,
    modifiers: egui::Modifiers,
) {
    run_grid_frame_mods(app, ctx, vec![egui::Event::PointerMoved(pos)], modifiers);
    run_grid_frame_mods(
        app,
        ctx,
        vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers,
        }],
        modifiers,
    );
    run_grid_frame_mods(
        app,
        ctx,
        vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers,
        }],
        modifiers,
    );
}

fn click_pos(app: &mut SheetApp, ctx: &egui::Context, pos: egui::Pos2) {
    click_pos_mods(app, ctx, pos, egui::Modifiers::default());
}

fn drag_pos(app: &mut SheetApp, ctx: &egui::Context, from: egui::Pos2, to: egui::Pos2) {
    let m = egui::Modifiers::default();
    run_grid_frame(
        app,
        ctx,
        vec![
            egui::Event::PointerMoved(from),
            egui::Event::PointerButton {
                pos: from,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: m,
            },
        ],
    );
    let mid = egui::pos2((from.x + to.x) * 0.5, (from.y + to.y) * 0.5);
    run_grid_frame(app, ctx, vec![egui::Event::PointerMoved(mid)]);
    run_grid_frame(app, ctx, vec![egui::Event::PointerMoved(to)]);
    run_grid_frame(
        app,
        ctx,
        vec![egui::Event::PointerButton {
            pos: to,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: m,
        }],
    );
}

// ============================================================================
// #3: Border drag-move / Ctrl+drag copy / Shift+drag shift-insert with merges
// ============================================================================

#[test]
fn drag_move_merges_rejects_partial_slices_and_moves_contained_merges_with_undo_and_collab() {
    let env = TestEnv::new("edit-filter-3-drag-move-merges");
    let (mut host, mut guest) = collab_pair(&env, |wb| {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, num(10.0));
        sh.merges.push((0, 0, 1, 1)); // A1:B2
        sh.set(0, 2, num(20.0));
        sh.merges.push((0, 2, 1, 3)); // C1:D2
        sh.set(0, 4, formula("=A1*2"));
        sheetcore::formula::recalc_all(wb);
    });
    assert_eq!(host.wb.sheet(0).value(0, 4), Value::Number(20.0));

    // (a) Source partially slicing merge A1:B2 (selecting A1:A2) must be rejected cleanly.
    host.sel = (0, 0);
    host.sel_end = (1, 0);
    assert!(!host.move_selection_with_history(3, 0, true));
    assert!(
        host.status.contains("合并"),
        "expected merge rejection status, got: {}",
        host.status
    );
    assert_eq!(host.wb.sheet(0).merges, vec![(0, 0, 1, 1), (0, 2, 1, 3)]);
    assert_eq!(host.undo.depth(), (0, 0));

    // (b) Single-anchor selection A1 dragged onto B1:C2 partially slices dest merge C1:D2 -> rejected.
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    assert!(!host.move_selection_with_history(0, 1, true));
    assert!(
        host.status.contains("合并"),
        "expected dest merge slice rejection, got: {}",
        host.status
    );
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(10.0));
    assert_eq!(host.wb.sheet(0).value(0, 2), Value::Number(20.0));
    assert_eq!(host.wb.sheet(0).merges, vec![(0, 0, 1, 1), (0, 2, 1, 3)]);
    assert_eq!(host.undo.depth(), (0, 0));

    // (c) Single-anchor drag of A1:B2 down by 1 row (overlapping own source merge -> A2:B3):
    // must atomically move merge + value + rewrite =A1*2 -> =A2*2 across Host & Guest.
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    assert!(
        host.move_selection_with_history(1, 0, true),
        "overlapping self-merge drag-move should succeed: {}",
        host.status
    );
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|app| {
            let sh = app.wb.sheet(0);
            sh.value(0, 0) == Value::Empty
                && sh.value(1, 0) == Value::Number(10.0)
                && sh.merges.contains(&(1, 0, 2, 1))
                && !sh.merges.contains(&(0, 0, 1, 1))
                && sh.formula_of(0, 4) == Some("=A2*2")
                && sh.value(0, 4) == Value::Number(20.0)
        })
    });

    // Undo restores A1:B2 and =A1*2 on both peers; Redo restores A2:B3 and =A2*2.
    assert!(host.apply_undo(false), "undo failed: {}", host.status);
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|app| {
            let sh = app.wb.sheet(0);
            sh.value(0, 0) == Value::Number(10.0)
                && sh.value(1, 0) == Value::Empty
                && sh.merges.contains(&(0, 0, 1, 1))
                && !sh.merges.contains(&(1, 0, 2, 1))
                && sh.formula_of(0, 4) == Some("=A1*2")
        })
    });
    assert!(host.apply_undo(true), "redo failed: {}", host.status);
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|app| {
            let sh = app.wb.sheet(0);
            sh.value(1, 0) == Value::Number(10.0)
                && sh.merges.contains(&(1, 0, 2, 1))
                && sh.formula_of(0, 4) == Some("=A2*2")
        })
    });

    // (d) Moving A2:B3 completely over existing merge C1:D2 replaces C1:D2 cleanly with zero duplicates.
    host.sel = (1, 0);
    host.sel_end = (2, 1);
    assert!(
        host.move_selection_with_history(-1, 2, true),
        "overwrite contained dest merge should succeed: {}",
        host.status
    );
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|app| {
            let sh = app.wb.sheet(0);
            sh.merges == vec![(0, 2, 1, 3)]
                && sh.value(0, 2) == Value::Number(10.0)
                && sh.value(1, 0) == Value::Empty
        })
    });
}

#[test]
fn drag_copy_and_shift_insert_merges_enforce_guards_and_transfer_atomically() {
    let _env = TestEnv::new("edit-filter-3-copy-shift-merges");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let bold_sid = app.wb.styles.intern(CellStyle {
        bold: true,
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("SRC"));
        sh.set_style(0, 0, bold_sid);
        sh.merges.push((0, 0, 1, 1)); // A1:B2
        sh.set(3, 0, text("OLD_DEST"));
        sh.merges.push((3, 0, 4, 1)); // A4:B5
        sh.set(0, 3, text("SIDE"));
        sh.merges.push((0, 3, 1, 4)); // D1:E2
    }

    // 1) Ctrl+drag copy: partial source slice rejected
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.copy_selection_by(5, 0);
    assert!(app.status.contains("合并"), "got: {}", app.status);
    assert_eq!(app.undo.depth(), (0, 0));

    // 2) Ctrl+drag copy: destination overlapping own source merge A1:B2 -> A2:B3 rejected
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.copy_selection_by(1, 0);
    assert!(app.status.contains("合并"), "got: {}", app.status);
    assert_eq!(app.undo.depth(), (0, 0));

    // 3) Ctrl+drag copy: destination partially slicing A4:B5 (landing on A3:B4) rejected
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.copy_selection_by(2, 0);
    assert!(app.status.contains("合并"), "got: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::text("OLD_DEST"));
    assert_eq!(app.undo.depth(), (0, 0));

    // 4) Ctrl+drag copy: full copy onto contained dest merge A4:B5 succeeds atomically + Undo/Redo
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.copy_selection_by(3, 0);
    assert_eq!(app.undo.depth(), (1, 0), "copy status: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("SRC"));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::text("SRC"));
    assert_eq!(app.wb.sheet(0).style_of(3, 0), bold_sid);
    assert!(app.wb.sheet(0).merges.contains(&(0, 0, 1, 1)));
    assert!(app.wb.sheet(0).merges.contains(&(3, 0, 4, 1)));
    assert_eq!(
        app.wb.sheet(0).merges.iter().filter(|&&m| m == (3, 0, 4, 1)).count(),
        1,
        "dest merge must not be duplicated"
    );
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::text("OLD_DEST"));
    assert!(app.wb.sheet(0).merges.contains(&(3, 0, 4, 1)));
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::text("SRC"));

    // 5) Shift+drag shift-insert: partial source slice rejected
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.shift_insert_by(2, 0);
    assert!(app.status.contains("合并"), "got: {}", app.status);

    // 6) Shift+drag shift-insert: insertion boundary slicing existing merge A4:B5 (rows 3..=4) at row 4 rejected
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.status.clear();
    app.shift_insert_by(4, 0); // nr1 = 4 slices A4:B5 (3..=4)
    assert!(app.status.contains("合并"), "expected slice rejection, got: {}", app.status);
    assert!(app.wb.sheet(0).merges.contains(&(0, 0, 1, 1)));
    assert!(app.wb.sheet(0).merges.contains(&(3, 0, 4, 1)));

    // Moving A1:B2 down to A6:B7 (nr1 = 5, below A4:B5) succeeds cleanly and moves merge atomically!
    let depth_before = app.undo.depth();
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.wb.sheet_mut(0).set(2, 0, text("MID"));
    app.shift_insert_by(5, 0); // target rows 5..=6, completely below A4:B5
    assert_eq!(app.undo.depth().0, depth_before.0 + 1, "shift status: {}", app.status);
    assert!(app.wb.sheet(0).merges.contains(&(5, 0, 6, 1)));
    assert!(!app.wb.sheet(0).merges.contains(&(0, 0, 1, 1)));
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::text("SRC"));
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).merges.contains(&(0, 0, 1, 1)));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("SRC"));
}

// ============================================================================
// #13: Border drag-move / copy / shift-insert reject filter hidden_rows
// ============================================================================

#[test]
fn drag_move_copy_shift_insert_reject_filter_hidden_rows_without_residue() {
    let _env = TestEnv::new("edit-filter-13-drag-hidden-rows");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("Header"));
        sh.set(1, 0, text("V1"));
        sh.set(2, 0, text("HIDDEN_SENTINEL"));
        sh.set(3, 0, text("V3"));
        sh.set(4, 0, text("V4"));
        sh.set(5, 0, text("V5"));
        sh.hidden_rows.insert(2);
    }

    // (a) Source spans hidden row 2 -> all three operations must reject with zero mutation
    for op in 0..3 {
        app.sel = (1, 0);
        app.sel_end = (3, 0);
        app.status.clear();
        match op {
            0 => {
                assert!(!app.move_selection_with_history(0, 2, true));
            }
            1 => app.copy_selection_by(0, 2),
            _ => app.shift_insert_by(0, 2),
        }
        assert!(
            app.status.contains("隐藏") || app.status.contains("筛选"),
            "op={op} expected hidden-row rejection status, got: {}",
            app.status
        );
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("HIDDEN_SENTINEL"));
        assert_eq!(app.wb.sheet(0).value(2, 2), Value::Empty);
        assert_eq!(app.undo.depth(), (0, 0));
    }

    // (b) Visible source A5:A6 targeting hidden row 2 (dr = -3 -> A2:A3) -> all three reject
    for op in 0..3 {
        app.sel = (4, 0);
        app.sel_end = (5, 0);
        app.status.clear();
        match op {
            0 => {
                assert!(!app.move_selection_with_history(-3, 0, true));
            }
            1 => app.copy_selection_by(-3, 0),
            _ => app.shift_insert_by(-3, 0),
        }
        assert!(
            app.status.contains("隐藏") || app.status.contains("筛选"),
            "op={op} expected dest hidden-row rejection status, got: {}",
            app.status
        );
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("HIDDEN_SENTINEL"));
        assert_eq!(app.wb.sheet(0).value(4, 0), Value::text("V4"));
        assert_eq!(app.undo.depth(), (0, 0));
    }

    // (c) Contiguous visible source & destination (A5:A6 -> B5:B6) succeeds cleanly
    app.sel = (4, 0);
    app.sel_end = (5, 0);
    app.copy_selection_by(0, 1);
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::text("V4"));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::text("V5"));
    assert_eq!(app.undo.depth(), (1, 0));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Empty);

    app.sel = (4, 0);
    app.sel_end = (5, 0);
    assert!(app.move_selection_with_history(0, 1, true));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::text("V4"));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("HIDDEN_SENTINEL"));
}

// ============================================================================
// #5: Inward fill-handle drag-to-clear respects filter, pivot, CSE, rich, lock
// ============================================================================

#[test]
fn inward_fill_handle_clear_respects_filter_pivot_cse_rich_and_selection_shrink() {
    let _env = TestEnv::new("edit-filter-5-inward-fill-clear");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("KEEP_0"));
        sh.set(1, 0, text("KEEP_1"));
        sh.set(2, 0, text("HIDDEN_KEEP"));
        sh.hidden_rows.insert(2);
        sh.set(3, 0, text("RICH_TAIL"));
        sh.rich.insert(
            (3, 0),
            vec![RichRun {
                bold: true,
                ..RichRun::plain("RICH_TAIL")
            }],
        );
        sh.set(4, 0, text("TAIL_4"));
    }

    // 1) Real headless RawInput inward fill-handle drag from A5 up to A2:
    // preserves filter-hidden row 2, clears visible rows 3 & 4 + rich runs, shrinks selection to A1:A2.
    app.sel = (0, 0);
    app.sel_end = (4, 0);
    run_grid_frame(&mut app, &ctx, Vec::new());
    let (cols, rows) = app.view_axes();
    let handle_pt = egui::pos2(
        HEAD_W + cols.pos(0) + cols.size(0),
        HEAD_H + rows.pos(4) + rows.size(4),
    );
    let drag_inward_to = egui::pos2(
        HEAD_W + cols.pos(0) + cols.size(0) * 0.5,
        HEAD_H + rows.pos(1) + rows.size(1) * 0.5,
    );
    drag_pos(&mut app, &ctx, handle_pt, drag_inward_to);

    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("KEEP_0"));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("KEEP_1"));
    assert_eq!(
        app.wb.sheet(0).value(2, 0),
        Value::text("HIDDEN_KEEP"),
        "filter-hidden row must NOT be cleared by inward fill drag"
    );
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Empty);
    assert!(
        !app.wb.sheet(0).rich.contains_key(&(3, 0)),
        "rich runs on cleared cell must be removed"
    );
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Empty);
    assert_eq!(app.sel_rect(), (0, 0, 1, 0), "selection should shrink on commit success");

    // Undo restores cleared cells AND rich text runs cleanly.
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::text("RICH_TAIL"));
    assert!(app.wb.sheet(0).rich.contains_key(&(3, 0)));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::text("TAIL_4"));

    // 2) CSE array guard: partial CSE slice in clear tail must reject without clearing
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 1, num(1.0));
        sh.set(1, 1, formula("=10"));
        sh.set(2, 1, formula("=10"));
        sh.arrays.push((CellRef::new(1, 1), (1, 1, 2, 1)));
    }
    assert!(
        !app.clear_fill_drag_tail_rect((2, 1, 2, 1)),
        "partial CSE array slice must be rejected"
    );
    assert_eq!(app.wb.sheet(0).formula_of(2, 1), Some("=10"));

    // 3) Pivot guard: clear tail overlapping pivot table must reject
    {
        let sid0 = app.wb.sheet(0).identity;
        let mut pt = PivotTableModel::new(
            "PT_FILL".into(),
            app.wb.sheet(0).name.clone(),
            Some(sid0),
            0,
            (2, 2),
            PivotSpec2 {
                source: (0, 6, 2, 7),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: PivotLayout::default(),
            },
        );
        pt.rect = (2, 2, 4, 3);
        app.wb.pivots.push(pt);
        app.wb.sheet_mut(0).set(2, 2, text("PIVOT_VAL"));
    }
    assert!(
        !app.clear_fill_drag_tail_rect((2, 2, 3, 2)),
        "pivot overlap must reject inward clear"
    );
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::text("PIVOT_VAL"));

    // 4) Protected sheet locked tail: make target row 2 visible (clear earlier filter-hidden state),
    //    clear stale pivot status, verify protected inward RawInput drag rejects with protection status
    //    and zero mutation, AND verify unprotected control with exact same drag DOES clear E2:E3.
    {
        let sh = app.wb.sheet_mut(0);
        sh.hidden_rows.remove(&2);
        sh.set(0, 4, text("E1"));
        sh.set(1, 4, text("E2"));
        sh.set(2, 4, text("E3_LOCKED"));
        sh.protection = Some(SheetProtection {
            sheet: true,
            ..Default::default()
        });
    }
    app.status.clear();
    let undo_before_prot = app.undo.depth();
    app.sel = (0, 4);
    app.sel_end = (2, 4);
    run_grid_frame(&mut app, &ctx, Vec::new());
    let (cols, rows) = app.view_axes();
    assert!(
        !app.wb.sheet(0).hidden_rows.contains(&2) && rows.size(2) > 0.0,
        "target locked row 2 must be visible before inward drag"
    );
    let locked_handle = egui::pos2(
        HEAD_W + cols.pos(4) + cols.size(4),
        HEAD_H + rows.pos(2) + rows.size(2),
    );
    let locked_target = egui::pos2(
        HEAD_W + cols.pos(4) + cols.size(4) * 0.5,
        HEAD_H + rows.pos(0) + rows.size(0) * 0.5,
    );
    drag_pos(&mut app, &ctx, locked_handle, locked_target);
    assert_eq!(app.wb.sheet(0).value(0, 4), Value::text("E1"));
    assert_eq!(app.wb.sheet(0).value(1, 4), Value::text("E2"));
    assert_eq!(app.wb.sheet(0).value(2, 4), Value::text("E3_LOCKED"));
    assert_eq!(
        app.undo.depth(),
        undo_before_prot,
        "rejected protected inward clear must not push undo history"
    );
    assert_eq!(
        app.sel_rect(),
        (0, 4, 2, 4),
        "selection must NOT shrink when inward clear commit fails"
    );
    assert!(
        app.status.contains("保护") || app.status.contains("锁定"),
        "protected inward drag must report protection rejection, got: {}",
        app.status
    );
    assert!(
        !app.status.contains("透视表"),
        "status must not retain stale pivot message: {}",
        app.status
    );

    // Unprotected control: the exact same inward RawInput drag MUST clear E2:E3 and shrink selection.
    app.wb.sheet_mut(0).protection = None;
    app.status.clear();
    app.sel = (0, 4);
    app.sel_end = (2, 4);
    run_grid_frame(&mut app, &ctx, Vec::new());
    let (cols_u, rows_u) = app.view_axes();
    let unlocked_handle = egui::pos2(
        HEAD_W + cols_u.pos(4) + cols_u.size(4),
        HEAD_H + rows_u.pos(2) + rows_u.size(2),
    );
    let unlocked_target = egui::pos2(
        HEAD_W + cols_u.pos(4) + cols_u.size(4) * 0.5,
        HEAD_H + rows_u.pos(0) + rows_u.size(0) * 0.5,
    );
    drag_pos(&mut app, &ctx, unlocked_handle, unlocked_target);
    assert_eq!(app.wb.sheet(0).value(0, 4), Value::text("E1"));
    assert_eq!(
        app.wb.sheet(0).value(1, 4),
        Value::Empty,
        "unprotected inward drag control must clear E2"
    );
    assert_eq!(
        app.wb.sheet(0).value(2, 4),
        Value::Empty,
        "unprotected inward drag control must clear E3"
    );
    assert_eq!(
        app.sel_rect(),
        (0, 4, 0, 4),
        "unprotected inward drag control must shrink selection to E1"
    );
    assert_eq!(
        app.undo.depth().0,
        undo_before_prot.0 + 1,
        "unprotected inward drag control must record one undo step"
    );
}

// ============================================================================
// #9: Format Painter (headers, autoscroll clamp, atomic undo, filter, extra_sel, wrap)
// ============================================================================

#[test]
fn format_painter_headers_and_autoscroll_release_via_raw_input() {
    let _env = TestEnv::new("edit-filter-9-painter-headers-autoscroll");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let src_sid = app.wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([255, 224, 130]),
        ..Default::default()
    });
    app.wb.sheet_mut(0).set_style(0, 0, src_sid);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clipboard.painter_double = true;
    app.ribbon_action("FormatPainter", &ctx);
    run_grid_frame(&mut app, &ctx, Vec::new());

    let (cols, rows) = app.view_axes();

    // (a1) Click Column C header -> paints whole column C once (no double apply)
    let col_c_hdr = egui::pos2(HEAD_W + cols.pos(2) + cols.size(2) * 0.5, HEAD_H * 0.5);
    click_pos(&mut app, &ctx, col_c_hdr);
    assert_eq!(app.undo.depth(), (1, 0), "col header click status: {}", app.status);
    assert_eq!(app.wb.sheet(0).style_of(0, 2), src_sid);
    assert_eq!(app.wb.sheet(0).style_of(5, 2), src_sid);
    assert!(app.clipboard.format_painter.is_some());

    // (a1b) Ctrl+click already-selected Column C header (deselect!) must NOT apply format painter
    let ctrl_mod = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let col_d_hdr = egui::pos2(HEAD_W + cols.pos(3) + cols.size(3) * 0.5, HEAD_H * 0.5);
    click_pos_mods(&mut app, &ctx, col_d_hdr, ctrl_mod);
    assert_eq!(app.undo.depth(), (2, 0), "Ctrl+add col D header should paint once: {}", app.status);
    assert_eq!(app.wb.sheet(0).style_of(0, 3), src_sid);
    // Clear style on col D cell (6,3) so if Ctrl-deselect of col C falsely triggered painter on remaining col D it would be caught!
    let alt_sid = app.wb.styles.intern(CellStyle {
        italic: true,
        ..Default::default()
    });
    app.wb.sheet_mut(0).set_style(6, 3, alt_sid);
    click_pos_mods(&mut app, &ctx, col_c_hdr, ctrl_mod);
    assert_eq!(
        app.undo.depth(),
        (2, 0),
        "Ctrl+deselect of already-selected col header must NOT apply format painter: {}",
        app.status
    );
    assert_eq!(
        app.wb.sheet(0).style_of(6, 3),
        alt_sid,
        "Ctrl+deselect col header must not repaint remaining selected column"
    );

    // (a2) Drag across Row headers 4..=5 (rows 3..=4) and release -> paints once on release
    let row_3_hdr = egui::pos2(HEAD_W * 0.5, HEAD_H + rows.pos(3) + rows.size(3) * 0.5);
    let row_4_hdr = egui::pos2(HEAD_W * 0.5, HEAD_H + rows.pos(4) + rows.size(4) * 0.5);
    drag_pos(&mut app, &ctx, row_3_hdr, row_4_hdr);
    assert_eq!(app.undo.depth(), (3, 0), "row header drag status: {}", app.status);
    assert_eq!(app.wb.sheet(0).style_of(3, 1), src_sid);
    assert_eq!(app.wb.sheet(0).style_of(4, 4), src_sid);
    assert_eq!(app.wb.sheet(0).style_of(5, 1), 0);
    assert!(app.clipboard.format_painter.is_some());

    // (a2b) Ctrl+click already-selected Row 4 (index 3) header (deselect) must NOT apply format painter
    app.wb.sheet_mut(0).set_style(4, 6, alt_sid);
    click_pos_mods(&mut app, &ctx, row_3_hdr, ctrl_mod);
    assert_eq!(
        app.undo.depth(),
        (3, 0),
        "Ctrl+deselect of already-selected row header must NOT apply format painter: {}",
        app.status
    );
    assert_eq!(
        app.wb.sheet(0).style_of(4, 6),
        alt_sid,
        "Ctrl+deselect row header must not repaint remaining selected row"
    );

    // (a3) Click Select-All corner -> paints entire sheet once
    let corner = egui::pos2(HEAD_W * 0.5, HEAD_H * 0.5);
    click_pos(&mut app, &ctx, corner);
    assert_eq!(app.undo.depth(), (4, 0), "corner click status: {}", app.status);
    assert_eq!(app.wb.sheet(0).style_of(20, 10), src_sid);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).style_of(20, 10), 0);

    // (b) Single-shot format painter autoscroll / out-of-clip release clamps to grid_clip
    app.clipboard.format_painter = None;
    app.clipboard.painter_double = false;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.ribbon_action("FormatPainter", &ctx);
    let start = egui::pos2(
        HEAD_W + cols.pos(4) + cols.size(4) * 0.5,
        HEAD_H + rows.pos(6) + rows.size(6) * 0.5,
    );
    let outside = egui::pos2(860.0, 640.0);
    drag_pos(&mut app, &ctx, start, outside);
    assert_eq!(app.undo.depth(), (4, 0), "clamped autoscroll release should commit");
    assert_eq!(app.wb.sheet(0).style_of(6, 4), src_sid);
    assert_eq!(app.wb.sheet(0).style_of(8, 6), src_sid);
    assert!(
        app.clipboard.format_painter.is_none(),
        "single-shot format painter must turn off after commit"
    );
}

#[test]
fn format_painter_select_all_with_filter_hidden_row_and_no_column_styles() {
    let _env = TestEnv::new("edit-filter-painter-select-all-hidden-row");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let src_sid = app.wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([210, 235, 255]),
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..4 {
            sh.set(r, 0, text("DATA"));
        }
        sh.set_style(0, 0, src_sid);
        sh.hidden_rows.insert(2);
        assert!(sh.col_styles.is_empty());
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.ribbon_action("FormatPainter", &ctx);
    app.sel = (0, 0);
    app.sel_end = (1_048_575, 16_383);
    app.apply_format_painter();

    let styles = |app: &SheetApp| [0, 1, 2, 3].map(|r| app.wb.sheet(0).style_of(r, 0));
    assert_eq!(styles(&app), [src_sid, src_sid, 0, src_sid], "status={}", app.status);
    assert_eq!(app.undo.depth(), (1, 0));
    assert!(app.apply_undo(false));
    assert_eq!(styles(&app), [src_sid, 0, 0, 0]);
}

#[test]
fn format_painter_atomic_undo_filter_extra_sel_and_wrap_row_height() {
    let env = TestEnv::new("edit-filter-9-painter-atomic-filter-wrap");
    let ctx = egui::Context::default();
    let setup_wb = |wb: &mut Workbook| {
        let wrap_sid = wb.styles.intern(CellStyle {
            bold: true,
            wrap: true,
            fill: Some([210, 235, 255]),
            ..Default::default()
        });
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, text("SRC"));
        sh.set_style(0, 0, wrap_sid);
        sh.cf.dxfs.push(Dxf {
            fill: Some([255, 200, 200]),
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 0, 0)],
            rules: vec![CfRule {
                kind: CfKind::Blanks {
                    blank: false,
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        let long_text = "Line one of wrapped content that definitely exceeds column width\nLine two\nLine three";
        sh.set(3, 1, text(long_text));
        sh.set(4, 1, text("HIDDEN_ROW_MUST_STAY_UNSTYLED"));
        sh.set(5, 1, text(long_text));
        sh.set(3, 2, text("EXTRA_VISIBLE_TOP"));
        sh.set(4, 2, text("EXTRA_HIDDEN_MID"));
        sh.set(5, 2, text("EXTRA_VISIBLE_BOT"));
        sh.hidden_rows.insert(4);
    };

    // 1) Offline check: single atomic undo (style + CF + wrap row height), filter-hidden skipped, extra_sel painted
    let mut app = SheetApp::new_with_context(&ctx, None);
    setup_wb(&mut app.wb);
    let src_sid = app.wb.sheet(0).style_of(0, 0);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.ribbon_action("FormatPainter", &ctx);

    app.sel = (3, 1);
    app.sel_end = (5, 1);
    app.doc.view.extra_sel = vec![(3, 2, 5, 2)];
    app.apply_format_painter();

    assert_eq!(
        app.undo.depth(),
        (1, 0),
        "style + CF + wrap height must be a single atomic undo entry; status={}",
        app.status
    );
    // Visible cells in both primary selection & extra_sel are painted; filter-hidden row 4 untouched
    assert_eq!(app.wb.sheet(0).style_of(3, 1), src_sid);
    assert_eq!(app.wb.sheet(0).style_of(5, 1), src_sid);
    assert_eq!(app.wb.sheet(0).style_of(3, 2), src_sid);
    assert_eq!(app.wb.sheet(0).style_of(5, 2), src_sid);
    assert_eq!(app.wb.sheet(0).style_of(4, 1), 0, "filter-hidden row in primary sel must stay untouched");
    assert_eq!(app.wb.sheet(0).style_of(4, 2), 0, "filter-hidden row in extra_sel must stay untouched");
    // CF painted onto visible target cells without covering hidden row 4
    let painted_cf_ranges: Vec<(u32, u32, u32, u32)> = app
        .wb
        .sheet(0)
        .cf
        .blocks
        .iter()
        .flat_map(|b| b.ranges.iter().copied())
        .collect();
    assert!(
        painted_cf_ranges.iter().any(|&(r1, c1, r2, c2)| r1 <= 3 && 3 <= r2 && c1 <= 1 && 1 <= c2),
        "CF must apply to primary visible row 3: {painted_cf_ranges:?}"
    );
    assert!(
        painted_cf_ranges.iter().any(|&(r1, c1, r2, c2)| r1 <= 5 && 5 <= r2 && c1 <= 2 && 2 <= c2),
        "CF must apply to extra_sel visible row 5: {painted_cf_ranges:?}"
    );
    assert!(
        !painted_cf_ranges.iter().any(|&(r1, c1, r2, c2)| r1 <= 4 && 4 <= r2 && c1 <= 1 && 1 <= c2),
        "CF must NOT cover filter-hidden row 4: {painted_cf_ranges:?}"
    );
    // Wrap row auto-height increased on visible wrapped rows 3 and 5
    let default_rh = app.wb.sheet(0).rows.size(100);
    let rh3 = app.wb.sheet(0).rows.size(3);
    let rh5 = app.wb.sheet(0).rows.size(5);
    assert!(rh3 > default_rh, "wrap row 3 height should expand automatically, got {rh3} (default {default_rh})");
    assert!(rh5 > default_rh, "wrap row 5 height should expand automatically, got {rh5} (default {default_rh})");

    // Single Undo reverts style, CF, AND wrap row height atomically!
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).style_of(3, 1), 0);
    assert_eq!(app.wb.sheet(0).style_of(5, 2), 0);
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 1);
    assert_eq!(app.wb.sheet(0).cf.blocks[0].ranges, vec![(0, 0, 0, 0)]);
    assert!((app.wb.sheet(0).rows.size(3) - default_rh).abs() < 0.5);

    // 2) TCP Collab check: style + CF format painter with a prior unrelated undo entry and pre-wrapped
    // target row must preserve pending room status, must NOT mutate row heights or pollute the prior
    // undo entry before Host confirms, and must converge cleanly across Host + Guest + Undo.
    let (mut host, mut guest) = collab_pair(&env, |wb| {
        setup_wb(wb);
        // Pre-mark row 5 as wrapped at default height so a buggy premature sync_wrap_rows_after_style_edit
        // against reverted `original` would mutate row 5 height and attach RowResize to the prior undo entry!
        let pre_wrap = wb.styles.intern(CellStyle {
            wrap: true,
            ..Default::default()
        });
        wb.sheet_mut(0).set_style(5, 1, pre_wrap);
    });
    let collab_default_rh = host.wb.sheet(0).rows.size(100);
    // Create an unrelated prior undo entry at F1 (0, 5)
    host.sel = (0, 5);
    host.sel_end = (0, 5);
    host.begin_edit(Some("PRIOR_EDIT".into()));
    assert!(host.commit_edit(None));
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(0, 5) == Value::text("PRIOR_EDIT")
            && g.wb.sheet(0).value(0, 5) == Value::text("PRIOR_EDIT")
    });
    assert_eq!(host.undo.depth(), (1, 0));

    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.ribbon_action("FormatPainter", &ctx);
    host.sel = (3, 1);
    host.sel_end = (5, 1);
    host.apply_format_painter();
    // Immediately after async room submit (before Host confirms):
    assert!(
        host.clipboard.format_painter.is_none(),
        "single-shot format painter should clear on room submit"
    );
    assert!(
        host.status.contains("等待") || host.status.contains("排队"),
        "pending room confirmation status must be preserved, got: {}",
        host.status
    );
    assert_eq!(host.undo.depth(), (1, 0), "undo depth must wait for room confirmation");
    assert!(
        (host.wb.sheet(0).rows.size(5) - collab_default_rh).abs() < 0.5,
        "must NOT run sync_wrap_rows_after_style_edit against reverted original before room confirmation (got {})",
        host.wb.sheet(0).rows.size(5)
    );
    assert!(
        (guest.wb.sheet(0).rows.size(5) - collab_default_rh).abs() < 0.5,
        "must NOT leak premature row-height Meta broadcast to Guest"
    );

    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            let sh = a.wb.sheet(0);
            a.wb.styles.get(sh.style_of(3, 1)).wrap
                && a.wb.styles.get(sh.style_of(5, 1)).bold
                && sh.style_of(4, 1) == 0
                && sh.cf.blocks.iter().any(|b| b.ranges.iter().any(|&(r1, c1, r2, c2)| r1 <= 3 && 3 <= r2 && c1 <= 1 && 1 <= c2))
        })
    });
    assert!(host.apply_undo(false), "collab painter undo failed: {}", host.status);
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            let sh = a.wb.sheet(0);
            !a.wb.styles.get(sh.style_of(3, 1)).wrap
                && !a.wb.styles.get(sh.style_of(5, 1)).bold
                && sh.cf.blocks.len() == 1
                && sh.cf.blocks[0].ranges == vec![(0, 0, 0, 0)]
                && sh.value(0, 5) == Value::text("PRIOR_EDIT")
        })
    });
    // Undoing the prior edit reverts F1 cleanly without any leaked RowResize side effects
    assert!(host.apply_undo(false), "prior edit undo failed: {}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(0, 5) == Value::Empty
            && g.wb.sheet(0).value(0, 5) == Value::Empty
            && (h.wb.sheet(0).rows.size(5) - collab_default_rh).abs() < 0.5
            && (g.wb.sheet(0).rows.size(5) - collab_default_rh).abs() < 0.5
    });
}

// ============================================================================
// #14: All 5 merge/unmerge commands respect sh.hidden_rows
// ============================================================================

#[test]
fn all_five_merge_commands_respect_filter_hidden_rows() {
    let _env = TestEnv::new("edit-filter-14-merge-hidden-rows");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(1, 0, text("A"));
        sh.set(1, 1, text("B1"));
        sh.set(2, 0, text("HIDDEN_A"));
        sh.set(2, 1, text("HIDDEN_B"));
        sh.set(3, 0, text("A"));
        sh.set(4, 0, text("A"));
        sh.hidden_rows.insert(2);
    }

    // 1) toggle_merge(true) across hidden row 2 -> rejected
    app.sel = (1, 0);
    app.sel_end = (3, 0);
    app.toggle_merge(true);
    assert!(app.status.contains("隐藏") || app.status.contains("筛选"), "got: {}", app.status);
    assert!(app.wb.sheet(0).merges.is_empty());
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("HIDDEN_A"));

    // 2) merge_contents across hidden row 2 -> rejected
    app.sel = (1, 0);
    app.sel_end = (3, 0);
    app.merge_contents();
    assert!(app.status.contains("隐藏") || app.status.contains("筛选"), "got: {}", app.status);
    assert!(app.wb.sheet(0).merges.is_empty());
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("HIDDEN_A"));

    // 3) merge_across over A2:B4 -> merges ONLY visible rows 1 and 3, never hidden row 2
    app.wb.sheet_mut(0).remove(1, 1); // avoid confirmation modal first
    app.sel = (1, 0);
    app.sel_end = (3, 1);
    app.merge_across();
    assert!(app.wb.sheet(0).merges.contains(&(1, 0, 1, 1)));
    assert!(app.wb.sheet(0).merges.contains(&(3, 0, 3, 1)));
    assert!(!app.wb.sheet(0).merges.contains(&(2, 0, 2, 1)), "hidden row 2 must not be merged");
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("HIDDEN_A"));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::text("HIDDEN_B"));

    // 4) toggle_merge(false) & unmerge_and_fill: preserve hidden-row merge & cross-hidden merge
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(2, 3, text("HID_MERGE"));
        sh.merges.push((2, 3, 2, 4)); // fully hidden row 2
        sh.set(1, 5, text("CROSS_MERGE"));
        sh.merges.push((1, 5, 3, 5)); // spans hidden row 2
    }
    app.sel = (1, 0);
    app.sel_end = (3, 5);
    app.toggle_merge(false);
    // Visible merges (1,0,1,1) & (3,0,3,1) unmerged; hidden & cross-hidden preserved!
    assert!(!app.wb.sheet(0).merges.contains(&(1, 0, 1, 1)));
    assert!(!app.wb.sheet(0).merges.contains(&(3, 0, 3, 1)));
    assert!(app.wb.sheet(0).merges.contains(&(2, 3, 2, 4)), "hidden-row merge must survive unmerge");
    assert!(app.wb.sheet(0).merges.contains(&(1, 5, 3, 5)), "cross-hidden merge must survive unmerge");

    // Re-add visible merge (1,0,1,1) and test unmerge_and_fill
    app.wb.sheet_mut(0).merges.push((1, 0, 1, 1));
    app.sel = (1, 0);
    app.sel_end = (3, 5);
    app.unmerge_and_fill();
    assert!(!app.wb.sheet(0).merges.contains(&(1, 0, 1, 1)));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::text("A"));
    assert!(app.wb.sheet(0).merges.contains(&(2, 3, 2, 4)));
    assert!(app.wb.sheet(0).merges.contains(&(1, 5, 3, 5)));
    assert_eq!(app.wb.sheet(0).value(2, 5), Value::Empty, "hidden interior of cross-hidden merge must not be written");

    // 5) merge_same_cells over A2:A5 (r=1 "A", r=2 hidden "A", r=3 "A", r=4 "A"):
    // must NOT merge across hidden row 2; only visible band r=3..=4 merges!
    app.wb.sheet_mut(0).set(2, 0, text("A"));
    app.sel = (1, 0);
    app.sel_end = (4, 0);
    app.merge_same_cells();
    assert!(app.wb.sheet(0).merges.contains(&(3, 0, 4, 0)));
    assert!(
        !app.wb.sheet(0).merges.iter().any(|&(r1, c1, r2, _)| c1 == 0 && r1 <= 2 && 2 <= r2),
        "merge_same_cells must never include or span hidden row 2: {:?}",
        app.wb.sheet(0).merges
    );
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("A"));
    assert!(app.apply_undo(false));
    assert!(!app.wb.sheet(0).merges.contains(&(3, 0, 4, 0)));
}

// ============================================================================
// #18: Filter-hidden cursor blocks begin_edit_at and auto_func_wps
// ============================================================================

#[test]
fn filter_hidden_cursor_blocks_begin_edit_and_auto_func_without_mutation() {
    let _env = TestEnv::new("edit-filter-18-hidden-cursor-guards");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, num(10.0));
        sh.set(1, 0, num(20.0));
        sh.set(2, 0, text("HIDDEN_DATA"));
        sh.hidden_rows.insert(2);
    }

    // (a) F2 & direct typing on hidden cursor row 2 must be blocked
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    app.begin_edit(None);
    assert!(app.editing.is_none(), "F2 on hidden row must not enter edit mode");
    assert!(app.status.contains("隐藏") || app.status.contains("筛选"), "got: {}", app.status);

    app.status.clear();
    app.begin_edit(Some("OVERWRITE".into()));
    assert!(app.editing.is_none(), "typing on hidden row must not enter edit mode");
    assert!(app.status.contains("隐藏") || app.status.contains("筛选"), "got: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("HIDDEN_DATA"));

    // (b) Single-cell auto_func_wps on hidden row 2 must be blocked
    app.status.clear();
    app.auto_func_wps("SUM");
    assert!(app.status.contains("隐藏") || app.status.contains("筛选"), "got: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("HIDDEN_DATA"));
    assert_eq!(app.undo.depth(), (0, 0));

    // (c) Single-row multi-col blank selection on hidden row 2 must be blocked
    app.sel = (2, 1);
    app.sel_end = (2, 3);
    app.status.clear();
    app.auto_func_wps("SUM");
    assert!(app.status.contains("隐藏") || app.status.contains("筛选"), "got: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Empty);
    assert_eq!(app.undo.depth(), (0, 0));

    // (d) Multi-row selection where all rows are hidden must be blocked
    app.wb.sheet_mut(0).hidden_rows.insert(3);
    app.sel = (2, 0);
    app.sel_end = (3, 0);
    app.status.clear();
    app.auto_func_wps("SUM");
    assert!(app.status.contains("隐藏") || app.status.contains("筛选"), "got: {}", app.status);
    assert_eq!(app.undo.depth(), (0, 0));

    // (e) Visible row 4 works normally for both begin_edit and auto_func_wps
    app.sel = (4, 0);
    app.sel_end = (4, 0);
    app.begin_edit(Some("42".into()));
    assert!(app.editing.is_some());
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(42.0));

    app.sel = (5, 0);
    app.sel_end = (5, 0);
    app.auto_func_wps("SUM");
    assert!(
        app.editing.is_some(),
        "single-cell auto_func on visible row should open formula preview edit mode: {}",
        app.status
    );
    assert!(app.commit_edit(None));
    assert!(
        app.wb.sheet(0).formula_of(5, 0).is_some(),
        "committed auto_func on visible row should write formula"
    );
}

// ============================================================================
// #21: Locked check after filter, visible outer borders, grouped sheet isolation
// ============================================================================

#[test]
fn style_filter_locked_check_visible_outer_borders_and_grouped_sheet_filter_isolation() {
    let _env = TestEnv::new("edit-filter-21-style-filter-grouped");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // --- #21a: Hidden locked row does NOT block formatting unlocked visible rows ---
    let unlocked_sid = app.wb.styles.intern(CellStyle {
        locked: false,
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set_style(0, 0, unlocked_sid);
        // Row 1 stays locked (default style 0) and is hidden by filter!
        sh.hidden_rows.insert(1);
        sh.set_style(2, 0, unlocked_sid);
        let mut prot = SheetProtection {
            sheet: true,
            ..Default::default()
        };
        prot.perms.format_cells = true;
        sh.protection = Some(prot);
    }
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    assert!(
        app.apply_style_xy(|st, _, _| st.bold = true),
        "apply_style_xy must ignore filter-hidden locked row: {}",
        app.status
    );
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
    assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(1, 0)).bold);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(2, 0)).bold);

    let edge = Border {
        style: 1,
        color: [0, 0, 0],
    };
    assert!(
        app.apply_style_rect_edges(|st, [l, r, t, b]| {
            if l { st.border[2] = edge; }
            if r { st.border[1] = edge; }
            if t { st.border[0] = edge; }
            if b { st.border[3] = edge; }
        }),
        "apply_style_rect_edges must ignore filter-hidden locked row: {}",
        app.status
    );

    // --- #21b: Outer top/bottom borders use FIRST/LAST visible row inside rect ---
    let mut app_b = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app_b.wb.sheet_mut(0);
        sh.hidden_rows.insert(0);
        sh.hidden_rows.insert(4);
    }
    app_b.sel = (0, 0);
    app_b.sel_end = (4, 1);
    assert!(app_b.apply_style_rect_edges(|st, [l, r, t, b]| {
        if l { st.border[2] = edge; }
        if r { st.border[1] = edge; }
        if t { st.border[0] = edge; }
        if b { st.border[3] = edge; }
    }));
    // Hidden outer rows 0 & 4 untouched
    assert_eq!(app_b.wb.sheet(0).style_of(0, 0), 0);
    assert_eq!(app_b.wb.sheet(0).style_of(4, 0), 0);
    // First visible row 1 gets TOP border; last visible row 3 gets BOTTOM border; row 2 gets neither
    assert_eq!(app_b.wb.styles.get(app_b.wb.sheet(0).style_of(1, 0)).border[0], edge);
    assert_eq!(app_b.wb.styles.get(app_b.wb.sheet(0).style_of(1, 0)).border[3], Border::default());
    assert_eq!(app_b.wb.styles.get(app_b.wb.sheet(0).style_of(2, 0)).border[0], Border::default());
    assert_eq!(app_b.wb.styles.get(app_b.wb.sheet(0).style_of(2, 0)).border[3], Border::default());
    assert_eq!(app_b.wb.styles.get(app_b.wb.sheet(0).style_of(3, 0)).border[3], edge);
    assert_eq!(app_b.wb.styles.get(app_b.wb.sheet(0).style_of(3, 1)).border[1], edge);

    // Also verify large CoW path (> COW_BATCH_THRESHOLD) uses first/last visible outer edges
    let mut app_cow = SheetApp::new_with_context(&ctx, None);
    let cow_last = sheetcore::undo::COW_BATCH_THRESHOLD as u32 + 50;
    {
        let sh = app_cow.wb.sheet_mut(0);
        sh.hidden_rows.insert(0);
        sh.hidden_rows.insert(cow_last);
    }
    app_cow.sel = (0, 0);
    app_cow.sel_end = (cow_last, 1);
    assert!(app_cow.apply_style_rect_edges(|st, [l, r, t, b]| {
        if l { st.border[2] = edge; }
        if r { st.border[1] = edge; }
        if t { st.border[0] = edge; }
        if b { st.border[3] = edge; }
    }));
    assert_eq!(app_cow.wb.sheet(0).style_of(0, 0), 0);
    assert_eq!(app_cow.wb.sheet(0).style_of(cow_last, 0), 0);
    assert_eq!(app_cow.wb.styles.get(app_cow.wb.sheet(0).style_of(1, 0)).border[0], edge);
    assert_eq!(app_cow.wb.styles.get(app_cow.wb.sheet(0).style_of(cow_last - 1, 0)).border[3], edge);

    // --- #21c: Grouped sheets compute filter visibility independently and skip hidden tabs ---
    let mut app_g = SheetApp::new_with_context(&ctx, None);
    app_g.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    app_g.wb.sheets.push(sheetcore::Sheet::new("HiddenTab"));
    app_g.wb.sheets[2].set_visibility(SheetVisibility::Hidden);
    for si in 0..3 {
        for r in 0..4 {
            app_g.wb.sheet_mut(si).set(r, 0, text(&format!("S{si}R{r}")));
        }
    }
    app_g.wb.sheet_mut(0).hidden_rows.insert(1); // Sheet1 hides row 1
    app_g.wb.sheet_mut(1).hidden_rows.insert(2); // Sheet2 hides row 2 (DIFFERENT from Sheet1!)
    app_g.sheet_idx = 0;
    app_g.interaction.selected_sheets = [0, 1, 2].into_iter().collect();
    app_g.sel = (0, 0);
    app_g.sel_end = (3, 0);

    // Grouped apply_style_xy
    assert!(app_g.apply_style_xy(|st, _, _| st.italic = true));
    // Sheet1: rows 0, 2, 3 italic; row 1 NOT italic
    assert!(app_g.wb.styles.get(app_g.wb.sheet(0).style_of(0, 0)).italic);
    assert!(!app_g.wb.styles.get(app_g.wb.sheet(0).style_of(1, 0)).italic);
    assert!(app_g.wb.styles.get(app_g.wb.sheet(0).style_of(2, 0)).italic);
    assert!(app_g.wb.styles.get(app_g.wb.sheet(0).style_of(3, 0)).italic);
    // Sheet2: rows 0, 1, 3 italic; row 2 NOT italic!
    assert!(app_g.wb.styles.get(app_g.wb.sheet(1).style_of(0, 0)).italic);
    assert!(app_g.wb.styles.get(app_g.wb.sheet(1).style_of(1, 0)).italic);
    assert!(!app_g.wb.styles.get(app_g.wb.sheet(1).style_of(2, 0)).italic);
    assert!(app_g.wb.styles.get(app_g.wb.sheet(1).style_of(3, 0)).italic);
    // Sheet3 (Hidden tab): skipped completely!
    for r in 0..4 {
        assert_eq!(app_g.wb.sheet(2).style_of(r, 0), 0, "hidden sheet must be skipped");
    }

    // Grouped clear_rects(Contents)
    app_g.clear_rects(ClearPart::Contents);
    // Sheet1 keeps hidden row 1, clears 0, 2, 3
    assert_eq!(app_g.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app_g.wb.sheet(0).value(1, 0), Value::text("S0R1"));
    assert_eq!(app_g.wb.sheet(0).value(2, 0), Value::Empty);
    // Sheet2 keeps hidden row 2, clears 0, 1, 3
    assert_eq!(app_g.wb.sheet(1).value(0, 0), Value::Empty);
    assert_eq!(app_g.wb.sheet(1).value(1, 0), Value::Empty);
    assert_eq!(app_g.wb.sheet(1).value(2, 0), Value::text("S1R2"));
    assert_eq!(app_g.wb.sheet(1).value(3, 0), Value::Empty);
    // Sheet3 (Hidden tab): ALL cells preserved!
    for r in 0..4 {
        assert_eq!(app_g.wb.sheet(2).value(r, 0), Value::text(format!("S2R{r}")));
    }

    // Undo restores cleared values on Sheet1 and Sheet2
    assert!(app_g.apply_undo(false));
    assert_eq!(app_g.wb.sheet(0).value(0, 0), Value::text("S0R0"));
    assert_eq!(app_g.wb.sheet(1).value(1, 0), Value::text("S1R1"));

    // Active sheet hides ALL selected rows (0..=2) while grouped Sheet2 still has visible rows (0, 1):
    // apply_style (which runs through apply_style_cached) must still format Sheet2's visible rows!
    let mut app_all_hid = SheetApp::new_with_context(&ctx, None);
    app_all_hid.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    for r in 0..=2 {
        app_all_hid.wb.sheet_mut(0).hidden_rows.insert(r);
    }
    app_all_hid.wb.sheet_mut(1).hidden_rows.insert(2);
    app_all_hid.sheet_idx = 0;
    app_all_hid.interaction.selected_sheets = [0, 1].into_iter().collect();
    app_all_hid.sel = (0, 0);
    app_all_hid.sel_end = (2, 0);
    app_all_hid.apply_style(|st| st.bold = true);
    for r in 0..=2 {
        assert!(
            !app_all_hid.wb.styles.get(app_all_hid.wb.sheet(0).style_of(r, 0)).bold,
            "active sheet hidden row {r} must stay unbold"
        );
    }
    assert!(
        app_all_hid.wb.styles.get(app_all_hid.wb.sheet(1).style_of(0, 0)).bold,
        "grouped Sheet2 visible row 0 must be bolded even when active sheet hides all selected rows"
    );
    assert!(
        app_all_hid.wb.styles.get(app_all_hid.wb.sheet(1).style_of(1, 0)).bold,
        "grouped Sheet2 visible row 1 must be bolded"
    );
    assert!(
        !app_all_hid.wb.styles.get(app_all_hid.wb.sheet(1).style_of(2, 0)).bold,
        "grouped Sheet2 hidden row 2 must stay unbold"
    );
}

// ============================================================================
// #27: Rich-text & BIFF8 BiffText preservation in trim + clear_formats + flash_fill
// ============================================================================

#[test]
fn trim_selected_cells_preserves_rich_and_biff_text_and_clear_formats_strips_them() {
    let env = TestEnv::new("edit-filter-27-rich-biff-trim-clear");
    let ctx = egui::Context::default();

    // Build a real BIFF8 .xls workbook containing rich-formatted cells with leading/trailing spaces
    // and BIFF8 double-underline (ulsDouble = 2) on a custom run font so reload attaches genuine BiffText.
    let xls_path = env.path("biff_rich.xls");
    {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, text("  Hello World  "));
        sh.rich.insert(
            (0, 0),
            vec![
                RichRun::plain("  "),
                RichRun {
                    bold: true,
                    ..RichRun::plain("Hello")
                },
                RichRun::plain(" "),
                RichRun {
                    italic: true,
                    underline: true,
                    font: Some("BiffDblFont".into()),
                    ..RichRun::plain("World  ")
                },
            ],
        );
        sh.set(1, 0, text("  SubTag  "));
        sh.rich.insert(
            (1, 0),
            vec![
                RichRun::plain("  "),
                RichRun {
                    bold: true,
                    underline: true,
                    font: Some("BiffDblFont".into()),
                    ..RichRun::plain("SubTag")
                },
                RichRun::plain("  "),
            ],
        );
        sh.set(2, 0, text("bob"));
        sh.rich.insert(
            (2, 0),
            vec![
                RichRun {
                    bold: true,
                    underline: true,
                    font: Some("BiffDblFont".into()),
                    ..RichRun::plain("bob")
                },
            ],
        );
        sheetcore::xls_write::write(&xls_path, &wb).expect("write biff8 .xls fixture");
        // Patch the BIFF8 FONT record for "BiffDblFont" in-place: underline byte 1 -> 2 (ulsDouble).
        let mut raw = std::fs::read(&xls_path).expect("read .xls bytes");
        let needle: Vec<u8> = "BiffDblFont"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut patched = 0usize;
        for pos in 0..raw.len().saturating_sub(needle.len() + 20) {
            if raw[pos] == 0x31 && raw[pos + 1] == 0x00 {
                let rlen = u16::from_le_bytes([raw[pos + 2], raw[pos + 3]]) as usize;
                let end = pos + 4 + rlen;
                if rlen >= 16
                    && end <= raw.len()
                    && raw[pos + 4 + 10] == 1
                    && raw[pos + 4 + 16..end]
                        .windows(needle.len())
                        .any(|w| w == needle)
                {
                    raw[pos + 4 + 10] = 2; // ulsDouble
                    patched += 1;
                }
            }
        }
        assert!(patched >= 1, "must patch at least one BIFF8 FONT record to ulsDouble");
        std::fs::write(&xls_path, &raw).expect("write patched .xls bytes");
    }
    let loaded_xls = sheetcore::xlsx::load(&xls_path).expect("reload biff8 .xls fixture");

    // --- #27a: Ribbon trim_selected_cells preserves rich runs & BIFF8 BiffText ---
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb = loaded_xls.clone();
    let had_biff_a1 = app.wb.sheet(0).has_source_character_data(0, 0);
    assert!(
        had_biff_a1,
        "BIFF8 .xls rich cell must carry BiffText source character data"
    );
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.ribbon_action("TrimSpaces", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("Hello World"));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("SubTag"));
    let runs_a1 = app.wb.sheet(0).rich.get(&(0, 0)).expect("A1 rich runs must survive trim");
    assert_eq!(runs_a1.iter().map(|r| r.text.as_str()).collect::<String>(), "Hello World");
    assert!(runs_a1.iter().any(|r| r.bold && r.text == "Hello"));
    assert!(runs_a1.iter().any(|r| r.italic && r.text == "World"));
    if had_biff_a1 {
        assert!(
            app.wb.sheet(0).has_source_character_data(0, 0),
            "BIFF8 BiffText source character data must survive Ribbon trim_selected_cells"
        );
    }
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("  Hello World  "));
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("Hello World"));

    // --- #27c: clear_formats strips BOTH sh.rich AND BIFF8 BiffText while preserving plain text ---
    let styled_sid = app.wb.styles.intern(CellStyle {
        fill: Some([230, 240, 255]),
        ..Default::default()
    });
    app.wb.sheet_mut(0).set_style(0, 0, styled_sid);
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clear_formats();

    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("Hello World"), "plain text must be kept");
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("SubTag"), "plain text must be kept");
    assert_eq!(app.wb.sheet(0).style_of(0, 0), 0, "cell style must be cleared");
    assert!(!app.wb.sheet(0).rich.contains_key(&(0, 0)), "A1 rich runs must be cleared");
    assert!(!app.wb.sheet(0).rich.contains_key(&(1, 0)), "A2 rich runs must be cleared");
    assert!(
        !app.wb.sheet(0).has_source_character_data(0, 0),
        "A1 BIFF8 BiffText must be cleared by clear_formats"
    );
    assert!(
        !app.wb.sheet(0).has_source_character_data(1, 0),
        "A2 BIFF8 BiffText must be cleared by clear_formats"
    );

    // Undo restores rich runs, BIFF8 BiffText, and cell style; Redo strips them again
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).style_of(0, 0), styled_sid);
    assert!(app.wb.sheet(0).rich.contains_key(&(0, 0)));
    if had_biff_a1 {
        assert!(app.wb.sheet(0).has_source_character_data(0, 0));
    }
    assert!(app.apply_undo(true));
    assert!(!app.wb.sheet(0).rich.contains_key(&(0, 0)));
    assert!(!app.wb.sheet(0).has_source_character_data(0, 0));

    // Large CoW path (> COW_BATCH_THRESHOLD) clear_formats also strips sh.rich keeping plain text
    let mut app_cow = SheetApp::new_with_context(&ctx, None);
    let cow_last = sheetcore::undo::COW_BATCH_THRESHOLD as u32 + 50;
    {
        let sh = app_cow.wb.sheet_mut(0);
        sh.set(0, 0, text("TOP_RICH"));
        sh.rich.insert((0, 0), vec![RichRun { bold: true, ..RichRun::plain("TOP_RICH") }]);
        sh.set(cow_last, 0, text("BOT_RICH"));
        sh.rich.insert((cow_last, 0), vec![RichRun { italic: true, ..RichRun::plain("BOT_RICH") }]);
    }
    app_cow.sel = (0, 0);
    app_cow.sel_end = (cow_last, 0);
    app_cow.clear_formats();
    assert_eq!(app_cow.wb.sheet(0).value(0, 0), Value::text("TOP_RICH"));
    assert_eq!(app_cow.wb.sheet(0).value(cow_last, 0), Value::text("BOT_RICH"));
    assert!(!app_cow.wb.sheet(0).rich.contains_key(&(0, 0)));
    assert!(!app_cow.wb.sheet(0).rich.contains_key(&(cow_last, 0)));
    assert!(app_cow.apply_undo(false));
    assert!(app_cow.wb.sheet(0).rich.contains_key(&(0, 0)));
    assert!(app_cow.wb.sheet(0).rich.contains_key(&(cow_last, 0)));

    // TCP Collab clear_formats syncs rich removal & Undo across Host + Guest
    let (mut host, mut guest) = collab_pair(&env, |wb| {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, text("SHARED_RICH"));
        sh.rich.insert(
            (0, 0),
            vec![RichRun {
                bold: true,
                ..RichRun::plain("SHARED_RICH")
            }],
        );
    });
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.clear_formats();
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            a.wb.sheet(0).value(0, 0) == Value::text("SHARED_RICH")
                && !a.wb.sheet(0).rich.contains_key(&(0, 0))
        })
    });
    assert!(host.apply_undo(false), "collab clear_formats undo failed: {}", host.status);
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            a.wb.sheet(0).value(0, 0) == Value::text("SHARED_RICH")
                && a.wb.sheet(0).rich.contains_key(&(0, 0))
        })
    });

    // --- #27b: flash_fill batch & execute_cell_batch_values_edit check has_source_character_data ---
    let mut app_ff = SheetApp::new_with_context(&ctx, None);
    {
        let biff_bob = loaded_xls.sheet(0).get(2, 0).unwrap().into_owned();
        assert!(loaded_xls.sheet(0).has_source_character_data(2, 0));
        let sh = app_ff.wb.sheet_mut(0);
        sh.set(0, 0, text("john smith"));
        sh.set(1, 0, text("jane doe"));
        sh.set(2, 0, text("bob lee"));
        sh.set(3, 0, text("tom chen"));
        sh.set(0, 1, text("john"));
        sh.set(1, 1, text("jane"));
        // Place a BIFF8 cell ("bob") with ONLY source character data (sh.rich absent) at (2, 1):
        // batch grouping (flash_fill/batch.rs:87,140) must exclude it from plain-literal counts
        // so cols 1 & 2 align on example rows 0..=1 and group into a 2-column plan.
        sh.set(2, 1, biff_bob);
        sh.set(0, 2, text("smith"));
        sh.set(1, 2, text("doe"));
    }
    let mut req = crate::flash_fill::Request {
        rect: (0, 1, 3, 2),
        anchor: (0, 1),
        ..Default::default()
    };
    let plans = req
        .plan_many(&app_ff.wb, 0, None)
        .expect("plan_many must group cols 1 & 2 when BiffText-only cell is ignored as plain example");
    assert_eq!(plans.len(), 2, "expected 2 grouped columns in multi-col flash fill");
    assert!(
        plans[1]
            .writes
            .iter()
            .any(|w| w.row == 2 && w.text == "lee"),
        "col 2 plan must fill row 2 with 'lee': {:?}",
        plans[1].writes
    );

    // Also verify tx_exec::execute_cell_batch_values_edit strips stale BiffText when overwriting with plain text
    let mut app_tx = SheetApp::new_with_context(&ctx, None);
    app_tx.wb = loaded_xls;
    app_tx.wb.sheet_mut(0).rich.remove(&(0, 0));
    assert!(
        app_tx.wb.sheet(0).has_source_character_data(0, 0),
        "BiffText must remain attached even when sh.rich is absent"
    );
    let intent = sheetcore::tx::CellBatchIntent::new(
        0,
        vec![sheetcore::tx::CellWrite::cell(0, 0, text("  Hello World  "))],
    );
    let _outcome = app_tx
        .execute_cell_batch_values_edit(intent, "测试覆盖", (0, 0, 0))
        .expect("overwrite BiffText cell with plain text must succeed");
    assert_eq!(app_tx.undo.depth(), (1, 0), "overwriting BiffText-only cell with plain text must not be a no-op");
    assert!(!app_tx.wb.sheet(0).has_source_character_data(0, 0));
    assert!(app_tx.apply_undo(false));
    assert!(app_tx.wb.sheet(0).has_source_character_data(0, 0));
}

// ============================================================================
// #46: Protected-sheet collab RoomTxPatch::ConditionalPaste permissions
// ============================================================================

#[test]
fn room_conditional_paste_protection_allows_locked_paste_formats_and_unlocked_rich_content_edit() {
    let env = TestEnv::new("edit-filter-46-room-paste-protection");

    // Part 1: Protected sheet with format_cells = true:
    //   (a) PasteFormats on LOCKED cell A1 (only style changes, content unchanged) -> ACCEPTED
    //   (b) Content edit on LOCKED cell A1 -> REJECTED
    //   (c) rich_edit on LOCKED cell A1 -> REJECTED
    let (mut host, mut guest) = collab_pair(&env, |wb| {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, text("KEEP"));
        sh.rich.insert((0, 0), vec![RichRun { bold: true, ..RichRun::plain("KEEP") }]);
        sh.protection = Some(SheetProtection {
            sheet: true,
            perms: ProtPerms {
                format_cells: true,
                ..Default::default()
            },
            ..Default::default()
        });
    });

    // (a) PasteFormats on locked A1
    let before = host.wb.clone();
    let mut after_fmt = before.clone();
    let fmt_sid = after_fmt.styles.intern(CellStyle {
        italic: true,
        fill: Some([220, 245, 220]),
        ..Default::default()
    });
    after_fmt.sheet_mut(0).set_style(0, 0, fmt_sid);
    let patch_fmt = std::sync::Arc::new(RoomTxPatch::ConditionalPaste(
        ConditionalPastePatch::between(&before, &after_fmt, 0, false, false).unwrap(),
    ));
    guest
        .net
        .as_ref()
        .unwrap()
        .request_room_tx(4601, CellShiftPhase::Forward, patch_fmt)
        .unwrap();
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            let st = a.wb.styles.get(a.wb.sheet(0).style_of(0, 0));
            st.italic && st.fill == Some([220, 245, 220]) && a.wb.sheet(0).value(0, 0) == Value::text("KEEP")
        })
    });

    // (b) Content change on locked A1 -> rejected
    let before2 = host.wb.clone();
    let mut after_content = before2.clone();
    after_content.sheet_mut(0).set(0, 0, text("HACKED"));
    let patch_content = std::sync::Arc::new(RoomTxPatch::ConditionalPaste(
        ConditionalPastePatch::between(&before2, &after_content, 0, false, false).unwrap(),
    ));
    guest.status.clear();
    guest
        .net
        .as_ref()
        .unwrap()
        .request_room_tx(4602, CellShiftPhase::Forward, patch_content)
        .unwrap();
    until(&mut host, &mut guest, |_, g| g.status.contains("受保护"));
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::text("KEEP"));

    // (c) rich_edit on locked A1 -> rejected
    let mut after_locked_rich = before2.clone();
    after_locked_rich.sheet_mut(0).set(0, 0, text("KEE"));
    after_locked_rich.sheet_mut(0).rich.insert(
        (0, 0),
        vec![RichRun { bold: true, ..RichRun::plain("KEE") }],
    );
    let patch_locked_rich = std::sync::Arc::new(RoomTxPatch::ConditionalPaste(
        ConditionalPastePatch::between(&before2, &after_locked_rich, 0, false, true).unwrap(),
    ));
    guest.status.clear();
    guest
        .net
        .as_ref()
        .unwrap()
        .request_room_tx(4603, CellShiftPhase::Forward, patch_locked_rich)
        .unwrap();
    until(&mut host, &mut guest, |_, g| g.status.contains("受保护"));
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::text("KEEP"));

    // Part 2: Protected sheet with format_cells = false:
    //   (d) Unlocked rich cell B1 edited in content only (rich_edit = true, same bold run style) -> ACCEPTED
    //   (e) Unlocked plain cell B2 adding NEW italic formatting via rich_edit = true -> REJECTED
    let (mut host2, mut guest2) = collab_pair(&env, |wb| {
        let unlocked = wb.styles.intern(CellStyle {
            locked: false,
            ..Default::default()
        });
        let sh = wb.sheet_mut(0);
        sh.set(0, 1, text("  Hi  "));
        sh.set_style(0, 1, unlocked);
        sh.rich.insert(
            (0, 1),
            vec![RichRun {
                bold: true,
                ..RichRun::plain("  Hi  ")
            }],
        );
        sh.set(1, 1, text("ab"));
        sh.set_style(1, 1, unlocked);
        sh.protection = Some(SheetProtection {
            sheet: true,
            perms: ProtPerms {
                format_cells: false,
                ..Default::default()
            },
            ..Default::default()
        });
    });

    // (d) Content edit inside existing unlocked rich cell B1 -> ACCEPTED
    let b2_before = host2.wb.clone();
    let mut b2_after = b2_before.clone();
    b2_after.sheet_mut(0).set(0, 1, text("Hi"));
    b2_after.sheet_mut(0).rich.insert(
        (0, 1),
        vec![RichRun {
            bold: true,
            ..RichRun::plain("Hi")
        }],
    );
    let patch_rich_content = std::sync::Arc::new(RoomTxPatch::ConditionalPaste(
        ConditionalPastePatch::between(&b2_before, &b2_after, 0, false, true).unwrap(),
    ));
    guest2
        .net
        .as_ref()
        .unwrap()
        .request_room_tx(4604, CellShiftPhase::Forward, patch_rich_content)
        .unwrap();
    until(&mut host2, &mut guest2, |h, g| {
        [h, g].into_iter().all(|a| {
            a.wb.sheet(0).value(0, 1) == Value::text("Hi")
                && a.wb
                    .sheet(0)
                    .rich
                    .get(&(0, 1))
                    .is_some_and(|r| r.len() == 1 && r[0].bold && r[0].text == "Hi")
        })
    });

    // (e) Introducing NEW italic formatting on unlocked plain cell B2 with format_cells = false -> REJECTED
    let b2_before_new = host2.wb.clone();
    let mut b2_after_new = b2_before_new.clone();
    b2_after_new.sheet_mut(0).rich.insert(
        (1, 1),
        vec![
            RichRun {
                italic: true,
                ..RichRun::plain("a")
            },
            RichRun::plain("b"),
        ],
    );
    let patch_new_fmt = std::sync::Arc::new(RoomTxPatch::ConditionalPaste(
        ConditionalPastePatch::between(&b2_before_new, &b2_after_new, 0, false, true).unwrap(),
    ));
    guest2.status.clear();
    guest2
        .net
        .as_ref()
        .unwrap()
        .request_room_tx(4605, CellShiftPhase::Forward, patch_new_fmt)
        .unwrap();
    until(&mut host2, &mut guest2, |_, g| g.status.contains("受保护"));
    assert!(!host2.wb.sheet(0).rich.contains_key(&(1, 1)));
    assert!(!guest2.wb.sheet(0).rich.contains_key(&(1, 1)));
}

#[cfg(test)]
#[path = "m4x_11_filter.rs"]
mod m4x_11;
