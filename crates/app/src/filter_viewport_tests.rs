use super::*;
use sheetcore::cell_shift_patch::OverlayFilter;
use sheetcore::sort_filter::{CmpOp, Filter};
use sheetcore::style::CellStyle;
use sheetcore::sync::SheetMetaKind;
use sheetcore::table::Table;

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

fn make_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.interaction.last_view = egui::vec2(1200.0, 600.0);
    app
}

fn populate_10k_sheet(app: &mut SheetApp, header_row: u32, data_rows: u32, match_every: u32) {
    let sh = app.wb.sheet_mut(0);
    for r in 0..header_row {
        sh.set(r, 0, cell_text(&format!("Banner{r}")));
    }
    sh.set(header_row, 0, cell_text("Group"));
    sh.set(header_row, 1, cell_text("Score"));
    sh.set(header_row, 2, cell_text("Tag"));
    for i in 1..=data_rows {
        let r = header_row + i;
        let is_match = if match_every == 0 {
            i <= 2_000
        } else {
            i % match_every == 0
        };
        sh.set(r, 0, cell_text(if is_match { "MATCH" } else { "OTHER" }));
        sh.set(r, 1, cell_num(i as f64));
        sh.set(r, 2, cell_text(if i % 10 == 0 { "TEN" } else { "STD" }));
    }
    sh.filter = Some(Filter::new(header_row, 0, header_row + data_rows, 2));
}

fn open_popup_loaded(
    app: &mut SheetApp,
    ctx: &egui::Context,
    range: (u32, u32, u32, u32),
    col: u32,
) {
    let mut popup = FilterPopup::open_for_range_in_workbook(
        &app.wb,
        app.sheet_idx,
        app.doc_gen,
        range,
        col,
        egui::pos2(80.0, 60.0),
        Some(ctx.clone()),
    )
    .expect("open filter popup");
    if let Some(rx) = popup.loading.take() {
        popup.list = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("popup list worker finished");
    }
    if let Some(rx) = popup.meta_loading.take() {
        let meta = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("popup meta worker finished");
        if let Some(f) = app.wb.sheet(app.sheet_idx).filter_for_range(range) {
            popup.set_filter_meta(f, meta);
        }
    }
    app.dialogs.data.filter_popup = Some(popup);
}

fn run_filter_frame(
    app: &mut SheetApp,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
) -> egui::FullOutput {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 720.0));
    ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        },
        |ctx| app.filter_dialog(ctx),
    )
}

fn find_label_center(out: &egui::FullOutput, needle: &str) -> egui::Pos2 {
    fn walk_shape(shape: &egui::Shape, needle: &str) -> Option<egui::Pos2> {
        match shape {
            egui::Shape::Text(t) if t.galley.text().contains(needle) => {
                Some(t.visual_bounding_rect().center())
            }
            egui::Shape::Vec(v) => v.iter().rev().find_map(|s| walk_shape(s, needle)),
            _ => None,
        }
    }
    out.shapes
        .iter()
        .rev()
        .find_map(|cs| walk_shape(&cs.shape, needle))
        .unwrap_or_else(|| panic!("label '{needle}' not found in shapes"))
}

fn click_pos(app: &mut SheetApp, ctx: &egui::Context, pos: egui::Pos2) -> egui::FullOutput {
    let _ = run_filter_frame(app, ctx, vec![egui::Event::PointerMoved(pos)]);
    let _ = run_filter_frame(
        app,
        ctx,
        vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    run_filter_frame(
        app,
        ctx,
        vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
    )
}

fn apply_popup_search_enter(
    app: &mut SheetApp,
    ctx: &egui::Context,
    range: (u32, u32, u32, u32),
    col: u32,
    query: &str,
) {
    open_popup_loaded(app, ctx, range, col);
    let _ = run_filter_frame(app, ctx, vec![]);
    let _ = run_filter_frame(app, ctx, vec![]);
    let _ = run_filter_frame(app, ctx, vec![egui::Event::Text(query.into())]);
    let _ = run_filter_frame(
        app,
        ctx,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert!(
        app.dialogs.data.filter_popup.is_none(),
        "Enter in filter search box must apply and close popup"
    );
}

#[test]
fn filter_apply_10k_to_2k_jumps_to_first_screen_frozen_unfrozen_and_relocates_sel() {
    let _env = crate::test_env::TestEnv::new("filter-viewport-10k-to-2k");

    // 1. Frozen header (fy = 1, r1 = 0): 10,000 rows scrolled to row 8,000 -> filter down to 2,000 rows.
    {
        let ctx = egui::Context::default();
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 0, 10_000, 0);
        app.wb.sheet_mut(0).freeze = Some((1, 0));
        let (_, old_rows) = app.view_axes();
        let old_frozen_h = old_rows.pos(1);
        app.doc.view.scroll = egui::vec2(345.0, old_rows.pos(8_000) - old_frozen_h);
        app.interaction.scroll_target = Some(egui::vec2(345.0, old_rows.pos(8_500)));
        app.sel = (8_000, 1);
        app.sel_end = (8_000, 1);

        apply_popup_search_enter(&mut app, &ctx, (0, 0, 10_000, 2), 0, "MATCH");

        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000);
        assert_eq!(app.doc.view.scroll.y, 0.0, "frozen filter must jump to scroll.y = 0");
        assert_eq!(app.doc.view.scroll.x, 345.0, "horizontal scroll must stay unchanged");
        assert!(app.interaction.scroll_target.is_none(), "smooth scroll target must be cleared");
        assert_eq!(app.sel, (8_000, 1), "filter apply must preserve active cell even when hidden (Excel/WPS behavior)");
        assert_eq!(app.sel_end, (8_000, 1), "preserved single selection must keep sel_end == sel");

        // Clearing the filter and pressing Arrow Down returns cleanly from row 8,000 -> 8,001.
        assert!(app.clear_filter_criteria());
        assert_eq!(app.sel, (8_000, 1));
        app.move_selection_by(1, 0);
        assert_eq!(app.sel, (8_001, 1));
    }

    // 2. Unfrozen header at row 5 (fy = 0, r1 = 5): aligns header row 5 to top of body.
    {
        let ctx = egui::Context::default();
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 5, 10_000, 0);
        let (_, old_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(210.0, old_rows.pos(8_005));
        app.interaction.scroll_target = Some(egui::vec2(210.0, old_rows.pos(8_200)));
        app.sel = (8_005, 2);
        app.sel_end = (8_005, 2);

        apply_popup_search_enter(&mut app, &ctx, (5, 0, 10_005, 2), 0, "MATCH");

        let (_, new_rows) = app.view_axes();
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000);
        assert!(
            (app.doc.view.scroll.y - new_rows.pos(5)).abs() < 0.01,
            "unfrozen header row 5 must align to top of body: got {}, want {}",
            app.doc.view.scroll.y,
            new_rows.pos(5)
        );
        assert_eq!(app.doc.view.scroll.x, 210.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (8_005, 2));
        assert_eq!(app.sel_end, (8_005, 2));
    }

    // 3. TopN / Dynamic / Custom / Color popup paths also jump to first screen & clear scroll_target.
    {
        let ctx = egui::Context::default();
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 0, 1_000, 5);
        app.wb.sheet_mut(0).freeze = Some((1, 0));
        let range = (0, 0, 1_000, 2);

        // 3a. TopN via top_dlg OK button
        let (_, rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(120.0, rows.pos(900));
        app.interaction.scroll_target = Some(egui::vec2(120.0, rows.pos(950)));
        app.sel = (10, 1); // Score=10 will be hidden by Top 50 (scores 951..=1000)
        app.sel_end = app.sel;
        open_popup_loaded(&mut app, &ctx, range, 1);
        app.dialogs.data.filter_popup.as_mut().unwrap().top_dlg = Some((true, false, 50));
        let _ = run_filter_frame(&mut app, &ctx, vec![]);
        let out = run_filter_frame(&mut app, &ctx, vec![]);
        let ok_pos = find_label_center(&out, "确定");
        let _ = click_pos(&mut app, &ctx, ok_pos);
        assert!(app.dialogs.data.filter_popup.is_none());
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 950);
        assert_eq!(app.doc.view.scroll.y, 0.0);
        assert_eq!(app.doc.view.scroll.x, 120.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (10, 1), "Top-50 filter must preserve original active cell");

        // 3b. Custom filter via crit_dlg OK button (and active cell already matching stays put)
        app.clear_filter_criteria();
        let (_, rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(88.0, rows.pos(800));
        app.interaction.scroll_target = Some(egui::vec2(88.0, rows.pos(850)));
        app.sel = (50, 1); // Score=50 still matches <= 100!
        app.sel_end = app.sel;
        open_popup_loaded(&mut app, &ctx, range, 1);
        app.dialogs.data.filter_popup.as_mut().unwrap().crit_dlg =
            Some((CmpOp::Le, "100".into(), String::new()));
        let _ = run_filter_frame(&mut app, &ctx, vec![]);
        let out = run_filter_frame(&mut app, &ctx, vec![]);
        let ok_pos = find_label_center(&out, "确定");
        let _ = click_pos(&mut app, &ctx, ok_pos);
        assert!(app.dialogs.data.filter_popup.is_none());
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 900);
        assert_eq!(app.doc.view.scroll.y, 0.0);
        assert_eq!(app.doc.view.scroll.x, 88.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (50, 1), "already-matching active cell must not be needlessly moved");

        // 3c. Dynamic filter ("高于平均值" via ops_open submenu) jumps to first screen
        app.clear_filter_criteria();
        let (_, rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(77.0, rows.pos(900));
        app.interaction.scroll_target = Some(egui::vec2(77.0, rows.pos(920)));
        app.sel = (10, 1); // Score=10 is below average 500.5 -> becomes hidden
        app.sel_end = app.sel;
        open_popup_loaded(&mut app, &ctx, range, 1);
        if let Some(st) = app.dialogs.data.filter_popup.as_mut() {
            st.ops_open = true;
            st.ops_anchor = egui::pos2(360.0, 120.0);
        }
        let _ = run_filter_frame(&mut app, &ctx, vec![]);
        let out = run_filter_frame(&mut app, &ctx, vec![]);
        let dyn_pos = find_label_center(&out, "高于平均值");
        let _ = click_pos(&mut app, &ctx, dyn_pos);
        assert!(app.dialogs.data.filter_popup.is_none());
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 500);
        assert_eq!(app.doc.view.scroll.y, 0.0);
        assert_eq!(app.doc.view.scroll.x, 77.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (10, 1));

        // 3d. Hover "仅筛选此项" in value list jumps to first screen
        app.clear_filter_criteria();
        let (_, rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(66.0, rows.pos(900));
        app.interaction.scroll_target = Some(egui::vec2(66.0, rows.pos(920)));
        app.sel = (2, 0); // row 2 is "OTHER" -> hidden when keeping only "MATCH"
        app.sel_end = app.sel;
        open_popup_loaded(&mut app, &ctx, range, 0);
        let _ = run_filter_frame(&mut app, &ctx, vec![]);
        let out = run_filter_frame(&mut app, &ctx, vec![]);
        let match_pos = find_label_center(&out, "MATCH");
        let out_hover = run_filter_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(match_pos)]);
        let only_pos = find_label_center(&out_hover, "仅筛选此项");
        let _ = click_pos(&mut app, &ctx, only_pos);
        assert!(app.dialogs.data.filter_popup.is_none());
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 800);
        assert_eq!(app.doc.view.scroll.y, 0.0);
        assert_eq!(app.doc.view.scroll.x, 66.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (2, 0));

        // 3e. Protected sheet (ProtOp::AutoFilter denied) leaves viewport and selection untouched
        let mut prot = sheetcore::protection::SheetProtection::default();
        prot.perms.auto_filter = false;
        app.wb.sheet_mut(0).protection = Some(prot);
        let (_, rows) = app.view_axes();
        let saved_scroll = egui::vec2(66.0, rows.pos(500));
        app.doc.view.scroll = saved_scroll;
        app.sel = (500, 0);
        app.sel_end = (500, 0);
        assert!(!app.clear_filter_criteria());
        assert_eq!(app.doc.view.scroll, saved_scroll);
        assert_eq!(app.sel, (500, 0));
    }
}

#[test]
fn filter_zero_match_lands_on_header_and_clearing_never_teleports_to_blank_void() {
    let _env = crate::test_env::TestEnv::new("filter-viewport-zero-match");

    // 1. Frozen header (fy = 1, r1 = 0)
    {
        let ctx = egui::Context::default();
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 0, 10_000, 0);
        app.wb.sheet_mut(0).freeze = Some((1, 0));
        let range = (0, 0, 10_000, 2);
        let (_, old_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(180.0, old_rows.pos(8_000));
        app.interaction.scroll_target = Some(egui::vec2(180.0, old_rows.pos(8_100)));
        app.sel = (8_000, 2);
        app.sel_end = (8_000, 2);

        open_popup_loaded(&mut app, &ctx, range, 0);
        app.dialogs.data.filter_popup.as_mut().unwrap().crit_dlg =
            Some((CmpOp::Eq, "NO_SUCH_VALUE".into(), String::new()));
        let _ = run_filter_frame(&mut app, &ctx, vec![]);
        let out = run_filter_frame(&mut app, &ctx, vec![]);
        let ok_pos = find_label_center(&out, "确定");
        let _ = click_pos(&mut app, &ctx, ok_pos);

        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 10_000);
        assert_eq!(app.doc.view.scroll.y, 0.0);
        assert_eq!(app.doc.view.scroll.x, 180.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (8_000, 2), "0-match filter must preserve active cell while viewport lands at header");
        assert_eq!(app.sel_end, (8_000, 2));

        // Clearing the 0-match filter must stay at top (scroll.y == 0), NOT jump to row 10,001!
        assert!(app.clear_filter_criteria());
        assert!(app.wb.sheet(0).hidden_rows.is_empty());
        assert_eq!(
            app.doc.view.scroll.y, 0.0,
            "clearing 0-match frozen filter must not teleport into blank void"
        );
        assert_eq!(app.doc.view.scroll.x, 180.0);

        // Undo brings back 0-match cleanly; even if cursor stepped onto blank row 10,001,
        // disabling or undoing must not jump to row 10,001.
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 10_000);
        assert_eq!(app.doc.view.scroll.y, 0.0);
        app.sel = (10_001, 2);
        app.sel_end = (10_001, 2);
        assert!(app.disable_filter());
        assert!(app.wb.sheet(0).hidden_rows.is_empty());
        assert_eq!(
            app.doc.view.scroll.y, 0.0,
            "disabling 0-match filter with cursor on trailing blank row must not jump to row 10,001"
        );
    }

    // 2. Unfrozen header at row 5 (fy = 0, r1 = 5)
    {
        let ctx = egui::Context::default();
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 5, 10_000, 0);
        let range = (5, 0, 10_005, 2);
        let (_, old_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(90.0, old_rows.pos(8_005));
        app.sel = (8_005, 1);
        app.sel_end = (8_005, 1);

        open_popup_loaded(&mut app, &ctx, range, 0);
        app.dialogs.data.filter_popup.as_mut().unwrap().crit_dlg =
            Some((CmpOp::Eq, "NO_SUCH_VALUE".into(), String::new()));
        let _ = run_filter_frame(&mut app, &ctx, vec![]);
        let out = run_filter_frame(&mut app, &ctx, vec![]);
        let ok_pos = find_label_center(&out, "确定");
        let _ = click_pos(&mut app, &ctx, ok_pos);

        let (_, new_rows) = app.view_axes();
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 10_000);
        assert!((app.doc.view.scroll.y - new_rows.pos(5)).abs() < 0.01);
        assert_eq!(app.sel, (8_005, 1));
        assert_eq!(app.doc.view.scroll.x, 90.0);

        assert!(app.clear_filter_criteria());
        let (_, cleared_rows) = app.view_axes();
        assert!((app.doc.view.scroll.y - cleared_rows.pos(5)).abs() < 0.01);
        assert_eq!(app.doc.view.scroll.x, 90.0);
    }
}

#[test]
fn right_click_cell_filter_value_fill_font_color_anchors_clicked_row_in_place() {
    let _env = crate::test_env::TestEnv::new("filter-viewport-cell-anchor");
    let ctx = egui::Context::default();
    let mut app = make_app(&ctx);
    let styled_sid = app.wb.styles.intern(CellStyle {
        fill: Some([255, 242, 204]),
        color: [192, 0, 0],
        ..Default::default()
    });
    populate_10k_sheet(&mut app, 0, 10_000, 5);
    {
        let sh = app.wb.sheet_mut(0);
        sh.freeze = Some((1, 0));
        // Every 5th row gets yellow fill + red font on col 0 (2,000 matching rows total).
        for i in (5..=10_000u32).step_by(5) {
            sh.set_style(i, 0, styled_sid);
        }
    }
    // Also test non-100% zoom (125%) so pixel geometry scaling is verified.
    app.doc.view.zoom = 1.25;

    for (label, action) in [
        ("value", SheetApp::filter_by_cell_value as fn(&mut SheetApp)),
        ("fill_color", SheetApp::filter_by_cell_fill_color as fn(&mut SheetApp)),
        ("font_color", SheetApp::filter_by_cell_font_color as fn(&mut SheetApp)),
    ] {
        let _ = app.clear_filter_criteria();
        let (_, old_rows) = app.view_axes();
        let old_frozen_h = old_rows.pos(1);
        let target_rel_y = 220.0_f32;
        app.doc.view.scroll = egui::vec2(275.0, old_rows.pos(8_000) - old_frozen_h - target_rel_y);
        app.interaction.scroll_target = Some(egui::vec2(275.0, old_rows.pos(9_000)));
        app.sel = (8_000, 0);
        app.sel_end = (8_000, 0);

        action(&mut app);

        let (_, new_rows) = app.view_axes();
        let new_frozen_h = new_rows.pos(1);
        let new_rel_y = new_rows.pos(8_000) - new_frozen_h - app.doc.view.scroll.y;
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000, "{label}: 2,000 rows should remain");
        assert!(
            (new_rel_y - target_rel_y).abs() < 0.05,
            "{label}: right-clicked row 8000 must stay at exact rel_y {target_rel_y}, got {new_rel_y}"
        );
        assert_eq!(app.doc.view.scroll.x, 275.0, "{label}: scroll.x must be preserved");
        assert!(app.interaction.scroll_target.is_none(), "{label}: scroll_target cleared");
        assert_eq!(app.sel, (8_000, 0), "{label}: active cell stays on right-clicked cell");
    }

    // Merged cell right-click on slave row (8000) resolves through merge anchor (7999).
    {
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 0, 10_000, 5);
        {
            let sh = app.wb.sheet_mut(0);
            sh.freeze = Some((1, 0));
            sh.set(7_999, 0, cell_text("MATCH"));
            sh.set(8_000, 0, Cell::default());
            sh.set(8_001, 0, Cell::default());
            sh.merges.push((7_999, 0, 8_001, 0));
        }
        let (_, old_rows) = app.view_axes();
        let old_frozen_h = old_rows.pos(1);
        let target_rel_y = 198.0_f32;
        app.doc.view.scroll = egui::vec2(50.0, old_rows.pos(7_999) - old_frozen_h - target_rel_y);
        app.sel = (8_000, 0); // slave cell inside merge 7999..=8001
        app.sel_end = (8_000, 0);

        app.filter_by_cell_value();

        let (_, new_rows) = app.view_axes();
        let new_frozen_h = new_rows.pos(1);
        let new_rel_y = new_rows.pos(7_999) - new_frozen_h - app.doc.view.scroll.y;
        assert!(
            (new_rel_y - target_rel_y).abs() < 0.05,
            "merged cell anchor row 7999 must stay at {target_rel_y}, got {new_rel_y}"
        );
        assert_eq!(app.doc.view.scroll.x, 50.0);
    }

    // Frozen cell right-click while scrolled into tail must not stay stranded in blank void.
    {
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 0, 10_000, 0);
        app.wb.sheet_mut(0).freeze = Some((2, 0)); // header row 0 + data row 1 frozen
        let (_, old_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(40.0, old_rows.pos(8_000));
        app.sel = (1, 0); // frozen data row "MATCH" (only rows 1..=2000 match)
        app.sel_end = (1, 0);

        app.filter_by_cell_value();

        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000);
        assert_eq!(
            app.doc.view.scroll.y, 0.0,
            "frozen-pane right-click filter must reset overscrolled body out of blank void"
        );
        assert_eq!(app.doc.view.scroll.x, 40.0);
    }
}

#[test]
fn clear_disable_column_clear_undo_redo_preserve_logical_row_and_guard_hidden_redo() {
    let _env = crate::test_env::TestEnv::new("filter-viewport-clear-undo-redo");
    let ctx = egui::Context::default();
    let mut app = make_app(&ctx);
    populate_10k_sheet(&mut app, 0, 10_000, 5);
    app.wb.sheet_mut(0).freeze = Some((1, 0));
    let range = (0, 0, 10_000, 2);

    // Apply filter on col 0 ("MATCH" -> every 5th row = 2,000 visible rows).
    apply_popup_search_enter(&mut app, &ctx, range, 0, "MATCH");
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000);

    // Navigate to visible row 5,000 at rel_y = 220.0 px.
    let (_, filtered_rows) = app.view_axes();
    let frozen_h = filtered_rows.pos(1);
    let target_rel_y = 220.0_f32;
    app.doc.view.scroll = egui::vec2(190.0, filtered_rows.pos(5_000) - frozen_h - target_rel_y);
    app.interaction.scroll_target = Some(egui::vec2(190.0, 0.0));
    app.sel = (5_000, 1);
    app.sel_end = (5_000, 1);

    // 1. clear_filter_criteria preserves row 5,000 at exact rel_y = 220.0.
    assert!(app.clear_filter_criteria());
    assert!(app.wb.sheet(0).hidden_rows.is_empty());
    {
        let (_, rows) = app.view_axes();
        let rel_y = rows.pos(5_000) - rows.pos(1) - app.doc.view.scroll.y;
        assert!(
            (rel_y - target_rel_y).abs() < 0.05,
            "clear_filter_criteria must anchor row 5000 at {target_rel_y}, got {rel_y}"
        );
        assert_eq!(app.doc.view.scroll.x, 190.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (5_000, 1));
    }

    // 2. Undo clear (re-applies filter while row 5,000 is STILL visible) preserves row 5,000 at rel_y = 220.0!
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000);
    {
        let (_, rows) = app.view_axes();
        let rel_y = rows.pos(5_000) - rows.pos(1) - app.doc.view.scroll.y;
        assert!(
            (rel_y - target_rel_y).abs() < 0.05,
            "undoing clear must keep visible row 5000 at {target_rel_y}, got {rel_y}"
        );
        assert_eq!(app.doc.view.scroll.x, 190.0);
        assert_eq!(app.sel, (5_000, 1));
    }

    // 3. Column clear in filter popup preserves row 5,000 at exact rel_y when clearing col 2
    //    while col 0 remains filtered!
    apply_popup_search_enter(&mut app, &ctx, range, 2, "TEN");
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 9_000);
    {
        let (_, rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(190.0, rows.pos(5_000) - rows.pos(1) - 176.0);
        app.sel = (5_000, 2);
        app.sel_end = (5_000, 2);
    }
    open_popup_loaded(&mut app, &ctx, range, 2);
    let out = run_filter_frame(&mut app, &ctx, vec![]);
    let clear_pos = find_label_center(&out, "清除筛选");
    let _ = click_pos(&mut app, &ctx, clear_pos);
    assert!(app.dialogs.data.filter_popup.is_none());
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000);
    {
        let (_, rows) = app.view_axes();
        let rel_y = rows.pos(5_000) - rows.pos(1) - app.doc.view.scroll.y;
        assert!(
            (rel_y - 176.0).abs() < 0.05,
            "column-clear in popup must anchor row 5000 at 176.0, got {rel_y}"
        );
        assert_eq!(app.doc.view.scroll.x, 190.0);
    }

    // 4. disable_filter with active cell in frozen header uses top visible body row as anchor.
    {
        let (_, rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(215.0, rows.pos(5_000) - rows.pos(1));
        app.sel = (0, 0); // frozen header row
        app.sel_end = (0, 0);
    }
    assert!(app.disable_filter());
    assert!(app.wb.sheet(0).hidden_rows.is_empty());
    {
        let (_, rows) = app.view_axes();
        let top_r = rows.index_at(rows.pos(1) + app.doc.view.scroll.y);
        assert_eq!(top_r, 5_000, "disable_filter must keep top body row 5000 anchored");
        assert_eq!(app.doc.view.scroll.x, 215.0);
    }

    // 5. Undo / Redo when Redo hides user's current row and would fall into blank void.
    {
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 0, 10_000, 0); // matches rows 1..=2000 only
        app.wb.sheet_mut(0).freeze = Some((1, 0));
        apply_popup_search_enter(&mut app, &ctx, range, 0, "MATCH");
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000);

        // Undo filter -> all 10,000 rows visible; user scrolls to row 8,000.
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).hidden_rows.is_empty());
        let (_, unfilt_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(123.0, unfilt_rows.pos(8_000) - unfilt_rows.pos(1) - 220.0);
        app.interaction.scroll_target = Some(egui::vec2(123.0, unfilt_rows.pos(8_200)));
        app.sel = (8_000, 1);
        app.sel_end = (8_000, 1);

        // Redo filter -> rows 2001..=10000 hidden! Viewport must NOT stay stranded at row 8,000.
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000);
        let (_, new_rows) = app.view_axes();
        let top_vis = new_rows.index_at(new_rows.pos(1) + app.doc.view.scroll.y);
        assert!(
            top_vis >= 1 && top_vis <= 2_000,
            "redo hiding current row must not strand viewport in blank void; top_vis={top_vis}"
        );
        assert_eq!(
            app.sel,
            (8_000, 1),
            "redo hiding active cell must still preserve original sel while clamping viewport out of void"
        );
        assert_eq!(app.doc.view.scroll.x, 123.0);
        assert!(app.interaction.scroll_target.is_none());
    }
}

#[test]
fn in_place_advanced_filter_reapply_and_multi_table_filter_position_cleanly() {
    let _env = crate::test_env::TestEnv::new("filter-viewport-adv-reapply-table");
    let ctx = egui::Context::default();

    // 1. In-place Advanced Filter jumps to list header and clear re-anchors.
    {
        let mut app = make_app(&ctx);
        {
            let sh = app.wb.sheet_mut(0);
            sh.freeze = Some((1, 0));
            sh.set(0, 0, cell_text("Group"));
            sh.set(0, 1, cell_text("Val"));
            for r in 1..=5_000u32 {
                sh.set(r, 0, cell_text(if r <= 1_000 { "KEEP" } else { "DROP" }));
                sh.set(r, 1, cell_num(r as f64));
            }
            sh.set(0, 4, cell_text("Group"));
            sh.set(1, 4, cell_text("KEEP"));
        }
        let (_, old_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(150.0, old_rows.pos(4_000));
        app.interaction.scroll_target = Some(egui::vec2(150.0, old_rows.pos(4_100)));
        app.sel = (4_000, 1);
        app.sel_end = (4_000, 1);

        let dlg = AdvFilterDlg {
            list_range: "A1:B5001".into(),
            criteria_range: "E1:E2".into(),
            copy_to: String::new(),
            in_place: true,
            unique_only: false,
            msg: String::new(),
        };
        app.apply_adv_filter_dlg(&dlg).expect("in-place advanced filter succeeds");
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 4_000);
        assert_eq!(app.doc.view.scroll.y, 0.0);
        assert_eq!(app.doc.view.scroll.x, 150.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (4_000, 1));

        // Examine row 500 under advanced filter, then clear_filter_criteria -> row 500 stays anchored!
        let (_, adv_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(150.0, adv_rows.pos(500) - adv_rows.pos(1) - 154.0);
        app.sel = (500, 1);
        app.sel_end = (500, 1);
        assert!(app.clear_filter_criteria());
        let (_, cleared_rows) = app.view_axes();
        let rel_y = cleared_rows.pos(500) - cleared_rows.pos(1) - app.doc.view.scroll.y;
        assert!((rel_y - 154.0).abs() < 0.05, "clearing adv filter anchored row 500: got {rel_y}");
        assert_eq!(app.doc.view.scroll.x, 150.0);
    }

    // 2. reapply_filter jumps to first screen when visibility changes, and is a no-op when unchanged.
    {
        let mut app = make_app(&ctx);
        {
            let sh = app.wb.sheet_mut(0);
            sh.freeze = Some((1, 0));
            sh.set(0, 0, cell_text("Group"));
            for r in 1..=5_000u32 {
                sh.set(r, 0, cell_text("A"));
            }
            let mut f = Filter::new(0, 0, 5_000, 0);
            f.allows.insert(0, ["A".to_string()].into_iter().collect());
            sh.filter = Some(f);
        }
        // Mutate rows 1001..=5000 to "B", scroll to row 4,000, then reapply_filter.
        {
            let sh = app.wb.sheet_mut(0);
            for r in 1_001..=5_000u32 {
                sh.set(r, 0, cell_text("B"));
            }
        }
        let (_, old_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(99.0, old_rows.pos(4_000));
        app.interaction.scroll_target = Some(egui::vec2(99.0, old_rows.pos(4_200)));
        app.sel = (4_000, 0);
        app.sel_end = (4_000, 0);

        assert!(app.reapply_filter());
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 4_000);
        assert_eq!(app.doc.view.scroll.y, 0.0);
        assert_eq!(app.doc.view.scroll.x, 99.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (4_000, 0));

        // Second reapply with no visibility change must not move scroll or selection.
        let (_, rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(99.0, rows.pos(500));
        app.sel = (500, 0);
        app.sel_end = (500, 0);
        assert!(app.reapply_filter());
        assert!((app.doc.view.scroll.y - rows.pos(500)).abs() < 0.01);
        assert_eq!(app.sel, (500, 0));
    }

    // 3. Stacked multi-table filter jumps to Table2's header row 600 (not row 0) and relocates into Table2.
    {
        let mut app = make_app(&ctx);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, cell_text("K1"));
            sh.set(0, 1, cell_text("V1"));
            for r in 1..=200u32 {
                sh.set(r, 0, cell_text("T1"));
                sh.set(r, 1, cell_num(r as f64));
            }
            sh.set(600, 0, cell_text("K2"));
            sh.set(600, 1, cell_text("V2"));
            for i in 1..=4_000u32 {
                let r = 600 + i;
                sh.set(r, 0, cell_text(if i <= 500 { "KEEP" } else { "DROP" }));
                sh.set(r, 1, cell_num(i as f64));
            }
            sh.tables.push(Table {
                name: "Table1".into(),
                display: "Table1".into(),
                range: (0, 0, 200, 1),
                columns: vec!["K1".into(), "V1".into()],
                header_row: true,
                filter: Some(Box::new(Filter::new(0, 0, 200, 1))),
                ..Default::default()
            });
            sh.tables.push(Table {
                name: "Table2".into(),
                display: "Table2".into(),
                range: (600, 0, 4_600, 1),
                columns: vec!["K2".into(), "V2".into()],
                header_row: true,
                filter: Some(Box::new(Filter::new(600, 0, 4_600, 1))),
                ..Default::default()
            });
        }
        let (_, old_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(75.0, old_rows.pos(4_000));
        app.sel = (4_000, 1);
        app.sel_end = (4_000, 1);

        apply_popup_search_enter(&mut app, &ctx, (600, 0, 4_600, 1), 0, "KEEP");

        let (_, new_rows) = app.view_axes();
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 3_500);
        assert!(
            (app.doc.view.scroll.y - new_rows.pos(600)).abs() < 0.01,
            "Table2 filter must align Table2 header row 600 to top of body"
        );
        assert_eq!(app.doc.view.scroll.x, 75.0);
        assert_eq!(app.sel, (4_000, 1), "Table2 filter must preserve active cell while jumping viewport to Table2 header");
    }
}

#[test]
fn remote_collab_filter_gently_reanchors_without_yanking_or_stealing_selection() {
    let _env = crate::test_env::TestEnv::new("filter-viewport-remote-collab");
    let ctx = egui::Context::default();
    let mut app = make_app(&ctx);
    populate_10k_sheet(&mut app, 0, 10_000, 5);
    app.wb.sheet_mut(0).freeze = Some((1, 0));
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));

    // Case A: Remote SheetFilter matches every 5th row while local user is examining row 5,000
    // (which still matches). Must keep row 5,000 at exact rel_y, never yank to 0 or steal sel!
    {
        let (_, old_rows) = app.view_axes();
        let target_rel_y = 220.0_f32;
        app.doc.view.scroll = egui::vec2(300.0, old_rows.pos(5_000) - old_rows.pos(1) - target_rel_y);
        app.interaction.scroll_target = Some(egui::vec2(300.0, old_rows.pos(5_100)));
        app.sel = (5_000, 2);
        app.sel_end = (5_000, 2);

        let before = app.wb.sheet(0).ordinary_filter().cloned();
        let mut after = Filter::new(0, 0, 10_000, 2);
        after.allows.insert(0, ["MATCH".to_string()].into_iter().collect());
        let kind = SheetMetaKind::SheetFilter {
            before: before.as_ref().map(|f| Box::new(OverlayFilter::capture(f))),
            after: Some(Box::new(OverlayFilter::capture(&after))),
            before_hidden: None,
            after_hidden: None,
            after_adv: None,
        };
        app.apply_remote_sheet_meta(0, kind, false, false, false);

        let (_, new_rows) = app.view_axes();
        let rel_y = new_rows.pos(5_000) - new_rows.pos(1) - app.doc.view.scroll.y;
        assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000);
        assert!(
            (rel_y - target_rel_y).abs() < 0.05,
            "remote filter must preserve local user's visible row 5000 at {target_rel_y}, got {rel_y}"
        );
        assert!(app.doc.view.scroll.y > 1_000.0, "remote filter must not yank local peer to top");
        assert_eq!(app.doc.view.scroll.x, 300.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (5_000, 2), "remote filter must never steal local selection");
    }

    // Case B: Remote SheetFilter hides rows 2,001..=10,000 while local user is at row 8,000.
    // Must gently re-anchor out of blank void while STILL keeping local selection intact!
    {
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 0, 10_000, 0); // rows 1..=2000 are MATCH
        app.wb.sheet_mut(0).freeze = Some((1, 0));
        let (_, old_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(300.0, old_rows.pos(8_000) - old_rows.pos(1) - 220.0);
        app.sel = (8_000, 2);
        app.sel_end = (8_000, 2);

        let before = app.wb.sheet(0).ordinary_filter().cloned();
        let mut after = Filter::new(0, 0, 10_000, 2);
        after.allows.insert(0, ["MATCH".to_string()].into_iter().collect());
        let kind = SheetMetaKind::SheetFilter {
            before: before.as_ref().map(|f| Box::new(OverlayFilter::capture(f))),
            after: Some(Box::new(OverlayFilter::capture(&after))),
            before_hidden: None,
            after_hidden: None,
            after_adv: None,
        };
        app.apply_remote_sheet_meta(0, kind, false, false, false);

        let (_, new_rows) = app.view_axes();
        let top_vis = new_rows.index_at(new_rows.pos(1) + app.doc.view.scroll.y);
        assert!(
            top_vis >= 1 && top_vis <= 2_000,
            "remote filter must prevent local viewport from drifting into blank void; top_vis={top_vis}"
        );
        assert_eq!(app.sel, (8_000, 2), "remote filter must NEVER steal local selection");
        assert_eq!(app.doc.view.scroll.x, 300.0);
    }

    // Case C: Remote TableFilter on an inactive sheet (sheet 1) leaves active sheet 0 untouched.
    {
        let sh1 = app.wb.sheet_mut(1);
        sh1.set(0, 0, cell_text("K"));
        for r in 1..=100u32 {
            sh1.set(r, 0, cell_text(if r <= 10 { "A" } else { "B" }));
        }
        let mut tf = Filter::new(0, 0, 100, 0);
        sh1.tables.push(Table {
            name: "RemoteTbl".into(),
            display: "RemoteTbl".into(),
            range: (0, 0, 100, 0),
            columns: vec!["K".into()],
            header_row: true,
            filter: Some(Box::new(tf.clone())),
            ..Default::default()
        });
        tf.allows.insert(0, ["A".to_string()].into_iter().collect());

        let saved_scroll = app.doc.view.scroll;
        let saved_sel = app.sel;
        let kind = SheetMetaKind::table_filter("RemoteTbl", (0, 0, 100, 0), None, Some(&tf));
        app.apply_remote_sheet_meta(1, kind, false, false, false);
        assert_eq!(app.wb.sheet(1).hidden_rows.len(), 90);
        assert_eq!(app.doc.view.scroll, saved_scroll, "inactive sheet remote filter must not move active scroll");
        assert_eq!(app.sel, saved_sel);
    }
}

#[test]
fn split_pane_filter_reanchors_split_scroll_and_split_grid_quadrants_out_of_void() {
    let _env = crate::test_env::TestEnv::new("filter-viewport-split-pane");
    let ctx = egui::Context::default();

    // 1. Direct split_panes + split_scroll (no split_grids cache yet).
    {
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 0, 10_000, 0); // rows 1..=2000 match
        app.wb.sheet_mut(0).freeze = None;
        app.doc.view.split_panes = Some((10, 0));
        let (_, old_rows) = app.view_axes();
        app.doc.view.scroll = egui::vec2(140.0, old_rows.pos(8_000));
        app.doc.view.split_scroll = egui::vec2(60.0, old_rows.pos(8_000));
        app.sel = (8_000, 1);
        app.sel_end = (8_000, 1);

        apply_popup_search_enter(&mut app, &ctx, (0, 0, 10_000, 2), 0, "MATCH");

        let (_, new_rows) = app.view_axes();
        assert_eq!(app.doc.view.scroll.y, 0.0);
        assert_eq!(app.doc.view.scroll.x, 140.0);
        assert!(
            new_rows.index_at(app.doc.view.split_scroll.y) <= 2_000,
            "split_scroll.y must not stay stranded in blank void: got {}",
            app.doc.view.split_scroll.y
        );
        assert_eq!(app.doc.view.split_scroll.x, 60.0, "split_scroll.x must be preserved");
    }

    // 2. Real draw_grid_pane / draw_split_grid frame with populated workspace.split_grids:
    //    applying filter updates all quadrants so the next rendered frame does NOT snap back to row 8,000!
    {
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 0, 10_000, 0);
        app.wb.sheet_mut(0).freeze = None;
        app.doc.view.split_panes = Some((10, 0));
        let (_, old_rows) = app.view_axes();
        let far_y = old_rows.pos(8_000);
        app.doc.view.scroll = egui::vec2(100.0, far_y);
        app.doc.view.split_scroll = egui::vec2(50.0, far_y);

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 600.0));
        let render_grid = |app: &mut SheetApp| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        app.draw_grid_pane(ui, ctx, false);
                    });
                },
            );
        };
        render_grid(&mut app);
        let key = (app.doc_uid, app.wb.sheet(0).identity);
        assert!(app.workspace.split_grids.contains_key(&key), "split_grids must be populated");

        // Now filter down to 2,000 rows while both panes were scrolled to row 8,000.
        app.sel = (8_000, 0);
        app.sel_end = (8_000, 0);
        apply_popup_search_enter(&mut app, &ctx, (0, 0, 10_000, 2), 0, "MATCH");

        // Render another split-grid frame and verify neither active nor top pane snaps back to blank void!
        render_grid(&mut app);
        let (_, new_rows) = app.view_axes();
        assert!(
            new_rows.index_at(app.doc.view.scroll.y) <= 2_000,
            "active split pane must stay in filtered rows after redraw: scroll.y={}",
            app.doc.view.scroll.y
        );
        assert!(
            new_rows.index_at(app.doc.view.split_scroll.y) <= 2_000,
            "top split pane must stay in filtered rows after redraw: split_scroll.y={}",
            app.doc.view.split_scroll.y
        );
        let (_, offsets) = app.workspace.split_grids[&key].active_and_offsets();
        for (i, off) in offsets.iter().enumerate() {
            assert!(
                new_rows.index_at(off.y) <= 2_000,
                "split quadrant {i} must not stay stranded in blank void: y={}",
                off.y
            );
        }
    }
}

#[test]
fn frozen_zero_match_filter_with_footer_or_second_table_below_stays_at_top_on_clear_disable_undo() {
    let _env = crate::test_env::TestEnv::new("filter-viewport-zero-match-footer");
    let ctx = egui::Context::default();
    let mut app = make_app(&ctx);
    populate_10k_sheet(&mut app, 0, 10_000, 0);
    {
        let sh = app.wb.sheet_mut(0);
        sh.freeze = Some((1, 0));
        // Totals/footer row directly below filter range r2 = 10,000, plus a second summary table below it!
        sh.set(10_001, 0, cell_text("Total"));
        sh.set(10_001, 1, cell_num(999_999.0));
        sh.set(10_005, 0, cell_text("SecondTableHeader"));
        sh.set(10_006, 0, cell_text("SecondTableRow1"));
    }
    let range = (0, 0, 10_000, 2);

    // Apply 0-match filter -> lands at scroll.y == 0.0, sel == (0, 1) (frozen header).
    let (_, old_rows) = app.view_axes();
    app.doc.view.scroll = egui::vec2(140.0, old_rows.pos(8_000));
    app.sel = (8_000, 1);
    app.sel_end = (8_000, 1);
    open_popup_loaded(&mut app, &ctx, range, 0);
    app.dialogs.data.filter_popup.as_mut().unwrap().crit_dlg =
        Some((CmpOp::Eq, "NO_SUCH_VALUE".into(), String::new()));
    let _ = run_filter_frame(&mut app, &ctx, vec![]);
    let out = run_filter_frame(&mut app, &ctx, vec![]);
    let ok_pos = find_label_center(&out, "确定");
    let _ = click_pos(&mut app, &ctx, ok_pos);
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 10_000);
    assert_eq!(app.doc.view.scroll.y, 0.0);
    assert_eq!(app.sel, (8_000, 1));

    // 1. Undo 0-match filter with footer below r2: MUST stay at scroll.y == 0.0 (NOT jump to row 10,001!).
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).hidden_rows.is_empty());
    assert_eq!(
        app.doc.view.scroll.y, 0.0,
        "undoing frozen 0-match filter with footer below r2 must stay at scroll.y == 0.0"
    );
    assert_eq!(app.doc.view.scroll.x, 140.0);

    // 2. Redo 0-match filter, then clear_filter_criteria: MUST stay at scroll.y == 0.0!
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 10_000);
    assert_eq!(app.doc.view.scroll.y, 0.0);
    assert!(app.clear_filter_criteria());
    assert!(app.wb.sheet(0).hidden_rows.is_empty());
    assert_eq!(
        app.doc.view.scroll.y, 0.0,
        "clearing frozen 0-match filter with footer below r2 must stay at scroll.y == 0.0"
    );
    assert_eq!(app.doc.view.scroll.x, 140.0);

    // 3. Undo clear (back to 0-match), then disable_filter: MUST stay at scroll.y == 0.0!
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 10_000);
    assert_eq!(app.doc.view.scroll.y, 0.0);
    assert!(app.disable_filter());
    assert!(app.wb.sheet(0).hidden_rows.is_empty());
    assert_eq!(
        app.doc.view.scroll.y, 0.0,
        "disabling frozen 0-match filter with footer below r2 must stay at scroll.y == 0.0"
    );
    assert_eq!(app.doc.view.scroll.x, 140.0);
}

#[test]
fn page_layout_and_page_break_preview_do_not_map_page_canvas_scroll_through_row_axes() {
    let _env = crate::test_env::TestEnv::new("filter-viewport-page-modes");
    let ctx = egui::Context::default();

    for view_mode in [1u8, 2u8] {
        let mut app = make_app(&ctx);
        populate_10k_sheet(&mut app, 0, 2_000, 5);
        app.doc.view.view_mode = view_mode;
        let range = (0, 0, 2_000, 2);

        // 1. Applying a filter in page view resets scroll.y = 0.0, preserves scroll.x, clears scroll_target, relocates hidden sel.
        app.doc.view.scroll = egui::vec2(160.0, 2_500.0);
        app.interaction.scroll_target = Some(egui::vec2(160.0, 3_000.0));
        app.sel = (2, 1); // row 2 is "OTHER" -> becomes hidden
        app.sel_end = (2, 1);
        apply_popup_search_enter(&mut app, &ctx, range, 0, "MATCH");
        assert_eq!(app.doc.view.scroll.y, 0.0, "view_mode={view_mode}: apply resets scroll.y to 0");
        assert_eq!(app.doc.view.scroll.x, 160.0);
        assert!(app.interaction.scroll_target.is_none());
        assert_eq!(app.sel, (2, 1), "view_mode={view_mode}: apply preserves active cell");

        // 2. Clearing filter in page view preserves page-canvas scroll (does NOT feed page px into rows.pos/index_at!).
        app.doc.view.scroll = egui::vec2(160.0, 1_450.0);
        app.interaction.scroll_target = Some(egui::vec2(160.0, 1_500.0));
        app.sel = (5, 1);
        app.sel_end = (5, 1);
        assert!(app.clear_filter_criteria());
        assert_eq!(
            app.doc.view.scroll,
            egui::vec2(160.0, 1_450.0),
            "view_mode={view_mode}: clear must not corrupt page-canvas scroll via normal-grid rows.pos"
        );
        assert!(app.interaction.scroll_target.is_none());

        // 3. Undo clear (re-applies filter hiding row 2) in page view preserves page-canvas scroll and relocates hidden sel.
        app.sel = (2, 1);
        app.sel_end = (2, 1);
        app.doc.view.scroll = egui::vec2(160.0, 1_234.0);
        assert!(app.apply_undo(false));
        assert_eq!(app.doc.view.scroll, egui::vec2(160.0, 1_234.0));
        assert_eq!(app.sel, (2, 1), "view_mode={view_mode}: undo/redo preserves active cell");

        // 4. Right-click cell filter in page view does NOT map page-canvas scroll through row axes.
        assert!(app.clear_filter_criteria());
        app.sel = (1_500, 0);
        app.sel_end = (1_500, 0);
        app.doc.view.scroll = egui::vec2(95.0, 888.0);
        app.interaction.scroll_target = Some(egui::vec2(95.0, 900.0));
        app.filter_by_cell_value();
        assert_eq!(app.doc.view.scroll, egui::vec2(95.0, 888.0));
        assert!(app.interaction.scroll_target.is_none());

        // 5. Remote collab filter in page view does NOT corrupt page-canvas scroll or steal sel.
        let before = app.wb.sheet(0).ordinary_filter().cloned();
        let kind = SheetMetaKind::SheetFilter {
            before: before.as_ref().map(|f| Box::new(OverlayFilter::capture(f))),
            after: Some(Box::new(OverlayFilter::capture(&Filter::new(0, 0, 2_000, 2)))),
            before_hidden: None,
            after_hidden: None,
            after_adv: None,
        };
        app.doc.view.scroll = egui::vec2(95.0, 777.0);
        app.sel = (1_500, 0);
        app.apply_remote_sheet_meta(0, kind, false, false, false);
        assert_eq!(app.doc.view.scroll, egui::vec2(95.0, 777.0));
        assert_eq!(app.sel, (1_500, 0));
    }
}

#[test]
fn cross_feature_filter_jump_tightens_scrollbar_and_blank_col_delete_preserves_axes() {
    let _env = crate::test_env::TestEnv::new("filter-scroll-bounds-synergy");
    crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = make_app(&ctx);
    // Use a narrow horizontal viewport (560px < 10 cols * 72px = 720px) so horizontal scrolling
    // and post-delete horizontal reclaim are both actively exercised alongside vertical filtering.
    app.interaction.last_view = egui::vec2(560.0, 600.0);

    // 10,000 data rows x 10 cols (A1:J10001), frozen header row 0, every 5th row = MATCH (2,000 rows),
    // plus trailing whitespace ghost cells far out at row 10,500 / col 50.
    {
        let sh = app.wb.sheet_mut(0);
        sh.freeze = Some((1, 0));
        for c in 0..10u32 {
            sh.set(0, c, cell_text(&format!("Col{}", c + 1)));
        }
        for i in 1..=10_000u32 {
            sh.set(i, 0, cell_text(if i % 5 == 0 { "MATCH" } else { "OTHER" }));
            sh.set(i, 1, cell_num(i as f64));
            sh.set(i, 9, cell_num((i * 10) as f64));
        }
        // Ghost whitespace cells far beyond real data must NOT inflate visual scroll bounds.
        sh.set(10_500, 50, cell_text("   \t "));
        sh.set(10_600, 60, cell_text(""));
        sh.filter = Some(Filter::new(0, 0, 10_000, 9));
    }

    let view_w = (app.interaction.last_view.x - crate::HEAD_W).max(1.0);
    let view_h = (app.interaction.last_view.y - crate::HEAD_H).max(1.0);

    // Pre-filter: verify tight visual bounds ignore ghost whitespace, and scroll down to row 8,000.
    let vb_before = crate::grid::scroll_bounds::compute_sheet_visual_bounds(&app.wb, 0, None);
    assert_eq!((vb_before.max_row, vb_before.max_col), (10_000, 9));
    let (cols_before, rows_before) = app.view_axes();
    let frozen_h_before = rows_before.pos(1);
    let vbounds_before = crate::grid::scroll_bounds::compute_vertical_scroll_bounds(
        &rows_before,
        vb_before,
        (0, 0),
        (0, 0),
        view_h,
        frozen_h_before,
        0.0,
    );
    let hbounds_before = crate::grid::scroll_bounds::compute_horizontal_scroll_bounds(
        &cols_before,
        vb_before,
        (0, 0),
        (0, 0),
        view_w,
        0.0,
        0.0,
    );
    assert!(
        hbounds_before.content_total < cols_before.pos(13),
        "10-col sheet must stay tight despite col 50/60 ghost whitespace: got {}",
        hbounds_before.content_total
    );

    // Scroll to row 8,000, breach wheel soft-stop, and put active cell on hidden-to-be row 8,001.
    app.doc.view.scroll = egui::vec2(180.0, rows_before.pos(8_000) - frozen_h_before);
    app.interaction.scroll_target = Some(egui::vec2(180.0, rows_before.pos(8_200)));
    app.interaction.wheel_soft_stop.y.breached = true;
    app.interaction.wheel_soft_stop.y.last_scroll_px = Some(vbounds_before.content_max_scroll + 300.0);
    app.interaction.wheel_soft_stop.y.last_content_max = Some(vbounds_before.content_max_scroll);
    app.sel = (8_001, 1);
    app.sel_end = (8_001, 1);

    // 1. Apply filter down to 2,000 rows: viewport jumps to top AND vertical scrollbar tightens ~5x!
    apply_popup_search_enter(&mut app, &ctx, (0, 0, 10_000, 9), 0, "MATCH");
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000);
    assert_eq!(app.doc.view.scroll.y, 0.0, "filter apply must jump to top of filtered results");
    assert_eq!(app.doc.view.scroll.x, 180.0, "filter apply must preserve scroll.x");
    assert!(app.interaction.scroll_target.is_none());
    assert_eq!(app.sel, (8_001, 1), "filter apply must preserve active cell while jumping viewport and tightening scrollbar");

    let (cols_filt, rows_filt) = app.view_axes();
    let frozen_h_filt = rows_filt.pos(1);
    let vb_filt = crate::grid::scroll_bounds::compute_sheet_visual_bounds(&app.wb, 0, None);
    let vbounds_filt = crate::grid::scroll_bounds::compute_vertical_scroll_bounds(
        &rows_filt,
        vb_filt,
        app.sel,
        app.sel_end,
        view_h,
        frozen_h_filt,
        app.doc.view.scroll.y,
    );
    let frac_before = vbounds_before.body_view / vbounds_before.scrollbar_total;
    let frac_filt = vbounds_filt.body_view / vbounds_filt.scrollbar_total;
    let ratio = frac_filt / frac_before;
    assert!(
        (4.8..=5.2).contains(&ratio),
        "filtering 10k->2k must immediately tighten vertical thumb ~5x, got ratio={ratio:.2}"
    );

    // Filtered vertical drag tooltip at row 500 (100th visible match) reports accurate filtered count.
    let prefix = crate::grid::scroll_bounds::HiddenPrefixIndex::from_hidden(&app.wb.sheet(0).hidden_rows);
    let tip = crate::grid::scroll_bounds::format_vertical_drag_tooltip(
        app.wb.sheet(0),
        &rows_filt,
        frozen_h_filt,
        1,
        rows_filt.pos(500) - frozen_h_filt,
        vb_filt,
        Some(&prefix),
        false,
    );
    assert_eq!(tip, "第 100 / 2,000 条（行 501）");

    // Wheel soft-stop must re-arm at the tightened filtered boundary even though it was breached before.
    let stopped_y = crate::grid::scroll_bounds::apply_wheel_soft_boundary(
        vbounds_filt.content_max_scroll,
        200.0,
        vbounds_filt.content_max_scroll,
        vbounds_filt.hard_max_scroll,
        true,
        2.0,
        &mut app.interaction.wheel_soft_stop.y,
    );
    assert_eq!(
        stopped_y, vbounds_filt.content_max_scroll,
        "wheel soft-stop must re-arm after filter tightens vertical content_max_scroll"
    );

    // 2. While filtered, select K:XFD and scroll far right into blank void: neither axis blows up,
    //    and deleting K:XFD immediately reclaims horizontal scroll without disturbing vertical filter state!
    app.sel = (0, 10);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, sheetcore::sync::MAX_COLS - 1);
    app.doc.view.scroll.x = 3_200.0;
    let h_sel_k_xfd = crate::grid::scroll_bounds::compute_horizontal_scroll_bounds(
        &cols_filt,
        vb_filt,
        app.sel,
        app.sel_end,
        view_w,
        0.0,
        0.0,
    );
    let v_sel_k_xfd = crate::grid::scroll_bounds::compute_vertical_scroll_bounds(
        &rows_filt,
        vb_filt,
        app.sel,
        app.sel_end,
        view_h,
        frozen_h_filt,
        app.doc.view.scroll.y,
    );
    assert!(
        (h_sel_k_xfd.scrollbar_total - hbounds_before.scrollbar_total).abs() < 1.0,
        "selecting K:XFD must not explode horizontal scrollbar"
    );
    assert!(
        (v_sel_k_xfd.scrollbar_total - vbounds_filt.scrollbar_total).abs() < 1.0,
        "selecting K:XFD must not explode filtered vertical scrollbar"
    );

    crate::structural_ops::structural(
        &mut *app,
        sheetcore::structural::Structural::DeleteCols {
            at: 10,
            n: sheetcore::sync::MAX_COLS - 10,
        },
    );
    assert!(app.sel.1 <= 9 && app.sel_end.1 <= 9);
    assert!(
        app.doc.view.scroll.x <= hbounds_before.content_max_scroll + 1.0,
        "deleting K:XFD must immediately reclaim horizontal scroll, got {}",
        app.doc.view.scroll.x
    );
    assert_eq!(app.doc.view.scroll.y, 0.0, "deleting blank cols must not disrupt vertical filter scroll");
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 8_000, "filtered rows remain intact");

    // 3. Clear filter -> right-click cell filter at row 5,000 anchors in place AND tightens vertical scrollbar ~5x!
    assert!(app.clear_filter_criteria());
    assert!(app.wb.sheet(0).hidden_rows.is_empty());
    let (_, rows_unfilt) = app.view_axes();
    let frozen_h_unfilt = rows_unfilt.pos(1);
    let target_rel_y = 220.0_f32;
    app.doc.view.scroll = egui::vec2(50.0, rows_unfilt.pos(5_000) - frozen_h_unfilt - target_rel_y);
    app.sel = (5_000, 0);
    app.sel_end = (5_000, 0);
    app.filter_by_cell_value();

    let (_, rows_cell_filt) = app.view_axes();
    let frozen_h_cf = rows_cell_filt.pos(1);
    let new_rel_y = rows_cell_filt.pos(5_000) - frozen_h_cf - app.doc.view.scroll.y;
    assert!(
        (new_rel_y - target_rel_y).abs() < 0.05,
        "right-click cell filter must anchor row 5000 at {target_rel_y}, got {new_rel_y}"
    );
    let vbounds_cf = crate::grid::scroll_bounds::compute_vertical_scroll_bounds(
        &rows_cell_filt,
        crate::grid::scroll_bounds::compute_sheet_visual_bounds(&app.wb, 0, None),
        app.sel,
        app.sel_end,
        view_h,
        frozen_h_cf,
        app.doc.view.scroll.y,
    );
    assert!(
        (vbounds_cf.content_total - vbounds_filt.content_total).abs() < 1.0,
        "right-click cell filter must simultaneously tighten vertical scrollbar extent"
    );
}

use crate::test_env::FixtureSheets as _;

fn settle_filter_numbers(a: &mut SheetApp, ctx: &egui::Context) {
    crate::audit_history_tests::wait(
        a,
        "calc",
        |a| a.tasks.recalc_pending() || a.doc.calc.bg_recalc_rx.is_some(),
        |a| {
            a.poll_silent_recalc();
            a.start_silent_recalc(ctx);
        },
    );
}

fn load_filter_numbers(path: &std::path::Path, ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = make_app(ctx);
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a.app.prefs.backup_enabled = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.local_history = false;
    a.open_path(path.to_path_buf());
    crate::audit_history_tests::wait(
        &mut a,
        "open",
        |a| a.tasks.open_rx.is_some() || a.tasks.open_aux_rx.is_some(),
        |a| {
            a.poll_open();
        },
    );
    settle_filter_numbers(&mut a, ctx);
    assert!(a.net.is_none());
    assert_eq!(a.wb.path.as_deref(), Some(path));
    a
}

fn enter_other_criterion(
    a: &mut SheetApp,
    ctx: &egui::Context,
    last: u32,
    col: u32,
    op: CmpOp,
    t: &str,
) {
    open_popup_loaded(a, ctx, (0, 0, last, 1), col);
    a.dialogs.data.filter_popup.as_mut().unwrap().crit_dlg =
        Some((op, String::new(), String::new()));
    for _ in 0..3 {
        let _ = run_filter_frame(a, ctx, vec![]);
    }
    let _ = run_filter_frame(a, ctx, vec![egui::Event::Text(t.into())]);
    assert_eq!(
        a.dialogs
            .data
            .filter_popup
            .as_ref()
            .unwrap()
            .crit_dlg
            .as_ref()
            .unwrap()
            .1,
        t
    );
    let shown = run_filter_frame(a, ctx, vec![]);
    let _ = click_pos(a, ctx, find_label_center(&shown, "确定"));
    assert!(a.dialogs.data.filter_popup.is_none());
    settle_filter_numbers(a, ctx);
}

fn check_filter_numbers(a: &SheetApp, mask: &str, expected: f64) {
    let s = a.wb.sheet(0);
    let actual = (1..=mask.len() as u32)
        .map(|r| {
            if s.hidden_rows_user.contains(&r) {
                'U'
            } else if s.hidden_rows.contains(&r) {
                'F'
            } else {
                '-'
            }
        })
        .collect::<String>();
    assert_eq!(actual, mask);
    for c in [3, 4] {
        assert_eq!(s.value(0, c), Value::Number(expected));
    }
}

#[test]
fn custom_text_equality_survives_same_display_number_and_edit_after_xls_reopen() {
    use crate::audit_history_tests::{save, type_in};
    use sheetcore::{Workbook, xlsx};
    let env = crate::test_env::TestEnv::new("m2-filter-xls");
    env.sc("SC_AUTO_SHARE", "0");
    assert!(!sheetcore::office_compat::enabled());
    for (case, ext, label, fmt) in [
        ("pct", "xls", "50%", "0%"),
        ("money", "xls", "0.50 USD", r#"0.00" USD""#),
        ("plain", "xls", "50%", "General"),
        ("pct", "xlsx", "50%", "0%"),
    ] {
        let p = env.path(&format!("{case}.{ext}"));
        let ctx = egui::Context::default();
        let mut w = Workbook::new_blank();
        let sid = w.styles.intern(CellStyle {
            format: fmt.into(),
            ..Default::default()
        });
        let s = w.fixture_sheet_mut(0);
        s.set(0, 0, cell_text("Category"));
        s.set(0, 1, cell_text("Cost"));
        s.set(1, 0, cell_text(label));
        s.set(2, 0, cell_num(0.5));
        s.set_style(2, 0, sid);
        s.set(3, 0, cell_num(7.));
        for (r, n) in [(1, 100.), (2, 800.), (3, 70.)] {
            s.set(r, 1, cell_num(n));
        }
        for (c, op) in [(3, 9), (4, 109)] {
            s.set(
                0,
                c,
                Cell {
                    formula: Some(format!("=SUBTOTAL({op},B2:B4)").into()),
                    value: Value::Empty,
                },
            );
        }
        s.filter = Some(Filter::new(0, 0, 3, 1));
        s.filter_dirty = true;
        sheetcore::formula::recalc_all_force(&mut w);
        xlsx::save_atomic(&p, &w).unwrap();
        let mut a = load_filter_numbers(&p, &ctx);
        if fmt != "General" {
            assert_eq!(a.wb.display_cell(0, 2, 0), label);
        }
        enter_other_criterion(&mut a, &ctx, 3, 0, CmpOp::Eq, label);
        check_filter_numbers(&a, "-FF", 100.);
        save(&mut a);
        assert!(!a.wb.dirty);
        drop(a);
        let mut a = load_filter_numbers(&p, &ctx);
        check_filter_numbers(&a, "-FF", 100.);
        type_in(&mut a, 1, 1, "125");
        settle_filter_numbers(&mut a, &ctx);
        check_filter_numbers(&a, "-FF", 125.);
        save(&mut a);
        assert!(!a.wb.dirty);
        drop(a);
        let mut a = load_filter_numbers(&p, &ctx);
        check_filter_numbers(&a, "-FF", 125.);
        if ext == "xlsx" {
            env.retain_xlsx("268-pct-xlsx", &p);
        }
        a.sel = (0, 0);
        a.sel_end = a.sel;
        assert!(a.clear_filter_criteria());
        settle_filter_numbers(&mut a, &ctx);
        check_filter_numbers(&a, "---", 995.);
    }
}

#[test]
fn date_groups_keep_hour_minute_and_second_when_another_column_is_filtered() {
    use sheetcore::{Workbook, fixups, xlsx};
    let env = crate::test_env::TestEnv::new("m2-filter-time");
    env.sc("SC_AUTO_SHARE", "0");
    assert!(!sheetcore::office_compat::enabled());
    let sheet = "xl/worksheets/sheet1.xml";
    let xml = |path: &std::path::Path| {
        String::from_utf8(fixups::read_part_file(path, sheet).unwrap()).unwrap()
    };
    for (level, attrs, mask, sum) in [
        ("day", "", "----F", 1050.),
        ("hour", r#" hour="9""#, "---FF", 350.),
        ("minute", r#" hour="9" minute="0""#, "--FFF", 300.),
        (
            "second",
            r#" hour="9" minute="0" second="30""#,
            "-FFFF",
            100.,
        ),
    ] {
        let p = env.path(&format!("dates-{level}.xlsx"));
        let ctx = egui::Context::default();
        let mut w = Workbook::new_blank();
        let sid = w.styles.intern(CellStyle {
            format: "yyyy-mm-dd hh:mm:ss".into(),
            ..Default::default()
        });
        let s = w.fixture_sheet_mut(0);
        s.set(0, 0, cell_text("Timestamp"));
        s.set(0, 1, cell_text("Cost"));
        for (r, secs, n) in [
            (1, 32430., 100.),
            (2, 32440., 200.),
            (3, 34200., 50.),
            (4, 54000., 700.),
            (5, 118830., 800.),
        ] {
            s.set(r, 0, cell_num(45292. + secs / 86400.));
            s.set_style(r, 0, sid);
            s.set(r, 1, cell_num(n));
        }
        for (c, op) in [(3, 9), (4, 109)] {
            s.set(
                0,
                c,
                Cell {
                    formula: Some(format!("=SUBTOTAL({op},B2:B6)").into()),
                    value: Value::Number(sum),
                },
            );
        }
        xlsx::save_atomic(&p, &w).unwrap();
        let mut text = xml(&p).replace("<sheetPr>", r#"<sheetPr filterMode="1">"#);
        for (i, m) in mask.chars().enumerate() {
            if m != 'F' {
                continue;
            }
            let token = format!("<row r=\"{}\"", i + 2);
            assert_eq!(text.matches(&token).count(), 1);
            text = text.replace(&token, &format!("{token} hidden=\"1\""));
        }
        let filter = format!(
            r#"<autoFilter ref="A1:B6"><filterColumn colId="0"><filters><dateGroupItem year="2024" month="1" day="1"{attrs} dateTimeGrouping="{level}"/></filters></filterColumn></autoFilter>"#
        );
        assert_eq!(text.matches("</sheetData>").count(), 1);
        text = text.replace("</sheetData>", &format!("</sheetData>{filter}"));
        fixups::write_parts(&p, &[(sheet.to_string(), text.into_bytes())]).unwrap();
        let mut a = load_filter_numbers(&p, &ctx);
        check_filter_numbers(&a, mask, sum);
        enter_other_criterion(&mut a, &ctx, 5, 1, CmpOp::Gt, "5");
        check_filter_numbers(&a, mask, sum);
        crate::audit_history_tests::save(&mut a);
        assert!(!a.wb.dirty);
        drop(a);
        let saved = xml(&p);
        let start = saved
            .split("<dateGroupItem")
            .nth(1)
            .unwrap()
            .split('>')
            .next()
            .unwrap();
        assert!(start.contains(&format!("dateTimeGrouping=\"{level}\"")));
        for attr in attrs.split_ascii_whitespace() {
            assert!(start.contains(attr), "{start}");
        }
        let mut a = load_filter_numbers(&p, &ctx);
        check_filter_numbers(&a, mask, sum);
        env.retain_xlsx(&format!("294-{level}"), &p);
        // The XML proves >5 persisted. >100 actually removes rows; verify the intersection.
        let (narrow, amount) = match level {
            "day" => ("F-F-F", 900.),
            "hour" | "minute" => ("F-FFF", 200.),
            "second" => ("FFFFF", 0.),
            _ => unreachable!(),
        };
        enter_other_criterion(&mut a, &ctx, 5, 1, CmpOp::Gt, "100");
        check_filter_numbers(&a, narrow, amount);
        enter_other_criterion(&mut a, &ctx, 5, 1, CmpOp::Gt, "5");
        check_filter_numbers(&a, mask, sum);
    }
}
