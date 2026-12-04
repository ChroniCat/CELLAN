use crate::{SheetApp, test_env::TestEnv};
use eframe::egui;
use sheetcore::{
    Cell, Sheet, Value,
    charts::{Chart, Series},
};

fn number(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}
fn formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn paste(
    app: &mut SheetApp,
    source: (u32, u32, u32, u32),
    to_sheet: usize,
    dest: (u32, u32),
    cut: bool,
) {
    crate::clear_test_clipboard();
    app.sel = (source.0, source.1);
    app.sel_end = (source.2, source.3);
    app.clip_copy(cut, &egui::Context::default());
    let text = app.clipboard.clip_stamp.clone();
    app.switch_sheet_view(to_sheet);
    app.sel = dest;
    app.sel_end = dest;
    app.clip_paste(false, text);
}

#[test]
fn clipboard_data_validation_copies_empty_dropdown_and_persists_it() {
    use sheetcore::dv::{self, DataValidation, DvKind};
    let env = TestEnv::new("paste-empty-validation-list");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let rule = DataValidation {
        ranges: vec![(11, 14, 11, 14)],
        kind: DvKind::List,
        f1: r#""普通常规,普通常规1""#.into(),
        prompt_title: "请选择类别".into(),
        allow_blank: false,
        ..Default::default()
    };
    app.wb.sheet_mut(0).dv.push(rule.clone());
    app.sel = (11, 14); // O12 is blank and has a dropdown.
    app.sel_end = app.sel;
    app.clip_copy(false, &ctx);
    app.sel = (12, 14);
    app.sel_end = (14, 14);
    app.clip_paste(false, None);
    for r in 12..=14 {
        let pasted = dv::find(&app.wb.sheet(0).dv, r, 14).unwrap();
        assert!(pasted.same_rule(&rule));
        assert_eq!(app.wb.sheet(0).value(r, 14), Value::Empty);
        assert!(!dv::validate_wb(&app.wb, 0, pasted, &Value::Text("无效".into()), r, 14, |_, _, _| unreachable!()));
    }
    app.dv_open_for_selection();
    assert_eq!(app.interaction.dv_open, Some((12, 14)));
    assert_eq!(app.caches.dv_cache, ["普通常规", "普通常规1"]);
    assert!(app.dv_pick_apply(12, 14, "普通常规1"));
    let path = env.path("dropdown.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheet(0).value(12, 14), Value::Text("普通常规1".into()));
    assert!(dv::find(&reopened.sheet(0).dv, 14, 14).unwrap().same_rule(&rule));
    app.do_undo(false); // Picked value.
    app.do_undo(false); // All three pasted validations.
    assert_eq!(app.wb.sheet(0).dv, [rule.clone()]);
    app.do_undo(true);
    assert!(dv::find(&app.wb.sheet(0).dv, 14, 14).unwrap().same_rule(&rule));
}

#[test]
fn clipboard_data_validation_handles_sparse_and_full_column_rules_without_cell_values() {
    use sheetcore::dv::{self, DataValidation, DvKind};
    let _env = TestEnv::new("paste-sparse-validations");
    for height in [4097, 16_385, sheetcore::sync::MAX_ROWS] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Dest"));
        app.wb.sheet_mut(0).dv.push(DataValidation {
            ranges: vec![(1, 0, height - 1, 0)],
            kind: DvKind::List,
            f1: "=$D2:$D3".into(),
            ..Default::default()
        });
        paste(&mut app, (0, 0, height - 1, 0), 1, (0, 2), false);
        let dest = app.wb.sheet(1);
        assert!(dv::find(&dest.dv, 0, 2).is_none());
        assert_eq!(dv::find(&dest.dv, height - 1, 2).unwrap().ranges, [(1, 2, height - 1, 2)]);
        app.do_undo(false);
        assert!(app.wb.sheet(1).dv.is_empty(), "{height}: {}", app.status);
        app.do_undo(true);
        assert_eq!(dv::find(&app.wb.sheet(1).dv, height - 1, 2).unwrap().f1, "=$D2:$D3");
    }
}

#[test]
fn clipboard_data_validation_cut_undo_and_redo_are_atomic_across_sheets() {
    use sheetcore::dv::{self, DataValidation, DvKind};
    let _env = TestEnv::new("cut-validation");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.wb.sheets.push(Sheet::new("Destination"));
    let strict = DataValidation {
        ranges: vec![(1, 2, 3, 2)],
        kind: DvKind::List,
        f1: r#""A,B""#.into(),
        allow_blank: false,
        ..Default::default()
    };
    app.wb.sheet_mut(0).dv.push(strict.clone());
    paste(&mut app, (2, 2, 2, 2), 1, (5, 3), true);
    assert!(dv::find(&app.wb.sheet(0).dv, 2, 2).is_none());
    assert!(dv::find(&app.wb.sheet(0).dv, 3, 2).unwrap().same_rule(&strict));
    assert!(dv::find(&app.wb.sheet(1).dv, 5, 3).unwrap().same_rule(&strict));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).dv, [strict.clone()]);
    assert!(app.wb.sheet(1).dv.is_empty());
    app.do_undo(true);
    assert!(dv::find(&app.wb.sheet(0).dv, 2, 2).is_none());
    assert!(dv::find(&app.wb.sheet(1).dv, 5, 3).unwrap().same_rule(&strict));
}

#[test]
fn clipboard_data_validation_protection_and_room_preflight_precede_cell_writes() {
    use sheetcore::dv::{DataValidation, DvKind};
    let _env = TestEnv::new("paste-validation-permissions");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(Sheet::new("Destination"));
    let source = app.wb.sheet_mut(0);
    source.set(0, 0, number(9.0));
    source.dv.push(DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: DvKind::Whole,
        f1: "1".into(),
        f2: "10".into(),
        ..Default::default()
    });
    let unlocked = app.wb.styles.intern(sheetcore::style::CellStyle { locked: false, ..Default::default() });
    let dest = app.wb.sheet_mut(1);
    dest.set_style(0, 0, unlocked);
    dest.protection = Some(Default::default());
    paste(&mut app, (0, 0, 0, 0), 1, (0, 0), false);
    assert!(app.status.contains("受保护"), "{}", app.status);
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Empty);
    app.wb.sheet_mut(1).protection = None;
    app.doc.collab.room_lost = true;
    app.clip_paste(false, app.clipboard.clip_stamp.clone());
    assert!(app.status.contains("协作房间"), "{}", app.status);
    assert!(app.wb.sheet(1).dv.is_empty());
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Empty);
    app.clip_paste(true, app.clipboard.clip_stamp.clone());
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(9.0));
    assert!(app.wb.sheet(1).dv.is_empty());
}

#[test]
fn clipboard_dynamic_formula_survives_copy_save_and_undo() {
    let env = TestEnv::new("clipboard-single-cell-array");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let expression = "=LET(alpha,{-2,0,3},SUM(IF(alpha>0,alpha^2,-alpha)))";
    let source = app.wb.sheet_mut(0);
    source.set(0,6,formula(expression));
    source.set_dynamic_formula_declaration(0,6,true);
    source.set(0,7,formula(expression)); // Identical ordinary formula.
    app.wb.sheets.push(Sheet::new("Dest"));
    app.recalc_all_and_deps_adaptive();

    // Change the source after Ctrl+C. Ctrl+V must use the original snapshot.
    crate::clear_test_clipboard();
    app.sel = (0,6);
    app.sel_end = (0,7);
    app.clip_copy(false,&ctx);
    let text = app.clipboard.clip_stamp.clone();
    app.wb.sheet_mut(0).set_dynamic_formula_declaration(0,6,false);
    app.switch_sheet_view(1);
    app.sel = (0,11);
    app.sel_end = (1,12);
    app.clip_paste(false,text.clone());
    let check = |app: &SheetApp, row, col, declared| {
        let sh = app.wb.sheet(1);
        assert_eq!(sh.is_declared_dynamic_formula(row,col), declared, "row={row} col={col}");
        assert_eq!(sh.value(row,col), Value::Number(11.0));
    };
    check(&app,0,11,true);
    check(&app,1,11,true);
    check(&app,1,12,false);
    let path = env.path("copied.xlsx");
    sheetcore::xlsx::save_atomic(&path,&app.wb).unwrap();
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert!(saved.sheet(1).is_declared_dynamic_formula(0,11));
    assert!(!saved.sheet(1).is_declared_dynamic_formula(0,12));
    app.reapply_last_paste(1);
    assert!(app.wb.sheet(1).formula_of(0,11).is_none());
    check(&app,0,11,false);
    app.reapply_last_paste(2);
    check(&app,0,11,true);
    app.sel = (0,11);
    app.sel_end = app.sel;
    app.clip_paste(true,text);
    assert!(app.wb.sheet(1).formula_of(0,11).is_none());
    check(&app,0,11,false);
    app.do_undo(false);
    check(&app,0,11,true);
    // Overwriting with the same formula text changes only its declaration.
    paste(&mut app,(0,12,0,12),1,(0,11),false);
    check(&app,0,11,false);
    app.do_undo(false);
    check(&app,0,11,true);
    app.do_undo(true);
    check(&app,0,11,false);
}

#[test]
fn clipboard_dynamic_formula_preserves_cut_and_transposed_formula_paste() {
    let _env = TestEnv::new("clipboard-dynamic-cut-and-transpose");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, formula("=D1+1"));
    sh.set(0, 1, formula("=D1+1"));
    sh.set_dynamic_formula_declaration(0, 1, true);
    crate::clear_test_clipboard();
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clip_copy(false, &ctx);
    app.sel = (2, 0);
    app.sel_end = app.sel;
    app.dialogs.cell_sheet.ps_transpose = true;
    app.dialogs.cell_sheet.ps_kind = 2;
    app.paste_special_apply_text(&ctx, app.clipboard.clip_stamp.clone());
    assert!(!app.wb.sheet(0).is_declared_dynamic_formula(2, 0));
    assert!(app.wb.sheet(0).is_declared_dynamic_formula(3, 0));
    assert_eq!(app.wb.sheet(0).formula_of(3, 0), Some("=C4+1"));
    paste(&mut app, (3, 0, 3, 0), 0, (3, 3), true);
    assert!(!app.wb.sheet(0).is_declared_dynamic_formula(3, 0));
    assert!(app.wb.sheet(0).is_declared_dynamic_formula(3, 3));
    app.do_undo(false);
    assert!(app.wb.sheet(0).is_declared_dynamic_formula(3, 0));
    assert!(!app.wb.sheet(0).is_declared_dynamic_formula(3, 3));
}

#[test]
fn clipboard_dynamic_formula_survives_sparse_and_full_column_paste() {
    let _env = TestEnv::new("clipboard-sparse-single-cell-array");
    for height in [4097, 16_385, sheetcore::sync::MAX_ROWS] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Dest"));
        let sh = app.wb.sheet_mut(0);
        sh.set(2,0,formula("=1+1"));
        sh.set_dynamic_formula_declaration(2,0,true);
        paste(&mut app,(0,0,height-1,0),1,(0,2),false);
        assert!(app.wb.sheet(1).is_declared_dynamic_formula(2,2), "{height}: {}", app.status);
        app.do_undo(false);
        assert!(!app.wb.sheet(1).is_declared_dynamic_formula(2,2));
        app.do_undo(true);
        assert!(app.wb.sheet(1).is_declared_dynamic_formula(2,2));
    }
}

#[test]
fn large_filtered_selection_tiles_only_visible_rows_for_normal_and_special_paste() {
    let _env = TestEnv::new("large-filtered-selection-tiling");
    let ctx = egui::Context::default();
    let last = sheetcore::undo::MAX_DENSE_RECT_KEYS as u32;
    for special in [false, true] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(19.0));
        sh.set(10, 1, number(42.0));
        sh.hidden_rows.insert_range(2, last - 1);
        sh.hidden_rows_user.insert(1);
        app.clip_copy(false, &ctx);
        app.sel = (0, 1);
        app.sel_end = (last, 1);
        if special {
            app.dialogs.cell_sheet.ps_kind = 2;
            app.paste_special_apply_text(&ctx, app.clipboard.clip_stamp.clone());
        } else {
            app.clip_paste(false, app.clipboard.clip_stamp.clone());
        }
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(0, 1), Value::Number(19.0), "{}", app.status);
        assert_eq!(sh.value(1, 1), Value::Empty);
        assert_eq!(sh.value(10, 1), Value::Number(42.0));
        assert_eq!(sh.value(last, 1), Value::Number(19.0), "{}", app.status);
        assert_eq!(sh.value(last + 1, 1), Value::Empty);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(last, 1), Value::Empty);
    }
}

#[test]
fn sparse_and_dense_pastes_preserve_filtered_values_and_styles_with_one_undo() {
    let _env = TestEnv::new("sparse-paste-filtered-dest");
    for height in [4096, 4097, 16_385] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Dest"));
        let st = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        app.wb.sheet_mut(0).set(0, 0, number(11.0));
        app.wb.sheet_mut(0).set(1, 0, formula("=A1*2"));
        app.wb.sheet_mut(0).set(2, 0, number(33.0));
        let sh = app.wb.sheet_mut(1);
        sh.hidden_rows.insert(1);
        sh.set(1, 1, number(999.0));
        sh.set_style(1, 1, st);
        sh.set(height, 1, number(777.0)); // displaced logical tail is also covered
        app.recalc_all_and_deps_adaptive();
        paste(&mut app, (0, 0, height - 1, 0), 1, (0, 1), false);
        let sh = app.wb.sheet(1);
        assert_eq!(sh.value(1, 1), Value::Number(999.0));
        assert_eq!(sh.style_of(1, 1), st);
        assert_eq!(sh.formula_of(2, 1), Some("=B2*2"));
        assert_eq!(sh.value(3, 1), Value::Number(33.0));
        assert_eq!(sh.value(height, 1), Value::Empty);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(1).value(height, 1), Value::Number(777.0));
        assert_eq!(app.wb.sheet(1).value(0, 1), Value::Empty);
        app.do_undo(true);
        assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(999.0));
    }
}

#[test]
fn dense_and_sparse_cuts_follow_moved_cells_and_retain_outside_references() {
    let _env = TestEnv::new("sparse-cut-references");
    for (height, dest_sheet) in [(4096, 0), (4097, 0), (4097, 1)] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Dest"));
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(11.0));
        sh.set(1, 0, formula("=D1"));
        sh.set(2, 0, formula("=A1*2"));
        sh.set(0, 3, number(22.0));
        sh.set(0, 4, number(33.0));
        sh.set(0, 5, formula("=A1"));
        app.recalc_all_and_deps_adaptive();
        paste(&mut app, (0, 0, height - 1, 0), dest_sheet, (0, 1), true);
        let sh = app.wb.sheet(dest_sheet);
        assert_eq!(sh.value(1, 1), Value::Number(22.0));
        assert_eq!(sh.value(2, 1), Value::Number(22.0));
        assert_eq!(app.wb.sheet(0).value(0, 5), Value::Number(11.0));
        assert_eq!(
            app.wb.sheet(0).formula_of(0, 5),
            Some(if dest_sheet == 0 { "=B1" } else { "=Dest!B1" })
        );
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.0));
        assert_eq!(app.wb.sheet(0).formula_of(0, 5), Some("=A1"));
        app.do_undo(true);
        assert_eq!(app.wb.sheet(dest_sheet).value(1, 1), Value::Number(22.0));
    }
}

#[test]
fn a_cut_restores_names_chart_series_and_formula_values_in_one_step() {
    let env = TestEnv::new("cut-workbook-refs");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.wb
        .names
        .push(("Amount".into(), None, "Sheet1!$A$1".into()));
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, number(11.0));
    sh.set(0, 1, number(22.0));
    sh.set(0, 5, formula("=Amount"));
    sh.charts.push(Chart {
        series: vec![Series {
            val_ref: "Sheet1!$A$1".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    app.wb.names_dirty = true;
    app.wb.sheet_mut(0).charts_dirty = true;
    let path = env.path("cut-chart.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    assert!(!app.wb.sheet(0).charts[0].part.is_empty());
    app.recalc_all_and_deps_adaptive();
    paste(&mut app, (0, 0, 0, 0), 0, (0, 1), true);
    for (redo, expected) in [
        (None, "Sheet1!$B$1"),
        (Some(false), "Sheet1!$A$1"),
        (Some(true), "Sheet1!$B$1"),
    ] {
        if let Some(redo) = redo {
            app.do_undo(redo);
        }
        assert_eq!(app.wb.names[0].2, expected);
        assert_eq!(app.wb.sheet(0).charts[0].series[0].val_ref, expected);
        assert_eq!(app.wb.sheet(0).value(0, 5), Value::Number(11.0));
        sheetcore::xlsx::save_atomic_with_receipt(&path, &app.wb)
            .unwrap()
            .apply_to(&mut app.wb);
        let saved = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(saved.sheet(0).charts[0].series[0].val_ref, expected);
        assert_eq!(
            saved
                .names
                .iter()
                .find(|(name, _, _)| name == "Amount")
                .unwrap()
                .2,
            expected
        );
    }
}

#[test]
fn filtered_cut_rewrites_visible_cells_once_and_leaves_hidden_formulas_in_place() {
    let _env = TestEnv::new("filtered-cut-outside-refs");
    for end in [3, 4100] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let sh = app.wb.sheet_mut(0);
        sh.set(1, 0, number(11.0));
        sh.set(2, 0, formula("=A4"));
        sh.set(3, 0, number(33.0));
        sh.set(0, 5, formula("=A4+A2"));
        sh.hidden_rows.insert(2);
        app.recalc_all_and_deps_adaptive();
        paste(&mut app, (1, 0, end, 0), 0, (3, 0), true); // old A2 -> A4; old A4 -> A5
        let sh = app.wb.sheet(0);
        assert_eq!(sh.formula_of(0, 5), Some("=A5+A4"));
        assert_eq!(sh.formula_of(2, 0), Some("=A5"));
        assert_eq!(sh.value(0, 5), Value::Number(44.0));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).formula_of(2, 0), Some("=A4"));
        assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(33.0));
    }
}

#[test]
fn external_sparse_paste_maps_filtered_rows_and_rejects_overflow_atomically() {
    let _env = TestEnv::new("sparse-office-filtered-dest");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let xml = r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table><Row><Cell><Data ss:Type="Number">11</Data></Cell></Row><Row><Cell><Data ss:Type="Number">22</Data></Cell></Row></Table></Worksheet></Workbook>"#;
    let block = sheetcore::clipboard_xmlss::parse_sparse_ext(xml, false).unwrap();
    let sh = app.wb.sheet_mut(0);
    sh.set(1, 0, number(999.0));
    sh.hidden_rows.insert(1);
    assert!(app.paste_sparse_xmlss_ext(&block, true));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(999.0));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(22.0));
    app.do_undo(false);
    let last = sheetcore::sync::MAX_ROWS - 1;
    app.wb.sheet_mut(0).hidden_rows.insert(last);
    app.sel = (last - 1, 0);
    let history = app.undo.depth();
    assert!(app.paste_sparse_xmlss_ext(&block, true));
    assert_eq!(app.undo.depth(), history);
    assert_eq!(app.wb.sheet(0).value(last - 1, 0), Value::Empty);
}

#[test]
fn a_full_column_cannot_fit_into_a_filtered_destination() {
    let _env = TestEnv::new("filtered-column-destination");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.wb.sheets.push(Sheet::new("Dest"));
    app.wb.sheet_mut(0).set(1, 0, number(22.0));
    app.wb.sheet_mut(1).hidden_rows.insert(1);
    app.wb.sheet_mut(1).set(1, 1, number(999.0));
    let history = app.undo.depth();
    paste(
        &mut app,
        (0, 0, sheetcore::sync::MAX_ROWS - 1, 0),
        1,
        (0, 1),
        false,
    );
    assert_eq!(app.undo.depth(), history);
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(999.0));
}

#[test]
fn cut_reference_conflicts_leave_values_history_and_clipboard_intact() {
    let _env = TestEnv::new("cut-reference-conflicts");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.wb
        .names
        .push(("Amount".into(), None, "Sheet1!$A$1".into()));
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, number(11.0));
    sh.set(1, 0, number(12.0));
    sh.set(0, 1, number(22.0));
    let original = app.wb.clone();
    app.net = Some(crate::net::host_for_test(91, "host", "cut", "pw").0);
    app.doc.collab.peer = Some(sheetcore::sync::Peer::new(91));
    app.undo.set_site(91);
    let history = app.undo.depth();
    paste(&mut app, (0, 0, 1, 0), 0, (0, 1), true);
    // The source and clipboard stay live until host acceptance of the complete transaction.
    assert_eq!(app.doc.collab.shift_intro.conditional_queue.len(),1,"{}",app.status);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.0));
    assert_eq!(app.undo.depth(), history);
    assert!(app.clipboard.clip.as_ref().is_some_and(|clip| clip.cut));
    drop(app);
    // A previous local cut still requires its exact source/target values to undo.
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.wb=original;
    paste(&mut app, (0,0,1,0),0,(0,1),true);
    let net = Some(crate::net::host_for_test(92,"host","cut-undo","pw").0);
    let history = app.undo.depth();
    assert_eq!(app.wb.names[0].2, "Sheet1!$B$1");
    app.net = net;
    assert!(!app.apply_undo(false));
    assert_eq!(app.undo.depth(), history);
    app.net = None;
    app.wb.sheet_mut(0).set(1, 1, number(77.0)); // conflict on another row of the same cut
    assert!(!app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(11.0));
    assert_eq!(app.undo.depth(), history);
    app.wb.sheet_mut(0).set(1, 1, number(12.0));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.names[0].2, "Sheet1!$A$1");
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(22.0));
}

#[test]
fn many_isolated_visible_rows_keep_hidden_and_inherited_formats() {
    let _env = TestEnv::new("filtered-row-style-runs");
    let mut sh = Sheet::new("Filtered");
    for row in 0..20_000 {
        sh.row_styles.insert(row, 1);
    }
    let visible: Vec<_> = (0..20_000).step_by(2).map(|r| (r, r)).collect();
    sh.clear_styles_in_row_runs(0, 0, &visible);
    for row in [0, 17_998, 19_998] {
        assert_eq!(sh.style_of(row, 0), 0);
        assert_eq!(sh.style_of(row + 1, 0), 1);
    }
}

#[test]
fn eager_cut_does_not_clear_peer_edits_and_ignores_formula_cache_changes() {
    let _env = TestEnv::new("eager-cut-source");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let ctx = egui::Context::default();
    let mut peer = sheetcore::sync::Peer::new(22);
    app.doc.collab.peer = Some(sheetcore::sync::Peer::new(11));
    app.net = Some(crate::net::host_for_test(11, "host", "eager-cut", "pw").0);
    app.wb.sheet_mut(0).set(0, 0, number(11.0));
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.clip_copy(true, &ctx);
    let op = peer.local_set(0, 0, 0, &number(99.0));
    let local = app.doc.collab.peer.as_mut().unwrap();
    assert!(local.apply(op));
    local.apply_list_to_workbook(&mut app.wb, &[(0, 0, 0)]);
    app.sel = (0, 1);
    app.sel_end = app.sel;
    let history = app.undo.depth();
    app.clip_paste(false, app.clipboard.clip_stamp.clone());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(99.0));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
    assert_eq!(app.undo.depth(), history);
    assert!(app.clipboard.clip.as_ref().is_some_and(|c| c.cut));
    assert!(app.status.contains("剪切源已更改"));

    app.net = None;
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, formula("=D1"));
    sh.set(0, 3, number(1.0));
    app.recalc_all_and_deps_adaptive();
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.clip_copy(true, &ctx);
    app.wb.sheet_mut(0).set(0, 3, number(2.0));
    app.recalc_all_and_deps_adaptive();
    app.sel = (0, 1);
    app.sel_end = app.sel;
    app.clip_paste(false, app.clipboard.clip_stamp.clone());
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(2.0));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
}

#[test]
fn filtered_eager_cut_validates_visible_notes_and_explicit_styles_before_clearing() {
    let _env = TestEnv::new("eager-cut-style-and-notes");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    for change_note in [false, true] {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(11.0));
        sh.set(2, 0, number(33.0));
        sh.hidden_rows.insert(1);
        app.sel = (0, 0);
        app.sel_end = (2, 0);
        app.clip_copy(true, &ctx);
        let sh = app.wb.sheet_mut(0);
        if change_note {
            sh.notes.insert(
                sheetcore::CellRef::new(2, 0),
                sheetcore::notes::Note {
                    r: 2,
                    c: 0,
                    text: "new note".into(),
                    author: "peer".into(),
                },
            );
        } else {
            sh.set_style(2, 0, sid);
        }
        app.sel = (5, 1);
        app.sel_end = app.sel;
        app.clip_paste(false, app.clipboard.clip_stamp.clone());
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.0));
        assert_eq!(app.wb.sheet(0).value(5, 1), Value::Empty);
        assert!(app.status.contains("剪切源已更改"));
    }
}

#[test]
fn filtered_menu_paste_and_floating_options_preserve_skipped_rows() {
    use crate::wps_menus::PasteMode;
    let _env = TestEnv::new("filtered-menu-paste");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let st = app.wb.styles.intern(sheetcore::style::CellStyle { bold: true, ..Default::default() });
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, number(9.0));
    sh.set(1, 0, formula("=A1"));
    sh.set_style(1, 0, st);
    sh.set(3, 2, number(456.0));
    sh.hidden_rows.insert(3);
    app.recalc_all_and_deps_adaptive();
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clip_copy(false, &ctx);
    app.sel = (2, 2);
    app.sel_end = app.sel;
    app.apply_wps_paste_variant_rich(PasteMode::Formulas, app.clipboard.clip_stamp.clone(), None);
    assert_eq!(app.wb.sheet(0).formula_of(4, 2), Some("=C4"));
    assert_eq!(app.sel_end, (4, 2));
    // A floating option switches the cells actually pasted, even if the gap becomes visible.
    app.wb.sheet_mut(0).hidden_rows.remove(&3);
    app.reapply_last_paste(3);
    app.wb.sheet_mut(0).hidden_rows.insert(3);
    assert_eq!(app.wb.sheet(0).style_of(4, 2), st);
    assert_eq!(app.wb.sheet(0).value(4, 2), Value::Empty);
    assert_eq!(app.wb.sheet(0).style_of(3, 2), 0);
    assert_eq!(app.wb.sheet(0).value(3, 2), Value::Number(456.0));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).formula_of(4, 2), Some("=C4"));
    assert_eq!(app.wb.sheet(0).style_of(4, 2), 0);
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.clip_copy(false, &ctx);
    app.sel = (2, 3);
    app.sel_end = (4, 3);
    app.paste_link();
    for r in [2, 4] {
        assert_eq!(app.wb.sheet(0).formula_of(r, 3), Some("=A1"));
    }
    assert_eq!(app.wb.sheet(0).value(3, 3), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(5, 3), Value::Empty);
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clip_copy(false, &ctx);
    // At the last two rows there is only one visible slot. No partial write is allowed.
    let last = sheetcore::sync::MAX_ROWS - 1;
    app.wb.sheet_mut(0).hidden_rows.insert(last);
    app.sel = (last - 1, 1);
    app.sel_end = app.sel;
    app.apply_wps_paste_variant_rich(PasteMode::Values, app.clipboard.clip_stamp.clone(), None);
    assert!(app.status.contains("上限"));
    assert_eq!(app.wb.sheet(0).value(last - 1, 1), Value::Empty);
}

#[test]
fn filtered_office_html_and_cut_preserve_hidden_records() {
    let _env = TestEnv::new("filtered-office-and-cut");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sh = app.wb.sheet_mut(0);
    sh.hidden_rows.insert(1);
    sh.set(1, 2, number(500.0));
    let html = crate::office_clipboard::parse_html_checked("<table><tr><td>X</td></tr><tr><td>Y</td></tr></table>").unwrap();
    app.sel = (0, 2);
    app.sel_end = app.sel;
    assert!(app.paste_office_block(&html));
    assert_eq!(app.wb.sheet(0).value(2, 2).display(), "Y");
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(500.0));
    app.do_undo(false);
    app.wb.sheet_mut(0).merges.push((0, 2, 1, 2));
    assert!(app.paste_office_block(&html));
    assert!(app.wb.sheet(0).merges.is_empty());
    assert_eq!(app.wb.sheet(0).value(0, 2).display(), "X");
    assert_eq!(app.wb.sheet(0).value(2, 2).display(), "Y");
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(500.0));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).merges, vec![(0,2,1,2)]);
    app.wb.sheet_mut(0).merges.clear();
    let horizontal = crate::office_clipboard::parse_html_checked(
        "<table><tr><td>X</td></tr><tr><td colspan='2'>Y</td></tr></table>").unwrap();
    assert!(app.paste_office_block(&horizontal));
    assert!(app.wb.sheet(0).merges.contains(&(2, 2, 2, 3)));
    app.do_undo(false);
    assert!(app.wb.sheet(0).merges.is_empty());
    app.wb.sheet_mut(0).set(5, 0, number(4.0));
    app.wb.sheet_mut(0).set(6, 0, number(5.0));
    app.wb.sheet_mut(0).set(0,5,formula("=SUM($A$6:$A$7)"));
    paste(&mut app, (5, 0, 6, 0), 0, (0, 2), true);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty, "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(4.0));
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::Number(5.0));
    assert_eq!(app.wb.sheet(0).formula_of(0,5),Some("=SUM(($C$1:$C$1,$C$3:$C$3))"));
    assert_eq!(app.wb.sheet(0).value(0,5),Value::Number(9.0));
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(500.0));
}

#[test]
fn filtered_cut_preserves_reference_areas_and_hidden_merge_fragments_on_undo_redo() {
    let _env = TestEnv::new("filtered-cut-merged-formulas");
    for height in [3, 4097] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Dest"));
        let src = app.wb.sheet_mut(0);
        src.hidden_rows.insert(1);
        src.set(0, 0, number(4.0));
        src.set(1, 0, number(100.0));
        src.set(2, 0, number(5.0));
        src.merges.push((0, 1, 2, 2));
        let src_name = src.name.clone();
        let dest = app.wb.sheet_mut(1);
        dest.hidden_rows.insert(1);
        dest.set(1, 2, formula(&format!("={src_name}!A3")));
        dest.set(4, 5, formula(&format!("=SUM({src_name}!A1:A3)")));

        paste(&mut app, (0, 0, height - 1, 2), 1, (0, 2), true);
        let dst = app.wb.sheet(1);
        assert_eq!(dst.value(0, 2), Value::Number(4.0), "{}", app.status);
        assert_eq!(dst.value(2, 2), Value::Number(5.0));
        assert_eq!(dst.get(1, 2).unwrap().formula.as_deref(), Some("=C3"));
        assert_eq!(dst.value(4, 5), Value::Number(109.0));
        assert_eq!(dst.merges, vec![(0, 3, 0, 4), (2, 3, 2, 4)]);
        assert_eq!(app.wb.sheet(0).merges, vec![(1, 1, 1, 2)]);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(100.0));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).merges, vec![(0, 1, 2, 2)]);
        assert!(app.wb.sheet(1).merges.is_empty());
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(5.0));
        app.do_undo(true);
        assert_eq!(app.wb.sheet(1).value(4, 5), Value::Number(109.0));
        assert_eq!(app.wb.sheet(1).merges.len(), 2);
    }
}

#[test]
fn filtered_cut_can_overlap_its_own_source_merge() {
    let _env = TestEnv::new("cut-overlapping-visible-merge");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let sh = app.wb.sheet_mut(0);
    sh.set(0,0,number(7.0));
    sh.set(1,0,number(900.0));
    sh.hidden_rows.insert(1);
    sh.merges.push((0,0,2,1));
    paste(&mut app,(0,0,2,1),0,(0,1),true);
    assert_eq!(app.wb.sheet(0).value(0,1),Value::Number(7.0),"{}",app.status);
    assert_eq!(app.wb.sheet(0).value(1,0),Value::Number(900.0));
    let mut actual=app.wb.sheet(0).merges.to_vec();
    actual.sort_unstable();
    assert_eq!(actual,vec![(0,1,0,2),(1,0,1,1),(2,1,2,2)]);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).merges,vec![(0,0,2,1)]);
}

#[test]
fn filtered_cut_tracks_reordered_source_and_refuses_removed_or_replaced_sheet() {
    let _env=TestEnv::new("cut-stable-sheet");
    let ctx=egui::Context::default();
    for height in [3,4097] {
        for removed in [false,true] {
            let mut app=SheetApp::new_with_context(&ctx,None);
            app.wb.sheets.push(Sheet::new("Other"));
            app.wb.sheet_mut(0).hidden_rows.insert(1);
            app.wb.sheet_mut(0).set(0,0,number(11.0));
            app.wb.sheet_mut(0).set(2,0,number(33.0));
            app.wb.sheet_mut(1).set(0,0,number(77.0));
            app.sel=(0,0); app.sel_end=(height-1,0);
            crate::clear_test_clipboard();
            app.clip_copy(true,&ctx);
            let stamp=app.clipboard.clip_stamp.clone();
            if removed {
                let mut replacement=Sheet::new("Sheet1");
                replacement.set(0,0,number(11.0));
                app.wb.sheets[0]=replacement;
            } else {
                assert!(sheetcore::sheet_ops::reorder_sheet(&mut app.wb,0,1));
            }
            app.sheet_idx=0; app.sel=(0,3); app.sel_end=app.sel;
            app.clip_paste(false,stamp);
            if removed {
                assert_eq!(app.wb.sheet(0).value(0,0),Value::Number(11.0));
                assert_eq!(app.wb.sheet(0).value(0,3),Value::Empty);
                assert!(app.status.contains("剪切源"));
            } else {
                assert_eq!(app.wb.sheet(0).value(0,0),Value::Number(77.0));
                assert_eq!(app.wb.sheet(0).value(0,3),Value::Number(11.0),"{}",app.status);
                assert_eq!(app.wb.sheet(1).value(0,0),Value::Empty);
                app.do_undo(false);
                assert_eq!(app.wb.sheet(1).value(2,0),Value::Number(33.0));
            }
        }
    }
}

#[test]
fn filtered_cut_refuses_rows_hidden_after_cut() {
    let _env=TestEnv::new("cut-changed-filter");
    let ctx=egui::Context::default();
    let mut app=SheetApp::new_with_context(&ctx,None);
    app.wb.sheet_mut(0).set(2,0,number(9.0));
    app.wb.sheet_mut(0).hidden_rows.insert(1);
    app.sel=(0,0); app.sel_end=(2,0);
    crate::clear_test_clipboard();
    app.clip_copy(true,&ctx);
    let stamp=app.clipboard.clip_stamp.clone();
    app.wb.sheet_mut(0).hidden_rows.insert(2);
    app.sel=(3,2); app.sel_end=app.sel;
    app.clip_paste(false,stamp);
    assert!(app.status.contains("剪切源"));
    assert_eq!(app.wb.sheet(0).value(2,0),Value::Number(9.0));
    assert_eq!(app.wb.sheet(0).value(4,2),Value::Empty);
}

#[test]
fn rich_cut_moves_runs_and_restores_same_text_destination_with_undo_and_redo() {
    use sheetcore::richtext::RichRun;
    let _env=TestEnv::new("rich-cut-round-trip");
    let ctx=egui::Context::default();
    let runs=|italic:bool| vec![RichRun::plain("期"),RichRun {italic,bold:!italic,..RichRun::plain("末")}];
    for (height, filtered) in [(3,false),(3,true),(4097,true)] {
        let mut app=SheetApp::new_with_context(&ctx,None);
        app.wb.sheets.push(Sheet::new("Dest"));
        for (i,style) in [(0,true),(1,false)] {
            let sh=app.wb.sheet_mut(i);
            for r in 0..=2 {
                sh.set(r,0,Cell {value:Value::Text("期末".into()),formula:None});
                sh.rich.insert((r,0),runs(style));
            }
            if filtered {sh.hidden_rows.insert(1);}
        }
        paste(&mut app,(0,0,height-1,0),1,(0,0),true);
        for r in [0,2] {
            assert!(app.wb.sheet(0).rich.get(&(r,0)).is_none(),"{}",app.status);
            assert_eq!(app.wb.sheet(1).rich.get(&(r,0)),Some(&runs(true)));
        }
        if filtered {
            assert_eq!(app.wb.sheet(0).rich.get(&(1,0)),Some(&runs(true)));
            assert_eq!(app.wb.sheet(1).rich.get(&(1,0)),Some(&runs(false)));
        }
        app.do_undo(false);
        for r in [0,2] {
            assert_eq!(app.wb.sheet(0).rich.get(&(r,0)),Some(&runs(true)));
            assert_eq!(app.wb.sheet(1).rich.get(&(r,0)),Some(&runs(false)));
        }
        app.do_undo(true);
        assert_eq!(app.wb.sheet(1).rich.get(&(2,0)),Some(&runs(true)));
        app.switch_sheet_view(1);
        crate::clear_test_clipboard();
        app.sel=(0,0);app.sel_end=(height-1,0);
        app.clip_copy(true,&ctx);
        let stamp=app.clipboard.clip_stamp.clone();
        app.wb.sheet_mut(1).rich.insert((0,0),runs(false));
        app.sel=(0,4);app.sel_end=app.sel;
        app.clip_paste(false,stamp);
        assert!(app.status.contains("剪切源"),"{}",app.status);
        assert_eq!(app.wb.sheet(1).value(0,4),Value::Empty);
        assert_eq!(app.wb.sheet(1).rich.get(&(0,0)),Some(&runs(false)));
    }
}

#[test]
fn goto_visible_selects_every_disjoint_area() {
    let _env = TestEnv::new("goto-visible-many-areas");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let last = 131_074;
    app.wb.sheet_mut(0).hidden_rows = sheetcore::layout::HiddenIndices::from_intervals(
        (1..last).step_by(2).map(|r| (r, r)));
    app.sel = (0, 0);
    app.sel_end = (last, 0);
    app.select_special(crate::wps_menus::SpecialTarget::VisibleCells);
    assert_eq!(app.doc.view.extra_sel.len(), 65_537);
    assert_eq!(app.doc.view.extra_sel.last(), Some(&(last, 0, last, 0)));
}

#[test]
fn paste_copies_conditional_rules_across_sheets_and_preserves_their_formula_anchor() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    let _env = TestEnv::new("paste-rules-across-sheets");
    for height in [3,4097,16_385] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Dest"));
        let src = app.wb.sheet_mut(0);
        src.cf.dxfs.push(Dxf { bold:true,..Default::default() });
        src.cf.blocks.push(CfBlock {
            ranges:vec![(0,0,height+1,0)],
            rules:vec![CfRule {kind:CfKind::Expr { formula:"B1>$C$1".into(),dxf:0 },stop:true,priority:1}],
        });
        src.set(1,0,number(9.));
        let dest=app.wb.sheet_mut(1);
        dest.cf.dxfs.push(Dxf {italic:true,..Default::default()});
        dest.hidden_rows.insert(4);
        paste(&mut app,(1,0,height,0),1,(3,2),false);
        let cf=&app.wb.sheet(1).cf;
        assert_eq!(cf.blocks[0].ranges,[(3,2,3,2),(5,2,3+height,2)]);
        assert!(matches!(&cf.blocks[0].rules[0].kind, CfKind::Expr {formula,dxf:1} if formula == "D4>$C$1"));
        assert!(cf.dxfs[1].bold);
        app.do_undo(false);
        assert!(app.wb.sheet(1).cf.blocks.is_empty());
        assert_eq!(app.wb.sheet(1).value(3,2),Value::Empty);
        app.do_undo(true);
        assert_eq!(app.wb.sheet(1).value(3,2), Value::Number(9.));
        assert_eq!(app.wb.sheet(1).cf.blocks.len(),1);
    }
}

#[test]
fn paste_options_restore_conditional_rules_when_switching_to_values_and_back() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    let _env = TestEnv::new("paste-options-cf");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let sh = app.wb.sheet_mut(0);
    sh.set(0,0,number(4.));
    sh.cf.dxfs.push(Dxf {bold:true,..Default::default()});
    sh.cf.blocks.push(CfBlock {ranges: vec![(0,0,0,0)],rules:vec![CfRule {kind:CfKind::Expr {formula:"A1>2".into(),dxf:0}, stop:false,priority:1}]});
    let original=sh.cf.clone();
    paste(&mut app,(0,0,0,0),0,(2,2),false);
    let pasted=app.wb.sheet(0).cf.clone();
    assert_eq!(pasted.blocks.len(),2);
    app.doc.collab.room_lost = true;
    app.do_undo(false);
    assert!(app.status.contains("尚无宿主事务记录"), "{}",app.status);
    assert_eq!(app.wb.sheet(0).cf,pasted);
    app.doc.collab.room_lost = false;
    app.reapply_last_paste(1);
    assert_eq!(app.wb.sheet(0).cf,original);
    app.reapply_last_paste(0);
    assert_eq!(app.wb.sheet(0).cf,pasted);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).cf,original);
    app.wb.sheets[0] = Sheet::new("Replacement");
    app.reapply_last_paste(0);
    assert!(app.wb.sheet(0).cf.blocks.is_empty());
    assert_eq!(app.wb.sheet(0).value(2,2),Value::Empty);
}

#[test]
fn paste_plain_source_removes_destination_rules_only_for_written_cells() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    let _env = TestEnv::new("paste-remove-cf");
    for special in [false,true] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(Sheet::new("Dest"));
        app.wb.sheet_mut(0).set(0,0,number(11.));
        app.wb.sheet_mut(0).set(2,0,number(33.));
        let sh = app.wb.sheet_mut(1);
        sh.hidden_rows.insert(1);
        sh.cf.dxfs.push(Dxf{bold:true,..Default::default()});
        sh.cf.blocks.push(CfBlock{ranges:vec![(0,3,4,3)],rules:vec![CfRule{
            kind:CfKind::Expr{formula:"D1>0".into(),dxf:0},priority:1,stop:true
        }]});
        let original = sh.cf.clone();
        if special {
            app.sel=(0,0); app.sel_end=(2,0);
            app.clip_copy(false,&ctx);
            let stamp = app.clipboard.clip_stamp.clone();
            app.switch_sheet_view(1); app.sel=(0,3); app.sel_end=app.sel;
            app.dialogs.cell_sheet.ps_kind=3; app.dialogs.cell_sheet.ps_skip_blanks=true;
            app.paste_special_apply_text(&ctx,stamp);
        } else { paste(&mut app,(0,0,2,0),1,(0,3),false); }
        let remaining=&app.wb.sheet(1).cf.blocks[0];
        if special { assert_eq!(remaining.ranges,[(1,3,2,3),(4,3,4,3)]); }
        else { assert_eq!(remaining.ranges,[(1,3,1,3),(4,3,4,3)]); }
        assert!(matches!(&remaining.rules[0].kind, CfKind::Expr{formula,..} if formula=="D2>0"));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(1).cf,original);
    }
}

#[test]
fn conditional_rule_paste_respects_room_reconnect_and_cut_source_permissions() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    let _env = TestEnv::new("paste-cf-permission");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let unlocked = app.wb.styles.intern(sheetcore::style::CellStyle { locked:false,..Default::default() });
    app.wb.sheets.push(Sheet::new("Dest"));
    let src = app.wb.sheet_mut(0);
    src.set(0,0,number(9.));
    src.set(0,1,number(7.));
    src.set_style(0,0,unlocked);
    src.cf.dxfs.push(Dxf { bold:true,..Default::default() });
    src.cf.blocks.push(CfBlock { ranges:vec![(0,0,0,0)],rules:vec![CfRule {
        kind:CfKind::Expr {formula:"A1>0".into(),dxf:0}, stop:false,priority:1,
    }] });
    src.protection=Some(sheetcore::protection::SheetProtection::default());
    paste(&mut app,(0,0,0,0),1,(1,1),true);
    assert!(app.status.contains("剪切来源"),"{}",app.status);
    assert_eq!(app.wb.sheet(0).value(0,0),Value::Number(9.));
    assert_eq!(app.wb.sheet(1).value(1,1),Value::Empty);
    app.switch_sheet_view(0);
    app.doc.collab.room_lost = true;
    paste(&mut app,(0,0,0,0),1,(1,1),false);
    assert!(app.status.contains("尚未协商条件格式"),"{}",app.status);
    assert_eq!(app.wb.sheet(1).value(1,1),Value::Empty);
    app.switch_sheet_view(0);
    paste(&mut app,(0,1,0,1),1,(1,1),false);
    assert_eq!(app.wb.sheet(1).value(1,1),Value::Number(7.));
}

#[test]
fn clipboard_value_modes_strip_source_characters_and_full_paste_restores_them() {
    use crate::wps_menus::PasteMode;
    use sheetcore::richtext::RichRun;

    let env = TestEnv::new("clipboard-biff-source-characters");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let path = env.path("source.xls");
    let plain = Cell { value: Value::text("日本"), formula: None };
    app.wb.sheet_mut(0).set(0, 0, plain.clone());
    app.wb.sheet_mut(0).rich.insert((0, 0), vec![
        RichRun::plain("日"),
        RichRun { underline: true, ..RichRun::plain("本") },
    ]);
    sheetcore::xls_write::write(&path, &app.wb).unwrap();

    // Give the second character a genuine BIFF double underline. The rich
    // projection can express only a single underline, so equality of the
    // resulting cell inputs also checks its retained source FONT.
    let mut stream = sheetcore::cfb::read_workbook_stream_file(&path).unwrap();
    let mut fonts = Vec::new();
    let mut at = 0;
    let font_at = loop {
        let tag = u16::from_le_bytes(stream[at..at + 2].try_into().unwrap());
        let n = usize::from(u16::from_le_bytes(stream[at + 2..at + 4].try_into().unwrap()));
        let start = at + 4;
        if tag == 0x31 {
            fonts.push(start);
        }
        if tag == 0xfc {
            let index = usize::from(u16::from_le_bytes(stream[start + n - 2..start + n].try_into().unwrap()));
            break fonts[index - usize::from(index > 4)];
        }
        assert_ne!(tag, 0x0a, "source string table");
        at = start + n;
    };
    assert_eq!(stream[font_at + 10], 1);
    stream[font_at + 10] = 2;
    sheetcore::ole_write::write(&path, &stream).unwrap();
    app.wb = sheetcore::xls_read::load(&path).unwrap();
    let source = app.wb.sheet(0).get(0, 0).unwrap().into_owned();
    assert!(!plain.same_input(&source));

    let check = |app: &SheetApp, row: u32, expected: &Cell| {
        let sheet = app.wb.sheet(0);
        let got = sheet.get(row, 1).unwrap();
        assert!(got.same_input(expected), "unexpected character resources at row {row}");
        assert_eq!(sheet.rich.contains_key(&(row, 1)), expected.same_input(&source));
    };
    crate::clear_test_clipboard();
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.clip_copy(false, &ctx);
    app.sel = (1, 1);
    app.sel_end = app.sel;
    app.clip_paste(true, app.clipboard.clip_stamp.clone());
    check(&app, 1, &plain);
    for (mode, expected) in [(6, &source), (1, &plain), (2, &plain), (0, &source), (5, &plain)] {
        app.reapply_last_paste(mode);
        check(&app, 1, expected);
    }
    for (i, (mode, expected)) in [
        (PasteMode::Values, &plain), (PasteMode::ValuesNumFmt, &plain),
        (PasteMode::Formulas, &plain), (PasteMode::FormulasNumFmt, &plain),
        (PasteMode::ValuesSourceFmt, &source),
    ].into_iter().enumerate() {
        let row = 2 + i as u32;
        app.sel = (row, 1);
        app.sel_end = app.sel;
        app.apply_wps_paste_variant_rich(mode, app.clipboard.clip_stamp.clone(), None);
        check(&app, row, expected);
    }
    for (i, kind) in [1, 2, 6, 7].into_iter().enumerate() {
        let row = 10 + i as u32;
        app.sel = (row, 1);
        app.sel_end = app.sel;
        app.dialogs.cell_sheet.ps_kind = kind;
        app.paste_special_apply_text(&ctx, app.clipboard.clip_stamp.clone());
        check(&app, row, &plain);
    }

    // A values-only paste over identical displayed text still changes the
    // saved character data. The transaction must retain it for undo and redo.
    app.wb.sheet_mut(0).set(20, 1, source.clone());
    let edited_runs = {
        let runs = app.wb.sheet_mut(0).rich.get_mut(&(20, 1)).unwrap();
        runs.last_mut().unwrap().bold = true;
        runs.clone()
    };
    app.sel = (20, 1);
    app.sel_end = app.sel;
    app.clip_paste(true, app.clipboard.clip_stamp.clone());
    check(&app, 20, &plain);
    app.do_undo(false);
    check(&app, 20, &source);
    assert_eq!(app.wb.sheet(0).rich.get(&(20, 1)), Some(&edited_runs));
    app.do_undo(true);
    check(&app, 20, &plain);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).rich.get(&(20, 1)), Some(&edited_runs));
    app.do_undo(true);
    // A later formatting edit at the destination conflicts with the first
    // paste. Undo must preserve both that edit and the current literal.
    app.wb.sheet_mut(0).rich.insert((20, 1), vec![RichRun { italic: true, ..RichRun::plain("日本") }]);
    app.do_undo(false);
    assert!(app.wb.sheet(0).get(20, 1).unwrap().same_input(&plain));
    assert!(app.wb.sheet(0).rich.get(&(20, 1)).unwrap()[0].italic);

    // Formatting-only reapplication restores the target's former source
    // value. Its undo transaction therefore has a plain *before* endpoint.
    app.wb.sheet_mut(0).set(21, 1, source.clone());
    app.wb.sheet_mut(0).rich.insert((21, 1), edited_runs.clone());
    app.sel = (21, 1);
    app.sel_end = app.sel;
    app.clip_paste(true, app.clipboard.clip_stamp.clone());
    app.reapply_last_paste(3);
    assert_eq!(app.wb.sheet(0).rich.get(&(21, 1)), Some(&edited_runs));
    app.do_undo(false);
    check(&app, 21, &plain);
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).rich.get(&(21, 1)), Some(&edited_runs));

    // The same conflict guard applies to an unmodified imported projection.
    app.wb.sheet_mut(0).set(22, 1, source.clone());
    app.sel = (22, 1);
    app.sel_end = app.sel;
    app.clip_paste(true, app.clipboard.clip_stamp.clone());
    let newer = vec![RichRun { italic: true, ..RichRun::plain("日本") }];
    app.wb.sheet_mut(0).rich.insert((22, 1), newer.clone());
    app.do_undo(false);
    assert!(app.wb.sheet(0).get(22, 1).unwrap().same_input(&plain));
    assert_eq!(app.wb.sheet(0).rich.get(&(22, 1)), Some(&newer));

    // Ordinary authored runs also survive undo when the replacement acquires
    // BIFF formatting for the first time.
    app.wb.sheet_mut(0).set(23, 1, plain.clone());
    app.wb.sheet_mut(0).rich.insert((23, 1), newer.clone());
    app.sel = (23, 1);
    app.sel_end = app.sel;
    app.clip_paste(false, app.clipboard.clip_stamp.clone());
    check(&app, 23, &source);
    app.do_undo(false);
    assert!(app.wb.sheet(0).get(23, 1).unwrap().same_input(&plain));
    assert_eq!(app.wb.sheet(0).rich.get(&(23, 1)), Some(&newer));

    // Whole columns have a separate sparse planner and write only changed
    // cells. Even a source and destination with identical text need a write.
    app.wb.sheet_mut(0).set(0, 1, source.clone());
    app.wb.sheet_mut(0).rich.insert((0, 1), edited_runs.clone());
    let copied = app.wb.clone();
    app.sel = (0, 1);
    app.sel_end = app.sel;
    app.paste_full_columns(&copied, 0, 0, true);
    check(&app, 0, &plain);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 1)), Some(&edited_runs));

    let unpaired = Value::Text(sheetcore::model::CellText::from_utf16(vec![0xd800]));
    let Value::Text(copied) = unpaired.without_character_formatting() else { panic!("text value") };
    assert_eq!(copied.unpaired_units(), Some(&[0xd800][..]));
}

#[test]
fn data_validation_copies_via_fill_handle_shortcuts_and_reapply_options() {
    use crate::fill_seq::FillMode;
    use sheetcore::dv::{self, DataValidation, DvKind};
    let _env = TestEnv::new("dv-fill-all-directions");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let list_rule = DataValidation {
        ranges: vec![(11, 14, 11, 14)],
        kind: DvKind::List,
        f1: r#""普通常规,普通常规1""#.into(),
        ..Default::default()
    };
    app.wb.sheet_mut(0).dv.push(list_rule.clone());

    // 1) Drag fill handle down on blank cells + reapply fill options (ValuesOnly <-> CopyCells) + Undo/Redo.
    app.sel = (11, 14);
    app.sel_end = (11, 14);
    app.smart_fill_to_mode(14, true, FillMode::Smart, true);
    for r in 11..=14 {
        assert!(dv::find(&app.wb.sheet(0).dv, r, 14).is_some_and(|d| d.same_rule(&list_rule)), "row {r}");
    }
    app.reapply_last_fill(FillMode::ValuesOnly);
    assert!(dv::find(&app.wb.sheet(0).dv, 11, 14).is_some());
    for r in 12..=14 {
        assert!(dv::find(&app.wb.sheet(0).dv, r, 14).is_none(), "ValuesOnly must restore row {r}");
    }
    app.reapply_last_fill(FillMode::FormatsOnly);
    for r in 12..=14 {
        assert!(dv::find(&app.wb.sheet(0).dv, r, 14).is_some_and(|d| d.same_rule(&list_rule)));
    }
    app.do_undo(false);
    for r in 12..=14 {
        assert!(dv::find(&app.wb.sheet(0).dv, r, 14).is_none());
    }
    app.do_undo(true);
    assert!(dv::find(&app.wb.sheet(0).dv, 14, 14).is_some_and(|d| d.same_rule(&list_rule)));

    // 2) Multi-row upward drag preserves alternating phase and relative formulas while skipping hidden rows.
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    app2.wb.sheet_mut(0).dv.push(DataValidation {
        ranges: vec![(5, 2, 5, 2)],
        kind: DvKind::Custom,
        f1: "=C6>0".into(),
        ..Default::default()
    });
    app2.wb.sheet_mut(0).hidden_rows.insert(3); // hide row 4 (index 3)
    app2.sel = (4, 2);
    app2.sel_end = (5, 2); // C5 (no DV) + C6 (DV =C6>0)
    app2.smart_fill_to_mode(0, true, FillMode::CopyCells, false);
    // Visible rows above C5 are [0, 1, 2]: idx0=row2 gets row5 (DV), idx1=row1 gets row4 (none), idx2=row0 gets row5 (DV).
    assert!(dv::find(&app2.wb.sheet(0).dv, 3, 2).is_none(), "hidden row must stay untouched");
    assert!(dv::find(&app2.wb.sheet(0).dv, 1, 2).is_none());
    assert_eq!(dv::find(&app2.wb.sheet(0).dv, 2, 2).unwrap().f1, "=C3>0");
    assert_eq!(dv::find(&app2.wb.sheet(0).dv, 0, 2).unwrap().f1, "=C1>0");
    app2.do_undo(false);
    assert!(dv::find(&app2.wb.sheet(0).dv, 2, 2).is_none());
    assert!(dv::find(&app2.wb.sheet(0).dv, 0, 2).is_none());

    // 3) Horizontal right & left drag fill (single coalesced range per fill with anchor-relative formula).
    app2.sel = (5, 2);
    app2.sel_end = (5, 2);
    app2.smart_fill_to_mode(4, false, FillMode::CopyCells, false);
    let right_rule = dv::find(&app2.wb.sheet(0).dv, 5, 4).unwrap();
    assert_eq!(right_rule.ranges, [(5, 3, 5, 4)]);
    assert_eq!(right_rule.f1, "=D6>0");
    let (ar, ac) = dv::range_anchor(right_rule, 5, 4);
    assert_eq!(
        sheetcore::refs::translate(&right_rule.f1, i64::from(5 - ar), i64::from(4 - ac), &app2.wb.sheet(0).name),
        "=E6>0"
    );
    app2.sel = (5, 2);
    app2.sel_end = (5, 2);
    app2.smart_fill_to_mode(0, false, FillMode::CopyCells, false);
    let left_rule = dv::find(&app2.wb.sheet(0).dv, 5, 0).unwrap();
    assert_eq!(left_rule.ranges, [(5, 0, 5, 1)]);
    assert_eq!(left_rule.f1, "=A6>0");

    // 4) Ctrl+D (single-row, dense multi-row blank, and CoW batch > threshold) + Ctrl+R + fill_down + fill_up + fill_left.
    let mut app3 = SheetApp::new_with_context(&ctx, None);
    app3.wb.sheet_mut(0).dv.push(list_rule.clone());
    // Single-row Ctrl+D on O13 copies O12.
    app3.sel = (12, 14);
    app3.sel_end = (12, 14);
    app3.fill_cmd(true);
    assert!(dv::find(&app3.wb.sheet(0).dv, 12, 14).is_some_and(|d| d.same_rule(&list_rule)));
    app3.do_undo(false);
    assert!(dv::find(&app3.wb.sheet(0).dv, 12, 14).is_none());
    // Multi-row blank Ctrl+D on O12:O15.
    app3.sel = (11, 14);
    app3.sel_end = (14, 14);
    app3.fill_cmd(true);
    for r in 12..=14 {
        assert!(dv::find(&app3.wb.sheet(0).dv, r, 14).is_some_and(|d| d.same_rule(&list_rule)));
    }
    // Single-col Ctrl+R on P12:P15 copies O12:O15.
    app3.sel = (11, 15);
    app3.sel_end = (14, 15);
    app3.fill_cmd(false);
    assert!(dv::find(&app3.wb.sheet(0).dv, 14, 15).is_some_and(|d| d.same_rule(&list_rule)));
    // Multi-col blank Ctrl+R on O12:R12.
    app3.sel = (11, 14);
    app3.sel_end = (11, 17);
    app3.fill_cmd(false);
    assert!(dv::find(&app3.wb.sheet(0).dv, 11, 17).is_some_and(|d| d.same_rule(&list_rule)));
    // fill_up & fill_left on blank cells.
    app3.sel = (9, 14);
    app3.sel_end = (11, 14);
    app3.fill_up();
    assert!(dv::find(&app3.wb.sheet(0).dv, 9, 14).is_some_and(|d| d.same_rule(&list_rule)));
    app3.sel = (11, 12);
    app3.sel_end = (11, 14);
    app3.fill_left();
    assert!(dv::find(&app3.wb.sheet(0).dv, 11, 12).is_some_and(|d| d.same_rule(&list_rule)));
    // fill_down directly.
    app3.sel = (11, 12);
    app3.sel_end = (13, 12);
    app3.fill_down();
    assert!(dv::find(&app3.wb.sheet(0).dv, 13, 12).is_some_and(|d| d.same_rule(&list_rule)));
    // CoW batch Ctrl+D on 20,000 blank rows (O12:O20011).
    app3.sel = (11, 14);
    app3.sel_end = (20_011, 14);
    app3.fill_cmd(true);
    assert!(dv::find(&app3.wb.sheet(0).dv, 20_011, 14).is_some_and(|d| d.same_rule(&list_rule)));
    app3.do_undo(false);
    assert!(dv::find(&app3.wb.sheet(0).dv, 20_011, 14).is_none());
}

#[test]
fn data_validation_copies_via_whole_column_paste_ribbon_variants_and_drag_move() {
    use crate::wps_menus::PasteMode;
    use sheetcore::dv::{self, DataValidation, DvKind};
    let env = TestEnv::new("dv-whole-col-ribbon-move");
    let ctx = egui::Context::default();
    // Start from a native BIFF8 .xls workbook (matching the reported .xls workflow).
    let xls_path = env.path("source.xls");
    let mut seed_wb = sheetcore::Workbook::new_blank();
    seed_wb.sheet_mut(0).set(11, 10, sheetcore::Cell { value: Value::Text("普通常规1".into()), formula: None });
    sheetcore::xlsx::save_atomic(&xls_path, &seed_wb).unwrap();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb = sheetcore::xlsx::load(&xls_path).unwrap();
    let list_rule = DataValidation {
        ranges: vec![(11, 14, 11, 14)],
        kind: DvKind::List,
        f1: r#""普通常规,普通常规1""#.into(),
        ..Default::default()
    };
    assert!(app.replace_validation_rule((11, 14, 11, 14), Some(list_rule.clone())));
    app.wb.sheet_mut(0).hidden_rows.insert(15); // AutoFilter hides row 16 (index 15).

    // Copy O12 and Ctrl+V onto O13:O1048576 (Ctrl+Shift+Down on an empty column > 500k rows!).
    app.sel = (11, 14);
    app.sel_end = (11, 14);
    app.clip_copy(false, &ctx);
    app.sel = (12, 14);
    app.sel_end = (1_048_575, 14);
    app.clip_paste(false, None);
    assert!(dv::find(&app.wb.sheet(0).dv, 12, 14).is_some_and(|d| d.same_rule(&list_rule)));
    assert!(dv::find(&app.wb.sheet(0).dv, 15, 14).is_none(), "filtered hidden row must be skipped");
    assert!(dv::find(&app.wb.sheet(0).dv, 1_048_575, 14).is_some_and(|d| d.same_rule(&list_rule)));
    app.do_undo(false);
    assert!(dv::find(&app.wb.sheet(0).dv, 12, 14).is_none());
    assert!(dv::find(&app.wb.sheet(0).dv, 1_048_575, 14).is_none());

    // Paste Special -> Validation (ps_kind = 9) onto whole column P:P (1,048,576 rows).
    app.sel = (0, 15);
    app.sel_end = (1_048_575, 15);
    app.dialogs.cell_sheet.ps_kind = 9;
    app.dialogs.cell_sheet.ps_op = 0;
    app.dialogs.cell_sheet.ps_skip_blanks = false;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.paste_special_apply_text(&ctx, None);
    assert!(dv::find(&app.wb.sheet(0).dv, 0, 15).is_some_and(|d| d.same_rule(&list_rule)));
    assert!(dv::find(&app.wb.sheet(0).dv, 15, 15).is_none(), "filtered hidden row must be skipped");
    assert!(dv::find(&app.wb.sheet(0).dv, 1_048_575, 15).is_some_and(|d| d.same_rule(&list_rule)));
    app.do_undo(false);
    assert!(dv::find(&app.wb.sheet(0).dv, 0, 15).is_none());

    // Ribbon Paste Variants (NoBorders / ColWidths) tile onto multi-cell selection.
    app.sel = (12, 16);
    app.sel_end = (14, 16);
    app.apply_wps_paste_variant_rich(PasteMode::NoBorders, app.clipboard.clip_stamp.clone(), None);
    for r in 12..=14 {
        assert!(dv::find(&app.wb.sheet(0).dv, r, 16).is_some_and(|d| d.same_rule(&list_rule)), "row {r}");
    }
    app.do_undo(false);
    assert!(dv::find(&app.wb.sheet(0).dv, 14, 16).is_none());

    // Border drag-move moves DV from source to destination and undoes/redoes atomically.
    app.sel = (11, 14);
    app.sel_end = (11, 14);
    assert!(app.move_selection_with_history(2, 1, true), "{}", app.status); // O12 -> P14
    assert!(dv::find(&app.wb.sheet(0).dv, 11, 14).is_none());
    assert!(dv::find(&app.wb.sheet(0).dv, 13, 15).is_some_and(|d| d.same_rule(&list_rule)));
    app.do_undo(false);
    assert!(dv::find(&app.wb.sheet(0).dv, 11, 14).is_some_and(|d| d.same_rule(&list_rule)));
    assert!(dv::find(&app.wb.sheet(0).dv, 13, 15).is_none());
    app.do_undo(true);
    assert!(dv::find(&app.wb.sheet(0).dv, 11, 14).is_none());
    assert!(dv::find(&app.wb.sheet(0).dv, 13, 15).is_some_and(|d| d.same_rule(&list_rule)));
}

#[test]
fn large_tiled_paste_handles_merges_formula_shift_filtered_cf_rich_and_multirow_limit() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    use sheetcore::dv::{self, DataValidation, DvKind};
    use sheetcore::richtext::RichRun;
    use sheetcore::style::CellStyle;
    let _env = TestEnv::new("large-tiled-paste-fixes");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let list_rule = DataValidation {
        ranges: vec![(11, 14, 11, 14)],
        kind: DvKind::List,
        f1: r#""A,B""#.into(),
        ..Default::default()
    };
    app.wb.sheet_mut(0).dv.push(list_rule.clone());

    // 1) Partial destination merge O15:P15 must block >500k paste onto O:O.
    app.wb.sheet_mut(0).merges.push((14, 14, 14, 15));
    app.sel = (11, 14);
    app.sel_end = (11, 14);
    app.clip_copy(false, &ctx);
    app.sel = (0, 14);
    app.sel_end = (1_048_575, 14);
    app.clip_paste(false, None);
    assert!(app.status.contains("合并单元格"), "{}", app.status);
    assert!(dv::find(&app.wb.sheet(0).dv, 0, 14).is_none());

    // 2) Contained destination merge O15:O16 is cleanly unmerged and restored on undo.
    app.wb.sheet_mut(0).merges.clear();
    app.wb.sheet_mut(0).merges.push((14, 14, 15, 14));
    app.wb.sheet_mut(0).set(13, 14, Cell { value: Value::Text("rich".into()), formula: None });
    app.wb.sheet_mut(0).rich.insert((13, 14), vec![RichRun { bold: true, ..RichRun::plain("rich") }]);
    app.sel = (12, 14);
    app.sel_end = (1_048_575, 14);
    app.clip_paste(false, None);
    assert!(app.wb.sheet(0).merges.is_empty(), "contained merge should be unmerged");
    assert!(!app.wb.sheet(0).rich.contains_key(&(13, 14)), "stale rich runs must be cleared");
    assert!(dv::find(&app.wb.sheet(0).dv, 14, 14).is_some_and(|d| d.same_rule(&list_rule)));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).merges, vec![(14, 14, 15, 14)]);
    assert!(app.wb.sheet(0).rich.contains_key(&(13, 14)));
    assert!(dv::find(&app.wb.sheet(0).dv, 14, 14).is_none());

    // 3) Filtered multi-interval CF paste lands in ONE CfBlock covering all visible bands.
    let mut app_cf = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app_cf.wb.sheet_mut(0);
        sh.cf.dxfs.push(Dxf { bold: true, ..Default::default() });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(11, 14, 11, 14)],
            rules: vec![CfRule {
                kind: CfKind::Dup { unique: false, dxf: 0 },
                stop: false,
                priority: 1,
            }],
        });
        sh.hidden_rows.insert(15);
        sh.hidden_rows.insert(20);
    }
    app_cf.sel = (11, 14);
    app_cf.sel_end = (11, 14);
    app_cf.clip_copy(false, &ctx);
    app_cf.sel = (12, 14);
    app_cf.sel_end = (1_048_575, 14);
    app_cf.clip_paste(false, None);
    let pasted_cf = app_cf.wb.sheet(0).cf.blocks.last().expect("pasted CF block");
    assert_eq!(app_cf.wb.sheet(0).cf.blocks.len(), 2, "all visible bands must share one CfBlock");
    assert_eq!(
        pasted_cf.ranges,
        vec![(12, 14, 14, 14), (16, 14, 19, 14), (21, 14, 1_048_575, 14)]
    );

    // 4) Formula >500k paste translates once from source (no intermediate #REF! underflow/overflow).
    let mut app_f = SheetApp::new_with_context(&ctx, None);
    app_f.wb.sheet_mut(0).set(11, 14, formula("=A5"));
    app_f.sel = (11, 14);
    app_f.sel_end = (11, 14);
    app_f.clip_copy(false, &ctx);
    app_f.sel = (0, 14);
    app_f.sel_end = (500_000, 14);
    app_f.clip_paste(false, None);
    assert_eq!(app_f.wb.sheet(0).formula_of(7, 14), Some("=A1"));
    assert_eq!(app_f.wb.sheet(0).formula_of(11, 14), Some("=A5"));
    assert_eq!(app_f.wb.sheet(0).formula_of(12, 14), Some("=A6"));

    app_f.wb.sheet_mut(0).set(11, 15, formula("=A1048560"));
    app_f.sel = (11, 15);
    app_f.sel_end = (11, 15);
    app_f.clip_copy(false, &ctx);
    // Bottom-up selection: anchor at row 500,012 would overflow =A1048560 if pre-translated!
    app_f.sel = (500_012, 15);
    app_f.sel_end = (12, 15);
    app_f.clip_paste(false, None);
    assert_eq!(app_f.wb.sheet(0).formula_of(12, 15), Some("=A1048561"));

    // 5) Multi-row (>1 row) >500k tiled paste reports explicit error instead of silent 2x1 fallback.
    let mut app_m = SheetApp::new_with_context(&ctx, None);
    app_m.wb.sheet_mut(0).set(11, 14, number(1.0));
    app_m.wb.sheet_mut(0).set(12, 14, number(2.0));
    app_m.sel = (11, 14);
    app_m.sel_end = (12, 14);
    app_m.clip_copy(false, &ctx);
    app_m.sel = (0, 15);
    app_m.sel_end = (1_048_575, 15);
    app_m.clip_paste(false, None);
    assert!(app_m.status.contains("粘贴内容过大"), "{}", app_m.status);
    assert_eq!(app_m.wb.sheet(0).value(0, 15), Value::Empty);

    // 6) In-room >500k blank paste rejects mismatched col_styles cleanly and skips dirty on no-op.
    let mut app_r = SheetApp::new_with_context(&ctx, None);
    let bold_sid = app_r.wb.styles.intern(CellStyle { bold: true, ..Default::default() });
    app_r.wb.sheet_mut(0).set_col_style(15, bold_sid);
    app_r.sel = (11, 14);
    app_r.sel_end = (11, 14);
    app_r.clip_copy(false, &ctx);
    app_r.doc.collab.room_lost = true;
    app_r.wb.dirty = false;
    app_r.sel = (0, 15);
    app_r.sel_end = (1_048_575, 15);
    app_r.clip_paste(false, None);
    assert!(app_r.status.contains("20 万"), "{}", app_r.status);
    assert!(app_r.wb.sheet(0).styles.is_empty(), "must not materialize 1M explicit overrides");
    // Pure in-room no-op on empty default-styled column Q:Q must not mark wb dirty.
    app_r.wb.dirty = false;
    app_r.sel = (0, 16);
    app_r.sel_end = (1_048_575, 16);
    app_r.clip_paste(false, None);
    assert!(!app_r.wb.dirty, "in-room no-op should not dirty workbook");
}

#[test]
fn dv_paste_coalesces_fixed_rules_and_preserves_overlap_precedence() {
    use sheetcore::dv::{self, DataValidation, DvKind};
    let _env = TestEnv::new("dv-paste-coalesce");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let list_rule = DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: DvKind::List,
        f1: r#""A,B""#.into(),
        ..Default::default()
    };
    app.wb.sheet_mut(0).dv.push(list_rule.clone());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_copy(false, &ctx);

    // 20 non-contiguous single-cell pastes coalesce into a single rule.
    for k in 1..=20u32 {
        app.sel = (k * 2, 0);
        app.sel_end = app.sel;
        app.clip_paste(false, None);
    }
    assert_eq!(app.wb.sheet(0).dv.len(), 1, "fixed DV pastes should coalesce");
    assert_eq!(app.wb.sheet(0).dv[0].ranges.len(), 21);

    // Contiguous single-cell pastes merge into one compact rectangle.
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    app2.wb.sheet_mut(0).dv.push(list_rule.clone());
    app2.sel = (0, 0);
    app2.sel_end = (0, 0);
    app2.clip_copy(false, &ctx);
    for r in 1..=5u32 {
        app2.sel = (r, 0);
        app2.sel_end = app2.sel;
        app2.clip_paste(false, None);
    }
    assert_eq!(app2.wb.sheet(0).dv.len(), 1);
    assert_eq!(app2.wb.sheet(0).dv[0].ranges, vec![(0, 0, 5, 0)]);

    // Overlapping imported rules keep first-match precedence after copy-paste and cut-paste
    // even when an earlier rule in `sh.dv` matches the lower-precedence rule.
    let mut app3 = SheetApp::new_with_context(&ctx, None);
    let first_rule = DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: DvKind::List,
        f1: r#""FIRST""#.into(),
        ..Default::default()
    };
    let second_rule = DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: DvKind::List,
        f1: r#""SECOND""#.into(),
        ..Default::default()
    };
    app3.wb.sheet_mut(0).dv = vec![
        DataValidation { ranges: vec![(5, 0, 5, 0)], ..second_rule.clone() },
        DataValidation { ranges: vec![(0, 0, 0, 0)], ..first_rule.clone() },
        DataValidation { ranges: vec![(0, 0, 0, 0)], ..second_rule.clone() },
    ];
    app3.sel = (0, 0);
    app3.sel_end = (0, 0);
    app3.clip_copy(true, &ctx);
    app3.sel = (0, 1);
    app3.sel_end = (0, 1);
    app3.clip_paste(false, None);
    assert_eq!(
        dv::find(&app3.wb.sheet(0).dv, 0, 1).unwrap().f1,
        r#""FIRST""#,
        "coalescing must not move a lower-precedence overlapping rule ahead of a higher-precedence one"
    );

    // Unquoted literal lists with parens/cell-like tokens (e.g. `型号(A1),型号(B2)`) must NOT be
    // ref-translated on copy/paste or drag-fill, and MUST coalesce as fixed rules.
    let mut app4 = SheetApp::new_with_context(&ctx, None);
    let paren_list = DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: DvKind::List,
        f1: "型号(A1),型号(B2)".into(),
        ..Default::default()
    };
    app4.wb.sheet_mut(0).dv.push(paren_list.clone());
    app4.sel = (0, 0);
    app4.sel_end = (0, 0);
    app4.clip_copy(false, &ctx);
    app4.sel = (2, 1);
    app4.sel_end = (2, 1);
    app4.clip_paste(false, None);
    app4.sel = (2, 1);
    app4.sel_end = (2, 1);
    assert!(app4.smart_fill_to_mode_checked(4, true, crate::fill_seq::FillMode::CopyCells, false));
    assert_eq!(
        app4.wb.sheet(0).dv.len(),
        1,
        "unquoted literal list with parens should coalesce into 1 rule"
    );
    for (r, c) in [(0, 0), (2, 1), (3, 1), (4, 1)] {
        assert_eq!(
            dv::find(&app4.wb.sheet(0).dv, r, c).unwrap().f1,
            "型号(A1),型号(B2)",
            "literal list must not be ref-translated at ({r}, {c})"
        );
    }
}

#[test]
fn paste_special_wps_variant_and_clear_dv_edge_guards() {
    use crate::wps_menus::PasteMode;
    use sheetcore::dv::{DataValidation, DvKind};
    use sheetcore::style::CellStyle;
    let _env = TestEnv::new("paste-special-wps-guards");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let list_rule = DataValidation {
        ranges: vec![(0, 0, 1, 0)],
        kind: DvKind::List,
        f1: r#""X,Y""#.into(),
        ..Default::default()
    };
    app.wb.sheet_mut(0).dv.push(list_rule);
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    app.wb.sheet_mut(0).set(1, 0, number(2.0));

    // 1) Paste Special ps_kind == 9 with 2x1 source on whole column O:O reports error (no 2x1 fallback).
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clip_copy(false, &ctx);
    app.sel = (0, 14);
    app.sel_end = (1_048_575, 14);
    app.dialogs.cell_sheet.ps_kind = 9;
    app.paste_special_apply_text(&ctx, None);
    assert!(app.status.contains("选择性粘贴范围过大"), "{}", app.status);
    assert!(sheetcore::dv::find(&app.wb.sheet(0).dv, 0, 14).is_none());

    // 2) Paste Special ps_kind == 0 and 4 with 1x1 source on O:O reports error (no 1x1 fallback).
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_copy(false, &ctx);
    for kind in [0u8, 4] {
        app.sel = (0, 14);
        app.sel_end = (1_048_575, 14);
        app.dialogs.cell_sheet.ps_kind = kind;
        app.paste_special_apply_text(&ctx, None);
        assert!(app.status.contains("选择性粘贴范围过大"), "kind={kind}: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 14), Value::Empty);
    }

    // 3) WPS paste variant on all-filter-hidden selection does not spill onto unselected row below.
    app.wb.sheet_mut(0).hidden_rows.insert(5);
    app.wb.sheet_mut(0).hidden_rows.insert(6);
    app.sel = (5, 2);
    app.sel_end = (6, 2);
    app.apply_wps_paste_variant_rich(PasteMode::NoBorders, app.clipboard.clip_stamp.clone(), None);
    assert!(app.status.contains("没有可粘贴的可见单元格"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(7, 2), Value::Empty);

    // 4) WPS paste variant on >200k selection emits error instead of 1x1 fallback.
    app.sel = (0, 15);
    app.sel_end = (1_048_575, 15);
    app.apply_wps_paste_variant_rich(PasteMode::NoBorders, app.clipboard.clip_stamp.clone(), None);
    assert!(app.status.contains("20 万"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 15), Value::Empty);

    // 5) Protected sheet: ps_kind == 9 on unlocked cells with no DV & clear_dv_in_sel both preserve protection hint.
    let unlocked = app.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
    app.wb.sheet_mut(0).set_style(10, 10, unlocked);
    app.wb.sheet_mut(0).set_style(10, 11, unlocked);
    app.sel = (10, 10);
    app.sel_end = (10, 10);
    app.clip_copy(false, &ctx);
    app.wb.sheet_mut(0).protection = Some(Default::default());
    app.sel = (10, 11);
    app.sel_end = (10, 11);
    app.dialogs.cell_sheet.ps_kind = 9;
    app.paste_special_apply_text(&ctx, None);
    assert!(app.status.contains("受保护") && app.status.contains("仅粘贴值"), "{}", app.status);
    app.clear_dv_in_sel();
    assert!(
        app.status.contains("受保护") && !app.status.contains("仅粘贴值"),
        "clear_dv_in_sel should show neutral protection message: {}",
        app.status
    );

    // 6) fill_up / fill_left CoW batch on blank no-op does not dirty workbook.
    let mut app_noop = SheetApp::new_with_context(&ctx, None);
    app_noop.wb.dirty = false;
    app_noop.sel = (0, 0);
    app_noop.sel_end = (25_000, 0);
    app_noop.fill_up();
    assert!(!app_noop.wb.dirty, "no-op CoW fill_up should not dirty workbook");
    app_noop.sel = (0, 0);
    app_noop.sel_end = (15_000, 2);
    app_noop.fill_left();
    assert!(!app_noop.wb.dirty, "no-op CoW fill_left should not dirty workbook");
}

#[test]
fn reject_duplicates_carves_existing_fill_reapply_guards_dv_and_badge_modes() {
    use crate::fill_seq::FillMode;
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    use sheetcore::dv::{self, DataValidation, DvKind};
    use sheetcore::style::CellStyle;
    let _env = TestEnv::new("reject-dup-fill-badge-dv");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 1) reject_duplicates carves existing DV so it is never shadowed.
    app.wb.sheet_mut(0).dv.push(DataValidation {
        ranges: vec![(0, 0, 5, 0)],
        kind: DvKind::List,
        f1: r#""A,B""#.into(),
        ..Default::default()
    });
    app.sel = (1, 0);
    app.sel_end = (3, 0);
    app.reject_duplicates();
    let r2 = dv::find(&app.wb.sheet(0).dv, 1, 0).expect("duplicate rule active");
    assert_eq!(r2.kind, DvKind::Custom);
    assert!(r2.f1.contains("COUNTIF"), "{}", r2.f1);
    assert_eq!(dv::find(&app.wb.sheet(0).dv, 0, 0).unwrap().kind, DvKind::List);
    assert_eq!(dv::find(&app.wb.sheet(0).dv, 4, 0).unwrap().kind, DvKind::List);

    // 2) smart_fill_to_mode_checked returns bool; reapply_last_fill refuses wiping newly added target DV.
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    app2.wb.sheet_mut(0).set(0, 0, number(1.0));
    app2.sel = (0, 0);
    app2.sel_end = (0, 0);
    assert!(app2.smart_fill_to_mode_checked(2, true, FillMode::CopyCells, true));
    let added = DataValidation {
        ranges: vec![(1, 0, 2, 0)],
        kind: DvKind::List,
        f1: r#""NEW""#.into(),
        ..Default::default()
    };
    app2.wb.sheet_mut(0).dv.push(added.clone());
    app2.reapply_last_fill(FillMode::ValuesOnly);
    assert!(app2.status.contains("目标数据验证已更改"), "{}", app2.status);
    assert!(dv::find(&app2.wb.sheet(0).dv, 1, 0).is_some_and(|d| d.same_rule(&added)));

    // Protected sheet returns false from smart_fill_to_mode_checked.
    app2.wb.sheet_mut(0).protection = Some(Default::default());
    app2.sel = (0, 0);
    app2.sel_end = (0, 0);
    assert!(!app2.smart_fill_to_mode_checked(2, true, FillMode::CopyCells, false));

    // 3) reapply_last_paste: mode 4 updates sel_end; mode 9 ("仅数据验证") restores cells/styles/CF and keeps only DV.
    let mut app3 = SheetApp::new_with_context(&ctx, None);
    let src_sid = app3.wb.styles.intern(CellStyle { bold: true, ..Default::default() });
    let dst_sid = app3.wb.styles.intern(CellStyle { italic: true, ..Default::default() });
    {
        let sh = app3.wb.sheet_mut(0);
        sh.set(0, 0, number(10.0));
        sh.set(0, 1, number(20.0));
        sh.set(0, 2, number(30.0));
        for c in 0..=2 {
            sh.set_style(0, c, src_sid);
        }
        sh.dv.push(DataValidation {
            ranges: vec![(0, 0, 0, 2)],
            kind: DvKind::List,
            f1: r#""10,20,30""#.into(),
            ..Default::default()
        });
        sh.cf.dxfs.push(Dxf { bold: true, ..Default::default() });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 0, 2)],
            rules: vec![CfRule {
                kind: CfKind::Dup { unique: false, dxf: 0 },
                stop: false,
                priority: 1,
            }],
        });
        sh.set(5, 0, number(99.0));
        sh.set_style(5, 0, dst_sid);
    }
    app3.sel = (0, 0);
    app3.sel_end = (0, 2);
    app3.clip_copy(false, &ctx);
    app3.sel = (5, 0);
    app3.sel_end = (5, 0);
    app3.clip_paste(false, app3.clipboard.clip_stamp.clone());
    assert_eq!(app3.wb.sheet(0).value(5, 0), Value::Number(10.0));
    assert_eq!(app3.wb.sheet(0).style_of(5, 0), src_sid);

    // Switch to Transpose (mode 4) -> sel_end updates to (7, 0).
    app3.reapply_last_paste(4);
    assert_eq!(app3.sel_end, (7, 0));
    assert_eq!(app3.wb.sheet(0).value(7, 0), Value::Number(30.0));

    // Switch to Validation Only (mode 9) -> restores original values/styles/CF and applies ONLY source DV.
    app3.reapply_last_paste(9);
    assert_eq!(app3.sel_end, (5, 2));
    assert_eq!(app3.wb.sheet(0).value(5, 0), Value::Number(99.0));
    assert_eq!(app3.wb.sheet(0).style_of(5, 0), dst_sid);
    assert_eq!(app3.wb.sheet(0).value(5, 1), Value::Empty);
    assert_eq!(app3.wb.sheet(0).value(7, 0), Value::Empty);
    assert_eq!(app3.wb.sheet(0).cf.blocks.len(), 1, "CF from mode 0/4 must be restored");
    for c in 0..=2 {
        assert_eq!(dv::find(&app3.wb.sheet(0).dv, 5, c).unwrap().f1, r#""10,20,30""#);
    }
    app3.do_undo(false);
    assert_eq!(app3.wb.sheet(0).value(7, 0), Value::Number(30.0));
    app3.do_undo(true);
    assert_eq!(app3.wb.sheet(0).value(5, 0), Value::Number(99.0));
    assert_eq!(dv::find(&app3.wb.sheet(0).dv, 5, 2).unwrap().f1, r#""10,20,30""#);
}

#[test]
fn cross_tab_eager_clip_falls_back_and_table_growth_extends_dv() {
    use sheetcore::dv::{self, DataValidation, DvKind};
    use sheetcore::style::CellStyle;
    let _env = TestEnv::new("cross-tab-and-table-dv");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 1) Cross-tab non-deferred Clip must not reuse Workbook A's raw StyleId in Workbook B.
    let custom_sid = app.wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([255, 230, 150]),
        ..Default::default()
    });
    app.wb.sheet_mut(0).set(0, 0, number(42.0));
    app.wb.sheet_mut(0).set_style(0, 0, custom_sid);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_copy(false, &ctx);
    let stamp = app.clipboard.clip_stamp.clone();
    assert!(app.internal_clip_for(stamp.as_deref(), false).is_some());

    // Simulate switching to another workbook tab (different doc_uid, fresh styles table).
    app.doc_uid = app.doc_uid.wrapping_add(1);
    app.wb = sheetcore::Workbook::new_blank();
    assert!(
        app.internal_clip_for(stamp.as_deref(), false).is_none(),
        "cross-tab eager clip must not be reused directly"
    );
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.clip_paste(false, stamp);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(42.0));
    assert_eq!(app.wb.sheet(0).style_of(1, 1), 0, "must not leak raw StyleId from Tab A");

    // 2) Typing in row r2 + 1 expands Table and extends row r2's DV onto r2 + 1 atomically with undo.
    let mut app_t = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app_t.wb.sheet_mut(0);
        sh.tables.push(sheetcore::table::Table {
            name: "Orders".into(),
            display: "Orders".into(),
            range: (0, 0, 2, 1),
            columns: vec!["品名".into(), "类别".into()],
            header_row: true,
            totals_row: false,
            ..Default::default()
        });
        sh.dv.push(DataValidation {
            ranges: vec![(1, 1, 2, 1)],
            kind: DvKind::List,
            f1: r#""普通常规,普通常规1""#.into(),
            ..Default::default()
        });
    }
    app_t.sel = (3, 0);
    app_t.sel_end = (3, 0);
    app_t.begin_edit(Some("新订单".into()));
    assert!(app_t.commit_edit(None));
    assert_eq!(app_t.wb.sheet(0).tables[0].range, (0, 0, 3, 1));
    assert_eq!(
        dv::find(&app_t.wb.sheet(0).dv, 3, 1).expect("row r2+1 inherits table DV").f1,
        r#""普通常规,普通常规1""#
    );
    app_t.do_undo(false);
    assert_eq!(app_t.wb.sheet(0).tables[0].range, (0, 0, 2, 1));
    assert!(dv::find(&app_t.wb.sheet(0).dv, 3, 1).is_none());
    app_t.do_undo(true);
    assert_eq!(app_t.wb.sheet(0).tables[0].range, (0, 0, 3, 1));
    assert_eq!(
        dv::find(&app_t.wb.sheet(0).dv, 3, 1).expect("redo restores table DV").f1,
        r#""普通常规,普通常规1""#
    );

    // 3) TableGrowth::plan_with_dv(..., false) (used in legacy collab rooms) expands table without touching DV.
    let mut legacy_sh = Sheet::new("Legacy");
    legacy_sh.tables.push(sheetcore::table::Table {
        name: "Orders".into(),
        display: "Orders".into(),
        range: (0, 0, 2, 1),
        columns: vec!["品名".into(), "类别".into()],
        header_row: true,
        totals_row: false,
        ..Default::default()
    });
    legacy_sh.dv.push(DataValidation {
        ranges: vec![(1, 1, 2, 1)],
        kind: DvKind::List,
        f1: r#""A,B""#.into(),
        ..Default::default()
    });
    legacy_sh.dv_dirty = false;
    let entered = Cell { value: Value::Text("行4".into()), formula: None };
    let growth = crate::table_growth::TableGrowth::plan_with_dv(&legacy_sh, 3, 0, &entered, false)
        .expect("legacy room table expansion should still plan");
    growth.apply(&mut legacy_sh);
    assert_eq!(legacy_sh.tables[0].range, (0, 0, 3, 1));
    assert!(dv::find(&legacy_sh.dv, 3, 1).is_none(), "legacy room must not mutate DV");
    assert!(!legacy_sh.dv_dirty);
}

#[test]
fn cross_tab_deferred_clip_remaps_styles_and_badge_hides_unrelated_dv() {
    use crate::wps_menus::PasteMode;
    use sheetcore::dv::{self, DataValidation, DvKind};
    use sheetcore::style::CellStyle;
    let _env = TestEnv::new("cross-tab-deferred-and-badge-dv");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // Build Tab A with a distinctive style at sid=2 and a 40x30 (1200-cell) deferred clip (1025..=4096).
    let _filler_a = app.wb.styles.intern(CellStyle { underline: true, ..Default::default() });
    let src_sid = app.wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([200, 220, 255]),
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(77.0));
        sh.set_style(0, 0, src_sid);
        sh.dv.push(DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: DvKind::List,
            f1: r#""甲,乙""#.into(),
            ..Default::default()
        });
    }
    app.sel = (0, 0);
    app.sel_end = (39, 29);
    app.clip_copy(false, &ctx);
    let stamp = app.clipboard.clip_stamp.clone();
    assert!(app.clipboard.clip.as_ref().is_some_and(|c| c.deferred.is_some()));

    // Switch to Tab B whose style table has a completely different style at the same raw StyleId.
    app.doc_uid = app.doc_uid.wrapping_add(1);
    app.wb = sheetcore::Workbook::new_blank();
    let _filler_b = app.wb.styles.intern(CellStyle { strikethrough: true, ..Default::default() });
    let decoy_b = app.wb.styles.intern(CellStyle {
        italic: true,
        fill: Some([255, 180, 180]),
        ..Default::default()
    });
    assert_eq!(decoy_b, src_sid);

    // 1) Ctrl+V routes 1025..=4096 cross-doc deferred clip through sparse remap (not raw StyleId).
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(false, stamp.clone());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(77.0));
    let pasted_st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
    assert!(pasted_st.bold && !pasted_st.italic && pasted_st.fill == Some([200, 220, 255]));
    assert!(dv::find(&app.wb.sheet(0).dv, 0, 0).is_some());

    // 2) Paste Special remaps deferred Tab A styles into Tab B.
    app.sel = (50, 0);
    app.sel_end = (50, 0);
    app.dialogs.cell_sheet.ps_kind = 3; // Formats
    app.dialogs.cell_sheet.ps_op = 0;
    app.dialogs.cell_sheet.ps_skip_blanks = false;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.paste_special_apply_text(&ctx, stamp.clone());
    let ps_st = app.wb.styles.get(app.wb.sheet(0).style_of(50, 0));
    assert!(ps_st.bold && !ps_st.italic && ps_st.fill == Some([200, 220, 255]));

    // 3) Ribbon PasteMode remaps deferred Tab A styles into Tab B.
    app.sel = (100, 0);
    app.sel_end = (100, 0);
    app.apply_wps_paste_variant_rich(PasteMode::ValuesSourceFmt, stamp, None);
    let pm_st = app.wb.styles.get(app.wb.sheet(0).style_of(100, 0));
    assert!(pm_st.bold && !pm_st.italic && pm_st.fill == Some([200, 220, 255]));
    assert_eq!(app.wb.sheet(0).value(100, 0), Value::Number(77.0));

    // 4) Unrelated DV elsewhere on the sheet must NOT enable "仅数据验证" in paste badge / mode 9.
    let mut app_b = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app_b.wb.sheet_mut(0);
        sh.dv.push(DataValidation {
            ranges: vec![(11, 14, 11, 14)],
            kind: DvKind::List,
            f1: r#""A,B""#.into(),
            ..Default::default()
        });
        sh.set(0, 0, number(5.0));
        sh.set(0, 1, number(99.0));
    }
    app_b.sel = (0, 0);
    app_b.sel_end = (0, 0);
    app_b.clip_copy(false, &ctx);
    app_b.sel = (0, 1);
    app_b.sel_end = (0, 1);
    app_b.clip_paste(false, app_b.clipboard.clip_stamp.clone());
    assert!(
        !app_b
            .editor.last_paste
            .as_ref()
            .expect("badge present")
            .can_paste_validation_only(app_b.wb.sheet(0)),
        "unrelated DV on O12 must not expose Validation Only on A1->B1 paste"
    );
    app_b.reapply_last_paste(9);
    assert!(app_b.status.contains("不包含数据验证"), "{}", app_b.status);
    assert_eq!(app_b.wb.sheet(0).value(0, 1), Value::Number(5.0));

    // Copying O12 (which carries DV) onto B1 as Values DOES expose Validation Only.
    app_b.sel = (11, 14);
    app_b.sel_end = (11, 14);
    app_b.clip_copy(false, &ctx);
    app_b.sel = (0, 1);
    app_b.sel_end = (0, 1);
    app_b.clip_paste(true, app_b.clipboard.clip_stamp.clone());
    assert!(
        app_b
            .editor.last_paste
            .as_ref()
            .expect("badge present")
            .can_paste_validation_only(app_b.wb.sheet(0))
    );
}
