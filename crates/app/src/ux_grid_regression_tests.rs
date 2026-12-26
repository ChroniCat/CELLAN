//! Comprehensive regression tests for ux-grid items #1, #2, #4, #6, #7, #8, #10, #11, #12.

use eframe::egui::{self, Key, Modifiers, Pos2, Rect, Vec2};
use sheetcore::model::{Cell, CellRef, DateSystem, Sheet, Value};
use sheetcore::notes::{Note, ThreadEntry, ThreadedComment};
use sheetcore::style::CellStyle;

use crate::ctx_menu_ops::CtxAct;
use crate::frame_pipeline::{self, NameBoxPick};
use crate::grid;
use crate::key_dispatch::{self, KeyFrameSnapshot, KeyTipsOutcome, KeyTipsState};
use crate::ribbon::ui::CompactRibbonHost;
use crate::test_env::TestEnv;
use crate::wps_menus::SpecialTarget;
use crate::wps_tools::LocalDateTime;
use crate::{HEAD_H, HEAD_W, SheetApp, fill_ops, fill_seq};

fn text_cell(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn num_cell(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn key_ev(key: Key, pressed: bool, modifiers: Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: Some(key),
        pressed,
        repeat: false,
        modifiers,
    }
}

fn ptr_btn(pos: Pos2, pressed: bool, modifiers: Modifiers) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers,
    }
}

fn run_grid_frame(
    app: &mut SheetApp,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
    modifiers: Modifiers,
) -> egui::CursorIcon {
    let out = ctx.run(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 640.0))),
            events,
            modifiers,
            ..Default::default()
        },
        |ctx| {
            app.handle_keys(ctx);
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        },
    );
    out.platform_output.cursor_icon
}

fn find_shape_text_rect(out: &egui::FullOutput, label: &str) -> Option<Rect> {
    fn walk(shapes: &[egui::epaint::ClippedShape], label: &str) -> Option<Rect> {
        for cs in shapes {
            if let Some(r) = walk_shape(&cs.shape, label) {
                return Some(r);
            }
        }
        None
    }
    fn walk_shape(shape: &egui::epaint::Shape, label: &str) -> Option<Rect> {
        match shape {
            egui::epaint::Shape::Text(ts) if ts.galley.text().trim() == label => {
                Some(Rect::from_min_size(ts.pos, ts.galley.size()))
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| walk_shape(s, label)),
            _ => None,
        }
    }
    walk(&out.shapes, label)
}

#[test]
fn item01_shift_click_sheet_tab_skips_hidden_and_very_hidden_and_grouped_writes_defensive() {
    let env = TestEnv::new("ux-grid-item01-shift-click");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    app.wb.sheets[0].name = "Vis1".into();
    let mut hidden_sh = Sheet::new("HiddenMid");
    hidden_sh.hidden = true;
    let mut very_hidden_sh = Sheet::new("VeryHiddenMid");
    very_hidden_sh.hidden = true;
    very_hidden_sh.very_hidden = true;
    let vis2 = Sheet::new("Vis2");
    app.wb.sheets.push(hidden_sh);
    app.wb.sheets.push(very_hidden_sh);
    app.wb.sheets.push(vis2);

    // Put sentinel content on hidden & veryHidden sheets.
    app.wb.sheet_mut(1).set(0, 0, text_cell("HIDDEN_KEEP"));
    app.wb.sheet_mut(2).set(0, 0, text_cell("VERY_HIDDEN_KEEP"));

    let run_bar = |app: &mut SheetApp, events: Vec<egui::Event>, modifiers: Modifiers| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 420.0))),
                events,
                modifiers,
                ..Default::default()
            },
            |ctx| app.draw_wps_bottom_bar(ctx),
        )
    };
    let out = run_bar(&mut app, vec![], Modifiers::NONE);
    let vis2_pos = find_shape_text_rect(&out, "Vis2")
        .expect("Vis2 tab must be rendered")
        .center();
    let shift = Modifiers {
        shift: true,
        ..Modifiers::NONE
    };
    let _ = run_bar(
        &mut app,
        vec![egui::Event::PointerMoved(vis2_pos), ptr_btn(vis2_pos, true, shift)],
        shift,
    );
    let _ = run_bar(
        &mut app,
        vec![egui::Event::PointerMoved(vis2_pos), ptr_btn(vis2_pos, false, shift)],
        shift,
    );
    assert_eq!(
        app.interaction.selected_sheets.iter().copied().collect::<Vec<_>>(),
        vec![0, 3],
        "Shift+Click sheet tab must exclude hidden and veryHidden sheets"
    );

    // Defensively inject hidden & veryHidden indices into selected_sheets and verify
    // grouped cell commit, grouped style edit, and grouped clear all skip hidden sheets.
    app.interaction.selected_sheets.extend([0, 1, 2, 3]);
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    app.begin_edit(Some("GROUPED_VAL".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("GROUPED_VAL".into()));
    assert_eq!(app.wb.sheet(3).value(0, 0), Value::Text("GROUPED_VAL".into()));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("HIDDEN_KEEP".into()));
    assert_eq!(app.wb.sheet(2).value(0, 0), Value::Text("VERY_HIDDEN_KEEP".into()));

    app.apply_style(|s| s.bold = true);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
    assert!(app.wb.styles.get(app.wb.sheet(3).style_of(0, 0)).bold);
    assert!(!app.wb.styles.get(app.wb.sheet(1).style_of(0, 0)).bold);
    assert!(!app.wb.styles.get(app.wb.sheet(2).style_of(0, 0)).bold);

    app.clear_values();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheet(3).value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("HIDDEN_KEEP".into()));
    assert_eq!(app.wb.sheet(2).value(0, 0), Value::Text("VERY_HIDDEN_KEEP".into()));
}

#[test]
fn item01_tab_ctx_menu_select_all_ungroup_and_unhide_very_hidden_guard() {
    let env = TestEnv::new("ux-grid-item01-tab-ctx");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    app.wb.sheets[0].name = "S1".into();
    let mut vh = Sheet::new("VeryHid");
    vh.hidden = true;
    vh.very_hidden = true;
    app.wb.sheets.push(vh);
    app.wb.sheets.push(Sheet::new("S2"));

    let row_enabled = |app: &SheetApp, act: CtxAct| {
        app.tab_ctx_menu_rows(0)
            .into_iter()
            .find(|r| r.act == Some(act))
            .unwrap_or_else(|| panic!("missing tab ctx act {act:?}"))
            .enabled
    };

    assert!(
        !row_enabled(&app, CtxAct::UnhideSheet),
        "UnhideSheet must be disabled when only veryHidden sheets exist"
    );
    assert!(row_enabled(&app, CtxAct::SelectAllSheets));
    assert!(!row_enabled(&app, CtxAct::UngroupSheets));

    // Add a regular hidden sheet -> UnhideSheet becomes enabled.
    let mut reg_hid = Sheet::new("RegHid");
    reg_hid.hidden = true;
    app.wb.sheets.push(reg_hid);
    assert!(row_enabled(&app, CtxAct::UnhideSheet));

    // SelectAllSheets selects ONLY visible sheets (0 and 2), excluding VeryHid(1) and RegHid(3).
    app.ctx_menu_run(CtxAct::SelectAllSheets, 0, &ctx);
    assert_eq!(
        app.interaction.selected_sheets.iter().copied().collect::<Vec<_>>(),
        vec![0, 2]
    );
    assert!(row_enabled(&app, CtxAct::UngroupSheets));

    // UngroupSheets clears group and disables UngroupSheets again.
    app.ctx_menu_run(CtxAct::UngroupSheets, 0, &ctx);
    assert!(app.interaction.selected_sheets.is_empty());
    assert!(!row_enabled(&app, CtxAct::UngroupSheets));
}

#[test]
fn item02_find_replace_values_mode_preserves_text_percent_and_creates_formulas() {
    let env = TestEnv::new("ux-grid-item02-find-replace");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();

    let text_sid = app.wb.styles.intern(CellStyle {
        format: "@".into(),
        ..Default::default()
    });
    let pct_sid = app.wb.styles.intern(CellStyle {
        format: "0%".into(),
        ..Default::default()
    });

    {
        let sh = app.wb.sheet_mut(0);
        // A1: Text format with leading zeros
        sh.set(0, 0, text_cell("00123"));
        sh.set_style(0, 0, text_sid);
        // A2: Text format with 18-digit ID/bank number
        sh.set(1, 0, text_cell("110101199001011234"));
        sh.set_style(1, 0, text_sid);
        // A3: Text format replaced with '=1+2' must stay literal text
        sh.set(2, 0, text_cell("keep_text"));
        sh.set_style(2, 0, text_sid);
        // B1: Percent format 25% replaced with '50' -> 0.50 (50%), not 50.0 (5000%)
        sh.set(0, 1, num_cell(0.25));
        sh.set_style(0, 1, pct_sid);
        // C1: General format replaced with '=10+25' -> real formula evaluating to 35
        sh.set(0, 2, text_cell("make_formula"));
    }

    // 1) Leading zeros preserved under '@' format
    app.find.in_formula = false;
    app.find.find = "3".into();
    app.find.replace = "4".into();
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.replace_current();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("00124".into()));
    assert!(app.wb.sheet(0).formula_of(0, 0).is_none());

    // 2) 18-digit ID/bank number preserved without f64 precision loss under '@' format
    app.find.find = "1234".into();
    app.find.replace = "5678".into();
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.replace_current();
    assert_eq!(
        app.wb.sheet(0).value(1, 0),
        Value::Text("110101199001015678".into())
    );

    // 3) '@' cell replaced with '=1+2' stays Text with formula: None
    app.find.find = "keep_text".into();
    app.find.replace = "=1+2".into();
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    app.replace_current();
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("=1+2".into()));
    assert!(app.wb.sheet(0).formula_of(2, 0).is_none());

    // 4) '%' cell: replacing "25%" with "50" scales to 0.50 (50%)
    app.find.find = "25%".into();
    app.find.replace = "50".into();
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.replace_current();
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(0.50));
    assert_eq!(app.wb.display_cell(0, 0, 1), "50%");

    // 5) General cell replaced with '=10+25' creates formula & evaluates to 35
    app.find.find = "make_formula".into();
    app.find.replace = "=10+25".into();
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.replace_current();
    assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=10+25"));
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(35.0));

    // Undo restores C1 cleanly
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Text("make_formula".into()));
    assert!(app.wb.sheet(0).formula_of(0, 2).is_none());

    // 6) Replace All in Values mode also creates formula + preserves '@' text simultaneously
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(4, 0, text_cell("00999"));
        sh.set_style(4, 0, text_sid);
        sh.set(4, 2, text_cell("TOKEN_F"));
    }
    app.find.find = "999".into();
    app.find.replace = "888".into();
    app.replace_all();
    for _ in 0..40 {
        app.poll_find_scan();
        if app.find_jobs.find_scan.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("00888".into()));

    app.find.find = "TOKEN_F".into();
    app.find.replace = "=2*21".into();
    app.replace_all();
    for _ in 0..40 {
        app.poll_find_scan();
        if app.find_jobs.find_scan.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(app.wb.sheet(0).formula_of(4, 2), Some("=2*21"));
    assert_eq!(app.wb.sheet(0).value(4, 2), Value::Number(42.0));
}

#[test]
fn item04_idle_backspace_edits_active_cell_without_preclear_and_respects_guards() {
    let env = TestEnv::new("ux-grid-item04-backspace");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    app.wb.sheet_mut(0).set(0, 0, text_cell("A1_ORIG"));
    app.wb.sheet_mut(0).set(0, 1, text_cell("B1_ORIG"));
    app.wb.sheet_mut(0).set(1, 0, text_cell("A2_ORIG"));
    app.wb.sheet_mut(0).set(1, 1, text_cell("B2_ORIG"));
    app.wb.dirty = false;
    app.sel = (0, 0);
    app.sel_end = (1, 1);

    // Warm frame
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::NONE);
    let undo_before = app.undo.depth();

    // 1) Idle Backspace on multi-cell selection opens empty edit on A1 WITHOUT pre-clearing any cell or pushing undo.
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::Backspace, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert!(app.editing.is_some());
    assert_eq!(app.editing.as_ref().unwrap().buf, "");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("A1_ORIG".into()));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("B1_ORIG".into()));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("A2_ORIG".into()));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("B2_ORIG".into()));
    assert_eq!(app.undo.depth(), undo_before);
    assert!(!app.wb.dirty);

    // 2) Esc cancels edit cleanly: original value intact, 0 undo entries.
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::Escape, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert!(app.editing.is_none());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("A1_ORIG".into()));
    assert_eq!(app.undo.depth(), undo_before);

    // 3) Backspace -> type "NEW" -> commit pushes exactly 1 undo entry and leaves B1/A2/B2 intact.
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::Backspace, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    app.editing.as_mut().unwrap().buf = "NEW".into();
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("NEW".into()));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("B1_ORIG".into()));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("A2_ORIG".into()));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("B2_ORIG".into()));
    assert_eq!(app.undo.depth().0, undo_before.0 + 1);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("A1_ORIG".into()));

    // 4) Protected locked cell rejects Backspace without opening edit or clearing value.
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::Backspace, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert!(app.editing.is_none(), "locked cell must not enter edit mode on Backspace");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("A1_ORIG".into()));
    app.wb.sheet_mut(0).protection = None;

    // 4b) Backspace on merged interior cell resolves merge anchor without pre-clearing anchor.
    app.wb.sheet_mut(0).set(0, 3, text_cell("MERGE_KEEP"));
    app.wb.sheet_mut(0).merges.push((0, 3, 1, 4));
    app.sel = (1, 4);
    app.sel_end = (1, 4);
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::Backspace, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert!(app.editing.is_some());
    assert_eq!(app.sel, (0, 3), "Backspace inside merged cell must anchor to top-left");
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("MERGE_KEEP".into()));
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::Escape, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert!(app.editing.is_none());

    // 5) Delete still clears multi-cell selection cleanly.
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::Delete, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
}

#[test]
fn item06_name_box_dropdown_goto_dialog_scoped_names_tables_and_multi_rect_define() {
    let env = TestEnv::new("ux-grid-item06-name-box");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    app.wb.sheets[0].name = "Sheet1".into();
    let mut s2 = Sheet::new("Sheet 2");
    s2.tables.push(sheetcore::table::Table {
        name: "SalesTbl".into(),
        display: "SalesTbl".into(),
        range: (0, 0, 3, 2),
        ..Default::default()
    });
    app.wb.sheets.push(s2);

    app.wb.names.push(("GlobalTotal".into(), None, "Sheet1!$C$3:$C$5".into()));
    app.wb.names.push(("LocalItem".into(), Some(0), "Sheet1!$A$2".into()));
    app.wb.names.push(("OtherLocal".into(), Some(1), "'Sheet 2'!$B$4:$D$6".into()));
    app.wb.names.push(("NoPrefixLocal".into(), Some(1), "$E$2:$E$3".into()));
    app.wb.names.push(("ConstPi".into(), None, "3.14".into()));

    // 1) Visible dropdown entries on Sheet1 include global + active sheet + tables,
    //    and exclude Sheet 2's private scoped names.
    let entries = frame_pipeline::visible_name_box_entries(&app.wb, 0);
    let picks: Vec<&str> = entries.iter().map(|(_, p)| p.display_name()).collect();
    assert!(picks.contains(&"GlobalTotal"));
    assert!(picks.contains(&"LocalItem"));
    assert!(picks.contains(&"SalesTbl"));
    assert!(!picks.contains(&"OtherLocal"));
    assert!(!picks.contains(&"NoPrefixLocal"));

    // 2) Picking a NameBoxPick directly navigates without creating any new defined name.
    let name_count = app.wb.names.len();
    app.goto_name_box_pick(NameBoxPick::DefinedName {
        name: "NoPrefixLocal".into(),
        scope: Some(1),
        body: "$E$2:$E$3".into(),
    });
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel_rect(), (1, 4, 2, 4));
    assert_eq!(app.wb.names.len(), name_count);

    app.switch_sheet_view(0);
    app.goto_name_box_pick(NameBoxPick::Table {
        sheet: 1,
        name: "SalesTbl".into(),
        range: (0, 0, 3, 2),
    });
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel_rect(), (0, 0, 3, 2));
    assert_eq!(app.wb.names.len(), name_count);

    app.switch_sheet_view(0);
    app.goto_name_box_pick(NameBoxPick::DefinedName {
        name: "ConstPi".into(),
        scope: None,
        body: "3.14".into(),
    });
    assert_eq!(app.wb.names.len(), name_count);

    // 3) Go To dialog sheet-qualified target for another sheet's scoped name navigates cleanly.
    app.switch_sheet_view(0);
    app.goto_ref_from_dialog("'Sheet 2'!OtherLocal")
        .expect("sheet-qualified local name must resolve in Go To dialog");
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel_rect(), (3, 1, 5, 3));
    assert_eq!(app.wb.names.len(), name_count);

    app.switch_sheet_view(0);
    app.goto_ref_from_dialog("'Sheet 2'!NoPrefixLocal")
        .expect("sheet-qualified local name without sheet prefix in body must resolve");
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel_rect(), (1, 4, 2, 4));

    // 3b) Real Go To dialog UI renders other-sheet scoped name with sheet qualifier and double-click jumps!
    app.switch_sheet_view(0);
    app.doc.analysis.goto_history.clear();
    // Place OtherLocal first so it is visible in the 88px quick-list viewport without scrolling.
    if let Some(pos) = app.wb.names.iter().position(|(n, _, _)| n == "OtherLocal") {
        let entry = app.wb.names.remove(pos);
        app.wb.names.insert(0, entry);
    }
    app.open_goto_dlg(0);
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 640.0))),
            ..Default::default()
        },
        |ctx| app.draw_goto_dlg(ctx),
    );
    let goto_out = ctx.run(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 640.0))),
            ..Default::default()
        },
        |ctx| app.draw_goto_dlg(ctx),
    );
    let find_contains = |out: &egui::FullOutput, needle: &str| -> Option<Rect> {
        fn walk_shape(shape: &egui::epaint::Shape, needle: &str) -> Option<Rect> {
            match shape {
                egui::epaint::Shape::Text(ts) if ts.galley.text().contains(needle) => {
                    Some(Rect::from_min_size(ts.pos, ts.galley.size()))
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| walk_shape(s, needle)),
                _ => None,
            }
        }
        out.shapes.iter().find_map(|cs| walk_shape(&cs.shape, needle))
    };
    let item_pos = find_contains(&goto_out, "'Sheet 2'!OtherLocal")
        .expect("Go To dialog must display sheet-qualified other-sheet scoped name")
        .center();
    // Simulate double-click on the quick-list item.
    for t in [0.0, 0.05] {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 640.0))),
                time: Some(t),
                events: vec![
                    egui::Event::PointerMoved(item_pos),
                    ptr_btn(item_pos, true, Modifiers::NONE),
                ],
                ..Default::default()
            },
            |ctx| app.draw_goto_dlg(ctx),
        );
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 640.0))),
                time: Some(t + 0.01),
                events: vec![
                    egui::Event::PointerMoved(item_pos),
                    ptr_btn(item_pos, false, Modifiers::NONE),
                ],
                ..Default::default()
            },
            |ctx| app.draw_goto_dlg(ctx),
        );
    }
    assert_eq!(app.sheet_idx, 1, "Go To dialog double-click must jump to Sheet 2");
    assert_eq!(app.sel_rect(), (3, 1, 5, 3));
    assert_eq!(app.wb.names.len(), name_count);

    // 4) Creating a new defined name via Name Box serializes ALL sel_rects() (including extra_sel).
    app.switch_sheet_view(0);
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.doc.view.extra_sel = vec![(3, 3, 4, 4)];
    app.editor.name_buf = "MultiRegion".into();
    app.goto_name();
    let created = app
        .wb
        .names
        .iter()
        .find(|(n, scope, _)| n == "MultiRegion" && scope.is_none())
        .expect("MultiRegion defined name must be created");
    assert_eq!(created.2, "Sheet1!$D$4:$E$5,Sheet1!$A$1:$B$2");

    // Navigating back to MultiRegion restores both rects.
    app.sel = (9, 9);
    app.sel_end = (9, 9);
    app.doc.view.extra_sel.clear();
    app.editor.name_buf = "MultiRegion".into();
    app.goto_name();
    let mut got_rects = app.sel_rects();
    got_rects.sort_unstable();
    assert_eq!(got_rects, vec![(0, 0, 1, 1), (3, 3, 4, 4)]);
}

#[test]
fn item07_alt_keytips_activates_only_on_bare_alt_release_and_excludes_chords() {
    let env = TestEnv::new("ux-grid-item07-alt-keytips");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    app.wb.sheet_mut(0).set(0, 0, num_cell(10.0));
    app.wb.sheet_mut(0).set(1, 0, num_cell(20.0));
    app.sel = (2, 0);
    app.sel_end = (2, 0);

    // 1) Pure state machine checks: Alt down stays inactive, bare Alt up activates, second bare Alt up deactivates.
    let mut st = KeyTipsState::default();
    let alt_down_snap = KeyFrameSnapshot {
        modifiers: Modifiers::ALT,
        ..KeyFrameSnapshot::default()
    };
    let idle_snap = KeyFrameSnapshot::default();
    assert_eq!(key_dispatch::step_keytips(&mut st, &alt_down_snap, Vec::new), KeyTipsOutcome::Continue);
    assert!(!st.active);
    assert_eq!(key_dispatch::step_keytips(&mut st, &idle_snap, Vec::new), KeyTipsOutcome::Continue);
    assert!(st.active);
    assert_eq!(key_dispatch::step_keytips(&mut st, &alt_down_snap, Vec::new), KeyTipsOutcome::Continue);
    assert!(st.active);
    assert_eq!(key_dispatch::step_keytips(&mut st, &idle_snap, Vec::new), KeyTipsOutcome::Continue);
    assert!(!st.active, "bare Alt tap while active must toggle KeyTips off");

    // Alt + Shift modifier chord or Alt + pointer click must NOT toggle KeyTips on release.
    let _ = key_dispatch::step_keytips(&mut st, &alt_down_snap, Vec::new);
    let alt_shift = KeyFrameSnapshot {
        modifiers: Modifiers::ALT | Modifiers::SHIFT,
        ..KeyFrameSnapshot::default()
    };
    let _ = key_dispatch::step_keytips(&mut st, &alt_shift, Vec::new);
    let _ = key_dispatch::step_keytips(&mut st, &idle_snap, Vec::new);
    assert!(!st.active, "Alt+Shift chord must not activate KeyTips");

    let _ = key_dispatch::step_keytips(&mut st, &alt_down_snap, Vec::new);
    let alt_click = KeyFrameSnapshot {
        modifiers: Modifiers::ALT,
        pointer_any_click: true,
        ..KeyFrameSnapshot::default()
    };
    let _ = key_dispatch::step_keytips(&mut st, &alt_click, Vec::new);
    let _ = key_dispatch::step_keytips(&mut st, &idle_snap, Vec::new);
    assert!(!st.active, "Alt+Click must not activate KeyTips");

    // 2) Full handle_keys: Alt+= (AutoSum) must NOT leave KeyTips stuck active after Alt release.
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::NONE);
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::ALT);
    assert!(!app.chrome.keytips, "KeyTips must not activate on Alt key-down");
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::Equals, true, Modifiers::ALT)],
        Modifiers::ALT,
    );
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::NONE);
    assert!(!app.chrome.keytips, "Alt+= must not leave KeyTips active");
    app.cancel_edit();

    // 3) Full handle_keys: Ctrl+Alt+V (Paste Special) must NOT leave KeyTips stuck active.
    let ctrl_alt = Modifiers {
        ctrl: true,
        command: true,
        alt: true,
        ..Modifiers::NONE
    };
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::ALT);
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::V, true, ctrl_alt)],
        ctrl_alt,
    );
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::NONE);
    assert!(app.dialogs.cell_sheet.paste_special);
    assert!(!app.chrome.keytips, "Ctrl+Alt+V must not leave KeyTips active");
    app.dialogs.cell_sheet.paste_special = false;

    // 4) Full handle_keys: Alt+Down must NOT leave KeyTips stuck active.
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::ALT);
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::ArrowDown, true, Modifiers::ALT)],
        Modifiers::ALT,
    );
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::NONE);
    assert!(!app.chrome.keytips, "Alt+Down must not leave KeyTips active");

    // 5) Full handle_keys: bare Alt down then release activates KeyTips, and second bare Alt turns it off.
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::ALT);
    assert!(!app.chrome.keytips);
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::NONE);
    assert!(app.chrome.keytips, "bare Alt release must activate KeyTips");
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::ALT);
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::NONE);
    assert!(!app.chrome.keytips, "second bare Alt tap must toggle KeyTips off");
}

#[test]
fn item08_ctrl_drag_fill_handle_and_selection_border_outer_fringe() {
    let env = TestEnv::new("ux-grid-item08-ctrl-fringe");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    app.wb.sheet_mut(0).set(1, 1, num_cell(10.0));
    app.sel = (1, 1);
    app.sel_end = (1, 1);

    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::NONE);
    let (cols, rows) = app.view_axes();
    let x1 = HEAD_W + cols.pos(2);
    let y1 = HEAD_H + rows.pos(2);
    let y0 = HEAD_H + rows.pos(1);
    let h = rows.size(1);

    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Modifiers::NONE
    };
    let shift = Modifiers {
        shift: true,
        ..Modifiers::NONE
    };

    // 1) Hover outer bottom-right quadrant of fill handle with Ctrl held: must show Crosshair (NOT disabled!).
    let outer_handle = Pos2::new(x1 + 2.0, y1 + 2.0);
    let cur = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(outer_handle)],
        ctrl,
    );
    assert_eq!(
        cur,
        egui::CursorIcon::Crosshair,
        "Ctrl+hover on outer 75% of fill handle must keep Crosshair cursor active"
    );

    // 2) Ctrl+drag fill handle starting from outer bottom-right quadrant straight down to row 4 -> FillSeries 10, 11, 12!
    let b4_handle_x = Pos2::new(
        outer_handle.x,
        HEAD_H + rows.pos(3) + rows.size(3) * 0.5,
    );
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(outer_handle), ptr_btn(outer_handle, true, ctrl)],
        ctrl,
    );
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(Pos2::new(outer_handle.x, outer_handle.y + 12.0))],
        ctrl,
    );
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(b4_handle_x)],
        ctrl,
    );
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(b4_handle_x), ptr_btn(b4_handle_x, false, ctrl)],
        ctrl,
    );
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(11.0));
    assert_eq!(app.wb.sheet(0).value(3, 1), Value::Number(12.0));

    // 3) Ctrl+press on outer selection border (outside sel_box by 1px) arms Ctrl-copy move!
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::NONE);
    let outer_border = Pos2::new(x1 + 1.0, y0 + h * 0.5);
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(outer_border)],
        ctrl,
    );
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(outer_border), ptr_btn(outer_border, true, ctrl)],
        ctrl,
    );
    assert!(
        app.interaction.cell_move_armed.is_some_and(|a| a.copy),
        "Ctrl+press on outer selection border must arm copy drag"
    );
    let d2_mid = Pos2::new(
        HEAD_W + cols.pos(3) + cols.size(3) * 0.5,
        y0 + h * 0.5,
    );
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(d2_mid)],
        ctrl,
    );
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(d2_mid), ptr_btn(d2_mid, false, ctrl)],
        ctrl,
    );
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(10.0), "Ctrl+drag copy must keep source B2");
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Number(10.0), "Ctrl+drag copy must copy B2 to D2");

    // 4) Shift+press on outer selection border does NOT arm border move (protects Shift+click extend).
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.doc.view.extra_sel.clear();
    let _ = run_grid_frame(&mut app, &ctx, vec![], Modifiers::NONE);
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(outer_border), ptr_btn(outer_border, true, shift)],
        shift,
    );
    assert!(
        app.interaction.cell_move_armed.is_none(),
        "Shift+press on outer selection border must not arm move drag"
    );
}

#[test]
fn item10_ctrl_semicolon_date_system_local_time_merge_anchor_and_edit_caret() {
    let env = TestEnv::new("ux-grid-item10-datetime");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();

    // 1) Real OS local time sanity (GetLocalTime on Windows)
    let os_now = LocalDateTime::now();
    assert!(os_now.year >= 2020 && (1..=12).contains(&os_now.month) && (1..=31).contains(&os_now.day));
    assert!(os_now.hour < 24 && os_now.minute < 60 && os_now.second < 60);

    let fixed = LocalDateTime {
        year: 2026,
        month: 6,
        day: 15,
        hour: 14,
        minute: 35,
        second: 0,
    };

    // 2) Respects DateSystem::D1900 vs DateSystem::D1904
    app.wb.date_system = DateSystem::D1900;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.insert_datetime_value(fixed, false, None);
    let s1900 = match app.wb.sheet(0).value(0, 0) {
        Value::Number(v) => v,
        other => panic!("expected numeric date serial in D1900, got {other:?}"),
    };
    assert_eq!(app.wb.display_cell(0, 0, 0), "2026-06-15");

    app.wb.date_system = DateSystem::D1904;
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.insert_datetime_value(fixed, false, None);
    let s1904 = match app.wb.sheet(0).value(0, 1) {
        Value::Number(v) => v,
        other => panic!("expected numeric date serial in D1904, got {other:?}"),
    };
    assert_eq!(
        (s1900 - s1904).round() as i64,
        1462,
        "1900 vs 1904 date serial must differ by exactly 1462 days"
    );
    assert_eq!(app.wb.display_cell(0, 0, 1), "2026-06-15");

    // 3) Resolves merge_anchor_at when sel points at merged interior cell
    app.wb.date_system = DateSystem::D1900;
    app.wb.sheet_mut(0).merges.push((2, 0, 3, 1));
    app.sel = (3, 1);
    app.sel_end = (3, 1);
    app.insert_datetime_value(fixed, false, None);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(s1900));
    assert_eq!(app.wb.sheet(0).value(3, 1), Value::Empty);

    // 4) Active edit mode caret insertion: Ctrl+; Space Ctrl+Shift+; Enter -> real datetime cell!
    app.sel = (0, 3);
    app.sel_end = (0, 3);
    app.begin_edit(Some(String::new()));
    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Modifiers::NONE
    };
    let ctrl_shift = Modifiers {
        ctrl: true,
        command: true,
        shift: true,
        ..Modifiers::NONE
    };
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::Semicolon, true, ctrl)],
        ctrl,
    );
    assert!(app.editing.is_some(), "Ctrl+; during edit must stay in edit mode");
    let date_buf = app.editing.as_ref().unwrap().buf.clone();
    assert_eq!(date_buf.len(), 10, "expected YYYY-MM-DD, got {date_buf:?}");

    // Type Space via real text event frame, then press Ctrl+Shift+; to append HH:MM at caret
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Text(" ".into())],
        Modifiers::NONE,
    );
    let _ = run_grid_frame(
        &mut app,
        &ctx,
        vec![key_ev(Key::Semicolon, true, ctrl_shift)],
        ctrl_shift,
    );
    let combined = app.editing.as_ref().unwrap().buf.clone();
    assert_eq!(
        combined.len(),
        16,
        "expected 'YYYY-MM-DD HH:MM', got {combined:?}"
    );
    assert!(app.commit_edit(None));
    assert!(
        matches!(app.wb.sheet(0).value(0, 3), Value::Number(v) if v > 40_000.0),
        "committing 'YYYY-MM-DD HH:MM' must store a real Excel datetime serial, got {:?}",
        app.wb.sheet(0).value(0, 3)
    );

    // Mid-string caret insertion during edit mode
    app.sel = (1, 3);
    app.sel_end = (1, 3);
    app.begin_edit(Some("[]".into()));
    {
        let ed = app.editing.as_mut().unwrap();
        ed.caret = 1;
        ed.caret_override = None;
    }
    app.insert_datetime_value(fixed, false, None);
    assert_eq!(app.editing.as_ref().unwrap().buf, "[2026-06-15]");
    assert_eq!(app.editing.as_ref().unwrap().caret, 11);
    app.cancel_edit();
}

#[test]
fn item11_ctrl_drag_fill_handle_uses_is_date_format() {
    let mut wb = sheetcore::Workbook::new_blank();
    let set_fmt_num = |wb: &mut sheetcore::Workbook, r: u32, val: f64, fmt: &str| {
        let sid = wb.styles.intern(CellStyle {
            format: fmt.into(),
            ..Default::default()
        });
        let sh = wb.sheet_mut(0);
        sh.set(r, 0, num_cell(val));
        sh.set_style(r, 0, sid);
    };

    // Date & time formats WITHOUT 'y'/'Y' -> must be CopyCells under Ctrl+drag
    set_fmt_num(&mut wb, 0, 46000.0, "mm-dd");
    set_fmt_num(&mut wb, 1, 0.5, "hh:mm");
    set_fmt_num(&mut wb, 2, 46000.0, "yyyy-mm-dd");
    // Plain numbers whose quoted literals contain 'Y' or 'y' -> must be FillSeries under Ctrl+drag
    set_fmt_num(&mut wb, 3, 100.0, r#"#,##0 "CNY""#);
    set_fmt_num(&mut wb, 4, 5.0, r#"0 "Qty""#);

    assert_eq!(
        grid::ctrl_fill_mode_for_selection(&wb, 0, 0, 0, 0, 0),
        fill_seq::FillMode::CopyCells,
        "mm-dd is a date format and must copy on Ctrl+drag"
    );
    assert_eq!(
        grid::ctrl_fill_mode_for_selection(&wb, 0, 1, 0, 1, 0),
        fill_seq::FillMode::CopyCells,
        "hh:mm is a time format and must copy on Ctrl+drag"
    );
    assert_eq!(
        grid::ctrl_fill_mode_for_selection(&wb, 0, 2, 0, 2, 0),
        fill_seq::FillMode::CopyCells
    );
    assert_eq!(
        grid::ctrl_fill_mode_for_selection(&wb, 0, 3, 0, 3, 0),
        fill_seq::FillMode::FillSeries,
        "CNY literal containing Y must NOT be misclassified as date"
    );
    assert_eq!(
        grid::ctrl_fill_mode_for_selection(&wb, 0, 4, 0, 4, 0),
        fill_seq::FillMode::FillSeries,
        "Qty literal containing y must NOT be misclassified as date"
    );
}

#[test]
fn item12a_goto_special_comments_scans_both_notes_and_threads() {
    let env = TestEnv::new("ux-grid-item12a-comments");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();

    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(1, 0),
            Note {
                r: 1,
                c: 0,
                author: "A".into(),
                text: "legacy note".into(),
            },
        );
        sh.notes.insert(
            CellRef::new(2, 1),
            Note {
                r: 2,
                c: 1,
                author: "A".into(),
                text: "both note".into(),
            },
        );
        sh.threads.insert(
            CellRef::new(2, 1),
            ThreadedComment {
                r: 2,
                c: 1,
                resolved: false,
                entries: vec![ThreadEntry {
                    id: "r1".into(),
                    author: "B".into(),
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    text: "both thread".into(),
                }],
            },
        );
        sh.threads.insert(
            CellRef::new(3, 2),
            ThreadedComment {
                r: 3,
                c: 2,
                resolved: false,
                entries: vec![ThreadEntry {
                    id: "r2".into(),
                    author: "C".into(),
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    text: "thread only".into(),
                }],
            },
        );
    }

    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.select_special(SpecialTarget::Comments);
    let mut selected: Vec<(u32, u32)> = app
        .sel_rects()
        .into_iter()
        .flat_map(|(r1, c1, r2, c2)| {
            (r1..=r2).flat_map(move |r| (c1..=c2).map(move |c| (r, c)))
        })
        .collect();
    selected.sort_unstable();
    assert_eq!(selected, vec![(1, 0), (2, 1), (3, 2)]);
}

#[test]
fn item12b_f4_repeat_ctx_menu_format_dlg_font_size_and_ctrl_enter() {
    let env = TestEnv::new("ux-grid-item12b-f4-repeat");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();

    for r in 0..5u32 {
        app.wb.sheet_mut(0).set(r, 0, text_cell(&format!("R{r}")));
    }

    // 1) Context-menu InsertRows -> F4 repeats InsertRows at new selection
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.ctx_menu_run(CtxAct::InsertRows, 1, &ctx);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("R1".into()));

    app.sel = (3, 0);
    app.sel_end = (3, 0);
    app.repeat_last_action(&ctx);
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("R2".into()));

    // 2) Ctrl+1 Format Cells dialog -> F4 replays exact format patch on another range
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_format_dialog();
    app.dialogs.format.fmt_state.bold = true;
    app.dialogs.format.fmt_touched.bold = true;
    app.dialogs.format.fmt_state.fill = Some([0xFF, 0xEE, 0xAA]);
    app.dialogs.format.fmt_touched.fill = true;
    app.dialogs.format.fmt_state.format = "0.00".into();
    app.dialogs.format.fmt_touched.format = true;
    app.apply_format_dialog();
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);

    app.sel = (0, 3);
    app.sel_end = (1, 3);
    app.repeat_last_action(&ctx);
    for r in 0..=1 {
        let st = app.wb.styles.get(app.wb.sheet(0).style_of(r, 3));
        assert!(st.bold);
        assert_eq!(st.fill, Some([0xFF, 0xEE, 0xAA]));
        assert_eq!(st.format, "0.00");
    }

    // 3) Font picker -> F4 repeats font name
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.compact_set_font("黑体".into());
    app.sel = (0, 4);
    app.sel_end = (0, 4);
    app.repeat_last_action(&ctx);
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 4)).font, "黑体");

    // 4) Font size picker -> F4 repeats font size
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.compact_set_font_size(18.0);
    app.sel = (1, 4);
    app.sel_end = (1, 4);
    app.repeat_last_action(&ctx);
    assert!((app.wb.styles.get(app.wb.sheet(0).style_of(1, 4)).size - 18.0).abs() < 0.01);

    // 5) Ctrl+Enter multi-cell fill -> F4 fills ALL cells of new multi-cell selection
    app.sel = (0, 5);
    app.sel_end = (1, 5);
    app.begin_edit(Some("TAG".into()));
    assert!(app.commit_edit_fill_selection());
    assert_eq!(app.wb.sheet(0).value(0, 5), Value::Text("TAG".into()));
    assert_eq!(app.wb.sheet(0).value(1, 5), Value::Text("TAG".into()));

    app.sel = (0, 6);
    app.sel_end = (2, 6);
    app.repeat_last_action(&ctx);
    assert_eq!(app.wb.sheet(0).value(0, 6), Value::Text("TAG".into()));
    assert_eq!(app.wb.sheet(0).value(1, 6), Value::Text("TAG".into()));
    assert_eq!(app.wb.sheet(0).value(2, 6), Value::Text("TAG".into()));
}

#[test]
fn item12c_fill_down_limit_merges_hidden_user_fallback_and_multi_interval_shortcuts() {
    let env = TestEnv::new("ux-grid-item12c-fill-and-axis");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();

    // 1) fill_down_limit resolves neighbor merge anchor & skips hidden_rows_user
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text_cell("Header"));
        sh.set(1, 0, text_cell("MergedDept"));
        sh.merges.push((1, 0, 4, 0)); // A2:A5 merged (value only in A2)
        sh.set(5, 0, text_cell("Tail"));
        sh.hidden_rows_user.insert(3);
    }
    assert_eq!(
        fill_ops::fill_down_limit(app.wb.sheet(0), 0, 1, 1),
        5,
        "double-click fill must traverse vertical merge on neighbor col and skip hidden_rows_user"
    );

    // 2) fill_down_limit falls back to contiguous non-blank below when both neighbors are empty
    {
        let sh = app.wb.sheet_mut(0);
        sh.hidden_rows_user.clear();
        sh.set(0, 5, num_cell(1.0));
        sh.set(1, 5, num_cell(2.0));
        sh.set(2, 5, num_cell(3.0));
        sh.set(3, 5, num_cell(4.0));
        sh.hidden_rows_user.insert(2);
    }
    assert_eq!(
        fill_ops::fill_down_limit(app.wb.sheet(0), 0, 5, 5),
        3,
        "fallback to selection column below must scan contiguous non-blank rows skipping hidden_rows_user"
    );

    // 3) Ctrl+9 / Ctrl+Shift+9 and Ctrl+0 / Ctrl+Shift+0 honor extra_sel multi-intervals
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    app2.new_document();
    for r in 0..6u32 {
        app2.wb.sheet_mut(0).set(r, 0, text_cell(&format!("R{r}")));
    }
    let _ = run_grid_frame(&mut app2, &ctx, vec![], Modifiers::NONE);

    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Modifiers::NONE
    };
    let ctrl_shift = Modifiers {
        ctrl: true,
        command: true,
        shift: true,
        ..Modifiers::NONE
    };

    app2.sel = (1, 0);
    app2.sel_end = (1, 16_383);
    app2.doc.view.extra_sel = vec![(4, 0, 4, 16_383)];
    let _ = run_grid_frame(&mut app2, &ctx, vec![key_ev(Key::Num9, true, ctrl)], ctrl);
    assert!(app2.wb.sheet(0).hidden_rows_user.contains(&1));
    assert!(app2.wb.sheet(0).hidden_rows_user.contains(&4));
    assert!(!app2.wb.sheet(0).hidden_rows_user.contains(&2));

    let _ = run_grid_frame(&mut app2, &ctx, vec![key_ev(Key::Num9, true, ctrl_shift)], ctrl_shift);
    assert!(!app2.wb.sheet(0).hidden_rows_user.contains(&1));
    assert!(!app2.wb.sheet(0).hidden_rows_user.contains(&4));

    app2.sel = (0, 1);
    app2.sel_end = (1_048_575, 1);
    app2.doc.view.extra_sel = vec![(0, 3, 1_048_575, 3)];
    let _ = run_grid_frame(&mut app2, &ctx, vec![key_ev(Key::Num0, true, ctrl)], ctrl);
    assert!(app2.wb.sheet(0).hidden_cols.contains(&1));
    assert!(app2.wb.sheet(0).hidden_cols.contains(&3));
    assert!(!app2.wb.sheet(0).hidden_cols.contains(&2));

    let _ = run_grid_frame(&mut app2, &ctx, vec![key_ev(Key::Num0, true, ctrl_shift)], ctrl_shift);
    assert!(!app2.wb.sheet(0).hidden_cols.contains(&1));
    assert!(!app2.wb.sheet(0).hidden_cols.contains(&3));

    // 4) Ctrl++ (Ctrl+Shift+=) and Ctrl+- honor extra_sel multi-intervals
    app2.sel = (1, 0);
    app2.sel_end = (1, 16_383);
    app2.doc.view.extra_sel = vec![(3, 0, 3, 16_383)];
    let _ = run_grid_frame(&mut app2, &ctx, vec![key_ev(Key::Equals, true, ctrl_shift)], ctrl_shift);
    // Row 0 = R0, Row 1 = blank (inserted), Row 2 = R1, Row 3 = R2, Row 4 = blank (inserted), Row 5 = R3
    assert_eq!(app2.wb.sheet(0).value(0, 0), Value::Text("R0".into()));
    assert_eq!(app2.wb.sheet(0).value(1, 0), Value::Empty);
    assert_eq!(app2.wb.sheet(0).value(2, 0), Value::Text("R1".into()));
    assert_eq!(app2.wb.sheet(0).value(4, 0), Value::Empty);
    assert_eq!(app2.wb.sheet(0).value(5, 0), Value::Text("R3".into()));

    assert!(app2.apply_undo(false));
    assert_eq!(app2.wb.sheet(0).value(1, 0), Value::Text("R1".into()));
    assert_eq!(app2.wb.sheet(0).value(3, 0), Value::Text("R3".into()));

    app2.sel = (1, 0);
    app2.sel_end = (1, 16_383);
    app2.doc.view.extra_sel = vec![(3, 0, 3, 16_383)];
    let _ = run_grid_frame(&mut app2, &ctx, vec![key_ev(Key::Minus, true, ctrl)], ctrl);
    // Deleted R1 and R3 -> remaining: R0, R2, R4, R5
    assert_eq!(app2.wb.sheet(0).value(0, 0), Value::Text("R0".into()));
    assert_eq!(app2.wb.sheet(0).value(1, 0), Value::Text("R2".into()));
    assert_eq!(app2.wb.sheet(0).value(2, 0), Value::Text("R4".into()));
    assert_eq!(app2.wb.sheet(0).value(3, 0), Value::Text("R5".into()));
}

#[test]
fn item12d_bottom_tab_plus_button_inserts_after_active_sheet() {
    let env = TestEnv::new("ux-grid-item12d-tab-plus");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.new_document();
    app.wb.sheets[0].name = "Alpha".into();
    app.wb.sheets.push(Sheet::new("Beta"));
    app.wb.sheets.push(Sheet::new("Gamma"));
    app.switch_sheet_view(0);

    let run_bar = |app: &mut SheetApp, events: Vec<egui::Event>| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 420.0))),
                events,
                ..Default::default()
            },
            |ctx| app.draw_wps_bottom_bar(ctx),
        )
    };
    let _ = run_bar(&mut app, vec![]);
    let plus_pos = ctx
        .read_response(egui::Id::new("newsheet"))
        .expect("bottom tab bar '+' button must exist")
        .rect
        .center();
    let _ = run_bar(
        &mut app,
        vec![egui::Event::PointerMoved(plus_pos), ptr_btn(plus_pos, true, Modifiers::NONE)],
    );
    let _ = run_bar(
        &mut app,
        vec![egui::Event::PointerMoved(plus_pos), ptr_btn(plus_pos, false, Modifiers::NONE)],
    );

    let names: Vec<String> = app.wb.sheets.iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, vec!["Alpha", "Sheet4", "Beta", "Gamma"]);
    assert_eq!(app.sheet_idx, 1, "new sheet must be inserted immediately after active sheet");
}

#[test]
fn moving_the_selection_does_not_parse_every_defined_name_again() {
    let _env = crate::test_env::TestEnv::new("name-box-selection-moves");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    for k in 0..50u32 {
        app.wb.names.push((format!("Item{k}"), None, format!("Sheet1!$B${}", k + 1)));
    }
    app.wb.names.push(("Second".into(), None, "Sheet1!$B$1".into()));
    app.wb.names.push(("Mine".into(), Some(0), "$B$3".into()));
    app.wb.names.push(("Moved".into(), None, "Other!$B$9".into()));
    let builds = || crate::NAME_BOX_BUILDS.with(|n| n.get());
    let select = |app: &mut SheetApp, r: u32| {
        app.sel = (r, 1);
        app.sel_end = (r, 1);
        app.matching_defined_name_for_sel()
    };
    let before = builds();
    assert_eq!(select(&mut app, 0).as_deref(), Some("Item0"), "the first name of a cell wins");
    assert_eq!(select(&mut app, 2).as_deref(), Some("Mine"), "a name of this sheet wins");
    for r in 3..50 {
        assert_eq!(select(&mut app, r), Some(format!("Item{r}")));
        app.doc_gen += 1;
    }
    assert_eq!(builds(), before + 1, "neither moving nor editing cells changes the names");
    app.wb.names[4].2 = "Sheet1!$B$90".into();
    app.doc_gen += 1;
    assert_eq!(select(&mut app, 4), None);
    assert_eq!(select(&mut app, 89).as_deref(), Some("Item4"));
    app.sheet_idx = 1;
    assert_eq!(select(&mut app, 8).as_deref(), Some("Moved"));
}
