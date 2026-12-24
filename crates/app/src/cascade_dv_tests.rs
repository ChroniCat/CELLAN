//! End-to-end M6 & M7–M10 tests for Feature 4:
//! Multi-Level Cascading Dropdown Wizard & Enhanced Dropdown Experience.

use eframe::egui;
use sheetcore::cascade_dv::{
    CascadeApplyOptions, CascadeDataLayout, CascadeHelperPlacement, DetailSourceSpec,
    GroupedSourceSpec, build_tree_from_detail, build_tree_from_grouped, plan_cascade_validation,
};
use sheetcore::dv::{DataValidation, DvKind};
use sheetcore::model::{Cell, Value};

use crate::SheetApp;
use crate::option_pills;
use crate::theme::{self, AppTheme};

fn put_text(app: &mut SheetApp, si: usize, r: u32, c: u32, s: &str) {
    app.wb.sheets[si].set(
        r,
        c,
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        },
    );
}

#[test]
fn cascade_dv_3level_wizard_apply_parent_clear_undo_and_xlsx_roundtrip() {
    let env = crate::test_env::TestEnv::new("cascade-dv-3level-roundtrip");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // Build 3-level detail source table in A1:C6 (including shared Level-2 "朝阳区" under 2 provinces!)
    let rows = [
        ("省", "市", "区"),
        ("广东省", "广州市", "天河区"),
        ("广东省", "广州市", "越秀区"),
        ("广东省", "深圳市", "南山区"),
        ("北京市", "朝阳区", "望京"),
        ("辽宁省", "朝阳区", "双塔区"),
    ];
    for (r, (a, b, c)) in rows.iter().enumerate() {
        put_text(&mut app, 0, r as u32, 0, a);
        put_text(&mut app, 0, r as u32, 1, b);
        put_text(&mut app, 0, r as u32, 2, c);
    }

    let tree = build_tree_from_detail(
        &app.wb,
        &DetailSourceSpec {
            sheet: 0,
            rect: (0, 0, 5, 2),
            has_header: true,
            col_l1: 0,
            col_l2: 1,
            col_l3: Some(2),
        },
    )
    .expect("detail tree");

    let opts = CascadeApplyOptions {
        target_sheet: 0,
        range_l1: (1, 4, 20, 4), // E2:E21
        range_l2: (1, 5, 20, 5), // F2:F21
        range_l3: Some((1, 6, 20, 6)), // G2:G21
        helper: CascadeHelperPlacement::NewHiddenSheet {
            name: "联动数据".into(),
        },
        cascade_clear: true,
        pill_style: true,
        allow_blank: true,
        show_dropdown: true,
    };
    let (intent, preview) = plan_cascade_validation(&app.wb, &tree, &opts).expect("plan");
    assert_eq!(preview.level1_formula, "=_LD1_L1");
    assert!(preview.level3_formula.is_some());

    let depth_before = app.undo.depth();
    app.execute_cascade_validation_tx(intent).expect("apply wizard");
    assert_eq!(app.wb.sheets.len(), 2);
    assert!(app.wb.sheets[1].hidden);
    assert_eq!(app.undo.depth().0, depth_before.0 + 1, "must be 1 undo step");

    // Pick Level 1 -> Level 2 -> Level 3 on row 2 (北京市 / 朝阳区 / 望京)
    assert!(app.dv_apply_choice(1, 4, "北京市", false));
    assert_eq!(app.dv_items(1, 5), vec!["朝阳区"]);
    assert!(app.dv_apply_choice(1, 5, "朝阳区", false));
    assert_eq!(app.dv_items(1, 6), vec!["望京"]);
    assert!(app.dv_apply_choice(1, 6, "望京", false));
    assert_eq!(app.wb.display_cell(0, 1, 6), "望京");

    // Change Level 1 from 北京市 -> 广东省: BOTH F2 ("朝阳区") and G2 ("望京") auto-clear in 1 undo step!
    let undo_before_parent_edit = app.undo.depth().0;
    assert!(app.dv_apply_choice(1, 4, "广东省", false));
    assert_eq!(app.undo.depth().0, undo_before_parent_edit + 1);
    assert_eq!(app.wb.display_cell(0, 1, 4), "广东省");
    assert_eq!(app.wb.display_cell(0, 1, 5), "", "L2 stale value must auto-clear");
    assert_eq!(app.wb.display_cell(0, 1, 6), "", "L3 stale value must auto-clear transitively");
    assert_eq!(app.dv_items(1, 5), vec!["广州市", "深圳市"]);

    // 1-step Undo restores parent AND both cleared child cells!
    app.do_undo(false);
    assert_eq!(app.wb.display_cell(0, 1, 4), "北京市");
    assert_eq!(app.wb.display_cell(0, 1, 5), "朝阳区");
    assert_eq!(app.wb.display_cell(0, 1, 6), "望京");

    // Formula edit regression: typing `="北京市"` into L1 must NOT falsely clear valid L2/L3!
    app.sel = (1, 4);
    app.sel_end = (1, 4);
    app.begin_edit(Some("=\"北京市\"".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.display_cell(0, 1, 4), "北京市");
    assert_eq!(app.wb.display_cell(0, 1, 5), "朝阳区", "formula evaluating to same parent must keep L2");
    assert_eq!(app.wb.display_cell(0, 1, 6), "望京", "formula evaluating to same parent must keep L3");

    // Formula edit to a different parent `="广东省"` DOES auto-clear stale L2/L3 in 1 undoable step!
    let undo_before_formula_switch = app.undo.depth().0;
    app.begin_edit(Some("=\"广东省\"".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.undo.depth().0, undo_before_formula_switch + 1);
    assert_eq!(app.wb.display_cell(0, 1, 4), "广东省");
    assert_eq!(app.wb.display_cell(0, 1, 5), "");
    assert_eq!(app.wb.display_cell(0, 1, 6), "");
    app.do_undo(false);
    assert_eq!(app.wb.display_cell(0, 1, 4), "北京市");
    assert_eq!(app.wb.display_cell(0, 1, 5), "朝阳区");
    assert_eq!(app.wb.display_cell(0, 1, 6), "望京");

    // Save to .xlsx and reopen: verify helper sheet, defined names, INDIRECT, pill_style, cascade_clear roundtrip!
    let path = env.root().join("cascade_3level.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).expect("save xlsx");
    let reloaded = sheetcore::xlsx::load(&path).expect("reload xlsx");
    assert_eq!(reloaded.sheets.len(), 2);
    assert!(reloaded.sheets[1].hidden);
    let dv2 = sheetcore::dv::find(&reloaded.sheets[0].dv, 1, 5).expect("dv2 reloaded");
    assert!(dv2.pill_style);
    assert!(dv2.cascade_clear);
    let dv3 = sheetcore::dv::find(&reloaded.sheets[0].dv, 1, 6).expect("dv3 reloaded");
    assert_eq!(
        sheetcore::dv::list_items_wb(&reloaded, 0, dv3, 1, 6).as_deref(),
        Some(&["望京".to_string()][..])
    );

    // Undo all way back to before wizard apply (including active tab on visible helper sheet!)
    // + Apply -> Save -> Undo -> Save -> Reload roundtrip!
    while app.undo.depth().0 > depth_before.0 {
        app.do_undo(false);
    }
    assert_eq!(app.wb.sheets.len(), 1);
    assert!(app.wb.names.is_empty());
    assert!(app.wb.sheets[0].dv.is_empty());

    let vis_opts = CascadeApplyOptions {
        helper: CascadeHelperPlacement::NewVisibleSheet {
            name: "可见联动表".into(),
        },
        ..opts
    };
    let (vis_intent, _) = plan_cascade_validation(&app.wb, &tree, &vis_opts).expect("plan visible");
    app.execute_cascade_validation_tx(vis_intent).expect("apply visible");
    assert_eq!(app.wb.sheets.len(), 2);
    let path2 = env.root().join("cascade_apply_save_undo_save.xlsx");
    sheetcore::xlsx::save_atomic(&path2, &app.wb).expect("save after apply");
    // Switch active tab to the newly appended visible helper sheet before undoing!
    app.sheet_idx = 1;
    app.do_undo(false);
    assert_eq!(app.wb.sheets.len(), 1);
    assert_eq!(app.sheet_idx, 0, "undoing while active tab is helper sheet must refocus cleanly");
    assert!(app.wb.names.is_empty());
    assert!(app.wb.sheets[0].dv.is_empty());
    sheetcore::xlsx::save_atomic(&path2, &app.wb).expect("save after undo");
    let reloaded_undone = sheetcore::xlsx::load(&path2).expect("reload after undo");
    assert_eq!(reloaded_undone.sheets.len(), 1);
    assert!(reloaded_undone.names.is_empty());
    assert!(reloaded_undone.sheets[0].dv.is_empty());
}

#[test]
fn cascade_dv_grouped_layout_protection_reject_and_locked_child_skip() {
    let _env = crate::test_env::TestEnv::new("cascade-dv-protection-and-locked-child");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // Grouped layout in A1:B4
    put_text(&mut app, 0, 0, 0, "华东");
    put_text(&mut app, 0, 1, 0, "上海");
    put_text(&mut app, 0, 2, 0, "杭州");
    put_text(&mut app, 0, 0, 1, "华北");
    put_text(&mut app, 0, 1, 1, "北京");

    let tree = build_tree_from_grouped(
        &app.wb,
        &GroupedSourceSpec {
            sheet: 0,
            rect_l12: (0, 0, 2, 1),
            rect_l23: None,
        },
    )
    .expect("grouped tree");

    // Protect workbook structure -> wizard creating helper sheet MUST reject cleanly with 0 mutations
    app.wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        ..Default::default()
    });
    let opts = CascadeApplyOptions {
        target_sheet: 0,
        range_l1: (1, 3, 10, 3),
        range_l2: (1, 4, 10, 4),
        range_l3: None,
        helper: CascadeHelperPlacement::NewHiddenSheet {
            name: "联动表".into(),
        },
        cascade_clear: true,
        pill_style: false,
        allow_blank: true,
        show_dropdown: true,
    };
    assert!(plan_cascade_validation(&app.wb, &tree, &opts).is_err());
    assert_eq!(app.wb.sheets.len(), 1);
    assert_eq!(app.undo.depth(), (0, 0));

    // Unprotect structure -> verify M10 collab-room pre-reject leaves state untouched!
    app.wb.protection = None;
    app.wb.dirty = false;
    app.doc.collab.room_lost = true;
    let before_undo = app.undo.depth();
    let before_gen = app.doc_gen;
    let (collab_intent, _) = plan_cascade_validation(&app.wb, &tree, &opts).expect("plan ok");
    assert!(
        app.execute_cascade_validation_tx(collab_intent).is_err(),
        "live collab room must pre-reject cascade wizard apply"
    );
    assert_eq!(app.undo.depth(), before_undo);
    assert_eq!(app.doc_gen, before_gen);
    assert!(!app.wb.dirty);
    assert_eq!(app.wb.sheets.len(), 1);
    assert!(app.wb.names.is_empty());

    // Leave collab room -> apply cleanly
    app.doc.collab.room_lost = false;
    let (intent, _) = plan_cascade_validation(&app.wb, &tree, &opts).expect("plan ok");
    app.execute_cascade_validation_tx(intent).expect("apply ok");

    // Populate D2="华东", E2="上海"
    assert!(app.dv_apply_choice(1, 3, "华东", false));
    assert!(app.dv_apply_choice(1, 4, "上海", false));

    // Unlock D2, keep E2 locked, and protect sheet -> editing D2 succeeds, E2 stays untouched (no lock bypass!)
    let unlocked = app.wb.styles.intern(sheetcore::style::CellStyle {
        locked: false,
        ..Default::default()
    });
    app.wb.sheets[0].set_style(1, 3, unlocked);
    app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    });
    assert!(app.dv_apply_choice(1, 3, "华北", false));
    assert_eq!(app.wb.display_cell(0, 1, 3), "华北");
    assert_eq!(
        app.wb.display_cell(0, 1, 4),
        "上海",
        "protected locked child cell must NOT be auto-cleared"
    );
}

#[test]
fn dropdown_fuzzy_search_multiselect_preserves_hidden_checked_and_ime_guard() {
    let _env = crate::test_env::TestEnv::new("dv-fuzzy-search-multiselect-ime");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    app.wb.sheets[0].dv.push(DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: DvKind::List,
        f1: "\"广东省广州市,广东省深圳市,浙江省杭州市,北京市朝阳区\"".into(),
        multi_select: true,
        pill_style: true,
        ..Default::default()
    });

    // Fuzzy subsequence & prefix ranking check
    let items: Vec<String> = vec![
        "广东省广州市".into(),
        "广东省深圳市".into(),
        "浙江省杭州市".into(),
        "北京市朝阳区".into(),
    ];
    let matched = crate::validation::dv_fuzzy_matching_indices(&items, "广市");
    assert_eq!(matched, vec![0, 1], "ordered subsequence '广市' matches 广东省广州市 & 广东省深圳市");

    // Select 北京市朝阳区 first, then filter to "广东" and click "全选匹配项" ->
    // MUST preserve hidden checked "北京市朝阳区" while adding both Guangdong cities!
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.dv_apply_choice(0, 0, "北京市朝阳区", false));
    app.dv_open_for_selection();
    app.interaction.dv_query = "广东".into();
    app.refresh_dv_filter();
    assert_eq!(app.dv_item_count(), 2);
    assert!(app.dv_apply_multi_select_matched(0, 0));
    let selected = sheetcore::dv::selected_items(&app.wb.display_cell(0, 0, 0));
    assert_eq!(
        selected,
        vec![
            "北京市朝阳区".to_string(),
            "广东省广州市".to_string(),
            "广东省深圳市".to_string()
        ],
        "select-all-matched must keep hidden checked items intact"
    );

    // Clear button clears all when allow_blank = true (single-step undoable)
    assert!(app.dv_apply_multi_select_clear(0, 0));
    assert_eq!(app.wb.display_cell(0, 0, 0), "");
    app.do_undo(false);
    assert_eq!(
        sheetcore::dv::selected_items(&app.wb.display_cell(0, 0, 0)).len(),
        3
    );

    // Real headless full-frame RawInput IME guard + keyboard navigation check:
    // 1) With search box focused, IME Preedit + Enter/Escape MUST NOT commit or close dropdown.
    // 2) IME Commit("广东") + Enter filters search without closing or committing to the cell.
    // 3) After IME finishes, ArrowDown navigates, Enter toggles item, and plain Escape closes!
    let mut run_frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1024.0, 768.0),
            )),
            events,
            ..Default::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        let _ = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
    };
    app.workspace.show_start = false;
    app.dv_open_for_selection();
    assert_eq!(app.interaction.dv_open, Some((0, 0)));
    run_frame(&mut app, vec![]);
    ctx.memory_mut(|m| m.request_focus(crate::grid::dv_search_id()));
    run_frame(&mut app, vec![]);
    assert!(
        ctx.memory(|m| m.has_focus(crate::grid::dv_search_id())),
        "search box must hold focus before IME composition test"
    );
    let before_val = app.wb.display_cell(0, 0, 0);
    run_frame(
        &mut app,
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("guang".into())),
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert_eq!(
        app.interaction.dv_open,
        Some((0, 0)),
        "IME preedit frame must suppress Escape/Enter dropdown interception"
    );
    assert!(app.editing.is_none(), "IME in focused search box must not start cell editing");
    assert_eq!(app.wb.display_cell(0, 0, 0), before_val);

    // Commit Chinese text with Enter (classic Windows IME commit): filters search, does NOT close/pick
    run_frame(
        &mut app,
        vec![
            egui::Event::Ime(egui::ImeEvent::Commit("广东".into())),
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert_eq!(app.interaction.dv_open, Some((0, 0)));
    assert_eq!(app.interaction.dv_query, "广东");
    assert_eq!(app.dv_item_count(), 2);
    assert_eq!(app.wb.display_cell(0, 0, 0), before_val);

    // Without IME events, ArrowDown moves highlight even when search box holds focus,
    // and plain Escape closes the dropdown cleanly!
    let prev_hi = app.interaction.dv_hilite;
    run_frame(
        &mut app,
        vec![egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_ne!(
        app.interaction.dv_hilite, prev_hi,
        "ArrowDown must move dropdown highlight even when search box has focus"
    );
    run_frame(
        &mut app,
        vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert!(
        app.interaction.dv_open.is_none(),
        "plain Escape without IME must close dropdown (status={:?})",
        app.status
    );
}

#[test]
fn option_pills_wcag_contrast_across_themes_and_in_cell_layout_with_overflow() {
    let _env = crate::test_env::TestEnv::new("option-pills-contrast-and-layout");
    let ctx = egui::Context::default();

    // Verify all 12 built-in palette hues achieve WCAG AA >= 4.5:1 across Light, EyeCare, Dark, HighContrast!
    for app_theme in [
        AppTheme::Light,
        AppTheme::EyeCare,
        AppTheme::Dark,
        AppTheme::HighContrast,
    ] {
        theme::set_current_theme(app_theme);
        let pal = theme::palette();
        for &(name, rgb) in option_pills::PILL_PALETTE {
            let vis = option_pills::resolve_pill_visual(rgb, pal);
            let ratio = theme::contrast_ratio(vis.text, vis.fill);
            assert!(
                ratio >= 4.5,
                "pill palette '{name}' failed WCAG AA in {app_theme:?}: contrast={ratio:.2}"
            );
        }
    }
    theme::set_current_theme(AppTheme::Light);

    // Verify multi-select in-cell pill layout splits tokens cleanly & emits `+N` overflow in narrow cells
    let dv = DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: DvKind::List,
        f1: "\"高优,进行中,待评审,已延期\"".into(),
        multi_select: true,
        pill_style: true,
        option_colors: vec![("高优".into(), [244, 63, 94])],
        ..Default::default()
    };
    let mut wide_count = 0usize;
    let mut narrow_texts: Vec<String> = Vec::new();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let pal = theme::palette();
            let wide = option_pills::layout_cell_pills(
                ui.painter(),
                &dv,
                "高优; 进行中; 待评审; 已延期",
                320.0,
                26.0,
                4.0,
                4.0,
                14.0,
                0,
                0,
                false,
                pal,
            );
            wide_count = wide.len();
            let narrow = option_pills::layout_cell_pills(
                ui.painter(),
                &dv,
                "高优; 进行中; 待评审; 已延期",
                90.0,
                26.0,
                4.0,
                4.0,
                14.0,
                0,
                0,
                false,
                pal,
            );
            narrow_texts = narrow.iter().map(|p| p.galley.text().to_string()).collect();
        });
    });
    assert_eq!(wide_count, 4);
    assert!(
        narrow_texts.last().is_some_and(|t| t.starts_with('+')),
        "narrow multi-select pill cell should show +N overflow badge, got {narrow_texts:?}"
    );
}

#[test]
fn cascade_wizard_headless_ui_smoke_and_option_pill_xlsx_roundtrip() {
    let env = crate::test_env::TestEnv::new("cascade-wizard-ui-smoke");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    put_text(&mut app, 0, 0, 0, "大类");
    put_text(&mut app, 0, 0, 1, "子类");
    put_text(&mut app, 0, 1, 0, "办公用品");
    put_text(&mut app, 0, 1, 1, "打印纸");
    put_text(&mut app, 0, 2, 0, "办公用品");
    put_text(&mut app, 0, 2, 1, "签字笔");
    app.sel = (0, 0);
    app.sel_end = (2, 1);

    // Invoke via real Ribbon action dispatch!
    app.ribbon_action("CascadeDropdownWizard", &ctx);
    assert!(app.dialogs.data.cascade_dv_wizard.is_some());
    {
        let st = app.dialogs.data.cascade_dv_wizard.as_ref().unwrap();
        assert_eq!(st.layout, CascadeDataLayout::DetailColumns);
        assert!(st.preview_tree.is_some());
        assert!(st.preview_formulas.is_some());
    }

    // Smoke-render wizard dialog for 2 headless egui frames (ensures zero panics / layout issues)
    for _ in 0..2 {
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.draw_cascade_dv_wizard(ctx);
        });
    }

    // Also test option pill custom colors save/reopen via replace_validation_rule
    let rule = DataValidation {
        ranges: vec![(5, 0, 5, 0)],
        kind: DvKind::List,
        f1: "\"合格,待检,报废\"".into(),
        pill_style: true,
        option_colors: vec![
            ("合格".into(), [16, 185, 129]),
            ("报废".into(), [244, 63, 94]),
        ],
        ..Default::default()
    };
    assert!(app.replace_validation_rule((5, 0, 5, 0), Some(rule)));
    assert_ne!(option_pills::dv_pill_fingerprint(&app.wb.sheet(0).dv), 0);

    let path = env.root().join("pill_colors.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).expect("save pill xlsx");
    let reloaded = sheetcore::xlsx::load(&path).expect("reload pill xlsx");
    let got = sheetcore::dv::find(&reloaded.sheets[0].dv, 5, 0).expect("pill rule reloaded");
    assert!(got.pill_style);
    assert_eq!(
        got.option_colors,
        vec![
            ("合格".to_string(), [16, 185, 129]),
            ("报废".to_string(), [244, 63, 94]),
        ]
    );
}

#[test]
fn cascade_dv_date_leading_zero_protected_autoformat_and_grouped_sheet_clear() {
    let _env = crate::test_env::TestEnv::new("cascade-dv-h14-regressions");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 1) Date ("2026-01-01"), leading-zero ("001"), and numeric ("2026") cascade labels
    let rows = [
        ("期间/编码", "子项"),
        ("2026-01-01", "元旦批次"),
        ("2026-01-01", "跨年结算"),
        ("001", "一部门"),
        ("2026", "年度汇总"),
        ("80%", "八折档"),
    ];
    for (r, (a, b)) in rows.iter().enumerate() {
        put_text(&mut app, 0, r as u32, 0, a);
        put_text(&mut app, 0, r as u32, 1, b);
    }
    let tree = build_tree_from_detail(
        &app.wb,
        &DetailSourceSpec {
            sheet: 0,
            rect: (0, 0, (rows.len() - 1) as u32, 1),
            has_header: true,
            col_l1: 0,
            col_l2: 1,
            col_l3: None,
        },
    )
    .expect("detail tree");
    let opts = CascadeApplyOptions {
        target_sheet: 0,
        range_l1: (1, 3, 10, 3), // D2:D11
        range_l2: (1, 4, 10, 4), // E2:E11
        range_l3: None,
        helper: CascadeHelperPlacement::NewHiddenSheet {
            name: "日期联动".into(),
        },
        cascade_clear: true,
        pill_style: false,
        allow_blank: true,
        show_dropdown: true,
    };
    let (intent, _) = plan_cascade_validation(&app.wb, &tree, &opts).expect("plan");
    app.execute_cascade_validation_tx(intent).expect("apply");

    // Picking "2026-01-01", "001", "2026", "80%" via dv_apply_choice must preserve text semantics
    // so downstream INDIRECT/MATCH resolves every child list accurately!
    for (choice, stored, expected_l2) in [
        ("2026-01-01", Value::Text("2026-01-01".into()), vec!["元旦批次", "跨年结算"]),
        ("001", Value::Text("001".into()), vec!["一部门"]),
        // Reads the same as a number, so it stays usable in calculations.
        ("2026", Value::Number(2026.0), vec!["年度汇总"]),
        ("80%", Value::Text("80%".into()), vec!["八折档"]),
    ] {
        assert!(app.dv_apply_choice(1, 3, choice, false), "pick {choice} failed");
        assert_eq!(
            app.wb.sheet(0).value(1, 3),
            stored,
            "cascade parent {choice} must keep what its children look up"
        );
        assert_eq!(
            app.dv_items(1, 4),
            expected_l2,
            "L2 items failed after picking {choice}"
        );
    }

    // Typing an option stores the same value as picking it, and passes the list rule.
    for (typed, expected_l2) in [("001", "一部门"), ("80%", "八折档")] {
        app.sel = (1, 3);
        app.sel_end = (1, 3);
        app.begin_edit(Some(typed.into()));
        assert!(app.commit_edit(None), "type {typed}: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(1, 3), Value::Text(typed.into()));
        assert_eq!(app.dv_items(1, 4), vec![expected_l2]);
    }

    // 2) Default-protected sheet (`format_cells = false`) with UNLOCKED D2 & E2:
    //    typing `"90%"` (not an option; triggers auto-format style) via commit_edit on D2 when E2 is stale must SUCCEED
    //    and clear stale E2 in 1 undo step (consistent with `commit_edit`)!
    assert!(app.dv_apply_choice(1, 3, "001", false));
    assert!(app.dv_apply_choice(1, 4, "一部门", false));
    // Allow arbitrary typing on L1 for this edit test (show_error = false) while keeping cascade_clear on L2
    app.wb.sheets[0].dv[0].show_error = false;
    let unlocked = app.wb.styles.intern(sheetcore::style::CellStyle {
        locked: false,
        ..Default::default()
    });
    app.wb.sheets[0].set_style(1, 3, unlocked);
    app.wb.sheets[0].set_style(1, 4, unlocked);
    app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default() // format_cells == false by default!
    });
    app.sel = (1, 3);
    app.sel_end = (1, 3);
    let undo_before = app.undo.depth().0;
    app.begin_edit(Some("90%".into()));
    assert!(
        app.commit_edit(None),
        "unlocked parent auto-format edit on default-protected sheet must succeed: {}",
        app.status
    );
    assert_eq!(app.undo.depth().0, undo_before + 1);
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Number(0.9));
    assert_eq!(
        app.wb.display_cell(0, 1, 4),
        "",
        "stale unlocked child must auto-clear in the same transaction"
    );
    // 输入推导出的百分比格式和普通录入一样保留，撤销、重做也不需要格式权限。
    let percent = |app: &SheetApp| {
        app.wb.styles.get(app.wb.sheet(0).style_of(1, 3)).format.contains('%')
    };
    assert!(percent(&app), "typed percent format lost: {}", app.wb.display_cell(0, 1, 3));
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(!percent(&app));
    assert_eq!(app.wb.display_cell(0, 1, 4), "一部门");
    assert!(app.apply_undo(true), "{}", app.status);
    assert!(percent(&app));

    // 3) Multi-sheet group (`selected_sheets.len() > 1`): Delete (`clear_values`) must clear BOTH sheets!
    app.wb.sheets[0].protection = None;
    app.wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
    assert!(app.dv_apply_choice(1, 3, "001", false));
    assert!(app.dv_apply_choice(1, 4, "一部门", false));
    let rules = app.wb.sheets[0].dv.clone();
    app.wb.sheets[2].dv = rules;
    put_text(&mut app, 2, 1, 3, "001");
    put_text(&mut app, 2, 1, 4, "一部门");
    let undo_before = app.undo.depth().0;
    app.sheet_idx = 0;
    app.interaction.selected_sheets.clear();
    app.interaction.selected_sheets.insert(0);
    app.interaction.selected_sheets.insert(2);
    app.sel = (1, 3);
    app.sel_end = (1, 3);
    app.clear_values();
    assert_eq!(app.wb.display_cell(0, 1, 3), "", "active sheet D2 must be cleared");
    assert_eq!(
        app.wb.display_cell(2, 1, 3),
        "",
        "H14: grouped sheet D2 must NOT be skipped by single-sheet cascade shortcut"
    );
    for si in [0, 2] {
        assert_eq!(app.wb.display_cell(si, 1, 4), "", "stale child on sheet {si} must be cleared");
    }
    assert_eq!(app.undo.depth().0, undo_before + 1);
    assert!(app.apply_undo(false), "{}", app.status);
    for si in [0, 2] {
        assert_eq!(app.wb.display_cell(si, 1, 3), "001");
        assert_eq!(app.wb.display_cell(si, 1, 4), "一部门");
    }

    // 4) A locked child on one of the grouped sheets stays, and the status says so.
    app.sheet_idx = 0;
    app.interaction.selected_sheets = [0, 2].into();
    app.sel = (1, 3);
    app.sel_end = (1, 3);
    app.wb.sheets[2].set_style(1, 3, unlocked);
    app.wb.sheets[2].protection = Some(sheetcore::protection::SheetProtection::default());
    app.clear_values();
    for si in [0, 2] {
        assert_eq!(app.wb.display_cell(si, 1, 3), "", "{}", app.status);
    }
    assert_eq!(app.wb.display_cell(0, 1, 4), "");
    assert_eq!(app.wb.display_cell(2, 1, 4), "一部门");
    assert!(app.status.contains("另有 1 个下级"), "{}", app.status);
}

#[test]
fn dropdown_choices_are_stored_as_typed_except_for_cascade_parents() {
    let _env = crate::test_env::TestEnv::new("dropdown-typed-values");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
        kind: sheetcore::dv::DvKind::List,
        f1: "\"13%,2026-01-01,500\"".into(),
        ranges: vec![(0, 0, 2, 0)],
        ..Default::default()
    });
    let choices = [("13%", 0.13), ("2026-01-01", 46023.0), ("500", 500.0)];
    for (row, (choice, expected)) in (0u32..).zip(choices) {
        assert!(app.dv_apply_choice(row, 0, choice, false), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(row, 0), Value::Number(expected), "{choice}");
        assert_eq!(app.wb.display_cell(0, row, 0), choice);
        // Typing the option into a fresh cell gives the same result, and "circle invalid" agrees.
        app.wb.sheet_mut(0).set(row, 0, Cell::default());
        app.wb.sheet_mut(0).set_style(row, 0, 0);
        app.sel = (row, 0);
        app.sel_end = (row, 0);
        app.begin_edit(Some(choice.into()));
        assert!(app.commit_edit(None), "type {choice}: {}", app.status);
        let value = app.wb.sheet(0).value(row, 0);
        assert_eq!(value, Value::Number(expected), "{choice}");
        let rule = app.wb.sheet(0).dv[0].clone();
        let valid = |v: &Value| {
            sheetcore::dv::validate_wb(&app.wb, 0, &rule, v, row, 0, |_, _, _| unreachable!())
        };
        assert!(valid(&value) && !valid(&Value::Number(0.25)), "{choice}");
    }

    // The last level of a cascade has no children, so amounts stay numbers there too.
    for (r, (a, b)) in [("等级", "金额"), ("甲", "500"), ("甲", "80%")].iter().enumerate() {
        put_text(&mut app, 0, r as u32, 6, a);
        put_text(&mut app, 0, r as u32, 7, b);
    }
    let tree = build_tree_from_detail(
        &app.wb,
        &DetailSourceSpec {
            sheet: 0,
            rect: (0, 6, 2, 7),
            has_header: true,
            col_l1: 6,
            col_l2: 7,
            col_l3: None,
        },
    )
    .unwrap();
    let opts = CascadeApplyOptions {
        target_sheet: 0,
        range_l1: (5, 0, 9, 0),
        range_l2: (5, 1, 9, 1),
        range_l3: None,
        helper: CascadeHelperPlacement::NewHiddenSheet { name: "金额联动".into() },
        cascade_clear: true,
        pill_style: false,
        allow_blank: true,
        show_dropdown: true,
    };
    let (intent, _) = plan_cascade_validation(&app.wb, &tree, &opts).unwrap();
    app.execute_cascade_validation_tx(intent).unwrap();
    assert!(app.dv_apply_choice(5, 0, "甲", false), "{}", app.status);
    for (choice, expected) in [("500", 500.0), ("80%", 0.8)] {
        assert!(app.dv_apply_choice(5, 1, choice, false), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(5, 1), Value::Number(expected), "{choice}");
    }
}
