use crate::{SheetApp, test_env::TestEnv};
use eframe::egui;
use sheetcore::{
    Cell, Sheet, Value,
    charts::{Chart, Series},
};

#[test]
fn cross_book_rules_and_cells_share_price_source_for_one_or_many_areas() {
    use crate::test_env::FixtureSheets;
    use sheetcore::{cf::{CfBlock,CfRule,CfKind,Dxf},dv::{DataValidation,DvKind,DvOp,DvStyle}};
    let env=TestEnv::new("m3-rule-paste");
    env.sc("SC_AUTO_SHARE","0");
    let ctx=egui::Context::default();
    for many in [false,true] {
        crate::clear_test_clipboard();
        let mut app=SheetApp::new_with_context(&ctx,None);
        app.workspace.show_start=false; app.workspace.has_open_workbook=true;
        app.app.autosave=false; app.doc.collab.auto_share=false;
        app.wb.sheets.push(Sheet::new("Prices"));
        app.wb.fixture_sheet_mut(1).set(0,0,number(371.));
        let src=app.wb.fixture_sheet_mut(0);
        src.set(0,0,formula("=Prices!$A$1"));
        src.dv.push(DataValidation {
    ranges: vec![(0, 0, 0, 0)],
    kind: DvKind::Custom,
    op: DvOp::Between,
    f1: "=Prices!$A$1>100".into(),
    f2: String::new(),
    allow_blank: true,
    show_dropdown: true,
    multi_select: false,
    pill_style: false,
    option_colors: Vec::new(),
    cascade_clear: false,
    error_style: DvStyle::Stop,
    show_error: true,
    show_prompt: false,
    error_title: String::new(),
    error_msg: String::new(),
    prompt_title: String::new(),
    prompt_msg: String::new(),
});
        src.cf.dxfs.push(Dxf::default());
        src.cf.blocks.push(CfBlock { ranges:vec![(0,0,0,0)],pivot:false,rules:vec![CfRule {
            priority:1,stop:false,kind:CfKind::Expr { formula:"Prices!$A$1>100".into(),dxf:0 },
        }]});
        let from=env.path(&format!("source-{many}.xlsx"));
        sheetcore::formula::recalc_all_force(&mut app.wb);
        sheetcore::xlsx::save_atomic(&from,&app.wb).unwrap();
        app.wb.path=Some(from);
        app.sel=(0,0); app.sel_end=(1024,0);
        app.clip_copy(false,&ctx);
        let uid=app.doc_uid;
        app.open_new_tab_right_of(uid);
        app.wb.path=Some(env.path(&format!("dest-{many}.xlsx")));
        app.wb.sheets.push(Sheet::new("Prices"));
        app.wb.fixture_sheet_mut(1).set(0,0,number(17.));
        app.sel=(0,2); app.sel_end=(1024,2);
        if many { app.doc.view.extra_sel=vec![(0,4,1024,4)]; app.doc.view.bump_extra_sel_rev(); }
        app.clip_paste(false,None);
        let inspect=|book:&sheetcore::Workbook| {
            assert_eq!(book.links.len(),1);
            let sheet=book.sheet(0);
            for col in if many { vec![2,4] } else { vec![2] } {
                assert!(sheet.formula_of(0,col).unwrap().contains("[1]Prices"));
                let contains=|r:&(u32,u32,u32,u32)| r.0==0 && r.1<=col && col<=r.3;
                let dv=sheet.dv.iter().find(|dv| dv.ranges.iter().any(contains)).unwrap();
                assert!(dv.f1.contains("[1]Prices"),"{}",dv.f1);
                let cf=sheet.cf.blocks.iter().find(|b| b.ranges.iter().any(contains)).unwrap();
                let CfKind::Expr{formula,..}=&cf.rules[0].kind else {panic!("expression rule")};
                assert!(formula.contains("[1]Prices"),"{formula}");
            }
        };
        inspect(&app.wb);
        assert!(app.apply_undo_single(false));
        assert!(app.wb.sheet(0).dv.is_empty());
        assert!(app.apply_undo_single(true));
        inspect(&app.wb);
        let out=env.path(&format!("out-{many}.xlsx"));
        sheetcore::xlsx::save_atomic(&out,&app.wb).unwrap();
        inspect(&sheetcore::xlsx::load(&out).unwrap());
    }
}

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
fn multi_area_copy_compacts_merge_rows_and_columns_and_replays() {
    let env = TestEnv::new("multi-area-merge");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();
    // Four blocks with gaps on both axes, plus an unrelated merge in the gap.
    let sh = app.wb.sheet_mut(0);
    for (r, c) in [(1, 1), (1, 5), (6, 1), (6, 5)] {
        sh.merge_range(r, c, r + 1, c + 1);
        sh.set(r, c, number((r * 10 + c) as f64));
    }
    sh.merge_range(3, 3, 4, 4);
    sh.merge_range(10, 9, 13, 9);
    app.doc.view.extra_sel = vec![(6, 1, 7, 2), (1, 5, 2, 6), (1, 1, 2, 2)];
    app.doc.view.bump_extra_sel_rev();
    app.sel = (6, 5);
    app.sel_end = app.sel;
    app.clip_copy(false, &ctx);
    let stamp = app.clipboard.clip_stamp.clone();
    assert_eq!(app.clipboard.clip.as_ref().unwrap().merges.len(), 4);
    app.doc.view.extra_sel.clear();
    app.doc.view.bump_extra_sel_rev();
    app.sel = (10, 9);
    app.sel_end = app.sel;
    app.clip_paste(false, stamp.clone());
    let check = |sh: &Sheet| {
        for (r, c, value) in [(10, 9, 11.), (10, 11, 15.), (12, 9, 61.), (12, 11, 65.)] {
            assert_eq!(sh.value(r, c), Value::Number(value));
            assert_eq!(sh.merge_at(r, c), Some((r, c, r + 1, c + 1)));
        }
        assert_eq!(sh.merge_at(3, 3), Some((3, 3, 4, 4)));
    };
    check(app.wb.sheet(0));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).merge_at(10, 9), Some((10, 9, 13, 9)));
    assert!(app.wb.sheet(0).value(10, 9).is_empty());
    assert!(app.apply_undo(true));
    check(app.wb.sheet(0));
    let path = env.path("multi-merge.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    check(sheetcore::xlsx::load(&path).unwrap().sheet(0));

    app.sel = (16, 9);
    app.sel_end = app.sel;
    app.clip_paste(true, stamp);
    assert_eq!(app.wb.sheet(0).value(16, 9), Value::Number(11.));
    assert!(app.wb.sheet(0).merge_at(16, 9).is_none());
}

#[test]
fn multi_area_copy_refuses_a_gap_inside_a_merge_before_replacing_clipboard() {
    let _env = TestEnv::new("multi-area-merge-gap");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();
    app.wb.sheet_mut(0).set(0, 0, number(42.));
    app.clip_copy(false, &ctx);
    let stamp = app.clipboard.clip_stamp.clone();
    let generation = app.clipboard.clip_generation;
    app.wb.sheet_mut(0).merge_range(1, 1, 3, 2);
    app.doc.view.extra_sel = vec![(1, 1, 1, 2)];
    app.doc.view.bump_extra_sel_rev();
    app.sel = (3, 1);
    app.sel_end = (3, 2);
    app.clip_copy(false, &ctx);
    assert!(app.status.contains("部分合并"), "{}", app.status);
    assert_eq!(app.clipboard.clip_stamp, stamp);
    assert_eq!(app.clipboard.clip_generation, generation);
    assert_eq!(app.clipboard.clip.as_ref().unwrap().rect, (0, 0, 0, 0));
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

fn protected_paste_fixture(ctx: &egui::Context, height: u32) -> (Box<SheetApp>, u16) {
    use sheetcore::style::CellStyle;
    crate::clear_test_clipboard();
    let mut app = SheetApp::new_with_context(ctx, None);
    let plain = app.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
    let bold = app.wb.styles.intern(CellStyle { locked: false, bold: true, ..Default::default() });
    let sh = app.wb.sheet_mut(0);
    sh.set_col_style(0, plain);
    sh.set_col_style(2, plain);
    sh.set(0, 0, number(11.0));
    sh.set(height - 1, 0, number(22.0));
    sh.set_style(height - 1, 0, bold);
    sh.set(0, 2, number(77.0));
    sh.set(height - 1, 2, number(88.0));
    // Keep the style change representable for whole-column undo as well.
    sh.set_style(height - 1, 2, plain);
    app.sel = (0, 0);
    app.sel_end = (height - 1, 0);
    app.clip_copy(false, ctx);
    app.sel = (0, 2);
    app.sel_end = app.sel;
    app.wb.sheet_mut(0).protection = Some(Default::default());
    app.wb.dirty = false;
    (app, plain)
}

fn assert_protected_paste_unchanged(app: &SheetApp, height: u32, plain: u16) {
    let sh = app.wb.sheet(0);
    assert_eq!(sh.value(0, 2), Value::Number(77.0), "{}", app.status);
    assert_eq!(sh.value(height - 1, 2), Value::Number(88.0));
    assert_eq!(sh.style_of(height - 1, 2), plain, "{}", app.status);
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(!app.wb.dirty);
    assert!(app.status.contains("受保护"), "{}", app.status);
}

#[test]
fn m5_audit_group_clear_checks_every_sheet_and_restores_sparse_rich_cells() {
    use sheetcore::richtext::RichRun;
    let _env = TestEnv::new("m5-audit-group-clear");
    let ctx = egui::Context::default();
    for last in [7, 20_000, 1_048_575] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(Sheet::new("Sheet2"));
        app.interaction.selected_sheets.extend([0, 1]);
        app.sel = (0, 0);
        app.sel_end = (last, 0);
        app.wb.sheet_mut(0).set(0, 0, number(1.0));
        let runs = vec![RichRun { bold: true, ..RichRun::plain("ab") }];
        let sh = app.wb.sheet_mut(1);
        sh.set(last, 0, Cell { value: Value::text("ab"), formula: None });
        sh.rich.insert((last, 0), runs.clone());
        sh.set(1, 0, number(9.0));
        sh.hidden_rows.insert(1);
        sh.protection = Some(Default::default());
        app.wb.dirty = false;
        let gen_before = app.doc_gen;
        app.clear_values();
        assert!(app.status.contains("受保护"), "{last} {}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(app.wb.sheet(1).rich.get(&(last, 0)), Some(&runs));
        assert_eq!(app.undo.depth(), (0, 0));
        assert_eq!(app.doc_gen, gen_before);
        assert!(!app.wb.dirty);
        app.wb.sheet_mut(1).protection = None;
        app.clear_values();
        assert_eq!(app.undo.depth(), (1, 0), "{last} {}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(1).value(last, 0), Value::Empty);
        assert_eq!(app.wb.sheet(1).value(1, 0), Value::Number(9.0));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(app.wb.sheet(1).value(last, 0), Value::text("ab"));
        assert_eq!(app.wb.sheet(1).rich.get(&(last, 0)), Some(&runs));
        app.do_undo(true);
        assert!(!app.wb.sheet(1).rich.contains_key(&(last, 0)));
    }
}

#[test]
fn m5_audit_external_paste_checks_old_rich_runs_and_undo() {
    use crate::office_clipboard::{OfficeBlock, OfficeCell};
    use sheetcore::richtext::RichRun;
    let _env = TestEnv::new("m5-audit-external-rich");
    let ctx = egui::Context::default();
    let xml = r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
        <Worksheet><Table><Row><Cell><Data ss:Type="String">xy</Data></Cell></Row>
        </Table></Worksheet></Workbook>"#;
    let sparse = sheetcore::clipboard_xmlss::parse_sparse_ext(xml, false).unwrap();
    let block = OfficeBlock {
        rows: vec![vec![OfficeCell { text: "xy".into(), ..Default::default() }]],
    };
    for path in ["html", "xml"] {
        let (mut app, _) = protected_paste_fixture(&ctx, 2);
        let runs = vec![RichRun { bold: true, ..RichRun::plain("ab") }];
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 2, Cell { value: Value::text("ab"), formula: None });
        sh.rich.insert((0, 2), runs.clone());
        let perform = |app: &mut SheetApp| {
            if path == "html" {
                assert!(app.paste_office_block(&block));
            } else {
                assert!(app.paste_sparse_xmlss_ext(&sparse, false));
            }
        };
        perform(&mut app);
        assert!(app.status.contains("受保护"), "{path} {}", app.status);
        assert_eq!(app.undo.depth(), (0, 0));
        assert_eq!(app.wb.sheet(0).rich.get(&(0, 2)), Some(&runs));
        assert!(!app.wb.dirty);
        app.wb.sheet_mut(0).protection = None;
        perform(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::text("xy"), "{path} {}", app.status);
        assert!(!app.wb.sheet(0).rich.contains_key(&(0, 2)));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::text("ab"));
        assert_eq!(app.wb.sheet(0).rich.get(&(0, 2)), Some(&runs));
    }
}

#[test]
fn m5_audit_wps_format_only_accepts_locked_anchor_without_unlocking_it() {
    use crate::wps_menus::PasteMode;
    use sheetcore::style::CellStyle;
    let _env = TestEnv::new("m5-audit-wps-format-locked-anchor");
    let ctx = egui::Context::default();
    let (mut app, _) = protected_paste_fixture(&ctx, 2);
    let locked = app.wb.styles.intern(CellStyle { locked: true, hidden: true, ..Default::default() });
    let sh = app.wb.sheet_mut(0);
    sh.set_style(0, 2, locked);
    sh.set(0, 2, formula("=42"));
    sh.protection.as_mut().unwrap().perms.format_cells = true;
    app.apply_wps_paste_variant_rich(PasteMode::Formats, app.clipboard.clip_stamp.clone(), None);
    let sh = app.wb.sheet(0);
    assert!(app.wb.styles.get(sh.style_of(1, 2)).bold, "{}", app.status);
    let anchor = app.wb.styles.get(sh.style_of(0, 2));
    assert!(anchor.locked && anchor.hidden);
    assert_eq!(sh.formula_of(0, 2), Some("=42"));
    assert_eq!(app.undo.depth(), (1, 0));
    app.apply_wps_paste_variant_rich(PasteMode::Values, app.clipboard.clip_stamp.clone(), None);
    assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=42"));
    assert_eq!(app.undo.depth(), (1, 0));
}

#[test]
fn m5_audit_wps_badge_restores_authored_input_instead_of_spill_cache() {
    use crate::wps_menus::PasteMode;
    use sheetcore::model::CellRef;
    let _env = TestEnv::new("m5-audit-wps-badge-spill");
    let ctx = egui::Context::default();
    for wps in [true, false] {
        crate::clear_test_clipboard();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).set(0, 0, formula("=SEQUENCE(3,1)"));
        app.wb.sheet_mut(0).set(0, 3, number(77.0));
        app.recalc_all_and_deps_adaptive();
        assert!(app.wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
        app.sel = (0, 3);
        app.sel_end = app.sel;
        app.clip_copy(false, &ctx);
        app.sel = (1, 0);
        app.sel_end = app.sel;
        let stamp = app.clipboard.clip_stamp.clone();
        if wps {
            app.apply_wps_paste_variant_rich(PasteMode::Values, stamp, None);
        } else {
            app.clip_paste(true, stamp);
        }
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(77.0));
        app.reapply_last_paste(3);
        assert!(app.wb.sheet(0).authored_input(1, 0).is_none(), "wps={wps} {}", app.status);
        app.recalc_all_and_deps_adaptive();
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(2.0));
        assert!(app.wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
    }
}

#[test]
fn m5_audit_smart_fill_and_options_ignore_spill_cache_as_input() {
    use crate::fill_seq::FillMode;
    use sheetcore::model::CellRef;
    let _env = TestEnv::new("m5-audit-smart-spill");
    let ctx = egui::Context::default();
    for vertical in [true, false] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        let tail = if vertical { (2, 0) } else { (0, 2) };
        let blank = if vertical { (3, 0) } else { (0, 3) };
        let f = if vertical { "=SEQUENCE(3,1)" } else { "=SEQUENCE(1,3)" };
        app.wb.sheet_mut(0).set(0, 0, formula(f));
        app.recalc_all_and_deps_adaptive();
        app.doc.calc.manual_calc = true;
        app.wb.calc_manual = true;
        app.sel = blank;
        app.sel_end = blank;
        app.smart_fill_to_mode(2, vertical, FillMode::CopyCells, true);
        assert!(app.editor.last_fill.is_some());
        app.reapply_last_fill(FillMode::FormatsOnly);
        assert_eq!(app.wb.sheet(0).value(tail.0, tail.1), Value::Number(3.0));
        assert!(app.wb.sheet(0).spilled.contains(&CellRef::new(tail.0, tail.1)));
        app.sel = tail;
        app.sel_end = tail;
        app.smart_fill_to_mode(3, vertical, FillMode::CopyCells, false);
        assert!(app.wb.sheet(0).authored_input(blank.0, blank.1).is_none());
        assert_eq!(app.undo.depth(), (0, 0));
    }
}

#[test]
fn m5_audit_wps_blank_value_paste_preserves_spill_without_history() {
    use crate::wps_menus::PasteMode;
    use sheetcore::model::CellRef;
    let _env = TestEnv::new("m5-audit-paste-empty-spill");
    crate::clear_test_clipboard();
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, formula("=SEQUENCE(3,1)"));
    sh.set(1, 1, number(5.0));
    sh.set(0, 4, number(5.0));
    app.recalc_all_and_deps_adaptive();
    app.doc.calc.manual_calc = true;
    app.wb.calc_manual = true;
    app.sel = (0, 3);
    app.sel_end = (0, 4);
    app.clip_copy(false, &ctx);
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.wb.dirty = false;
    let generation = app.doc_gen;
    app.apply_wps_paste_variant_rich(PasteMode::Values, app.clipboard.clip_stamp.clone(), None);
    assert!(app.editor.last_paste.is_some(), "{}", app.status);
    app.reapply_last_paste(3);
    app.reapply_last_paste(1);
    let sh = app.wb.sheet(0);
    assert!(sh.spilled.contains(&CellRef::new(1, 0)));
    assert_eq!(sh.value(1, 0), Value::Number(2.0));
    assert!(sh.authored_input(1, 0).is_none());
    assert_eq!(app.undo.depth(), (0, 0));
    assert_eq!(app.doc_gen, generation);
    assert!(!app.wb.dirty);
}

#[test]
fn m5_audit_wps_directional_fill_preserves_spill_tails() {
    use sheetcore::model::CellRef;
    let _env = TestEnv::new("m5-audit-directional-spills");
    let ctx = egui::Context::default();
    for up in [true, false] {
        // 2 × 8,193 selects the large CoW branch in either direction.
        for span in [0, 8192] {
            for tail_is_source in [false, true] {
                let mut app = SheetApp::new_with_context(&ctx, None);
                let (target, source) = ((2, 2), if up { (3, 2) } else { (2, 3) });
                let (r, c) = if tail_is_source { source } else { target };
                let sh = app.wb.sheet_mut(0);
                if up == tail_is_source {
                    sh.set(r, 0, formula("=SEQUENCE(1,3)"));
                } else {
                    sh.set(0, c, formula("=SEQUENCE(3,1)"));
                }
                if tail_is_source {
                    sh.set(target.0, target.1, number(99.0));
                }
                app.recalc_all_and_deps_adaptive();
                let tail = CellRef::new(r, c);
                assert!(app.wb.sheet(0).spilled.contains(&tail));
                app.doc.calc.manual_calc = true;
                app.wb.calc_manual = true;
                app.wb.dirty = false;
                let generation = app.doc_gen;
                app.sel = target;
                app.sel_end = if up { (3, 2 + span) } else { (2 + span, 3) };
                if up { app.fill_up(); } else { app.fill_left(); }
                let sh = app.wb.sheet(0);
                assert!(sh.spilled.contains(&tail), "up={up} span={span} source={tail_is_source}");
                assert_eq!(sh.value(r, c), Value::Number(3.0));
                assert!(sh.authored_input(r, c).is_none());
                if tail_is_source {
                    assert_eq!(sh.value(target.0, target.1), Value::Empty);
                    assert_eq!(app.undo.depth(), (1, 0));
                    app.do_undo(false);
                    assert_eq!(app.wb.sheet(0).value(target.0, target.1), Value::Number(99.0));
                    assert!(app.wb.sheet(0).spilled.contains(&tail));
                } else {
                    assert_eq!(app.undo.depth(), (0, 0));
                    assert_eq!(app.doc_gen, generation);
                    assert!(!app.wb.dirty);
                }
            }
        }
    }
}

#[test]
fn m5_audit_fill_checks_format_permission_before_any_writes() {
    use crate::fill_seq::FillMode;
    let _env = TestEnv::new("m5-audit-fill-permission");
    let ctx = egui::Context::default();
    for (path, height) in [("up", 2), ("up", 16_385), ("left", 2), ("left", 16_385), ("smart", 2)] {
        let (mut app, plain) = protected_paste_fixture(&ctx, height);
        let last = height - 1;
        let bold = app.wb.sheet(0).style_of(last, 0);
        app.sel = (0, 0);
        app.sel_end = (last, 0);
        match path {
            "up" => app.fill_up(),
            "left" => {
                app.wb.sheet_mut(0).set_col_style(1, plain);
                app.wb.sheet_mut(0).set_style(0, 2, bold);
                app.sel_end = (last, 2);
                app.fill_left();
            }
            _ => {
                app.sel = (last, 0);
                app.smart_fill_to_mode(0, true, FillMode::CopyCells, true);
            }
        }
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.0), "{path} {height}");
        assert_eq!(app.wb.sheet(0).style_of(0, 0), plain);
        assert!(app.status.contains("受保护"), "{path} {height} {}", app.status);
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
    }
}

#[test]
fn m5_audit_fill_options_cannot_restore_newly_hidden_rows() {
    use crate::fill_seq::FillMode;
    let _env = TestEnv::new("m5-audit-fill-hidden");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(7.0));
    app.wb.sheet_mut(0).set(1, 0, number(99.0));
    app.smart_fill_to_mode(2, true, FillMode::CopyCells, true);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(7.0));
    app.wb.sheet_mut(0).hidden_rows.insert(1);
    let depth = app.undo.depth();
    app.reapply_last_fill(FillMode::FillSeries);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(7.0));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(7.0));
    assert_eq!(app.undo.depth(), depth);
}

#[test]
fn m5_audit_wps_width_and_cells_share_one_history_entry() {
    use crate::wps_menus::PasteMode;
    let _env = TestEnv::new("m5-audit-wps-width-undo");
    let ctx = egui::Context::default();
    for width_only in [false, true] {
        let (mut app, _) = protected_paste_fixture(&ctx, 2);
        let sh = app.wb.sheet_mut(0);
        sh.protection = None;
        let old = sh.cols.size(2);
        sh.cols.set(0, old + 30.0);
        if width_only {
            sh.set(0, 2, number(11.0));
            sh.set(1, 2, number(22.0));
            sh.set_style(1, 2, sh.style_of(1, 0));
        }
        app.apply_wps_paste_variant_rich(PasteMode::ColWidths, app.clipboard.clip_stamp.clone(), None);
        assert_eq!(app.undo.depth(), (1, 0), "{}", app.status);
        assert_eq!(app.wb.sheet(0).cols.size(2), old + 30.0);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).cols.size(2), old);
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(if width_only { 11.0 } else { 77.0 }));
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).cols.size(2), old + 30.0);
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(11.0));
    }
}

#[test]
fn m5_audit_smart_fill_and_drag_copy_keep_rich_history_and_permissions() {
    use crate::fill_seq::FillMode;
    use sheetcore::richtext::RichRun;
    let _env = TestEnv::new("m5-audit-fill-runs");
    let ctx = egui::Context::default();
    let runs = vec![RichRun { bold: true, ..RichRun::plain("a") }, RichRun::plain("b")];
    for action in ["smart", "drag", "up", "down"] {
        let (mut app, plain) = protected_paste_fixture(&ctx, 2);
        let sh = app.wb.sheet_mut(0);
        sh.set_style(1, 0, plain);
        for r in 0..=1 {
            sh.set(r, 0, Cell { value: Value::text("ab"), formula: None });
        }
        let src = if action == "up" { 1 } else { 0 };
        let dst = (1 - src, 0);
        sh.rich.insert((src, 0), runs.clone());
        let perform = |app: &mut SheetApp| {
            app.sel = (0, 0);
            app.sel_end = if matches!(action, "up" | "down") { (1, 0) } else { (0, 0) };
            match action {
                "drag" => app.copy_selection_by(1, 0),
                "up" => app.fill_up(),
                "down" => app.fill_down(),
                _ => app.smart_fill_to_mode(1, true, FillMode::CopyCells, true),
            }
        };
        perform(&mut app);
        assert!(app.status.contains("受保护"), "{action} {}", app.status);
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.sheet(0).rich.contains_key(&dst));
        app.wb.sheet_mut(0).protection = None;
        perform(&mut app);
        assert_eq!(app.wb.sheet(0).rich.get(&dst), Some(&runs), "{action}");
        assert_eq!(app.undo.depth(), (1, 0), "{action}");
        app.do_undo(false);
        assert!(!app.wb.sheet(0).rich.contains_key(&dst), "{action}");
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).rich.get(&dst), Some(&runs), "{action}");
    }
}

#[test]
fn m5_audit_wps_pasting_identical_values_keeps_clean_revision() {
    use crate::wps_menus::PasteMode;
    let _env = TestEnv::new("m5-audit-wps-noop");
    let ctx = egui::Context::default();
    let (mut app, _) = protected_paste_fixture(&ctx, 2);
    app.wb.sheet_mut(0).set(0, 2, number(11.0));
    app.wb.sheet_mut(0).set(1, 2, number(22.0));
    let generation = app.doc_gen;
    app.apply_wps_paste_variant_rich(PasteMode::Values, app.clipboard.clip_stamp.clone(), None);
    assert!(app.editor.last_paste.is_some(), "{}", app.status);
    assert_eq!(app.undo.depth(), (0, 0));
    assert_eq!(app.doc_gen, generation);
    assert!(!app.wb.dirty);
    app.reapply_last_paste(1);
    assert_eq!(app.undo.depth(), (0, 0));
    assert_eq!(app.doc_gen, generation);
    assert!(!app.wb.dirty);
}

#[test]
fn m41_paste_permission_rich_only_change_requires_format_cells() {
    use crate::wps_menus::PasteMode;
    use sheetcore::{richtext::RichRun, style::CellStyle};

    let _env = TestEnv::new("m41-perm-rich");
    let ctx = egui::Context::default();
    let text = |s: &str| Cell { value: Value::text(s), formula: None };
    let runs = vec![RichRun { bold: true, ..RichRun::plain("a") }, RichRun::plain("b")];
    for path in ["ordinary", "special", "wps", "sparse", "column"] {
        crate::clear_test_clipboard();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let unlocked = app.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
        let sh = app.wb.sheet_mut(0);
        sh.set_col_style(0, unlocked);
        sh.set_col_style(2, unlocked);
        sh.set(0, 0, text("ab"));
        sh.set(0, 2, text("ab"));
        sh.rich.insert((0, 0), runs.clone());
        app.sel = (0, 0);
        app.sel_end = if path == "sparse" { (4096, 0) } else { app.sel };
        app.clip_copy(false, &ctx);
        app.sel = (0, 2);
        app.sel_end = app.sel;
        app.wb.sheet_mut(0).protection = Some(Default::default());
        app.wb.dirty = false;
        let stamp = app.clipboard.clip_stamp.clone();
        match path {
            "special" => {
                app.dialogs.cell_sheet.ps_kind = 0;
                app.paste_special_apply_text(&ctx, stamp);
            }
            "wps" => app.apply_wps_paste_variant_rich(PasteMode::ValuesSourceFmt, stamp, None),
            "column" => app.paste_full_columns(&app.wb.clone(), 0, 0, false),
            _ => app.clip_paste(false, stamp),
        }
        assert_protected_rich_denial(&app, path);
        if path != "ordinary" { continue; }

        // A rich source alone must not block value transfer to a plain target.
        app.wb.sheet_mut(0).set(0, 2, text("old"));
        app.clip_paste(true, app.clipboard.clip_stamp.clone());
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::text("ab"));
        assert!(!app.wb.sheet(0).rich.contains_key(&(0, 2)));
        let depth = app.undo.depth();
        app.reapply_last_paste(0);
        assert!(app.status.contains("受保护"), "{}", app.status);
        assert_eq!(app.undo.depth(), depth);
        assert_eq!(app.editor.last_paste.as_ref().unwrap().mode, 1);
        assert!(!app.wb.sheet(0).rich.contains_key(&(0, 2)));

        // Matching runs need no permission, but stripping them does.
        app.wb.sheet_mut(0).rich.insert((0, 2), runs.clone());
        app.clip_paste(false, app.clipboard.clip_stamp.clone());
        assert!(!app.status.contains("受保护"), "{}", app.status);
        app.clip_paste(true, app.clipboard.clip_stamp.clone());
        assert!(app.status.contains("受保护"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).rich.get(&(0, 2)), Some(&runs));
    }
}

fn assert_protected_rich_denial(app: &SheetApp, path: &str) {
    assert!(app.status.contains("受保护"), "{path}: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::text("ab"));
    assert!(!app.wb.sheet(0).rich.contains_key(&(0, 2)), "{path}");
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(!app.wb.dirty);
}

#[test]
fn m41_paste_permission_dense_rejects_batch_but_allows_values_and_same_styles() {
    let _env = TestEnv::new("m41-perm-dense");
    let ctx = egui::Context::default();
    let (mut app, plain) = protected_paste_fixture(&ctx, 2);
    app.clip_paste(false, app.clipboard.clip_stamp.clone());
    assert_protected_paste_unchanged(&app, 2, plain);
    app.clip_paste(true, app.clipboard.clip_stamp.clone());
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(22.0));
    assert_eq!(app.wb.sheet(0).style_of(1, 2), plain);
    assert!(app.apply_undo(false));
    let bold = app.wb.sheet(0).style_of(1, 0);
    app.wb.sheet_mut(0).set_style(1, 2, bold);
    app.sel = (0, 2);
    app.sel_end = app.sel;
    app.clip_paste(false, app.clipboard.clip_stamp.clone());
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(22.0), "{}", app.status);
}

#[test]
fn m41_paste_permission_special_checks_actual_format_and_skipped_blanks() {
    let _env = TestEnv::new("m41-perm-special");
    let ctx = egui::Context::default();
    let (mut app, plain) = protected_paste_fixture(&ctx, 2);
    app.dialogs.cell_sheet.ps_kind = 3;
    app.paste_special_apply_text(&ctx, app.clipboard.clip_stamp.clone());
    assert_protected_paste_unchanged(&app, 2, plain);
    app.dialogs.cell_sheet.ps_kind = 6;
    app.paste_special_apply_text(&ctx, app.clipboard.clip_stamp.clone());
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(22.0), "{}", app.status);
    assert_eq!(app.wb.sheet(0).style_of(1, 2), plain);
    app.wb.sheet_mut(0).set(1, 0, Cell::default());
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clip_copy(false, &ctx);
    app.sel = (0, 2);
    app.sel_end = app.sel;
    app.wb.sheet_mut(0).set(0, 2, number(99.0));
    app.dialogs.cell_sheet.ps_kind = 0;
    app.dialogs.cell_sheet.ps_skip_blanks = true;
    app.paste_special_apply_text(&ctx, app.clipboard.clip_stamp.clone());
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(11.0), "{}", app.status);
    assert_eq!(app.wb.sheet(0).style_of(1, 2), plain);
}

#[test]
fn m41_paste_permission_deferred_and_streaming_do_not_clear_before_denial() {
    let _env = TestEnv::new("m41-perm-deferred");
    let ctx = egui::Context::default();
    for height in [4097, 16_385] {
        let (mut app, plain) = protected_paste_fixture(&ctx, height);
        assert!(app.clipboard.clip.as_ref().unwrap().deferred.is_some());
        app.clip_paste(false, app.clipboard.clip_stamp.clone());
        assert_protected_paste_unchanged(&app, height, plain);
        app.clip_paste(true, app.clipboard.clip_stamp.clone());
        assert_eq!(app.wb.sheet(0).value(height - 1, 2), Value::Number(22.0), "{}", app.status);
        assert_eq!(app.wb.sheet(0).style_of(height - 1, 2), plain);
    }
}

#[test]
fn m41_paste_permission_wps_and_badge_keep_the_accepted_paste() {
    use crate::wps_menus::PasteMode;
    let _env = TestEnv::new("m41-perm-badge");
    let ctx = egui::Context::default();
    let (mut app, plain) = protected_paste_fixture(&ctx, 2);
    app.apply_wps_paste_variant_rich(PasteMode::ValuesSourceFmt, app.clipboard.clip_stamp.clone(), None);
    assert_protected_paste_unchanged(&app, 2, plain);
    app.clip_paste(true, app.clipboard.clip_stamp.clone());
    let depth = app.undo.depth();
    app.reapply_last_paste(0);
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(22.0));
    assert_eq!(app.wb.sheet(0).style_of(1, 2), plain);
    assert_eq!(app.undo.depth(), depth);
    assert_eq!(app.editor.last_paste.as_ref().unwrap().mode, 1);
    assert!(app.status.contains("受保护"), "{}", app.status);
    app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.format_cells = true;
    app.reapply_last_paste(0);
    assert_eq!(app.wb.sheet(0).style_of(1, 2), app.wb.sheet(0).style_of(1, 0));
}

#[test]
fn m41_paste_permission_format_only_respects_locked_hidden_cells() {
    use crate::wps_menus::PasteMode;
    use sheetcore::style::CellStyle;
    let _env = TestEnv::new("m41-perm-format-only");
    let ctx = egui::Context::default();
    for special in [true, false] {
        let (mut app, _) = protected_paste_fixture(&ctx, 2);
        let locked = app.wb.styles.intern(CellStyle { locked: true, hidden: true, ..Default::default() });
        let sh = app.wb.sheet_mut(0);
        sh.protection.as_mut().unwrap().perms.format_cells = true;
        sh.set_style(1, 2, locked);
        sh.set(1, 2, formula("=42"));
        if special {
            app.dialogs.cell_sheet.ps_kind = 3;
            app.paste_special_apply_text(&ctx, app.clipboard.clip_stamp.clone());
        } else {
            app.apply_wps_paste_variant_rich(PasteMode::Formats, app.clipboard.clip_stamp.clone(), None);
        }
        let sh = app.wb.sheet(0);
        let style = app.wb.styles.get(sh.style_of(1, 2));
        assert!(style.bold && style.locked && style.hidden, "{}", app.status);
        assert_eq!(sh.formula_of(1, 2), Some("=42"));
        let depth = app.undo.depth();
        app.sel = (0, 2);
        app.sel_end = app.sel;
        app.clip_paste(true, app.clipboard.clip_stamp.clone());
        assert_eq!(app.undo.depth(), depth);
        assert_eq!(app.wb.sheet(0).formula_of(1, 2), Some("=42"));
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(77.0));
    }
}

#[test]
fn m41_paste_permission_external_formats_do_not_commit_cells_or_merges() {
    use crate::office_clipboard::{OfficeBlock, OfficeCell};
    let _env = TestEnv::new("m41-perm-office");
    let ctx = egui::Context::default();
    let (mut app, plain) = protected_paste_fixture(&ctx, 2);
    let block = OfficeBlock {
        rows: vec![
            vec![OfficeCell { text: "11".into(), ..Default::default() }],
            vec![OfficeCell { text: "22".into(), bold: true, ..Default::default() }],
        ],
    };
    let initial_styles = app.wb.styles.len();
    assert!(app.paste_office_block(&block));
    assert_protected_paste_unchanged(&app, 2, plain);
    assert_eq!(app.wb.styles.len(), initial_styles);
    app.dialogs.cell_sheet.ps_kind = 0;
    app.paste_special_apply_rich(&ctx, Some("external".into()),
        Some(crate::office_clipboard::RichClipboard::Block(block)));
    assert_protected_paste_unchanged(&app, 2, plain);
    assert_eq!(app.wb.styles.len(), initial_styles);
    let xml = r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
        <Styles><Style ss:ID="s1"><Font ss:Bold="1"/></Style></Styles>
        <Worksheet><Table><Row><Cell ss:StyleID="s1" ss:MergeDown="1"><Data ss:Type="Number">11</Data></Cell></Row>
        <Row/></Table></Worksheet></Workbook>"#;
    let sparse = sheetcore::clipboard_xmlss::parse_sparse_ext(xml, false).unwrap();
    assert!(app.paste_sparse_xmlss_ext(&sparse, false));
    assert_protected_paste_unchanged(&app, 2, plain);
    assert!(app.wb.sheet(0).merges.is_empty());
    assert_eq!(app.wb.styles.len(), initial_styles);
}

#[test]
fn m41_paste_permission_cut_checks_source_format_before_clearing() {
    let _env = TestEnv::new("m41-perm-cut");
    let ctx = egui::Context::default();
    let (mut app, _) = protected_paste_fixture(&ctx, 2);
    app.wb.sheets.push(Sheet::new("Destination"));
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clip_copy(true, &ctx);
    app.switch_sheet_view(1);
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.clip_paste(false, app.clipboard.clip_stamp.clone());
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(22.0), "{}", app.status);
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::Empty);
    assert!(app.clipboard.clip.as_ref().is_some_and(|clip| clip.cut));
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(app.status.contains("受保护"), "{}", app.status);
}

#[test]
fn m41_paste_permission_wps_width_change_is_checked_before_cell_writes() {
    use crate::wps_menus::PasteMode;
    let _env = TestEnv::new("m41-perm-width");
    let ctx = egui::Context::default();
    let (mut app, plain) = protected_paste_fixture(&ctx, 2);
    let sh = app.wb.sheet_mut(0);
    sh.protection.as_mut().unwrap().perms.format_cells = true;
    let original = sh.cols.size(2);
    sh.cols.set(0, original + 30.0);
    app.apply_wps_paste_variant_rich(PasteMode::ColWidths, app.clipboard.clip_stamp.clone(), None);
    assert_protected_paste_unchanged(&app, 2, plain);
    assert_eq!(app.wb.sheet(0).cols.size(2), original);
    app.wb.sheet_mut(0).cols.set(0, original);
    app.apply_wps_paste_variant_rich(PasteMode::ColWidths, app.clipboard.clip_stamp.clone(), None);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(11.0), "{}", app.status);
}

#[test]
fn m41_paste_permission_sparse_styles_use_effective_cross_book_ids() {
    use sheetcore::style::CellStyle;
    use sheetcore::transfer::{CellTransferPlan, CellTransferPolicy, MappedRows, TransferOpKind};

    let _env = TestEnv::new("m41-perm-style-map");
    let mut source = sheetcore::Workbook::new_blank();
    let mut dest = sheetcore::Workbook::new_blank();
    let bold = CellStyle { bold: true, locked: false, ..Default::default() };
    let italic = CellStyle { italic: true, locked: false, ..Default::default() };
    let sb = source.styles.intern(bold.clone());
    let si = source.styles.intern(italic.clone());
    let di = dest.styles.intern(italic);
    let db = dest.styles.intern(bold);
    assert_eq!(sb, di);
    assert_ne!(sb, db);
    let rect = (2, 1, 4, 2);
    let mut plan = CellTransferPlan::for_rect_transfer(
        CellTransferPolicy::for_op(TransferOpKind::PasteAll), 0, rect, (8, 5),
    ).unwrap();
    plan.dst_rows = MappedRows::from_explicit_rows(&[8, 10, 11]);
    let src = source.sheet_mut(0);
    src.set_col_style(1, sb);
    src.set_row_style(3, si);
    src.set_style(4, 1, si);
    let dst = dest.sheet_mut(0);
    dst.set_col_style(5, db);
    dst.set_row_style(10, di);
    dst.set_style(11, 5, di);
    dst.set_style(9, 6, di); // filtered out
    let changed = |dest: &sheetcore::Workbook, streaming| {
        super::format_access::deferred_styles_change(
            dest.sheet(0), &dest.styles, &source, rect, &plan, streaming,
        )
    };
    for streaming in [true, false] {
        assert!(!changed(&dest, streaming));
    }
    dest.sheet_mut(0).set_col_style(5, di);
    for streaming in [true, false] {
        assert!(changed(&dest, streaming));
    }
}

#[test]
fn m41_paste_permission_whole_column_checks_the_changed_styles() {
    let _env = TestEnv::new("m41-perm-column");
    let ctx = egui::Context::default();
    let (mut app, plain) = protected_paste_fixture(&ctx, 2);
    let source = app.wb.clone();
    app.paste_full_columns(&source, 0, 0, false);
    assert_protected_paste_unchanged(&app, 2, plain);
    app.paste_full_columns(&source, 0, 0, true);
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(22.0));
    assert_eq!(app.wb.sheet(0).style_of(1, 2), plain);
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
    assert!(app.status.contains("协作会话"), "{}", app.status);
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
fn overlapping_drag_preserves_dynamic_dependents_and_record_history() {
    use sheetcore::{CellRef, hyperlinks::Hyperlink, notes::Note};

    let _env = TestEnv::new("drag-declared-dependents");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.wb.sheets.push(Sheet::new("Summary"));
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, number(12.0));
    sh.set(1, 0, number(23.0));
    sh.hyperlinks.insert((0, 0), Hyperlink {
        target: "invoice-12.pdf".into(), external: true, ..Default::default()
    });
    sh.notes.insert(CellRef::new(0, 0), Note {
        r: 0, c: 0, text: "reviewed".into(), author: "Finance".into()
    });
    sh.set_with_dynamic_declaration(0, 3, formula("=A1*2"), true);
    app.wb.sheet_mut(1).set_with_dynamic_declaration(0, 3, formula("=Sheet1!A1*2"), true);
    app.recalc_all_and_deps_adaptive();
    let verify = |app: &SheetApp, row: u32| {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(row, 0), Value::Number(12.0));
        assert_eq!(sh.value(row + 1, 0), Value::Number(23.0));
        assert_eq!(sh.hyperlinks[&(row, 0)].target, "invoice-12.pdf");
        assert_eq!(sh.notes[&CellRef::new(row, 0)].text, "reviewed");
        for (si, prefix) in [(0, ""), (1, "Sheet1!")] {
            let sheet = app.wb.sheet(si);
            let expected = format!("={prefix}A{}*2", row + 1);
            assert_eq!(sheet.formula_of(0, 3), Some(expected.as_str()));
            assert!(sheet.is_declared_dynamic_formula(0, 3), "sheet {si}, {expected}");
            assert_eq!(sheet.value(0, 3), Value::Number(24.0));
        }
    };
    verify(&app, 0);
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    assert!(app.move_selection_with_history(1, 0, true), "{}", app.status);
    verify(&app, 1);
    assert_eq!(app.undo.depth(), (1, 0));
    app.do_undo(false);
    verify(&app, 0);
    // A protected dependent must also roll back the preceding structural insertion.
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.wb.sheet_mut(1).protection = Some(sheetcore::protection::SheetProtection::default());
    let before = (app.wb.dirty, app.doc_gen, app.undo.depth(), app.sel, app.sel_end);
    app.shift_insert_by(3, 0);
    verify(&app, 0);
    assert_eq!((app.wb.dirty, app.doc_gen, app.undo.depth(), app.sel, app.sel_end), before);
    app.wb.sheet_mut(1).protection = None;
    app.do_undo(true);
    verify(&app, 1);
    app.do_undo(false);
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.shift_insert_by(3, 0);
    verify(&app, 3);
    assert_eq!(app.undo.depth(), (1, 0));
    app.do_undo(false);
    verify(&app, 0);
    app.do_undo(true);
    verify(&app, 3);
}

#[test]
fn cross_sheet_cut_keeps_whole_row_and_column_dependencies_on_source() {
    let env = TestEnv::new("cut-axis-dependents");
    for height in [1, 4097] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Dest"));
        let sh = app.wb.sheet_mut(0);
        sh.name = "Sales Data".into();
        sh.set(0, 0, number(17.0));
        sh.set(3, 5, number(23.0));
        sh.set(7, 1, formula("=SUM($A:$A)+SUM(4:4)+C8"));
        sh.set(7, 2, number(3.0));
        let dst = app.wb.sheet_mut(1);
        dst.set(0, 0, number(100.0));
        dst.set(3, 5, number(200.0));
        app.recalc_all_and_deps_adaptive();
        assert_eq!(app.wb.sheet(0).value(7, 1), Value::Number(43.0));
        paste(&mut app, (7, 1, 7 + height - 1, 2), 1, (5, 4), true);
        let verify = |wb: &sheetcore::Workbook| {
            assert_eq!(wb.sheet(1).formula_of(5, 4),
                Some("=SUM('Sales Data'!$A:$A)+SUM('Sales Data'!4:4)+F6"));
            assert_eq!(wb.sheet(1).value(5, 4), Value::Number(43.0));
            assert!(wb.sheet(0).get(7, 1).is_none());
        };
        verify(&app.wb);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).formula_of(7, 1), Some("=SUM($A:$A)+SUM(4:4)+C8"));
        assert_eq!(app.wb.sheet(0).value(7, 1), Value::Number(43.0));
        app.do_undo(true);
        verify(&app.wb);
        let path = env.path(&format!("cut-whole-axes-{height}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        verify(&sheetcore::xlsx::load(&path).unwrap());
    }
}

#[test]
fn moving_one_sheet_preserves_three_dimensional_reference_coordinates() {
    let _env = TestEnv::new("move-three-dimensional-reference");
    for drag in [false, true] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheet_mut(0).name = "Jan".into();
        app.wb.sheets.push(Sheet::new("Mar"));
        app.wb.sheets.push(Sheet::new("Summary"));
        app.wb.sheet_mut(0).set(1, 1, number(10.0));
        app.wb.sheet_mut(1).set(1, 1, number(7.0));
        let original = "=SUM(Jan:Mar!B2)+Mar!B2";
        let moved = "=SUM(Jan:Mar!B2)+Mar!C3";
        app.wb.sheet_mut(2).set(0, 0, formula(original));
        app.recalc_all_and_deps_adaptive();
        app.switch_sheet_view(1);
        if drag {
            app.sel = (1, 1);
            app.sel_end = app.sel;
            assert!(app.move_selection_with_history(1, 1, true), "{}", app.status);
        } else {
            paste(&mut app, (1, 1, 1, 1), 1, (2, 2), true);
        }
        assert_eq!(app.wb.sheet(2).formula_of(0, 0), Some(moved));
        assert_eq!(app.wb.sheet(2).value(0, 0), Value::Number(17.0));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(2).formula_of(0, 0), Some(original));
        assert_eq!(app.wb.sheet(2).value(0, 0), Value::Number(24.0));
        app.do_undo(true);
        assert_eq!(app.wb.sheet(2).formula_of(0, 0), Some(moved));
        assert_eq!(app.wb.sheet(2).value(0, 0), Value::Number(17.0));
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
            pivot: false,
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
    sh.cf.blocks.push(CfBlock {ranges: vec![(0,0,0,0)],rules:vec![CfRule {kind:CfKind::Expr {formula:"A1>2".into(),dxf:0}, stop:false,priority:1}], pivot: false});
    let original=sh.cf.clone();
    paste(&mut app,(0,0,0,0),0,(2,2),false);
    let pasted=app.wb.sheet(0).cf.clone();
    assert_eq!(pasted.blocks.len(),2);
    app.doc.collab.room_lost = true;
    app.do_undo(false);
    assert!(app.status.contains("尚无主持人事务记录"), "{}",app.status);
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
        }], pivot: false});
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
    }], pivot: false });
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
fn m41_rich_paste_options_keep_snapshot_and_undo_identical_literals() {
    use crate::wps_menus::PasteMode;
    use sheetcore::richtext::RichRun;

    let _env = TestEnv::new("m41-rich-paste-options");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();
    let source = vec![RichRun { bold: true, ..RichRun::plain("ab") }];
    let old = vec![RichRun { italic: true, ..RichRun::plain("ab") }];
    let sh = app.wb.sheet_mut(0);
    for (r, c) in [(0, 0), (0, 1), (2, 2), (2, 3), (3, 2)] {
        sh.set(r, c, Cell { value: Value::text("ab"), formula: None });
    }
    sh.rich.insert((0, 1), source.clone());
    sh.rich.insert((2, 2), old.clone());
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clip_copy(false, &ctx);
    app.wb.sheet_mut(0).rich.remove(&(0, 1));
    app.sel = (2, 2);
    app.sel_end = app.sel;
    app.apply_wps_paste_variant_rich(PasteMode::ValuesSourceFmt, app.clipboard.clip_stamp.clone(), None);
    assert!(!app.wb.sheet(0).rich.contains_key(&(2, 2)));
    assert_eq!(app.wb.sheet(0).rich.get(&(2, 3)), Some(&source));

    // The badge owns a copy-time snapshot independent of the live clipboard.
    app.clipboard.clip_runs.clear();
    app.reapply_last_paste(1);
    assert!(!app.wb.sheet(0).rich.contains_key(&(2, 3)));
    app.reapply_last_paste(3);
    assert_eq!(app.wb.sheet(0).rich.get(&(2, 2)), Some(&old));
    app.reapply_last_paste(4);
    assert!(!app.wb.sheet(0).rich.contains_key(&(2, 2)));
    assert!(!app.wb.sheet(0).rich.contains_key(&(2, 3)));
    assert_eq!(app.wb.sheet(0).rich.get(&(3, 2)), Some(&source));
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).rich.get(&(2, 2)), Some(&old));
    assert!(!app.wb.sheet(0).rich.contains_key(&(3, 2)));
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).rich.get(&(3, 2)), Some(&source));
    assert!(!app.wb.sheet(0).rich.contains_key(&(2, 2)));
}

#[test]
fn m41_rich_special_transposes_tiles_skips_blanks_and_hidden_rows() {
    use sheetcore::richtext::RichRun;

    let _env = TestEnv::new("m41-rich-special");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();
    let source = vec![RichRun { bold: true, ..RichRun::plain("ab") }];
    let old = vec![RichRun { italic: true, ..RichRun::plain("ab") }];
    let sh = app.wb.sheet_mut(0);
    let cell = Cell { value: Value::text("ab"), formula: None };
    sh.set(0, 1, cell.clone());
    sh.rich.insert((0, 1), source.clone());
    for r in 4..=8 {
        sh.set(r, 2, cell.clone());
        if r != 6 {
            sh.rich.insert((r, 2), old.clone());
        }
    }
    sh.hidden_rows.insert(5);
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clip_copy(false, &ctx);
    app.wb.sheet_mut(0).rich.remove(&(0, 1));
    app.sel = (4, 2);
    app.sel_end = (8, 2);
    app.dialogs.cell_sheet.ps_kind = 0;
    app.dialogs.cell_sheet.ps_op = 0;
    app.dialogs.cell_sheet.ps_transpose = true;
    app.dialogs.cell_sheet.ps_skip_blanks = true;
    app.paste_special_apply_text(&ctx, app.clipboard.clip_stamp.clone());
    for r in [4, 5, 7] {
        assert_eq!(app.wb.sheet(0).rich.get(&(r, 2)), Some(&old), "row {r}");
    }
    for r in [6, 8] {
        assert_eq!(app.wb.sheet(0).rich.get(&(r, 2)), Some(&source), "row {r}");
    }
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(!app.wb.sheet(0).rich.contains_key(&(6, 2)));
    assert_eq!(app.wb.sheet(0).rich.get(&(8, 2)), Some(&old));
    assert!(app.apply_undo(true), "{}", app.status);
    for r in [6, 8] {
        assert_eq!(app.wb.sheet(0).rich.get(&(r, 2)), Some(&source));
    }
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
            pivot: false,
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
            pivot: false,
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

#[test]
fn m3a_paste_all_equivalence_across_dense_special_sparse_cross_sheet_and_whole_column() {
    use sheetcore::{
        CellRef,
        cf::{CfBlock, CfKind, CfRule, Dxf},
        dv::{self, DataValidation, DvKind},
        notes::Note,
        richtext::RichRun,
        style::CellStyle,
        sync::MAX_ROWS,
    };
    let _env = TestEnv::new("m3a-paste-all-equivalence");
    let ctx = egui::Context::default();

    let setup_app = |extra_sheet: bool| {
        let mut app = SheetApp::new_with_context(&ctx, None);
        if extra_sheet {
            app.wb.sheets.push(Sheet::new("Dest"));
        }
        let sid = app.wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([210, 235, 255]),
            format: "#,##0".into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, number(10.0));
            sh.set_style(0, 0, sid);
            sh.set(
                0,
                1,
                Cell {
                    value: Value::Number(20.0),
                    formula: Some("=A1*2".into()),
                },
            );
            sh.set_style(0, 1, sid);
            sh.set_with_dynamic_declaration(
                1,
                0,
                Cell {
                    value: Value::Number(1.0),
                    formula: Some("=SEQUENCE(1)".into()),
                },
                true,
            );
            sh.set(
                1,
                1,
                Cell {
                    value: Value::Text("富文本".into()),
                    formula: None,
                },
            );
            sh.rich.insert(
                (1, 1),
                vec![RichRun {
                    bold: true,
                    ..RichRun::plain("富文本")
                }],
            );
            sh.notes.insert(
                CellRef::new(0, 0),
                Note {
                    r: 0,
                    c: 0,
                    author: "alice".into(),
                    text: "src-note".into(),
                },
            );
            sh.dv.push(DataValidation {
                ranges: vec![(0, 0, 1, 1)],
                kind: DvKind::List,
                f1: r#""是,否""#.into(),
                ..Default::default()
            });
            sh.cf.dxfs.push(Dxf {
                fill: Some([255, 240, 200]),
                ..Default::default()
            });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 1, 1)],
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr {
                        formula: "=A1>0".into(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            });
        }
        (app, sid)
    };

    // Helper asserting target block at (dr, dc) on sheet `dst_si` matches PasteAll contract.
    let assert_pasted_all = |app: &SheetApp,
                             dst_si: usize,
                             dr: u32,
                             dc: u32,
                             sid: u16,
                             expect_note: bool,
                             label: &str| {
        let sh = app.wb.sheet(dst_si);
        let expected_formula = format!("={}*2", sheetcore::cell_name(dr, dc));
        assert_eq!(sh.value(dr, dc), Value::Number(10.0), "{label}: val(0,0)");
        assert_eq!(sh.style_of(dr, dc), sid, "{label}: style(0,0)");
        assert_eq!(
            sh.formula_of(dr, dc + 1),
            Some(expected_formula.as_str()),
            "{label}: translated formula"
        );
        assert_eq!(sh.style_of(dr, dc + 1), sid, "{label}: style(0,1)");
        assert!(
            sh.is_declared_dynamic_formula(dr + 1, dc),
            "{label}: declared dynamic formula"
        );
        assert_eq!(
            sh.value(dr + 1, dc + 1),
            Value::Text("富文本".into()),
            "{label}: text(1,1)"
        );
        assert_eq!(
            dv::find(&sh.dv, dr, dc).map(|d| d.f1.as_str()),
            Some(r#""是,否""#),
            "{label}: DV copied"
        );
        assert!(
            sh.cf
                .blocks
                .iter()
                .flat_map(|b| &b.ranges)
                .any(|&(a, b, c, d)| dr >= a && dr <= c && dc >= b && dc <= d),
            "{label}: CF copied"
        );
        if expect_note {
            assert_eq!(
                sh.notes.get(&CellRef::new(dr, dc)).map(|n| n.text.as_str()),
                Some("src-note"),
                "{label}: Note copied"
            );
        }
    };

    // Path A: Ordinary dense paste (2x2 -> D5:E6)
    let (mut app_a, sid_a) = setup_app(false);
    app_a.sel = (0, 0);
    app_a.sel_end = (1, 1);
    app_a.clip_copy(false, &ctx);
    let stamp_a = app_a.clipboard.clip_stamp.clone();
    app_a.sel = (4, 3);
    app_a.sel_end = (4, 3);
    app_a.clip_paste(false, stamp_a);
    assert_pasted_all(&app_a, 0, 4, 3, sid_a, true, "dense");
    app_a.do_undo(false);
    assert!(app_a.wb.sheet(0).get(4, 3).is_none(), "dense undo");
    assert!(app_a.wb.sheet(0).notes.get(&CellRef::new(4, 3)).is_none(), "dense undo note");
    app_a.do_undo(true);
    assert_pasted_all(&app_a, 0, 4, 3, sid_a, true, "dense redo");

    // Path B: Paste Special -> All (ps_kind = 0)
    let (mut app_b, sid_b) = setup_app(false);
    app_b.sel = (0, 0);
    app_b.sel_end = (1, 1);
    app_b.clip_copy(false, &ctx);
    let stamp_b = app_b.clipboard.clip_stamp.clone();
    app_b.sel = (4, 3);
    app_b.sel_end = (4, 3);
    app_b.dialogs.cell_sheet.ps_kind = 0; // All
    app_b.dialogs.cell_sheet.ps_op = 0;
    app_b.dialogs.cell_sheet.ps_skip_blanks = false;
    app_b.dialogs.cell_sheet.ps_transpose = false;
    app_b.paste_special_apply_text(&ctx, stamp_b);
    assert_pasted_all(&app_b, 0, 4, 3, sid_b, true, "paste_special_all");
    app_b.do_undo(false);
    assert!(app_b.wb.sheet(0).get(4, 3).is_none(), "paste_special_all undo");
    assert!(
        app_b.wb.sheet(0).notes.get(&CellRef::new(4, 3)).is_none(),
        "paste_special_all undo note"
    );
    app_b.do_undo(true);
    assert_pasted_all(&app_b, 0, 4, 3, sid_b, true, "paste_special_all redo");

    // Path C: Large deferred sparse paste (> 16,384 CoW batch: 600x30 = 18,000 cells)
    let (mut app_c, sid_c) = setup_app(false);
    app_c.sel = (0, 0);
    app_c.sel_end = (599, 29);
    app_c.clip_copy(false, &ctx);
    assert!(app_c.clipboard.clip.as_ref().is_some_and(|c| c.deferred.is_some()));
    let stamp_c = app_c.clipboard.clip_stamp.clone();
    app_c.sel = (4, 40);
    app_c.sel_end = (4, 40);
    app_c.clip_paste(false, stamp_c);
    assert_pasted_all(&app_c, 0, 4, 40, sid_c, true, "sparse_cow");
    app_c.do_undo(false);
    assert!(app_c.wb.sheet(0).get(4, 40).is_none(), "sparse_cow undo");
    assert!(dv::find(&app_c.wb.sheet(0).dv, 4, 40).is_none(), "sparse_cow undo dv");
    app_c.do_undo(true);
    assert_pasted_all(&app_c, 0, 4, 40, sid_c, true, "sparse_cow redo");

    // Path D: Cross-sheet deferred sparse paste (200x30 = 6,000 cells -> Sheet 1)
    let (mut app_d, sid_d) = setup_app(true);
    app_d.sel = (0, 0);
    app_d.sel_end = (199, 29);
    app_d.clip_copy(false, &ctx);
    let stamp_d = app_d.clipboard.clip_stamp.clone();
    app_d.sheet_idx = 1;
    app_d.sel = (4, 3);
    app_d.sel_end = (4, 3);
    app_d.clip_paste(false, stamp_d);
    assert_pasted_all(&app_d, 1, 4, 3, sid_d, true, "cross_sheet_sparse");
    app_d.do_undo(false);
    assert!(app_d.wb.sheet(1).get(4, 3).is_none(), "cross_sheet_sparse undo");
    app_d.do_undo(true);
    assert_pasted_all(&app_d, 1, 4, 3, sid_d, true, "cross_sheet_sparse redo");

    // Path E: Whole-column paste (column_clip: A:B -> D:E)
    let (mut app_e, sid_e) = setup_app(false);
    app_e.sel = (0, 0);
    app_e.sel_end = (MAX_ROWS - 1, 1);
    app_e.clip_copy(false, &ctx);
    let stamp_e = app_e.clipboard.clip_stamp.clone();
    app_e.sel = (0, 3);
    app_e.sel_end = (0, 3);
    app_e.clip_paste(false, stamp_e);
    assert_pasted_all(&app_e, 0, 0, 3, sid_e, false, "whole_column");
    app_e.do_undo(false);
    assert!(app_e.wb.sheet(0).get(0, 3).is_none(), "whole_column undo");
    assert!(dv::find(&app_e.wb.sheet(0).dv, 0, 3).is_none(), "whole_column undo dv");
    app_e.do_undo(true);
    assert_pasted_all(&app_e, 0, 0, 3, sid_e, false, "whole_column redo");
}

#[test]
fn m3a_paste_values_equivalence_preserves_target_metadata_across_all_entry_points() {
    use sheetcore::{
        CellRef,
        cf::{CfBlock, CfKind, CfRule, Dxf},
        dv::{self, DataValidation, DvKind},
        hyperlinks::Hyperlink,
        notes::Note,
        richtext::RichRun,
        style::CellStyle,
        sync::MAX_ROWS,
    };
    let _env = TestEnv::new("m3a-paste-values-equivalence");
    let ctx = egui::Context::default();

    let build_case = || {
        let mut app = SheetApp::new_with_context(&ctx, None);
        let src_sid = app.wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([180, 210, 255]),
            ..Default::default()
        });
        let dst_sid = app.wb.styles.intern(CellStyle {
            italic: true,
            fill: Some([255, 220, 220]),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            // Source at (0,0) and (0,1)
            sh.set_with_dynamic_declaration(
                0,
                0,
                Cell {
                    value: Value::Number(42.0),
                    formula: Some("=21*2".into()),
                },
                true,
            );
            sh.set_style(0, 0, src_sid);
            sh.set(
                0,
                1,
                Cell {
                    value: Value::Text("富文本值".into()),
                    formula: None,
                },
            );
            sh.rich.insert(
                (0, 1),
                vec![RichRun {
                    bold: true,
                    ..RichRun::plain("富文本值")
                }],
            );
            sh.dv.push(DataValidation {
                ranges: vec![(0, 0, 0, 1)],
                kind: DvKind::List,
                f1: r#""源A,源B""#.into(),
                ..Default::default()
            });
            sh.notes.insert(
                CellRef::new(0, 0),
                Note {
                    r: 0,
                    c: 0,
                    author: "s".into(),
                    text: "src-note".into(),
                },
            );
            // Target at (0, 3) and (0, 4) with distinct metadata that MUST be preserved
            sh.set(0, 3, number(999.0));
            sh.set_style(0, 3, dst_sid);
            sh.set_style(0, 4, dst_sid);
            sh.dv.push(DataValidation {
                ranges: vec![(0, 3, 0, 4)],
                kind: DvKind::List,
                f1: r#""保留1,保留2""#.into(),
                ..Default::default()
            });
            sh.cf.dxfs.push(Dxf {
                fill: Some([200, 255, 200]),
                ..Default::default()
            });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 3, 0, 4)],
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr {
                        formula: "=D1>0".into(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            });
            sh.notes.insert(
                CellRef::new(0, 3),
                Note {
                    r: 0,
                    c: 3,
                    author: "t".into(),
                    text: "keep-note".into(),
                },
            );
            sh.hyperlinks.insert(
                (0, 3),
                Hyperlink {
                    target: "https://example.com".into(),
                    external: true,
                    ..Default::default()
                },
            );
        }
        (app, dst_sid)
    };

    let assert_values_only = |app: &SheetApp, dst_sid: u16, label: &str| {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(0, 3), Value::Number(42.0), "{label}: value copied");
        assert!(sh.formula_of(0, 3).is_none(), "{label}: formula stripped");
        assert!(
            !sh.is_declared_dynamic_formula(0, 3),
            "{label}: dynamic array cleared"
        );
        assert_eq!(sh.value(0, 4), Value::Text("富文本值".into()), "{label}: text copied");
        assert!(!sh.rich.contains_key(&(0, 4)), "{label}: rich text stripped");
        assert_eq!(sh.style_of(0, 3), dst_sid, "{label}: target style preserved");
        assert_eq!(sh.style_of(0, 4), dst_sid, "{label}: target style(4) preserved");
        assert_eq!(
            dv::find(&sh.dv, 0, 3).map(|d| d.f1.as_str()),
            Some(r#""保留1,保留2""#),
            "{label}: target DV preserved"
        );
        assert!(
            sh.cf
                .blocks
                .iter()
                .any(|b| b.ranges.contains(&(0, 3, 0, 4))),
            "{label}: target CF preserved"
        );
        assert_eq!(
            sh.notes.get(&CellRef::new(0, 3)).map(|n| n.text.as_str()),
            Some("keep-note"),
            "{label}: target Note preserved"
        );
        assert_eq!(
            sh.hyperlinks.get(&(0, 3)).map(|h| h.target.as_str()),
            Some("https://example.com"),
            "{label}: target Hyperlink preserved"
        );
    };

    // 1) Dense Ctrl+Shift+V
    let (mut a, dst_sid) = build_case();
    a.sel = (0, 0);
    a.sel_end = (0, 1);
    a.clip_copy(false, &ctx);
    let stamp = a.clipboard.clip_stamp.clone();
    a.sel = (0, 3);
    a.sel_end = (0, 3);
    a.clip_paste(true, stamp);
    assert_values_only(&a, dst_sid, "dense_values");

    // 2) Paste Special -> Values (ps_kind = 1)
    let (mut b, dst_sid) = build_case();
    b.sel = (0, 0);
    b.sel_end = (0, 1);
    b.clip_copy(false, &ctx);
    let stamp = b.clipboard.clip_stamp.clone();
    b.sel = (0, 3);
    b.sel_end = (0, 3);
    b.dialogs.cell_sheet.ps_kind = 1;
    b.dialogs.cell_sheet.ps_op = 0;
    b.dialogs.cell_sheet.ps_skip_blanks = false;
    b.dialogs.cell_sheet.ps_transpose = false;
    b.paste_special_apply_text(&ctx, stamp);
    assert_values_only(&b, dst_sid, "special_values");

    // 3) Deferred sparse Paste Values (200x30 = 6,000 cells, cols 0..=1 populated)
    let (mut c, dst_sid) = build_case();
    c.sel = (0, 0);
    c.sel_end = (2500, 1);
    c.clip_copy(false, &ctx);
    assert!(c.clipboard.clip.as_ref().is_some_and(|cl| cl.deferred.is_some()));
    let stamp = c.clipboard.clip_stamp.clone();
    c.sel = (0, 3);
    c.sel_end = (0, 3);
    c.clip_paste(true, stamp);
    assert_values_only(&c, dst_sid, "sparse_values");

    // 4) Whole-column Paste Values
    let (mut d, dst_sid) = build_case();
    d.sel = (0, 0);
    d.sel_end = (MAX_ROWS - 1, 1);
    d.clip_copy(false, &ctx);
    let stamp = d.clipboard.clip_stamp.clone();
    d.sel = (0, 3);
    d.sel_end = (0, 3);
    d.clip_paste(true, stamp);
    assert_values_only(&d, dst_sid, "whole_col_values");
}

#[test]
fn m3a_filtered_visible_rows_equivalence_across_paste_special_sparse_and_fill() {
    use sheetcore::{
        dv::{self, DataValidation, DvKind},
        style::CellStyle,
    };
    let _env = TestEnv::new("m3a-filtered-visible-equivalence");
    let ctx = egui::Context::default();

    let make_filtered = || {
        let mut app = SheetApp::new_with_context(&ctx, None);
        let src_sid = app.wb.styles.intern(CellStyle {
            bold: true,
            ..Default::default()
        });
        let hidden_sid = app.wb.styles.intern(CellStyle {
            italic: true,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..=4 {
                sh.set(r, 0, number((r + 1) as f64));
            }
            sh.set(
                0,
                1,
                Cell {
                    value: Value::Number(10.0),
                    formula: Some("=A1*10".into()),
                },
            );
            sh.set_style(0, 1, src_sid);
            sh.dv.push(DataValidation {
                ranges: vec![(0, 1, 0, 1)],
                kind: DvKind::Whole,
                f1: "1".into(),
                f2: "100".into(),
                ..Default::default()
            });
            // Hidden rows 1 and 3 carry sentinel data/styles/DVs that MUST remain untouched.
            for hr in [1u32, 3u32] {
                sh.hidden_rows.insert(hr);
                sh.set(hr, 1, number(999.0));
                sh.set_style(hr, 1, hidden_sid);
                sh.dv.push(DataValidation {
                    ranges: vec![(hr, 1, hr, 1)],
                    kind: DvKind::List,
                    f1: r#""隐藏规则""#.into(),
                    ..Default::default()
                });
            }
        }
        (app, src_sid, hidden_sid)
    };

    let assert_filtered = |app: &SheetApp, src_sid: u16, hidden_sid: u16, label: &str| {
        let sh = app.wb.sheet(0);
        // Visible rows 2 and 4 updated identically
        for vr in [2u32, 4u32] {
            let expected_f = format!("=A{}*10", vr + 1);
            assert_eq!(sh.formula_of(vr, 1), Some(expected_f.as_str()), "{label}: vis row {vr} formula");
            assert_eq!(sh.style_of(vr, 1), src_sid, "{label}: vis row {vr} style");
            assert_eq!(
                dv::find(&sh.dv, vr, 1).map(|d| d.f2.as_str()),
                Some("100"),
                "{label}: vis row {vr} DV"
            );
        }
        // Hidden rows 1 and 3 untouched
        for hr in [1u32, 3u32] {
            assert_eq!(sh.value(hr, 1), Value::Number(999.0), "{label}: hidden row {hr} val");
            assert_eq!(sh.style_of(hr, 1), hidden_sid, "{label}: hidden row {hr} style");
            assert_eq!(
                dv::find(&sh.dv, hr, 1).map(|d| d.f1.as_str()),
                Some(r#""隐藏规则""#),
                "{label}: hidden row {hr} DV"
            );
        }
    };

    // 1) Ordinary tiled paste over filtered selection B3:B5 (visible rows 2, 4)
    let (mut a, src_sid, hidden_sid) = make_filtered();
    a.sel = (0, 1);
    a.sel_end = (0, 1);
    a.clip_copy(false, &ctx);
    let stamp = a.clipboard.clip_stamp.clone();
    a.sel = (1, 1);
    a.sel_end = (4, 1);
    a.clip_paste(false, stamp);
    assert_filtered(&a, src_sid, hidden_sid, "ordinary_filtered_paste");

    // 2) Paste Special -> All over same filtered selection
    let (mut b, src_sid, hidden_sid) = make_filtered();
    b.sel = (0, 1);
    b.sel_end = (0, 1);
    b.clip_copy(false, &ctx);
    let stamp = b.clipboard.clip_stamp.clone();
    b.sel = (1, 1);
    b.sel_end = (4, 1);
    b.dialogs.cell_sheet.ps_kind = 0;
    b.dialogs.cell_sheet.ps_op = 0;
    b.dialogs.cell_sheet.ps_skip_blanks = false;
    b.dialogs.cell_sheet.ps_transpose = false;
    b.paste_special_apply_text(&ctx, stamp);
    assert_filtered(&b, src_sid, hidden_sid, "special_filtered_paste");

    // 3) Ctrl+D fill_cmd over B1:B5 (rows 0..=4 with hidden rows 1, 3)
    let (mut c, src_sid, hidden_sid) = make_filtered();
    c.sel = (0, 1);
    c.sel_end = (4, 1);
    crate::fill_ops::fill_cmd(&mut *c, true);
    assert_filtered(&c, src_sid, hidden_sid, "fill_cmd_filtered");
}

#[test]
fn m3a_cut_move_equivalence_between_clipboard_cut_and_border_drag() {
    use sheetcore::{
        CellRef,
        cf::{CfBlock, CfKind, CfRule, Dxf},
        dv::{self, DataValidation, DvKind},
        hyperlinks::Hyperlink,
        notes::Note,
        richtext::RichRun,
        style::CellStyle,
    };
    let _env = TestEnv::new("m3a-cut-move-equivalence");
    let ctx = egui::Context::default();

    let build = || {
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sid = app.wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([220, 240, 220]),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, number(15.0));
            sh.set_style(0, 0, sid);
            sh.set_with_dynamic_declaration(
                0,
                1,
                Cell {
                    value: Value::Number(30.0),
                    formula: Some("=A1*2".into()),
                },
                true,
            );
            sh.set_style(0, 1, sid);
            // External formula referencing A1
            sh.set(
                5,
                0,
                Cell {
                    value: Value::Number(16.0),
                    formula: Some("=A1+1".into()),
                },
            );
            sh.notes.insert(
                CellRef::new(0, 0),
                Note {
                    r: 0,
                    c: 0,
                    author: "u".into(),
                    text: "moved-note".into(),
                },
            );
            sh.hyperlinks.insert(
                (0, 0),
                Hyperlink {
                    target: "https://cellan.local".into(),
                    external: true,
                    ..Default::default()
                },
            );
            sh.rich.insert(
                (0, 0),
                vec![RichRun {
                    bold: true,
                    ..RichRun::plain("15")
                }],
            );
            sh.dv.push(DataValidation {
                ranges: vec![(0, 0, 0, 1)],
                kind: DvKind::Whole,
                f1: "0".into(),
                f2: "50".into(),
                ..Default::default()
            });
            sh.cf.dxfs.push(Dxf {
                fill: Some([255, 230, 180]),
                ..Default::default()
            });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 0, 1)],
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr {
                        formula: "=A1>10".into(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            });
        }
        (app, sid)
    };

    // App 1: Ctrl+X / Ctrl+V A1:B1 -> C3:D3
    let (mut cut_app, sid) = build();
    cut_app.sel = (0, 0);
    cut_app.sel_end = (0, 1);
    cut_app.clip_copy(true, &ctx);
    let stamp = cut_app.clipboard.clip_stamp.clone();
    cut_app.sel = (2, 2);
    cut_app.sel_end = (2, 2);
    cut_app.clip_paste(false, stamp);

    // App 2: Border drag-move A1:B1 -> C3:D3
    let (mut drag_app, _) = build();
    drag_app.sel = (0, 0);
    drag_app.sel_end = (0, 1);
    crate::fill_ops::move_selection_by(&mut *drag_app, 2, 2);

    // Verify both apps match across all 10 attribute classes & undo/redo!
    for (name, app) in [("clipboard_cut", &mut cut_app), ("border_drag", &mut drag_app)] {
        let sh = app.wb.sheet(0);
        assert!(sh.get(0, 0).is_none() && sh.get(0, 1).is_none(), "{name}: source cleared");
        assert_eq!(sh.style_of(0, 0), 0, "{name}: source style cleared");
        assert!(dv::find(&sh.dv, 0, 0).is_none(), "{name}: source DV cleared");
        assert!(
            !sh.cf
                .blocks
                .iter()
                .flat_map(|b| &b.ranges)
                .any(|&(a, b, _, _)| a == 0 && b == 0),
            "{name}: source CF cleared"
        );
        assert_eq!(sh.value(2, 2), Value::Number(15.0), "{name}: dst val");
        assert_eq!(sh.style_of(2, 2), sid, "{name}: dst style");
        assert_eq!(sh.formula_of(2, 3), Some("=C3*2"), "{name}: internal formula relocated");
        assert!(sh.is_declared_dynamic_formula(2, 3), "{name}: dynamic declaration moved");
        assert_eq!(sh.formula_of(5, 0), Some("=C3+1"), "{name}: external ref relocated");
        assert_eq!(
            sh.notes.get(&CellRef::new(2, 2)).map(|n| n.text.as_str()),
            Some("moved-note"),
            "{name}: note moved"
        );
        assert_eq!(
            sh.hyperlinks.get(&(2, 2)).map(|h| h.target.as_str()),
            Some("https://cellan.local"),
            "{name}: hyperlink moved"
        );
        assert!(sh.rich.contains_key(&(2, 2)), "{name}: rich text moved");
        assert_eq!(
            dv::find(&sh.dv, 2, 2).map(|d| d.f2.as_str()),
            Some("50"),
            "{name}: DV moved"
        );
        assert!(
            sh.cf
                .blocks
                .iter()
                .flat_map(|b| &b.ranges)
                .any(|&(a, b, c, d)| 2 >= a && 2 <= c && 2 >= b && 2 <= d),
            "{name}: CF moved"
        );

        // Atomic undo restores everything at source and clears destination
        app.do_undo(false);
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(0, 0), Value::Number(15.0), "{name}: undo source val");
        assert!(sh.is_declared_dynamic_formula(0, 1), "{name}: undo dynamic");
        assert!(sh.get(2, 2).is_none(), "{name}: undo dst cleared");
        assert!(dv::find(&sh.dv, 0, 0).is_some(), "{name}: undo source DV");
        assert!(
            sh.cf
                .blocks
                .iter()
                .flat_map(|b| &b.ranges)
                .any(|&(a, b, _, _)| a == 0 && b == 0),
            "{name}: undo source CF"
        );
        assert_eq!(sh.formula_of(5, 0), Some("=A1+1"), "{name}: undo external ref");
    }
}

#[test]
fn m3a_table_auto_expand_fill_missing_only_preserves_independent_dv_and_styles() {
    use sheetcore::{
        dv::{self, DataValidation, DvKind},
        style::CellStyle,
        table::Table,
        transfer::{CellTransferPlan, CellTransferPolicy, MappedRows, SourceAxis, TransferOpKind},
    };
    let _env = TestEnv::new("m3a-table-auto-expand-fill-missing-only");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let calc_sid = app.wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([230, 240, 255]),
        ..Default::default()
    });
    let indep_sid = app.wb.styles.intern(CellStyle {
        italic: true,
        fill: Some([255, 245, 220]),
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.tables.push(Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 2, 2),
            columns: vec!["项".into(), "单价".into(), "翻倍".into()],
            header_row: true,
            totals_row: false,
            ..Default::default()
        });
        sh.set(0, 0, Cell { value: Value::Text("项".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("单价".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("翻倍".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
        sh.set(1, 1, number(10.0));
        sh.set(1, 2, Cell { value: Value::Number(20.0), formula: Some("=B2*2".into()) });
        sh.set(2, 0, Cell { value: Value::Text("B".into()), formula: None });
        sh.set(2, 1, number(15.0));
        sh.set(2, 2, Cell { value: Value::Number(30.0), formula: Some("=B3*2".into()) });
        sh.set_style(2, 2, calc_sid);
        // Table DV on cols B & C (rows 1..=2)
        sh.dv.push(DataValidation {
            ranges: vec![(1, 1, 2, 2)],
            kind: DvKind::Whole,
            f1: "1".into(),
            f2: "100".into(),
            ..Default::default()
        });
        // Row 3 (new row): col B has an independent DV, col C has an explicit style already
        sh.dv.push(DataValidation {
            ranges: vec![(3, 1, 3, 1)],
            kind: DvKind::List,
            f1: r#""独立规则""#.into(),
            ..Default::default()
        });
        sh.set_style(3, 2, indep_sid);
    }

    // Trigger TableGrowth by entering into A4 (3, 0)
    app.sel = (3, 0);
    app.sel_end = (3, 0);
    app.begin_edit(Some("C".into()));
    assert!(app.commit_edit(None));

    let sh = app.wb.sheet(0);
    assert_eq!(sh.tables[0].range, (0, 0, 3, 2));
    // Calculated column C4 got translated formula, kept explicit indep_sid (FillMissingOnly!)
    assert_eq!(sh.formula_of(3, 2), Some("=B4*2"));
    assert_eq!(sh.style_of(3, 2), indep_sid, "existing explicit style preserved");
    // B4 kept its independent DV, while C4 inherited the missing table DV!
    assert_eq!(
        dv::find(&sh.dv, 3, 1).map(|d| d.f1.as_str()),
        Some(r#""独立规则""#),
        "independent DV on B4 must not be overwritten"
    );
    assert_eq!(
        dv::find(&sh.dv, 3, 2).map(|d| d.f2.as_str()),
        Some("100"),
        "missing DV gap on C4 must be filled"
    );

    // Defensive check: even without a precomputed write_mask, FillMissingOnly policy refuses to overwrite independent DV.
    let mut sh_direct = Sheet::new("Direct");
    sh_direct.dv.push(DataValidation {
        ranges: vec![(0, 0, 0, 1)],
        kind: DvKind::Whole,
        f1: "1".into(),
        f2: "50".into(),
        ..Default::default()
    });
    sh_direct.dv.push(DataValidation {
        ranges: vec![(1, 0, 1, 0)],
        kind: DvKind::List,
        f1: r#""不可覆盖""#.into(),
        ..Default::default()
    });
    let copied = super::CopiedValidations::capture(&sh_direct, (0, 0, 0, 1), None, None);
    let unmasked_plan = CellTransferPlan::new(
        CellTransferPolicy::for_op(TransferOpKind::TableAutoExpand),
        Some(0),
        0,
        SourceAxis::Contiguous { start: 0, len: 1 },
        SourceAxis::Contiguous { start: 0, len: 2 },
        1,
        2,
        1,
        1,
        MappedRows::contiguous(1, 1).unwrap(),
        0,
        false,
        false,
        None,
    );
    copied.paste_plan(&mut sh_direct, &unmasked_plan);
    assert_eq!(
        dv::find(&sh_direct.dv, 1, 0).map(|d| d.f1.as_str()),
        Some(r#""不可覆盖""#)
    );
    assert_eq!(
        dv::find(&sh_direct.dv, 1, 1).map(|d| d.f2.as_str()),
        Some("50")
    );

    // Regression: unsorted sh.dv (row 5 before row 1) AND overlapping multi-row + single-row rules
    // must BOTH be preserved intact by unmasked FillMissingOnly paste_plan.
    let mut sh_unsorted = Sheet::new("UnsortedDirect");
    sh_unsorted.dv.push(DataValidation {
        ranges: vec![(0, 0, 0, 3)],
        kind: DvKind::Whole,
        f1: "1".into(),
        f2: "50".into(),
        ..Default::default()
    });
    sh_unsorted.dv.push(DataValidation {
        ranges: vec![(5, 0, 5, 1)],
        kind: DvKind::List,
        f1: r#""Row5""#.into(),
        ..Default::default()
    });
    sh_unsorted.dv.push(DataValidation {
        ranges: vec![(0, 0, 5, 0)],
        kind: DvKind::List,
        f1: r#""MultiRowColA""#.into(),
        ..Default::default()
    });
    sh_unsorted.dv.push(DataValidation {
        ranges: vec![(1, 2, 1, 2)],
        kind: DvKind::List,
        f1: r#""SingleRowColC""#.into(),
        ..Default::default()
    });
    let copied4 = super::CopiedValidations::capture(&sh_unsorted, (0, 0, 0, 3), None, None);
    let plan4 = CellTransferPlan::new(
        CellTransferPolicy::for_op(TransferOpKind::TableAutoExpand),
        Some(0),
        0,
        SourceAxis::Contiguous { start: 0, len: 1 },
        SourceAxis::Contiguous { start: 0, len: 4 },
        1,
        4,
        1,
        1,
        MappedRows::contiguous(1, 1).unwrap(),
        0,
        false,
        false,
        None,
    );
    copied4.paste_plan(&mut sh_unsorted, &plan4);
    // Col 0 (multi-row rule) & Col 2 (single-row rule) must stay untouched; Cols 1 & 3 filled!
    assert_eq!(
        dv::find(&sh_unsorted.dv, 1, 0).map(|d| d.f1.as_str()),
        Some(r#""MultiRowColA""#),
        "multi-row DV on col A must not be overwritten"
    );
    assert_eq!(
        dv::find(&sh_unsorted.dv, 1, 2).map(|d| d.f1.as_str()),
        Some(r#""SingleRowColC""#),
        "single-row DV on col C must not be overwritten"
    );
    assert_eq!(
        dv::find(&sh_unsorted.dv, 1, 1).map(|d| d.f2.as_str()),
        Some("50"),
        "uncovered gap col B must be filled"
    );
    assert_eq!(
        dv::find(&sh_unsorted.dv, 1, 3).map(|d| d.f2.as_str()),
        Some("50"),
        "uncovered gap col D must be filled"
    );
    assert_eq!(
        dv::find(&sh_unsorted.dv, 5, 1).map(|d| d.f1.as_str()),
        Some(r#""Row5""#),
        "unrelated row 5 DV must stay intact"
    );
}

#[test]
fn m53a_unified_access_requirements_atomic_zero_residue_across_content_format_width_and_cut_source() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use crate::office_clipboard::{OfficeBlock, OfficeCell};
    use sheetcore::protection::SheetProtection;
    use sheetcore::richtext::RichRun;
    use sheetcore::style::CellStyle;

    let env = TestEnv::new("m53a-access-zero-residue");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

    let unlocked_plain = host
        .wb
        .styles
        .intern(CellStyle { locked: false, ..Default::default() });
    let unlocked_bold = host
        .wb
        .styles
        .intern(CellStyle { locked: false, bold: true, ..Default::default() });
    let locked_hidden = host
        .wb
        .styles
        .intern(CellStyle { locked: true, hidden: true, ..Default::default() });
    let rich_runs = vec![
        RichRun { bold: true, ..RichRun::plain("Hi") },
        RichRun::plain("!"),
    ];

    {
        let sh = host.wb.sheet_mut(0);
        // Use clean columns E (4), F (5), G (6) untouched by `sort_apps_with_baseline`'s A1 seed.
        // Source E1:E2 (unlocked, row 1 bold + rich text on E1, wider col E).
        sh.set_col_style(4, unlocked_plain);
        sh.set_col_style(5, unlocked_plain);
        sh.set_col_style(6, unlocked_plain);
        sh.set(0, 4, Cell { value: Value::text("Hi!"), formula: None });
        sh.rich.insert((0, 4), rich_runs.clone());
        sh.set(1, 4, number(22.0));
        sh.set_style(1, 4, unlocked_bold);
        sh.cols.set(4, 148.0);
        // Target F1:F2: F1 unlocked, F2 locked+hidden formula -> mixed content lock!
        sh.set(0, 5, Cell { value: Value::text("keep-f1"), formula: None });
        sh.set(1, 5, formula("=100+5"));
        sh.set_style(1, 5, locked_hidden);
        // Target G1:G2: fully unlocked plain (explicit style on G2 so whole-column undo is representable).
        sh.set(0, 6, Cell { value: Value::text("keep-g1"), formula: None });
        sh.set(1, 6, number(88.0));
        sh.set_style(1, 6, unlocked_plain);
    }
    host.recalc_and_broadcast(&[(0, 0, 4), (0, 1, 4), (0, 0, 5), (0, 1, 5), (0, 0, 6), (0, 1, 6)]);
    until(&mut host, &mut guest, |_, g| {
        let sh = g.wb.sheet(0);
        sh.value(0, 5) == Value::text("keep-f1")
            && sh.value(1, 5) == Value::Number(105.0)
            && sh.value(0, 6) == Value::text("keep-g1")
            && sh.value(1, 6) == Value::Number(88.0)
    });

    // Copy E1:E2 before protecting sheet 0.
    host.sel = (0, 4);
    host.sel_end = (1, 4);
    host.clip_copy(false, &ctx);
    let stamp = host.clipboard.clip_stamp.clone();

    host.wb.sheet_mut(0).protection = Some(SheetProtection::default());
    host.wb.dirty = false;
    let undo0 = host.undo.depth();
    let gen0 = host.doc_gen;
    let styles0 = host.wb.styles.len();
    let clock0 = host.doc.collab.peer.as_ref().unwrap().clock;

    let assert_zero_residue = |host: &mut SheetApp, guest: &mut SheetApp, tag: &str| {
        let sh = host.wb.sheet(0);
        assert!(host.status.contains("受保护"), "{tag}: {}", host.status);
        assert_eq!(sh.value(0, 5), Value::text("keep-f1"), "{tag}: F1 mutated");
        assert_eq!(sh.formula_of(1, 5), Some("=100+5"), "{tag}: F2 formula mutated");
        assert_eq!(sh.style_of(1, 5), locked_hidden, "{tag}: F2 style mutated");
        assert_eq!(sh.value(0, 6), Value::text("keep-g1"), "{tag}: G1 mutated");
        assert_eq!(sh.value(1, 6), Value::Number(88.0), "{tag}: G2 mutated");
        assert_eq!(sh.style_of(1, 6), unlocked_plain, "{tag}: G2 style mutated");
        assert!(!sh.rich.contains_key(&(0, 5)), "{tag}: F1 rich mutated");
        assert!(!sh.rich.contains_key(&(0, 6)), "{tag}: G1 rich mutated");
        assert!(sh.merges.is_empty(), "{tag}: merges mutated");
        assert_eq!(host.wb.styles.len(), styles0, "{tag}: style pool leaked");
        assert_eq!(host.undo.depth(), undo0, "{tag}: undo pushed");
        assert!(!host.wb.dirty, "{tag}: wb.dirty set");
        assert_eq!(host.doc_gen, gen0, "{tag}: doc_gen bumped");
        assert_eq!(
            host.doc.collab.peer.as_ref().unwrap().clock,
            clock0,
            "{tag}: outbound collab op leaked"
        );
        host.poll_net();
        guest.poll_net();
        assert_eq!(guest.wb.sheet(0).value(0, 5), Value::text("keep-f1"), "{tag}: guest F1 drifted");
        assert_eq!(guest.wb.sheet(0).value(0, 6), Value::text("keep-g1"), "{tag}: guest G1 drifted");
    };

    // 1) Content denial (mixed unlocked F1 + locked F2) across ordinary, special, Office HTML, XMLSS, whole-column.
    host.sel = (0, 5);
    host.sel_end = (0, 5);
    host.clip_paste(true, stamp.clone());
    assert_zero_residue(&mut host, &mut guest, "content-ordinary-values");

    host.dialogs.cell_sheet.ps_kind = 1; // Values
    host.paste_special_apply_text(&ctx, stamp.clone());
    assert_zero_residue(&mut host, &mut guest, "content-special-values");

    let html_block = OfficeBlock {
        rows: vec![
            vec![OfficeCell { text: "X1".into(), ..Default::default() }],
            vec![OfficeCell { text: "X2".into(), bold: true, ..Default::default() }],
        ],
    };
    assert!(host.paste_office_block(&html_block));
    assert_zero_residue(&mut host, &mut guest, "content-office-html");

    let xml = r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
        <Styles><Style ss:ID="s1"><Font ss:Bold="1"/></Style></Styles>
        <Worksheet><Table><Row><Cell ss:StyleID="s1" ss:MergeDown="1"><Data ss:Type="Number">99</Data></Cell></Row>
        <Row/></Table></Worksheet></Workbook>"#;
    let sparse_xml = sheetcore::clipboard_xmlss::parse_sparse_ext(xml, false).unwrap();
    assert!(host.paste_sparse_xmlss_ext(&sparse_xml, false));
    assert_zero_residue(&mut host, &mut guest, "content-sparse-xmlss");

    let copied_wb = host.wb.clone();
    host.paste_full_columns(&copied_wb, 4, 4, true);
    assert_zero_residue(&mut host, &mut guest, "content-whole-column");

    // 2) Format denial on unlocked G1:G2 (FormatCells = false).
    host.sel = (0, 6);
    host.sel_end = (0, 6);
    host.clip_paste(false, stamp.clone());
    assert_zero_residue(&mut host, &mut guest, "format-ordinary");

    host.dialogs.cell_sheet.ps_kind = 3; // Formats
    host.paste_special_apply_text(&ctx, stamp.clone());
    assert_zero_residue(&mut host, &mut guest, "format-special-formats");

    assert!(host.paste_office_block(&html_block));
    assert_zero_residue(&mut host, &mut guest, "format-office-html");

    assert!(host.paste_sparse_xmlss_ext(&sparse_xml, false));
    assert_zero_residue(&mut host, &mut guest, "format-sparse-xmlss");

    host.paste_full_columns(&copied_wb, 4, 4, false);
    assert_zero_residue(&mut host, &mut guest, "format-whole-column");

    // 3) Column-width denial: FormatColumns = false MUST reject even when FormatCells = true!
    host.wb.sheet_mut(0).protection.as_mut().unwrap().perms.format_cells = true;
    let orig_g_width = host.wb.sheet(0).cols.size(6);
    host.dialogs.cell_sheet.ps_kind = 5; // Paste Widths
    host.paste_special_apply_text(&ctx, stamp.clone());
    assert_zero_residue(&mut host, &mut guest, "width-denied-despite-format-cells");
    assert!((host.wb.sheet(0).cols.size(6) - orig_g_width).abs() < 0.01);

    // 4) Cut source denial (source_clear):
    //    (a) Cut from protected source with FormatCells = false (non-default style on unlocked source) -> atomic reject;
    //    (b) Cut from protected source with locked cell -> atomic reject.
    let mut local = SheetApp::new_with_context(&ctx, None);
    local.wb.sheets.push(Sheet::new("Dest"));
    let loc_unlocked = local
        .wb
        .styles
        .intern(CellStyle { locked: false, ..Default::default() });
    let loc_bold = local
        .wb
        .styles
        .intern(CellStyle { locked: false, bold: true, ..Default::default() });
    {
        let sh0 = local.wb.sheet_mut(0);
        sh0.set(0, 0, number(10.0));
        sh0.set_style(0, 0, loc_unlocked);
        sh0.set(1, 0, number(20.0));
        sh0.set_style(1, 0, loc_bold);
        sh0.rich.insert((0, 0), rich_runs.clone());
        sh0.set(0, 1, number(30.0)); // stays default locked (style 0)
    }
    local.sel = (0, 0);
    local.sel_end = (1, 0);
    local.clip_copy(true, &ctx);
    let cut_stamp = local.clipboard.clip_stamp.clone();
    local.wb.sheet_mut(0).protection = Some(SheetProtection::default());
    local.switch_sheet_view(1);
    local.sel = (0, 0);
    local.sel_end = (0, 0);
    local.wb.dirty = false;
    let loc_gen0 = local.doc_gen;
    let loc_undo0 = local.undo.depth();

    local.clip_paste(false, cut_stamp);
    assert!(local.status.contains("受保护"), "{}", local.status);
    assert_eq!(local.wb.sheet(0).value(0, 0), Value::Number(10.0));
    assert_eq!(local.wb.sheet(0).value(1, 0), Value::Number(20.0));
    assert_eq!(local.wb.sheet(0).style_of(1, 0), loc_bold);
    assert_eq!(local.wb.sheet(0).rich.get(&(0, 0)), Some(&rich_runs));
    assert_eq!(local.wb.sheet(1).value(0, 0), Value::Empty);
    assert!(local.clipboard.clip.as_ref().is_some_and(|c| c.cut));
    assert_eq!(local.undo.depth(), loc_undo0);
    assert!(!local.wb.dirty);
    assert_eq!(local.doc_gen, loc_gen0);

    // Cut locked cell B1 -> also atomic zero residue.
    local.switch_sheet_view(0);
    local.sel = (0, 1);
    local.sel_end = (0, 1);
    local.clip_copy(true, &ctx);
    let locked_cut_stamp = local.clipboard.clip_stamp.clone();
    local.switch_sheet_view(1);
    local.sel = (0, 1);
    local.sel_end = (0, 1);
    local.wb.dirty = false;
    let loc_gen1 = local.doc_gen;
    local.clip_paste(false, locked_cut_stamp);
    assert!(local.status.contains("受保护"), "{}", local.status);
    assert_eq!(local.wb.sheet(0).value(0, 1), Value::Number(30.0));
    assert_eq!(local.wb.sheet(1).value(0, 1), Value::Empty);
    assert!(local.clipboard.clip.as_ref().is_some_and(|c| c.cut));
    assert_eq!(local.undo.depth(), loc_undo0);
    assert!(!local.wb.dirty);
    assert_eq!(local.doc_gen, loc_gen1);

    // 5) Positive contracts:
    //    (a) FormatColumns = true with FormatCells = false ALLOWS PasteWidths + Undo/Redo!
    {
        let p = host.wb.sheet_mut(0).protection.as_mut().unwrap();
        p.perms.format_cells = false;
        p.perms.format_columns = true;
    }
    host.sel = (0, 6);
    host.sel_end = (0, 6);
    host.dialogs.cell_sheet.ps_kind = 5;
    host.paste_special_apply_text(&ctx, stamp.clone());
    assert!((host.wb.sheet(0).cols.size(6) - 148.0).abs() < 0.5, "{}", host.status);
    assert!(host.wb.dirty);
    assert!(host.apply_undo(false), "{}", host.status);
    assert!((host.wb.sheet(0).cols.size(6) - orig_g_width).abs() < 0.5);

    //    (b) PasteValues on unlocked G1:G2 strips source rich text & preserves target plain style.
    host.clip_paste(true, stamp.clone());
    assert_eq!(host.wb.sheet(0).value(0, 6), Value::text("Hi!"), "{}", host.status);
    assert_eq!(host.wb.sheet(0).value(1, 6), Value::Number(22.0));
    assert!(!host.wb.sheet(0).rich.contains_key(&(0, 6)));
    assert_eq!(host.wb.sheet(0).style_of(1, 6), unlocked_plain);

    //    (c) PasteFormats when FormatCells = true preserves locked & hidden flags on F2.
    host.wb.sheet_mut(0).protection.as_mut().unwrap().perms.format_cells = true;
    host.sel = (0, 5);
    host.sel_end = (0, 5);
    host.dialogs.cell_sheet.ps_kind = 3;
    host.paste_special_apply_text(&ctx, stamp.clone());
    let f2_st = host.wb.styles.get(host.wb.sheet(0).style_of(1, 5));
    assert!(f2_st.bold && f2_st.locked && f2_st.hidden, "{}", host.status);

    //    (d) Strict no-op paste on unprotected sheet does not dirty wb, push undo, or bump doc_gen.
    host.wb.sheet_mut(0).protection = None;
    host.wb.dirty = false;
    let noop_undo = host.undo.depth();
    let noop_gen = host.doc_gen;
    host.sel = (0, 6);
    host.sel_end = (1, 6);
    host.clip_copy(false, &ctx);
    let noop_stamp = host.clipboard.clip_stamp.clone();
    host.sel = (0, 6);
    host.sel_end = (0, 6);
    host.clip_paste(false, noop_stamp);
    assert_eq!(host.undo.depth(), noop_undo);
    assert!(!host.wb.dirty);
    assert_eq!(host.doc_gen, noop_gen);
}

#[test]
fn m53a_sparse_large_and_whole_column_non_materialized_preflight_commit_undo_and_collab() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use sheetcore::protection::SheetProtection;
    use sheetcore::richtext::RichRun;
    use sheetcore::style::CellStyle;
    use sheetcore::sync::MAX_ROWS;

    let env = TestEnv::new("m53a-sparse-col-fastpath");
    let ctx = egui::Context::default();

    // Part A: OversizedTiled (>500k rows) + Streaming CoW deferred paste (>16k rows)
    // detect a single deep locked cell via AccessRequirements::with_content_rect (zero materialization)
    // and leave zero residue; once unlocked, commit via commit_cow_batch_tx with full Undo/Redo.
    {
        let mut app = SheetApp::new_with_context(&ctx, None);
        let unlocked = app
            .wb
            .styles
            .intern(CellStyle { locked: false, ..Default::default() });
        let locked = app
            .wb
            .styles
            .intern(CellStyle { locked: true, ..Default::default() });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set_col_style(0, unlocked);
            sh.set_col_style(1, unlocked);
            sh.set_col_style(2, unlocked);
            sh.set(0, 0, number(7.0));
            sh.set_style(500_000, 1, locked); // Single locked cell deep in column B!
        }
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.clip_copy(false, &ctx);
        let stamp = app.clipboard.clip_stamp.clone();
        app.wb.sheet_mut(0).protection = Some(SheetProtection::default());
        app.wb.dirty = false;
        let gen0 = app.doc_gen;
        let undo0 = app.undo.depth();

        // 1) Million-row OversizedTiled paste onto B1:B600000 hits deep locked B500001 -> zero residue.
        app.sel = (0, 1);
        app.sel_end = (599_999, 1);
        app.clip_paste(true, stamp.clone());
        assert!(app.status.contains("受保护"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen0);

        // Unlock B500001 -> OversizedTiled commits via commit_cow_batch_tx + roundtrips Undo/Redo.
        app.wb.sheet_mut(0).set_style(500_000, 1, unlocked);
        app.clip_paste(true, stamp);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(7.0), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(500_000, 1), Value::Number(7.0));
        assert!(app.wb.dirty);
        assert_ne!(app.doc_gen, gen0);
        assert_eq!(app.undo.depth().0, undo0.0 + 1);
        assert!(app.apply_undo(false), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(500_000, 1), Value::Empty);
        assert!(app.apply_undo(true), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(500_000, 1), Value::Number(7.0));

        // 2) Deferred sparse cut (> 4096 rows) commits via commit_move_references_tx with external ref + rich runs!
        let mut cut_app = SheetApp::new_with_context(&ctx, None);
        let runs = vec![RichRun { bold: true, ..RichRun::plain("MoveMe") }];
        {
            let sh = cut_app.wb.sheet_mut(0);
            sh.set(0, 2, Cell { value: Value::text("MoveMe"), formula: None });
            sh.rich.insert((0, 2), runs.clone());
            sh.set(4_100, 2, number(42.0));
            sh.set(0, 5, formula("=C4101*2"));
        }
        cut_app.recalc_all_and_deps_adaptive();
        assert_eq!(cut_app.wb.sheet(0).value(0, 5), Value::Number(84.0));
        cut_app.sel = (0, 2);
        cut_app.sel_end = (4_100, 2);
        cut_app.clip_copy(true, &ctx);
        assert!(cut_app.clipboard.clip.as_ref().is_some_and(|c| c.deferred.is_some() && c.cut));
        cut_app.sel = (0, 3);
        cut_app.sel_end = (0, 3);
        cut_app.wb.dirty = false;
        let cut_gen0 = cut_app.doc_gen;
        cut_app.clip_paste(false, None);
        assert!(cut_app.clipboard.clip.is_none(), "cut clip cleared after sparse cut");
        assert!(cut_app.wb.dirty);
        assert_ne!(cut_app.doc_gen, cut_gen0);
        assert_eq!(cut_app.wb.sheet(0).value(0, 2), Value::Empty);
        assert_eq!(cut_app.wb.sheet(0).value(4_100, 2), Value::Empty);
        assert_eq!(cut_app.wb.sheet(0).value(0, 3), Value::text("MoveMe"));
        assert_eq!(cut_app.wb.sheet(0).rich.get(&(0, 3)), Some(&runs));
        assert_eq!(cut_app.wb.sheet(0).value(4_100, 3), Value::Number(42.0));
        assert_eq!(cut_app.wb.sheet(0).formula_of(0, 5), Some("=D4101*2"));
        assert_eq!(cut_app.wb.sheet(0).value(0, 5), Value::Number(84.0));
        // Undo & Redo restore source, destination, rich text, and external formula atomically.
        assert!(cut_app.apply_undo(false), "{}", cut_app.status);
        assert_eq!(cut_app.wb.sheet(0).value(4_100, 2), Value::Number(42.0));
        assert_eq!(cut_app.wb.sheet(0).rich.get(&(0, 2)), Some(&runs));
        assert_eq!(cut_app.wb.sheet(0).value(4_100, 3), Value::Empty);
        assert_eq!(cut_app.wb.sheet(0).formula_of(0, 5), Some("=C4101*2"));
        assert!(cut_app.apply_undo(true), "{}", cut_app.status);
        assert_eq!(cut_app.wb.sheet(0).value(4_100, 3), Value::Number(42.0));
        assert_eq!(cut_app.wb.sheet(0).rich.get(&(0, 3)), Some(&runs));
        assert_eq!(cut_app.wb.sheet(0).formula_of(0, 5), Some("=D4101*2"));
    }

    // Part B: Whole-column paste in live collaboration room:
    // deep peer edit lock at row 900_000 rejects atomically via AccessRequirements::with_content_rect;
    // after release, commits cleanly, broadcasts live to guest, and roundtrips Undo/Redo on both peers.
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    let mut accent = host.wb.styles.get(0).clone();
    accent.bold = true;
    accent.fill = Some([220, 240, 255]);
    let accent_sid = host.wb.styles.intern(accent.clone());
    {
        let sh = host.wb.sheet_mut(0);
        sh.set(0, 0, number(15.0));
        sh.set(1, 0, formula("=A1*3"));
        sh.set_style(0, 0, accent_sid);
        sh.set(900_000, 2, number(777.0)); // Tail value to be cleared in target col C.
    }
    host.recalc_and_broadcast(&[(0, 0, 0), (0, 1, 0), (0, 900_000, 2)]);
    host.broadcast_cell_styles(&[(0, 0, 0)]);
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(1, 0) == Value::Number(45.0)
            && g.wb.sheet(0).value(900_000, 2) == Value::Number(777.0)
    });

    // Guest locks C900001 (row 900_000, col 2).
    guest.editor.edit_sel = Some((900_000, 2));
    guest.doc.collab.pending_edit = Some("777".into());
    guest.net.as_ref().unwrap().request_lock(0, 900_000, 2, "G");
    until(&mut host, &mut guest, |h, g| {
        h.lock_holder_on(0, 900_000, 2).is_some()
            && h.net
                .as_ref()
                .unwrap()
                .host_lock_conflict_rect(0, (0, 2, MAX_ROWS - 1, 2))
                .is_some()
            && g.doc.collab.my_lock == Some((0, 900_000, 2))
    });

    let source_wb = host.wb.clone();
    host.sel = (0, 2);
    host.sel_end = (0, 2);
    host.wb.dirty = false;
    let undo0 = host.undo.depth();
    let gen0 = host.doc_gen;
    host.paste_full_columns(&source_wb, 0, 0, false);
    assert!(host.status.contains("G"), "{}", host.status);
    assert_eq!(host.wb.sheet(0).value(0, 2), Value::Empty);
    assert_eq!(host.wb.sheet(0).value(900_000, 2), Value::Number(777.0));
    assert_eq!(host.undo.depth(), undo0);
    assert!(!host.wb.dirty);
    assert_eq!(host.doc_gen, gen0);

    // Release peer lock -> whole-column paste commits & converges on guest, including Undo/Redo!
    guest.net.as_ref().unwrap().release_lock(0, 900_000, 2);
    guest.doc.collab.my_lock = None;
    until(&mut host, &mut guest, |h, _| {
        h.lock_holder_on(0, 900_000, 2).is_none()
            && h.net
                .as_ref()
                .unwrap()
                .host_lock_conflict_rect(0, (0, 2, MAX_ROWS - 1, 2))
                .is_none()
    });

    host.paste_full_columns(&source_wb, 0, 0, false);
    assert!(host.wb.dirty);
    assert_eq!(host.undo.depth().0, undo0.0 + 1);
    until(&mut host, &mut guest, |h, g| {
        for sh in [h.wb.sheet(0), g.wb.sheet(0)] {
            if sh.value(0, 2) != Value::Number(15.0)
                || sh.formula_of(1, 2) != Some("=C1*3")
                || sh.value(1, 2) != Value::Number(45.0)
                || sh.value(900_000, 2) != Value::Empty
            {
                return false;
            }
        }
        g.wb.styles.get(g.wb.sheet(0).style_of(0, 2)) == &accent
    });

    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(0, 2) == Value::Empty
            && h.wb.sheet(0).value(900_000, 2) == Value::Number(777.0)
            && g.wb.sheet(0).value(0, 2) == Value::Empty
            && g.wb.sheet(0).value(900_000, 2) == Value::Number(777.0)
    });

    assert!(host.apply_undo(true), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(1, 2) == Value::Number(45.0)
            && h.wb.sheet(0).value(900_000, 2) == Value::Empty
            && g.wb.sheet(0).value(1, 2) == Value::Number(45.0)
            && g.wb.sheet(0).value(900_000, 2) == Value::Empty
    });
}

#[test]
fn m53a_paste_cut_family_zero_raw_undo_and_dirty_ratchet_locked() {
    use crate::arch_guard_tests::{Delim, TokenKind, parse_production_source};

    let _env = TestEnv::new("m53a-zero-raw-ratchet");
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();

    let paste_cut_files = [
        "crates/app/src/clipboard.rs",
        "crates/app/src/clipboard/copy.rs",
        "crates/app/src/clipboard/cut.rs",
        "crates/app/src/clipboard/format_access.rs",
        "crates/app/src/clipboard/notes.rs",
        "crates/app/src/clipboard/office.rs",
        "crates/app/src/clipboard/paste.rs",
        "crates/app/src/clipboard/room_paste.rs",
        "crates/app/src/clipboard/rules.rs",
        "crates/app/src/clipboard/rules/validation.rs",
        "crates/app/src/clipboard/run_history.rs",
        "crates/app/src/clipboard/sparse.rs",
        "crates/app/src/clipboard/special.rs",
        "crates/app/src/clipboard/validation_options.rs",
        "crates/app/src/column_clip.rs",
    ];

    let mut violations = Vec::new();
    for rel in paste_cut_files {
        let src = std::fs::read_to_string(root.join(rel))
            .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));
        let parsed = parse_production_source(&src);
        let tokens = &parsed.tokens;
        for i in 0..tokens.len().saturating_sub(4) {
            // Pattern 1: `.undo.push*(`
            if tokens[i].kind == TokenKind::Dot
                && tokens[i + 1].kind == TokenKind::Ident("undo")
                && tokens[i + 2].kind == TokenKind::Dot
                && let TokenKind::Ident(method) = tokens[i + 3].kind
                && method.starts_with("push")
                && tokens[i + 4].kind == TokenKind::Open(Delim::Paren)
            {
                let line = tokens[i + 3].line;
                violations.push(format!("{rel}:{line} [raw undo.{method}]: {}", parsed.snippet(line)));
            }
            // Pattern 2: `wb.dirty = true`
            if tokens[i].kind == TokenKind::Ident("wb")
                && tokens[i + 1].kind == TokenKind::Dot
                && tokens[i + 2].kind == TokenKind::Ident("dirty")
                && tokens[i + 3].kind == TokenKind::Eq
                && tokens[i + 4].kind == TokenKind::Ident("true")
            {
                let line = tokens[i + 2].line;
                violations.push(format!("{rel}:{line} [raw wb.dirty = true]: {}", parsed.snippet(line)));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "M5.3a paste/cut family must have 0 raw undo.push* and 0 raw wb.dirty = true:\n{}",
        violations.join("\n")
    );
}

#[test]
fn copy_and_cut_status_uses_excel_a1_notation() {
    assert_eq!(
        super::copy::format_copy_status(false, (0, 0, 4, 2)),
        "已复制 A1:C5（5 行 × 3 列）"
    );
    assert_eq!(
        super::copy::format_copy_status(true, (1, 1, 1, 1)),
        "已剪切 B2（1 行 × 1 列）"
    );
    assert_eq!(
        super::copy::format_copy_status(false, (9, 27, 9, 27)),
        "已复制 AB10（1 行 × 1 列）"
    );

    let _env = TestEnv::new("copy-status-a1");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    app.sel = (0, 0);
    app.sel_end = (4, 2);
    app.clip_copy(false, &ctx);
    assert_eq!(app.status, "已复制 A1:C5（5 行 × 3 列）");
    assert!(!app.status.contains("(0, 0"), "不得暴露内部元组坐标：{}", app.status);

    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.clip_copy(true, &ctx);
    assert_eq!(app.status, "已剪切 B2（1 行 × 1 列）");
}

#[test]
fn paste_values_visible_skips_filter_manual_rows_hidden_cols_preserves_styles_and_roundtrips() {
    use sheetcore::dv::{self, DataValidation, DvKind};
    use sheetcore::notes::Note;
    use sheetcore::richtext::RichRun;
    use sheetcore::style::CellStyle;

    let env = TestEnv::new("paste-values-visible-full");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    let styled_id = app.wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([220, 245, 225]),
        format: "#,##0.00".into(),
        ..Default::default()
    });
    let rich_runs = vec![
        RichRun { bold: true, ..RichRun::plain("Val") },
        RichRun::plain("ue"),
    ];
    let hidden_rich_runs = vec![
        RichRun { bold: true, ..RichRun::plain("Keep") },
        RichRun::plain("Hidden"),
    ];

    {
        let sh = app.wb.sheet_mut(0);
        // Source formulas on cols A (0) and B (1), rows 0..=4:
        // Row 1 is AutoFilter-hidden; Row 3 is manually hidden; Col 4 (E) is hidden in target!
        for r in 0..5u32 {
            let a = (r + 1) as f64 * 10.0;
            sh.set(r, 0, formula(&format!("={a}+1")));
            sh.set(r, 1, formula(&format!("={a}+2")));
        }
        // Target area cols D (3), E (4 - HIDDEN), F (5), rows 0..=4:
        for r in 0..5u32 {
            for c in 3..=5u32 {
                sh.set(r, c, formula(&format!("=900+{r}*10+{c}")));
                sh.set_style(r, c, styled_id);
            }
        }
        // Put character-level rich text on visible cell D1 (0, 3) and hidden cell D2 (1, 3),
        // plus a note and DV rule on D1 to prove metadata/style are preserved while rich runs strip.
        sh.set(0, 3, Cell { value: Value::Text("Value".into()), formula: None });
        sh.rich.insert((0, 3), rich_runs.clone());
        sh.set(1, 3, Cell { value: Value::Text("KeepHidden".into()), formula: None });
        sh.rich.insert((1, 3), hidden_rich_runs.clone());
        sh.notes.insert(
            sheetcore::model::CellRef::new(0, 3),
            Note { r: 0, c: 3, author: "A".into(), text: "KeepNote".into() },
        );
        sh.dv.push(DataValidation {
            ranges: vec![(0, 3, 4, 5)],
            kind: DvKind::Whole,
            f1: "0".into(),
            f2: "9999".into(),
            ..Default::default()
        });
        sh.hidden_rows.insert(1);
        sh.hidden_rows_user.insert(3);
        sh.hidden_cols.insert(4);
    }
    sheetcore::formula::recalc_all(&mut app.wb);

    // 1) Copy filtered A1:B5 -> copies 3 visible rows (0, 2, 4) x 2 cols = [[11,12],[31,32],[51,52]].
    app.sel = (0, 0);
    app.sel_end = (4, 1);
    app.clip_copy(false, &ctx);

    // Select D1:F5 (visible rows [0, 2, 4] x visible cols [3, 5]) and invoke via real Ribbon action!
    app.sel = (0, 3);
    app.sel_end = (4, 5);
    app.ribbon_action("PasteValuesVisible", &ctx);

    let verify_pasted = |wb: &sheetcore::Workbook, tag: &str| {
        let sh = wb.sheet(0);
        // Visible target cells received evaluated plain values, formulas stripped, styles/metadata kept!
        for &(r, c, expected) in &[
            (0, 3, 11.0),
            (0, 5, 12.0),
            (2, 3, 31.0),
            (2, 5, 32.0),
            (4, 3, 51.0),
            (4, 5, 52.0),
        ] {
            assert_eq!(sh.value(r, c), Value::Number(expected), "{tag} ({r},{c}) value");
            assert!(sh.formula_of(r, c).is_none(), "{tag} ({r},{c}) formula must be stripped");
            assert_eq!(wb.styles.get(sh.style_of(r, c)).format, "#,##0.00", "{tag} ({r},{c}) format kept");
            assert!(wb.styles.get(sh.style_of(r, c)).bold, "{tag} ({r},{c}) bold kept");
        }
        assert!(!sh.rich.contains_key(&(0, 3)), "{tag} visible rich runs must be stripped");
        assert!(sh.notes.contains_key(&sheetcore::model::CellRef::new(0, 3)), "{tag} note kept");
        assert!(dv::find(&sh.dv, 0, 3).is_some(), "{tag} DV kept");

        // AutoFilter-hidden row 1, manually hidden row 3, AND hidden column 4 must be 100% untouched!
        assert_eq!(sh.value(1, 3), Value::Text("KeepHidden".into()), "{tag} hidden row 1 D2");
        assert_eq!(sh.rich.get(&(1, 3)), Some(&hidden_rich_runs), "{tag} hidden row 1 rich runs kept");
        assert_eq!(sh.formula_of(1, 5), Some("=900+1*10+5"), "{tag} hidden row 1 F2 formula");
        assert_eq!(sh.formula_of(3, 3), Some("=900+3*10+3"), "{tag} manual hidden row 3 D4 formula");
        assert_eq!(sh.formula_of(3, 5), Some("=900+3*10+5"), "{tag} manual hidden row 3 F4 formula");
        for r in 0..5u32 {
            assert_eq!(
                sh.formula_of(r, 4),
                Some(format!("=900+{r}*10+4").as_str()),
                "{tag} hidden col E row {r} formula"
            );
        }
    };
    verify_pasted(&app.wb, "after-paste");

    // 2) Single-step Undo restores exact original formulas & rich text; Redo re-applies.
    assert!(app.apply_undo(false), "undo must succeed");
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("Value".into()));
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 3)), Some(&rich_runs));
    assert_eq!(app.wb.sheet(0).formula_of(2, 3), Some("=900+2*10+3"));
    assert_eq!(app.wb.sheet(0).formula_of(4, 5), Some("=900+4*10+5"));
    assert!(app.apply_undo(true), "redo must succeed");
    verify_pasted(&app.wb, "after-redo");

    // 3) Save & reopen XLSX roundtrip preserves visible values and hidden formulas.
    let path = env.path("paste-values-visible.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    verify_pasted(&reopened, "after-reopen");

    // 4) Same-text rich stripping: paste plain "KeepText" over rich "KeepText" via CtxAct::PasteValuesVisible.
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 7, Cell { value: Value::Text("Value".into()), formula: None });
        sh.set(0, 8, Cell { value: Value::Text("Value".into()), formula: None });
        sh.rich.insert((0, 8), rich_runs.clone());
    }
    app.sel = (0, 7);
    app.sel_end = (0, 7);
    app.clip_copy(false, &ctx);
    app.sel = (0, 8);
    app.sel_end = (0, 8);
    app.ctx_menu_run(crate::CtxAct::PasteValuesVisible, 0, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 8), Value::Text("Value".into()));
    assert!(!app.wb.sheet(0).rich.contains_key(&(0, 8)), "same-text rich runs must be cleared");
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 8)), Some(&rich_runs), "undo must restore same-text rich runs");

    // 5) Manual-only hidden row (NO AutoFilter!) + 1x1 tiling + Alt+; Cartesian multi-selection + external TSV/XMLSS.
    let mut manual_app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();
    {
        let sh = manual_app.wb.sheet_mut(0);
        sh.set(0, 0, number(77.0));
        for r in 0..5u32 {
            for c in 1..=3u32 {
                sh.set(r, c, number((r * 10 + c) as f64));
            }
        }
        sh.hidden_rows_user.insert(1); // ONLY manual hidden row (sh.hidden_rows is empty!)
        sh.hidden_cols.insert(2); // Col C hidden
    }
    manual_app.sel = (0, 0);
    manual_app.sel_end = (0, 0);
    manual_app.clip_copy(false, &ctx);
    manual_app.sel = (0, 1);
    manual_app.sel_end = (3, 3);
    manual_app.paste_values_visible(&ctx);
    for &(r, c) in &[(0, 1), (0, 3), (2, 1), (2, 3), (3, 1), (3, 3)] {
        assert_eq!(manual_app.wb.sheet(0).value(r, c), Value::Number(77.0), "tiled ({r},{c})");
    }
    assert_eq!(manual_app.wb.sheet(0).value(1, 1), Value::Number(11.0), "manual hidden row 1 untouched");
    assert_eq!(manual_app.wb.sheet(0).value(1, 3), Value::Number(13.0), "manual hidden row 1 untouched");
    assert_eq!(manual_app.wb.sheet(0).value(0, 2), Value::Number(2.0), "hidden col 2 untouched");
    assert_eq!(manual_app.wb.sheet(0).value(2, 2), Value::Number(22.0), "hidden col 2 untouched");

    // Alt+; SelectVisibleCells produces Cartesian extra_sel -> external TSV 3x2 pastes cleanly!
    manual_app.sel = (0, 1);
    manual_app.sel_end = (3, 3);
    manual_app.ribbon_action("SelectVisibleCells", &ctx);
    assert!(!manual_app.doc.view.extra_sel.is_empty(), "Alt+; should create multi-area selection");
    manual_app.paste_values_visible_ext(Some("101\t102\n201\t202\n301\t302".into()), None);
    assert_eq!(manual_app.wb.sheet(0).value(0, 1), Value::Number(101.0));
    assert_eq!(manual_app.wb.sheet(0).value(0, 3), Value::Number(102.0));
    assert_eq!(manual_app.wb.sheet(0).value(2, 1), Value::Number(201.0));
    assert_eq!(manual_app.wb.sheet(0).value(2, 3), Value::Number(202.0));
    assert_eq!(manual_app.wb.sheet(0).value(3, 1), Value::Number(301.0));
    assert_eq!(manual_app.wb.sheet(0).value(3, 3), Value::Number(302.0));
    assert_eq!(manual_app.wb.sheet(0).value(1, 1), Value::Number(11.0));
    assert_eq!(manual_app.wb.sheet(0).value(2, 2), Value::Number(22.0));

    // Anchor-only external XMLSS paste starting at single visible cell skips hidden row 1 & hidden col 2!
    manual_app.doc.view.extra_sel.clear();
    manual_app.doc.view.bump_extra_sel_rev();
    manual_app.sel = (0, 1);
    manual_app.sel_end = (0, 1);
    let xml = r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
        <Worksheet><Table>
            <Row><Cell ss:Formula="=1+1"><Data ss:Type="Number">501</Data></Cell><Cell><Data ss:Type="Number">502</Data></Cell></Row>
            <Row><Cell><Data ss:Type="Number">601</Data></Cell><Cell><Data ss:Type="Number">602</Data></Cell></Row>
        </Table></Worksheet></Workbook>"#;
    let sparse = sheetcore::clipboard_xmlss::parse_sparse_ext(xml, true).unwrap();
    manual_app.paste_values_visible_ext(None, Some(crate::office_clipboard::RichClipboard::Sparse(sparse)));
    assert_eq!(manual_app.wb.sheet(0).value(0, 1), Value::Number(501.0));
    assert!(manual_app.wb.sheet(0).formula_of(0, 1).is_none());
    assert_eq!(manual_app.wb.sheet(0).value(0, 3), Value::Number(502.0));
    assert_eq!(manual_app.wb.sheet(0).value(2, 1), Value::Number(601.0));
    assert_eq!(manual_app.wb.sheet(0).value(2, 3), Value::Number(602.0));
    assert_eq!(manual_app.wb.sheet(0).value(1, 1), Value::Number(11.0));
    assert_eq!(manual_app.wb.sheet(0).value(0, 2), Value::Number(2.0));

    // Arbitrary non-Cartesian multi-selection with 1x1 scalar writes all unique visible cells only.
    manual_app.sel = (0, 1);
    manual_app.sel_end = (0, 1);
    manual_app.doc.view.extra_sel = vec![(0, 1, 2, 1), (3, 2, 3, 3)];
    manual_app.doc.view.bump_extra_sel_rev();
    manual_app.paste_values_visible_ext(Some("999".into()), None);
    assert_eq!(manual_app.wb.sheet(0).value(0, 1), Value::Number(999.0));
    assert_eq!(manual_app.wb.sheet(0).value(2, 1), Value::Number(999.0));
    assert_eq!(manual_app.wb.sheet(0).value(3, 3), Value::Number(999.0));
    assert_eq!(manual_app.wb.sheet(0).value(1, 1), Value::Number(11.0), "hidden row skipped in scattered");
    assert_eq!(manual_app.wb.sheet(0).value(3, 2), Value::Number(32.0), "hidden col skipped in scattered");
}

#[test]
fn paste_values_visible_rejections_noop_and_protection_preserve_redo_and_skip_hidden_locks() {
    use sheetcore::protection::SheetProtection;
    use sheetcore::richtext::RichRun;
    use sheetcore::style::CellStyle;

    let _env = TestEnv::new("paste-values-visible-guards");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    let unlocked_sid = app.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
    let locked_sid = app.wb.styles.intern(CellStyle { locked: true, ..Default::default() });

    // Create an undo + redo branch (depth = (1, 1)) that rejections and no-ops MUST preserve!
    app.execute_cell_batch_edit(
        sheetcore::tx::CellBatchIntent::new(0, vec![sheetcore::tx::CellWrite::cell(10, 0, number(1.0))]),
        "seed-1",
        (0, 10, 0),
    )
    .unwrap();
    app.execute_cell_batch_edit(
        sheetcore::tx::CellBatchIntent::new(0, vec![sheetcore::tx::CellWrite::cell(10, 0, number(2.0))]),
        "seed-2",
        (0, 10, 0),
    )
    .unwrap();
    assert!(app.apply_undo(false));
    assert_eq!(app.undo.depth(), (1, 1));

    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(10.0));
        sh.set(2, 0, number(20.0));
        // Row 1 is hidden and LOCKED; rows 0 & 2 are visible and UNLOCKED; row 4 is visible and LOCKED.
        sh.set_style(0, 0, unlocked_sid);
        sh.set_style(1, 0, locked_sid);
        sh.set_style(2, 0, unlocked_sid);
        sh.set_style(4, 0, locked_sid);
        sh.set(1, 0, number(999.0));
        sh.set(4, 0, number(888.0));
        sh.hidden_rows_user.insert(1);
    }

    let assert_preserved = |app: &SheetApp, gen0: u64, tag: &str| {
        assert_eq!(app.undo.depth(), (1, 1), "{tag}: redo branch must be preserved");
        assert!(!app.wb.dirty, "{tag}: dirty must remain false");
        assert_eq!(app.doc_gen, gen0, "{tag}: doc_gen must not advance");
    };

    // A) Empty clipboard -> rejected cleanly
    app.wb.dirty = false;
    let gen0 = app.doc_gen;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.paste_values_visible_ext(None, None);
    assert!(app.status.contains("空"), "{}", app.status);
    assert_preserved(&app, gen0, "empty-clip");

    // B) Strict no-op (same plain values, no formulas, no rich text) -> preserves redo!
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    app.paste_values_visible_ext(Some("10\n20".into()), None);
    assert_preserved(&app, gen0, "strict-noop");

    // C) Zero visible cells selected -> rejected cleanly
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.paste_values_visible_ext(Some("55".into()), None);
    assert!(app.status.contains("没有可粘贴的可见单元格"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(999.0));
    assert_preserved(&app, gen0, "no-visible");

    // D) Non-Cartesian multi-selection with multi-cell clipboard -> rejected cleanly
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(2, 1, 2, 2)];
    app.doc.view.bump_extra_sel_rev();
    app.paste_values_visible_ext(Some("1\n2".into()), None);
    assert!(app.status.contains("不匹配"), "{}", app.status);
    assert_preserved(&app, gen0, "incompatible-multi");
    app.doc.view.extra_sel.clear();
    app.doc.view.bump_extra_sel_rev();

    // E) Protected sheet: visible locked cell rejects entire batch atomically (even though row 0 is unlocked!)
    app.wb.sheet_mut(0).protection = Some(SheetProtection::default());
    app.wb.dirty = false;
    let gen0 = app.doc_gen;
    app.sel = (0, 0);
    app.sel_end = (4, 0);
    app.paste_values_visible_ext(Some("111\n222\n333\n444".into()), None);
    assert!(app.status.contains("受保护"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0), "atomic reject: row 0 untouched");
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(888.0), "locked row 4 untouched");
    assert_preserved(&app, gen0, "protected-visible-locked");

    // F) Protected sheet with format_cells=false: unlocked visible cell WITH rich text rejects!
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("Rich".into()), formula: None });
        sh.rich.insert((0, 0), vec![RichRun { bold: true, ..RichRun::plain("Rich") }]);
    }
    app.wb.dirty = false;
    let gen0 = app.doc_gen;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.paste_values_visible_ext(Some("Rich".into()), None);
    assert!(app.status.contains("受保护"), "{}", app.status);
    assert!(app.wb.sheet(0).rich.contains_key(&(0, 0)), "rich text preserved on denial");
    assert_preserved(&app, gen0, "protected-rich-format");

    // G) Pivot overlap on visible cell rejects cleanly!
    app.wb.sheet_mut(0).rich.remove(&(0, 0));
    app.wb.sheet_mut(0).protection = None;
    let sid = app.wb.sheet(0).identity;
    app.wb.external_pivots.push(
        sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
            sid,
            "Pivot1".into(),
            "xl/pivotTables/pivotTable1.xml".into(),
            (0, 2, 2, 2),
        ),
    );
    app.wb.dirty = false;
    let gen0 = app.doc_gen;
    app.sel = (0, 2);
    app.sel_end = (2, 2);
    app.paste_values_visible_ext(Some("77".into()), None);
    assert!(app.status.contains("透视表"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty);
    assert_preserved(&app, gen0, "pivot-overlap");
    app.wb.external_pivots.clear();

    // H) Protected sheet: hidden LOCKED row 1 between unlocked visible rows 0 & 2 MUST SUCCEED!
    app.wb.sheet_mut(0).protection = Some(SheetProtection::default());
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    app.paste_values_visible_ext(Some("100\n200".into()), None);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(100.0));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(200.0));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(999.0), "hidden locked row 1 untouched");
}

#[test]
fn paste_values_visible_tcp_collab_convergence_and_hidden_vs_visible_leases() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use sheetcore::richtext::RichRun;

    let env = TestEnv::new("paste-values-visible-tcp");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

    {
        let sh = host.wb.sheet_mut(0);
        // Use clean columns E (4), F (5 - HIDDEN), G (6) across rows 0..=3:
        // Row 1 manually hidden, Row 2 filter hidden.
        for r in 0..4u32 {
            for c in 4..=6u32 {
                sh.set(r, c, formula(&format!("=100+{r}*10+{c}")));
            }
        }
        sh.hidden_rows_user.insert(1);
        sh.hidden_rows.insert(2);
        sh.hidden_cols.insert(5);
    }
    let seeded: Vec<(usize, u32, u32)> = (0..4u32)
        .flat_map(|r| (4..=6u32).map(move |c| (0, r, c)))
        .collect();
    host.recalc_and_broadcast(&seeded);
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(3, 6) == Value::Number(136.0)
    });

    // 1) Guest locks HIDDEN cell (1, 4) -> Host pastes values to visible cells in E1:G4 -> SUCCEEDS!
    guest.editor.edit_sel = Some((1, 4));
    guest.doc.collab.pending_edit = Some("edit".into());
    guest.net.as_ref().unwrap().request_lock(0, 1, 4, "G");
    until(&mut host, &mut guest, |h, g| {
        h.lock_holder_on(0, 1, 4).is_some() && g.doc.collab.my_lock == Some((0, 1, 4))
    });

    host.sel = (0, 4);
    host.sel_end = (3, 6);
    host.paste_values_visible_ext(Some("501\t502\n601\t602".into()), None);
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(0, 4) == Value::Number(501.0)
            && g.wb.sheet(0).value(0, 6) == Value::Number(502.0)
            && g.wb.sheet(0).value(3, 4) == Value::Number(601.0)
            && g.wb.sheet(0).value(3, 6) == Value::Number(602.0)
    });
    for peer in [&host, &guest] {
        let sh = peer.wb.sheet(0);
        assert!(sh.formula_of(0, 4).is_none());
        assert!(sh.formula_of(3, 6).is_none());
        assert_eq!(sh.formula_of(1, 4), Some("=100+1*10+4"), "hidden row 1 preserved on peer");
        assert_eq!(sh.formula_of(2, 6), Some("=100+2*10+6"), "filtered row 2 preserved on peer");
        assert_eq!(sh.formula_of(0, 5), Some("=100+0*10+5"), "hidden col 5 preserved on peer");
    }

    guest.net.as_ref().unwrap().release_lock(0, 1, 4);
    guest.doc.collab.my_lock = None;
    until(&mut host, &mut guest, |h, _| h.lock_holder_on(0, 1, 4).is_none());

    // 2) Guest locks VISIBLE cell (3, 4) -> Host pastes values to visible cells in E1:G4 -> REJECTED atomically!
    guest.editor.edit_sel = Some((3, 4));
    guest.doc.collab.pending_edit = Some("edit".into());
    guest.net.as_ref().unwrap().request_lock(0, 3, 4, "G");
    until(&mut host, &mut guest, |h, g| {
        h.lock_holder_on(0, 3, 4).is_some() && g.doc.collab.my_lock == Some((0, 3, 4))
    });

    let undo_before = host.undo.depth();
    host.sel = (0, 4);
    host.sel_end = (3, 6);
    host.paste_values_visible_ext(Some("901\t902\n903\t904".into()), None);
    assert!(host.status.contains("G"), "{}", host.status);
    assert_eq!(host.undo.depth(), undo_before);
    assert_eq!(host.wb.sheet(0).value(0, 4), Value::Number(501.0), "atomic reject: E1 unchanged");
    assert_eq!(guest.wb.sheet(0).value(0, 4), Value::Number(501.0));

    guest.net.as_ref().unwrap().release_lock(0, 3, 4);
    guest.doc.collab.my_lock = None;
    until(&mut host, &mut guest, |h, _| h.lock_holder_on(0, 3, 4).is_none());

    // 3) Undo & Redo converge across TCP peers.
    assert!(host.apply_undo(false));
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).formula_of(0, 4) == Some("=100+0*10+4")
            && g.wb.sheet(0).formula_of(3, 6) == Some("=100+3*10+6")
    });
    assert!(host.apply_undo(true));
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(0, 4) == Value::Number(501.0)
            && g.wb.sheet(0).value(3, 6) == Value::Number(602.0)
    });

    // 4) Same-text rich stripping in a live collab room converges via ConditionalPastePatch!
    let runs = vec![RichRun { bold: true, ..RichRun::plain("Hi") }];
    host.wb.sheet_mut(0).set(0, 8, Cell { value: Value::Text("Hi".into()), formula: None });
    host.wb.sheet_mut(0).rich.insert((0, 8), runs.clone());
    guest.wb.sheet_mut(0).set(0, 8, Cell { value: Value::Text("Hi".into()), formula: None });
    guest.wb.sheet_mut(0).rich.insert((0, 8), runs.clone());
    host.sel = (0, 8);
    host.sel_end = (0, 8);
    host.paste_values_visible_ext(Some("Hi".into()), None);
    until(&mut host, &mut guest, |h, g| {
        !h.wb.sheet(0).rich.contains_key(&(0, 8)) && !g.wb.sheet(0).rich.contains_key(&(0, 8))
    });
    assert_eq!(guest.wb.sheet(0).value(0, 8), Value::Text("Hi".into()));
    let _ = ctx;
}

#[test]
fn paste_values_visible_threshold_boundaries_cow_and_sync_recalc() {
    use crate::recalc_sched::SYNC_RECALC_CELL_THRESHOLD;
    use sheetcore::undo::COW_BATCH_THRESHOLD;

    let _env = TestEnv::new("paste-values-visible-thresholds");
    let ctx = egui::Context::default();
    let mut thresholds = vec![
        COW_BATCH_THRESHOLD - 1,
        COW_BATCH_THRESHOLD,
        COW_BATCH_THRESHOLD + 1,
    ];
    for boundary in [
        SYNC_RECALC_CELL_THRESHOLD.saturating_sub(1),
        SYNC_RECALC_CELL_THRESHOLD,
        SYNC_RECALC_CELL_THRESHOLD + 1,
    ] {
        if !thresholds.contains(&boundary) {
            thresholds.push(boundary);
        }
    }

    for visible_count in thresholds {
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::clear_test_clipboard();
        // Put 2 hidden rows (1 manual + 1 filter) inside the span so physical rows = visible_count + 2.
        let total_rows = visible_count as u32 + 2;
        {
            let sh = app.wb.sheet_mut(0);
            sh.hidden_rows.insert(1);
            sh.hidden_rows_user.insert(3);
            sh.set(1, 0, number(777.0));
            sh.set(3, 0, number(888.0));
            // Dependent formula summing column A's first and last visible rows.
            sh.set(0, 2, formula(&format!("=A1+A{total_rows}")));
        }
        let await_recalc = |app: &mut SheetApp| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !app.doc.calc.deps_built
                || app.doc.calc.bg_recalc_rx.is_some()
                || app.tasks.needs_full
            {
                app.start_silent_recalc(&ctx);
                app.poll_silent_recalc();
                assert!(
                    std::time::Instant::now() < deadline,
                    "重算超时 count={visible_count} status={}",
                    app.status
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        app.recalc_all_and_deps_adaptive();
        await_recalc(&mut app);

        app.sel = (0, 0);
        app.sel_end = (total_rows - 1, 0);
        app.paste_values_visible_ext(Some("5".into()), None);

        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(5.0), "count={visible_count}");
        assert_eq!(app.wb.sheet(0).value(total_rows - 1, 0), Value::Number(5.0), "count={visible_count}");
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(777.0), "filter hidden untouched");
        assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(888.0), "manual hidden untouched");
        await_recalc(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(10.0), "dependent recalc count={visible_count}");

        assert!(app.apply_undo(false), "undo count={visible_count}");
        await_recalc(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(total_rows - 1, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(777.0));
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(0.0), "undo recalc count={visible_count}");
        assert!(app.apply_undo(true), "redo count={visible_count}");
        await_recalc(&mut app);
        assert_eq!(app.wb.sheet(0).value(total_rows - 1, 0), Value::Number(5.0));
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(10.0), "redo recalc count={visible_count}");
    }
}

#[test]
fn paste_values_visible_context_menu_strip_and_ribbon_entries_work_with_raw_input() {
    let _env = TestEnv::new("paste-values-visible-ui");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    // Verify Ribbon PasteMenu registers PasteValuesVisibleItem and ctl_state tracks clipboard.
    assert!(!app.ctl_state("PasteValuesVisibleItem").enabled, "disabled when clipboard is empty");
    let paste_menu = app
        .chrome
        .ribbon
        .find_menu("PasteMenu")
        .expect("PasteMenu must exist in customUI.xml");
    assert!(
        paste_menu.items.iter().any(|item| matches!(
            item,
            crate::ribbon::MenuNode::Button(b) if b.id == "PasteValuesVisibleItem" && b.action() == "PasteValuesVisible"
        )),
        "PasteValuesVisibleItem must be registered in Ribbon PasteMenu"
    );

    // Seed sheet: formula in A1:A4 with row 1 manually hidden.
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, formula("=10+1"));
        sh.set(1, 0, formula("=20+2"));
        sh.set(2, 0, formula("=30+3"));
        sh.set(0, 2, formula("=100+1"));
        sh.set(1, 2, formula("=200+2"));
        sh.set(2, 2, formula("=300+3"));
        sh.hidden_rows_user.insert(1);
    }
    sheetcore::formula::recalc_all(&mut app.wb);

    // Copy A1:A3 via Alt+; (visible cells [0, 2] -> [11, 33]).
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    app.ribbon_action("SelectVisibleCells", &ctx);
    app.clip_copy(false, &ctx);
    assert!(app.ctl_state("PasteValuesVisibleItem").enabled, "enabled once clipboard is populated");

    // Select C1:C3 (visible rows 0 and 2, hidden row 1), open cell context menu, and click the
    // 3rd icon in the 7-slot paste_strip (PasteValuesVisible) via real egui RawInput!
    app.doc.view.extra_sel.clear();
    app.doc.view.bump_extra_sel_rev();
    app.sel = (0, 2);
    app.sel_end = (2, 2);
    app.interaction.ctx_menu = Some(crate::CtxMenuState {
        pos: egui::pos2(80.0, 60.0),
        frame: 0,
        sub: None,
        kind: crate::CtxKind::Cell,
        idx: 0,
        key: 0,
        sub_key: 0,
    });
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0));
    let mut now = 0.0_f64;
    let mut run_frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
        now += 0.2;
        let input = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(now),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |c| app.ctx_menu_window(c));
    };
    run_frame(&mut app, vec![]);
    run_frame(&mut app, vec![]);
    let panel = *app.interaction.ctx_rects.first().expect("context menu panel rect");
    let rows = app.cell_ctx_menu_rows();
    let strip_idx = rows.iter().position(|r| r.strip).expect("paste strip row");
    let strip_top = crate::ctx_menu_ops::ctx_row_top(&rows, strip_idx, panel.top() + 4.0);
    let strip_left = panel.left() + 1.0 + 6.0;
    let strip_w = (panel.width() - 2.0) - 12.0;
    let slot_w = strip_w / 7.0;
    let click_pos = egui::pos2(
        strip_left + slot_w * 2.5,
        strip_top + 18.0 + 14.0,
    );
    run_frame(
        &mut app,
        vec![
            egui::Event::PointerMoved(click_pos),
            egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    run_frame(
        &mut app,
        vec![egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert!(app.interaction.ctx_menu.is_none(), "clicking PasteValuesVisible should execute and close menu");
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(11.0));
    assert!(app.wb.sheet(0).formula_of(0, 2).is_none());
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::Number(33.0));
    assert!(app.wb.sheet(0).formula_of(2, 2).is_none());
    assert_eq!(app.wb.sheet(0).formula_of(1, 2), Some("=200+2"), "hidden row 1 must remain untouched");
}

#[test]
fn filtered_select_all_cross_workbook_paste_preserves_vlookup_links_and_roundtrips() {
    let env = TestEnv::new("filtered-select-all-cross-book-vlookup");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    let src_path = env.path("报价单 2026.xlsx");
    app.wb.path = Some(src_path.clone());
    app.wb.sheets[0].name = "明细".into();
    let mut prices = Sheet::new("价格表");
    prices.set(0, 0, Cell { value: Value::Text("品名".into()), formula: None });
    prices.set(0, 1, Cell { value: Value::Text("单价".into()), formula: None });
    prices.set(1, 0, Cell { value: Value::Text("苹果".into()), formula: None });
    prices.set(1, 1, number(12.5));
    prices.set(2, 0, Cell { value: Value::Text("香蕉".into()), formula: None });
    prices.set(2, 1, number(6.8));
    let mut spaced = Sheet::new("价格 表");
    spaced.set(0, 0, Cell { value: Value::Text("品名".into()), formula: None });
    spaced.set(0, 1, Cell { value: Value::Text("会员价".into()), formula: None });
    spaced.set(1, 0, Cell { value: Value::Text("苹果".into()), formula: None });
    spaced.set(1, 1, number(10.0));
    spaced.set(2, 0, Cell { value: Value::Text("香蕉".into()), formula: None });
    spaced.set(2, 1, number(5.5));
    app.wb.sheets.push(prices);
    app.wb.sheets.push(spaced);

    // Existing external link `[1]` in Source Book A pointing to an external workbook.
    let mut ext_link = sheetcore::xlinks::ExternalBook {
        index: 1,
        part: "xl/externalLinks/externalLink1.xml".into(),
        target: "外部价目.xlsx".into(),
        sheets: vec!["外部报价".into()],
        refreshed: true,
        ..Default::default()
    };
    ext_link.cache.insert((0, 0, 0), Value::Text("品名".into()));
    ext_link.cache.insert((0, 0, 1), Value::Text("批发价".into()));
    ext_link.cache.insert((0, 1, 0), Value::Text("苹果".into()));
    ext_link.cache.insert((0, 1, 1), Value::Number(9.2));
    ext_link.cache.insert((0, 2, 0), Value::Text("香蕉".into()));
    ext_link.cache.insert((0, 2, 1), Value::Number(4.9));
    app.wb.links.push(ext_link);

    // Build a filtered table on `明细`: header at row 0, rows 1..=48 hidden by AutoFilter,
    // rows 49 and 79 visible; hidden rows also contain a self-sheet lookup table in H:I.
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("品名".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("绝对VLOOKUP".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("整列VLOOKUP".into()), formula: None });
        sh.set(0, 3, Cell { value: Value::Text("空格表VLOOKUP".into()), formula: None });
        sh.set(0, 4, Cell { value: Value::Text("本表显式VLOOKUP".into()), formula: None });
        sh.set(0, 5, Cell { value: Value::Text("外部簿VLOOKUP".into()), formula: None });
        sh.set(0, 6, Cell { value: Value::Text("相对下拉VLOOKUP".into()), formula: None });
        sh.set(0, 9, Cell { value: Value::Text("本表相对公式".into()), formula: None });

        // Self-sheet lookup table placed in hidden rows H2:I3 (`1..=2`), so filtering hides it.
        sh.set(1, 7, Cell { value: Value::Text("苹果".into()), formula: None });
        sh.set(1, 8, number(88.0));
        sh.set(2, 7, Cell { value: Value::Text("香蕉".into()), formula: None });
        sh.set(2, 8, number(66.0));

        // Visible row 50 (index 49) & row 80 (index 79).
        for &(r, item) in &[(49u32, "苹果"), (79u32, "香蕉")] {
            let r1 = r + 1;
            let rel_end = r1 + 98;
            sh.set(r, 0, Cell { value: Value::Text(item.into()), formula: None });
            sh.set(r, 1, formula(&format!("=VLOOKUP(A{r1},价格表!$A$1:$B$100,2,0)")));
            sh.set(r, 2, formula(&format!("=VLOOKUP(A{r1},价格表!A:B,2,0)")));
            sh.set(r, 3, formula(&format!("=VLOOKUP(A{r1},'价格 表'!$A$1:$B$100,2,0)")));
            sh.set(r, 4, formula(&format!("=VLOOKUP(A{r1},明细!$H$1:$I$100,2,0)")));
            sh.set(r, 5, formula(&format!("=VLOOKUP(A{r1},[1]外部报价!$A$1:$B$100,2,0)")));
            sh.set(r, 6, formula(&format!("=VLOOKUP(A{r1},价格表!A{r1}:B{rel_end},2,0)")));
            sh.set(r, 9, formula(&format!("=A{r1}&\"-OK\"")));
        }
        sh.hidden_rows.insert_range(1, 48);
        sh.hidden_rows.insert_range(50, 78);
    }
    sheetcore::formula::recalc_all(&mut app.wb);
    assert_eq!(app.wb.sheet(0).value(49, 1), Value::Number(12.5));
    assert_eq!(app.wb.sheet(0).value(49, 5), Value::Number(9.2));

    // User action: Select All (top-left corner / second Ctrl+A) -> Ctrl+C -> New blank workbook -> Ctrl+V.
    app.sel = (0, 0);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, sheetcore::sync::MAX_COLS - 1);
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clip.as_ref().unwrap().deferred.is_some());

    crate::doc_io::tabs::create_from_template(&mut *app, 0);
    assert_eq!(app.workspace.tabs.len(), 2);
    assert!(app.is_cross_doc_clip());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(false, None);

    // Verify row 2 (index 1, from row 50) and row 3 (index 2, from row 80): zero `#REF!`.
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(1, 0), Value::Text("苹果".into()));
        assert_eq!(sh.value(1, 1), Value::Number(12.5), "cross-sheet absolute VLOOKUP");
        assert_eq!(sh.value(1, 2), Value::Number(12.5), "cross-sheet whole-column VLOOKUP");
        assert_eq!(sh.value(1, 3), Value::Number(10.0), "quoted cross-sheet VLOOKUP");
        assert_eq!(sh.value(1, 4), Value::Number(88.0), "explicit self-sheet VLOOKUP into hidden rows");
        assert_eq!(sh.value(1, 5), Value::Number(9.2), "existing external link VLOOKUP remapped");
        assert_eq!(sh.value(1, 6), Value::Number(12.5), "dragged relative range shifted cleanly to A2:B100");
        assert_eq!(sh.value(1, 9), Value::Text("苹果-OK".into()), "unqualified formula stays local");

        assert_eq!(sh.formula_of(1, 1), Some("=VLOOKUP(A2,'[1]价格表'!$A$1:$B$100,2,0)"));
        assert_eq!(sh.formula_of(1, 2), Some("=VLOOKUP(A2,'[1]价格表'!A:B,2,0)"));
        assert_eq!(sh.formula_of(1, 3), Some("=VLOOKUP(A2,'[1]价格 表'!$A$1:$B$100,2,0)"));
        assert_eq!(sh.formula_of(1, 4), Some("=VLOOKUP(A2,'[1]明细'!$H$1:$I$100,2,0)"));
        assert_eq!(sh.formula_of(1, 5), Some("=VLOOKUP(A2,'[2]外部报价'!$A$1:$B$100,2,0)"));
        assert_eq!(sh.formula_of(1, 6), Some("=VLOOKUP(A2,'[1]价格表'!A2:B100,2,0)"));
        assert_eq!(sh.formula_of(1, 9), Some("=A2&\"-OK\""));

        let shown = sheetcore::xlinks::display_formula(&app.wb, sh.formula_of(1, 1).unwrap());
        assert_eq!(shown, "=VLOOKUP(A2,'[报价单 2026.xlsx]价格表'!$A$1:$B$100,2,0)");

        // Second visible row (row 80 -> row 3, index 2).
        assert_eq!(sh.value(2, 0), Value::Text("香蕉".into()));
        assert_eq!(sh.value(2, 1), Value::Number(6.8));
        assert_eq!(sh.value(2, 2), Value::Number(6.8));
        assert_eq!(sh.value(2, 3), Value::Number(5.5));
        assert_eq!(sh.value(2, 4), Value::Number(66.0));
        assert_eq!(sh.value(2, 5), Value::Number(4.9));
        assert_eq!(sh.value(2, 9), Value::Text("香蕉-OK".into()));
        assert!(sh.get(3, 0).is_none(), "only visible rows should be compacted");
        assert_eq!(app.wb.links.len(), 2);
        assert!(app.wb.links[1].part.is_empty(), "imported link must mint a fresh part on save");
    }

    // Live cross-tab update: edit price in Source Book A and switch back to Book B.
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.wb.sheet_mut(1).set(1, 1, number(15.25));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    sheetcore::formula::recalc_all(&mut app.wb);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(15.25));
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(15.25));

    // Save & reopen `.xlsx` roundtrip preserves external links and cached values without `#REF!`.
    let dst_path = env.path("新工作簿.xlsx");
    sheetcore::xlsx::save_atomic(&dst_path, &app.wb).expect("save pasted workbook");
    let mut reopened = sheetcore::xlsx::load(&dst_path).expect("reload pasted workbook");
    assert_eq!(reopened.links.len(), 2);
    sheetcore::formula::recalc_all(&mut reopened);
    assert_eq!(reopened.sheet(0).value(1, 1), Value::Number(15.25));
    assert_eq!(reopened.sheet(0).value(1, 2), Value::Number(15.25));
    assert_eq!(reopened.sheet(0).value(1, 3), Value::Number(10.0));
    assert_eq!(reopened.sheet(0).value(1, 4), Value::Number(88.0));
    assert_eq!(reopened.sheet(0).value(1, 5), Value::Number(9.2));

    // Undo and Redo stay completely clean.
    app.do_undo(false);
    assert!(app.wb.sheet(0).get(1, 1).is_none());
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(15.25));
    assert_eq!(app.wb.sheet(0).value(1, 5), Value::Number(9.2));

    // Unsaved source workbook (`path: None`) also binds cleanly via `doc_uid` and evaluates without `#REF!`.
    let mut unsaved_app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();
    unsaved_app.wb.sheets[0].name = "筛选表".into();
    let mut lookup = Sheet::new("字典");
    lookup.set(0, 0, Cell { value: Value::Text("K1".into()), formula: None });
    lookup.set(0, 1, number(321.0));
    unsaved_app.wb.sheets.push(lookup);
    {
        let sh = unsaved_app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("键".into()), formula: None });
        sh.set(19, 0, Cell { value: Value::Text("K1".into()), formula: None });
        sh.set(19, 1, formula("=VLOOKUP(A20,字典!$A$1:$B$10,2,0)"));
        sh.hidden_rows.insert_range(1, 18);
    }
    sheetcore::formula::recalc_all(&mut unsaved_app.wb);
    unsaved_app.sel = (0, 0);
    unsaved_app.sel_end = (sheetcore::sync::MAX_ROWS - 1, sheetcore::sync::MAX_COLS - 1);
    unsaved_app.clip_copy(false, &ctx);
    crate::doc_io::tabs::create_from_template(&mut *unsaved_app, 0);
    unsaved_app.sel = (0, 0);
    unsaved_app.sel_end = (0, 0);
    unsaved_app.clip_paste(false, None);
    assert_eq!(unsaved_app.wb.sheet(0).value(1, 1), Value::Number(321.0));
    assert_eq!(
        unsaved_app.wb.sheet(0).formula_of(1, 1),
        Some("=VLOOKUP(A2,'[1]字典'!$A$1:$B$10,2,0)")
    );
}

#[test]
fn cross_workbook_paste_special_wps_variants_xmlss_and_guards() {
    use crate::wps_menus::PasteMode;
    let env = TestEnv::new("cross-book-special-wps-xmlss-guards");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    let book_a_path = env.path("源表.xlsx");
    let book_b_path = env.path("目标表.xlsx");
    app.wb.path = Some(book_a_path.clone());
    app.wb.sheets[0].name = "数据".into();
    let mut ref_sh = Sheet::new("单价表");
    ref_sh.set(0, 0, Cell { value: Value::Text("P1".into()), formula: None });
    ref_sh.set(0, 1, number(77.5));
    app.wb.sheets.push(ref_sh);

    // Link `[1]` in Book A points to `book_b_path`, so pasting into Book B unqualifies locally.
    app.wb.links.push(sheetcore::xlinks::ExternalBook {
        index: 1,
        target: "目标表.xlsx".into(),
        abs: url::Url::from_file_path(&book_b_path).ok().map(|u| u.to_string()),
        sheets: vec!["本地价".into()],
        refreshed: true,
        ..Default::default()
    });

    // Populate a deferred-sized (520 x 2 = 1040 > 1024) filtered selection with row 0 and row 519 visible.
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("P1".into()), formula: None });
        sh.set(0, 1, formula("=VLOOKUP(A1,单价表!$A$1:$B$10,2,0)"));
        sh.set(0, 2, formula("=VLOOKUP(A1,单价表!A:B,2,0)"));
        sh.set(0, 3, formula("=VLOOKUP(A1,[1]本地价!$A$1:$B$10,2,0)"));
        sh.set(0, 4, formula("=A1&\"_local\""));
        sh.set(519, 0, Cell { value: Value::Text("P1".into()), formula: None });
        sh.set(519, 1, formula("=VLOOKUP(A520,单价表!$A$1:$B$10,2,0)"));
        sh.hidden_rows.insert_range(1, 518);
    }
    sheetcore::formula::recalc_all(&mut app.wb);

    // Select A1:E520 (2 visible rows x 5 cols = 10 cells? No, let's copy full-width rows 0..=519 via cols 0..=600 -> 2*601 > 1024 deferred).
    app.sel = (0, 0);
    app.sel_end = (519, 600);
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clip.as_ref().unwrap().deferred.is_some());

    // Capture small filtered XMLSS (only cols 0..=4) for XMLSS roundtrip check before switching tabs.
    let small_xmlss = crate::office_clipboard::selection_xmlss_filtered(
        &app.wb,
        0,
        (0, 0, 519, 4),
        &[0, 519],
    );
    assert!(
        small_xmlss.contains("[源表.xlsx]单价表"),
        "filtered XMLSS must qualify local sheet refs with source workbook name: {small_xmlss}"
    );
    assert!(
        small_xmlss.contains("C[-2]:C[-1]"),
        "whole-column VLOOKUP A:B must convert to R1C1 columns: {small_xmlss}"
    );

    // Open Book B (saved path matches Book A's link `[1]`, with local sheet `本地价`).
    crate::doc_io::tabs::create_from_template(&mut *app, 0);
    app.wb.path = Some(book_b_path);
    let mut local_prices = Sheet::new("本地价");
    local_prices.set(0, 0, Cell { value: Value::Text("P1".into()), formula: None });
    local_prices.set(0, 1, number(999.0));
    app.wb.sheets.push(local_prices);

    // 1) Protected sheet denial must leave `wb.links` completely empty and sheet untouched.
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(false, None);
    assert!(app.wb.links.is_empty(), "rejected paste must not mutate wb.links");
    assert!(app.wb.sheet(0).get(0, 1).is_none());
    app.wb.sheet_mut(0).protection = None;

    // 2) Paste Values (`values_only = true`) must paste values only and keep `wb.links` empty.
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(true, None);
    assert!(app.wb.links.is_empty(), "values-only paste must not add external links");
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(77.5));
    assert!(app.wb.sheet(0).formula_of(0, 1).is_none());
    app.do_undo(false);

    // 3) Paste Special (Formulas, ps_kind = 2) on cross-doc deferred clip.
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.dialogs.cell_sheet.ps_kind = 2;
    app.dialogs.cell_sheet.ps_op = 0;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_skip_blanks = false;
    app.paste_special_apply_text(&ctx, None);
    assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("=VLOOKUP(A1,'[1]单价表'!$A$1:$B$10,2,0)"));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(77.5));
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(77.5));
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(999.0), "link to target book unqualifies locally");
    assert_eq!(app.wb.sheet(0).formula_of(0, 3), Some("=VLOOKUP(A1,本地价!$A$1:$B$10,2,0)"));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(77.5));

    // 4) WPS Paste Variant (`PasteMode::Formulas`) at row 5.
    app.sel = (5, 0);
    app.sel_end = (5, 0);
    app.apply_wps_paste_variant_rich(PasteMode::Formulas, None, None);
    assert_eq!(app.wb.sheet(0).formula_of(5, 1), Some("=VLOOKUP(A6,'[1]单价表'!$A$1:$B$10,2,0)"));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::Number(77.5));
    assert_eq!(app.wb.sheet(0).value(5, 2), Value::Number(77.5));
    assert_eq!(app.wb.sheet(0).value(5, 3), Value::Number(999.0));
    assert_eq!(app.wb.sheet(0).value(6, 1), Value::Number(77.5));

    // 5) Small filtered XMLSS paste (`parse_sparse` -> `paste_sparse_xmlss_ext`) at row 10
    //    on a fresh blank tab resolves `[源表.xlsx]` against parked Tab 0 without `#REF!`.
    crate::doc_io::tabs::create_from_template(&mut *app, 0);
    let parsed_xmlss = sheetcore::clipboard_xmlss::parse_sparse(&small_xmlss).expect("parse filtered XMLSS");
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.paste_sparse_xmlss(&parsed_xmlss));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(77.5));
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(77.5));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(77.5));
    assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("=VLOOKUP(A1,'[1]单价表'!$A$1:$B$10,2,0)"));
    assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=VLOOKUP(A1,'[1]单价表'!A:B,2,0)"));

    // 6) Unfiltered Select-All cross-workbook paste (routed from full-column shortcut) also qualifies links.
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.wb.sheet_mut(0).hidden_rows.clear();
    app.sel = (0, 0);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, sheetcore::sync::MAX_COLS - 1);
    app.clip_copy(false, &ctx);
    crate::doc_io::tabs::create_from_template(&mut *app, 0);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(77.5));
    assert_eq!(app.wb.sheet(0).value(519, 1), Value::Number(77.5));

    // 7) Purely local formulas pasted across workbooks must NOT allocate any spurious `wb.links`.
    crate::doc_io::tabs::create_from_template(&mut *app, 0);
    app.wb.sheet_mut(0).set(0, 0, number(21.0));
    app.wb.sheet_mut(0).set(0, 1, formula("=A1*2"));
    sheetcore::formula::recalc_all(&mut app.wb);
    app.sel = (0, 0);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, sheetcore::sync::MAX_COLS - 1);
    app.clip_copy(false, &ctx);
    crate::doc_io::tabs::create_from_template(&mut *app, 0);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(42.0));
    assert!(app.wb.links.is_empty(), "purely local formulas must not allocate external links");
}

#[test]
fn cross_workbook_filtered_paste_syncs_external_links_and_cells_in_collab_room() {
    use std::time::{Duration, Instant};
    use sheetcore::sync::Peer;

    let env = TestEnv::new("cross-book-filtered-collab-room");
    let ctx = egui::Context::default();
    crate::clear_test_clipboard();

    // Tab 0 on host: filtered source workbook with cross-sheet VLOOKUP.
    let mut host = SheetApp::new_with_context(&ctx, None);
    host.workspace.show_start = false;
    host.workspace.has_open_workbook = true;
    host.app.my_name = "Host".into();
    host.wb.path = Some(env.path("源报价.xlsx"));
    host.wb.sheets[0].name = "明细".into();
    let mut prices = Sheet::new("价格表");
    prices.set(0, 0, Cell { value: Value::Text("苹果".into()), formula: None });
    prices.set(0, 1, number(42.5));
    host.wb.sheets.push(prices);
    {
        let sh = host.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("品名".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("单价".into()), formula: None });
        sh.set(29, 0, Cell { value: Value::Text("苹果".into()), formula: None });
        sh.set(29, 1, formula("=VLOOKUP(A30,价格表!$A$1:$B$10,2,0)"));
        sh.hidden_rows.insert_range(1, 28);
    }
    sheetcore::formula::recalc_all(&mut host.wb);
    host.sel = (0, 0);
    host.sel_end = (sheetcore::sync::MAX_ROWS - 1, sheetcore::sync::MAX_COLS - 1);
    host.clip_copy(false, &ctx);

    // Tab 1 on host: new shared room workbook joined by a live Guest peer.
    crate::doc_io::tabs::create_from_template(&mut *host, 0);
    let (host_net, port) = crate::net::host_for_test(1, "Host", "共享新表.xlsx", "pw123");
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

    let mut guest = SheetApp::new_with_context(&ctx, None);
    guest.workspace.show_start = false;
    guest.workspace.has_open_workbook = true;
    guest.app.my_name = "Guest".into();
    guest.net = Some(
        crate::net::join(
            2,
            "Guest".into(),
            "共享新表.xlsx".into(),
            &format!("127.0.0.1:{port}"),
            "pw123".into(),
        )
        .expect("guest join"),
    );
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.doc.collab.in_snapshot = true;
    guest.undo.set_site(2);

    let poll_pair = |host: &mut SheetApp, guest: &mut SheetApp, timeout_ms: u64, pred: &dyn Fn(&SheetApp, &SheetApp) -> bool| {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            host.poll_net();
            guest.poll_net();
            for a in [&mut *host,&mut *guest] {
                a.poll_queued_paste();
                a.start_silent_recalc(&ctx);
                a.poll_silent_recalc();
            }
            if pred(host, guest) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out; host_status={}, guest_status={}, guest_val={:?}, guest_links={}",
                host.status,
                guest.status,
                guest.wb.sheet(0).value(1, 1),
                guest.wb.links.len()
            );
            std::thread::sleep(Duration::from_millis(12));
        }
    };
    poll_pair(&mut host, &mut guest, 5000, &|_h, g| !g.doc.collab.in_snapshot && g.doc.collab.joined_doc);

    // Host pastes filtered Select-All clip from parked Tab 0 into shared Tab 1.
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.clip_paste(false, None);
    assert!(host.wb.links.is_empty() && host.last_forward_paste_tx().is_some());
    poll_pair(&mut host,&mut guest,5000,&|h,_| {
        h.doc.collab.shift_intro.conditional_queue.is_empty() && h.wb.sheet(0).value(1,1)==Value::Number(42.5)
    });
    assert_eq!(host.wb.sheet(0).value(1, 1), Value::Number(42.5));
    assert_eq!(host.wb.links.len(), 1);

    // Guest must receive BOTH the external link cache and the rewritten formula, evaluating to 42.5 without `#REF!`.
    poll_pair(&mut host, &mut guest, 5000, &|_h, g| {
        g.wb.links.len() == 1
            && g.wb.sheet(0).formula_of(1, 1) == Some("=VLOOKUP(A2,'[1]价格表'!$A$1:$B$10,2,0)")
            && g.wb.sheet(0).value(1, 1) == Value::Number(42.5)
    });
}

#[test]
fn paste_special_filtered_ctrl_a_streams_without_oom_and_oversized_blank_tile_uses_col_styles() {
    let _env = TestEnv::new("paste-special-filtered-and-blank-tile");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let yellow = app.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([255, 255, 0]),
        ..Default::default()
    });
    app.wb.sheet_mut(0).set(0, 0, number(10.0));
    app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(20.0), formula: Some("=A1*2".into()) });
    app.wb.sheet_mut(0).set_style(1, 0, yellow);
    app.wb.sheet_mut(0).hidden_rows.insert(2);

    // 1) Copy filtered Ctrl+A (large deferred clip) and Paste Special Values into a new sheet:
    //    must route to sparse streaming instead of materializing 67M cells.
    app.sel = (0, 0);
    app.sel_end = (1_048_575, 16_383);
    app.clip_copy(false, &ctx);
    app.wb.sheets.push(sheetcore::model::Sheet::new("Dest"));
    app.switch_sheet_view(1);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.dialogs.cell_sheet.ps_kind = 1; // PasteValues
    let t0 = std::time::Instant::now();
    app.paste_special_apply_text(&ctx, None);
    assert!(t0.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::Number(20.0));
    assert_eq!(app.wb.sheet(1).formula_of(1, 0), None);

    // 2) Copy single styled blank cell and paste onto Ctrl+A (OversizedTiled):
    //    must route via col_styles without 67M explicit style entries and undo cleanly.
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    let green = app2.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([0, 200, 0]),
        ..Default::default()
    });
    app2.wb.sheet_mut(0).set_style(0, 0, green);
    app2.wb.sheet_mut(0).set(5, 5, number(99.0));
    app2.sel = (0, 0);
    app2.sel_end = (0, 0);
    app2.clip_copy(false, &ctx);
    app2.sel = (0, 0);
    app2.sel_end = (1_048_575, 16_383);
    let t1 = std::time::Instant::now();
    app2.clip_paste(false, None);
    assert!(t1.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(app2.wb.sheet(0).styles.len(), 0);
    assert_eq!(app2.wb.sheet(0).value(5, 5), Value::Empty);
    assert_eq!(app2.wb.sheet(0).style_of(500_000, 10_000), green);
    app2.do_undo(false);
    assert_eq!(app2.wb.sheet(0).value(5, 5), Value::Number(99.0));
    assert_eq!(app2.wb.sheet(0).style_of(500_000, 10_000), 0);

    // 3) Deferred Paste Special Formats (Branch 3 non-streaming sparse_entries path!) must
    //    NEVER wipe or overwrite existing destination values/formulas, and PasteFormulas copies formulas only.
    let mut app3 = SheetApp::new_with_context(&ctx, None);
    let src_red = app3.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([255, 100, 100]),
        ..Default::default()
    });
    let dst_bold = app3.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    app3.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    app3.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(20.0), formula: Some("=A1*2".into()) });
    app3.wb.sheet_mut(0).set_style(1, 0, src_red);
    app3.wb.sheet_mut(0).hidden_rows.insert(2);
    // Copy filtered Ctrl+A (large deferred clip) and paste into Dest sheet with pre-existing values & formulas.
    app3.sel = (0, 0);
    app3.sel_end = (1_048_575, 16_383);
    app3.clip_copy(false, &ctx);
    app3.wb.sheets.push(sheetcore::model::Sheet::new("DestFmt"));
    app3.switch_sheet_view(1);
    app3.wb.sheet_mut(1).set(0, 0, Cell { value: Value::Text("KEEP-A1".into()), formula: None });
    app3.wb.sheet_mut(1).set(1, 0, Cell { value: Value::Number(777.0), formula: Some("=700+77".into()) });
    app3.wb.sheet_mut(1).set_style(0, 0, dst_bold);
    // Force Branch 3 (`sparse_entries` path: `room_lost == true` disables `uncapped_cow` & `streaming_cow`!).
    app3.doc.collab.room_lost = true;
    app3.sel = (0, 0);
    app3.sel_end = (0, 0);
    app3.dialogs.cell_sheet.ps_kind = 3; // PasteFormats
    app3.paste_special_apply_text(&ctx, None);
    assert_eq!(app3.wb.sheet(1).value(0, 0), Value::Text("KEEP-A1".into()), "Branch 3 PasteFormats must preserve A1 text");
    assert_eq!(app3.wb.sheet(1).formula_of(1, 0), Some("=700+77"), "Branch 3 PasteFormats must preserve A2 formula");
    assert_eq!(app3.wb.sheet(1).style_of(1, 0), src_red, "Branch 3 PasteFormats must apply source style");
    assert_eq!(app3.wb.sheet(1).style_of(0, 0), 0, "Branch 3 PasteFormats resets unstyled source cell style");

    // Verify Branch 2 (`uncapped_cow` with > 4096 sparse cells) & PasteFormulas via non-streaming path.
    app3.doc.collab.room_lost = false;
    app3.wb.sheets.push(sheetcore::model::Sheet::new("DestFormula"));
    app3.switch_sheet_view(2);
    app3.wb.sheet_mut(2).set_style(1, 0, dst_bold);
    app3.sel = (0, 0);
    app3.sel_end = (0, 0);
    app3.dialogs.cell_sheet.ps_kind = 2; // PasteFormulas
    app3.paste_special_apply_text(&ctx, None);
    assert_eq!(app3.wb.sheet(2).value(0, 0), Value::Number(10.0));
    assert_eq!(app3.wb.sheet(2).formula_of(1, 0), Some("=A1*2"));
    assert_eq!(app3.wb.sheet(2).style_of(1, 0), dst_bold, "PasteFormulas must preserve destination style");
}

#[test]
fn multi_select_paste_ctrl_scattered_blocks_formulas_metadata_external_and_roundtrip() {
    use sheetcore::CellRef;
    use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
    use sheetcore::dv::{DataValidation, DvKind};
    use sheetcore::notes::Note;
    use sheetcore::richtext::RichRun;
    use sheetcore::style::CellStyle;

    let env = TestEnv::new("multi-select-paste-ctrl-blocks");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    let yellow_bold = app.wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([255, 242, 204]),
        format: "#,##0.00".into(),
        ..Default::default()
    });
    let blue_fill = app.wb.styles.intern(CellStyle {
        fill: Some([217, 225, 242]),
        ..Default::default()
    });
    let rich_runs = vec![
        RichRun { bold: true, ..RichRun::plain("Hi ") },
        RichRun { color: Some([220, 40, 40]), ..RichRun::plain("All") },
    ];
    {
        let sh = app.wb.sheet_mut(0);
        // Seed inputs for relative formula checks: row 1 (index 0) and row 2 (index 1)
        for r in 0..8u32 {
            sh.set(r, 0, number((r + 1) as f64 * 10.0));
        }
        // Source 1x1 formula + style + note + CF + DV at B1 (0, 1): =A1*2
        sh.set(0, 1, formula("=A1*2"));
        sh.set_style(0, 1, yellow_bold);
        sh.notes.insert(
            CellRef::new(0, 1),
            Note { r: 0, c: 1, author: "tester".into(), text: "formula-note".into() },
        );
        sh.cf.dxfs.push(Dxf { fill: Some([200, 255, 200]), ..Default::default() });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 1, 0, 1)],
            rules: vec![CfRule {
                kind: CfKind::CellIs { op: CfOp::Greater, a: "10".into(), b: String::new(), dxf: 0 },
                priority: 1,
                stop: false,
            }],
            pivot: false,
        });
        sh.dv.push(DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: DvKind::Whole,
            op: sheetcore::dv::DvOp::Greater,
            f1: "0".into(),
            ..Default::default()
        });
        // Source 1x1 rich text at B2 (1, 1)
        sh.set(1, 1, Cell { value: Value::Text("Hi All".into()), formula: None });
        sh.rich.insert((1, 1), rich_runs.clone());
        sh.set_style(1, 1, blue_fill);
    }
    app.recalc_all_and_deps_adaptive();

    // 1) Ctrl multi-select scattered cells (C2, E4, G6) + overlapping rect (E4:F5 & F5:G6):
    //    paste 1x1 formula + style + note + CF + DV via Ctrl+V.
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.clip_copy(false, &ctx);
    let stamp1 = app.clipboard.clip_stamp.clone();

    app.sel = (1, 2); // C2
    app.sel_end = (1, 2);
    app.doc.view.extra_sel = vec![(3, 4, 4, 5), (4, 5, 5, 6)]; // E4:F5 overlapping F5:G6
    app.clip_paste(false, stamp1.clone());

    let expected_targets = [
        (1, 2), // C2 -> =B2*2
        (3, 4), (3, 5), (4, 4), (4, 5), (4, 6), (5, 5), (5, 6),
    ];
    let verify_scattered = |wb: &sheetcore::Workbook, tag: &str| {
        let sh = wb.sheet(0);
        for &(rr, cc) in &expected_targets {
            let expected_f = format!("={}*2", sheetcore::cell_name(rr, cc - 1));
            assert_eq!(sh.formula_of(rr, cc), Some(expected_f.as_str()), "{tag} ({rr},{cc}) formula");
            let st = wb.styles.get(sh.style_of(rr, cc));
            assert!(st.bold && st.fill == Some([255, 242, 204]), "{tag} ({rr},{cc}) style");
            assert_eq!(
                sh.notes.get(&CellRef::new(rr, cc)).map(|n| n.text.as_str()),
                Some("formula-note"),
                "{tag} ({rr},{cc}) note"
            );
            assert!(sheetcore::dv::find(&sh.dv, rr, cc).is_some(), "{tag} ({rr},{cc}) DV");
            assert!(
                sh.cf.blocks.iter().any(|b| b.ranges.iter().any(|&(a, b, c, d)| rr >= a && rr <= c && cc >= b && cc <= d)),
                "{tag} ({rr},{cc}) CF"
            );
        }
        // Gap cells must remain untouched.
        assert_eq!(sh.value(2, 3), Value::Empty, "{tag} gap D3");
        assert_eq!(sh.value(3, 6), Value::Empty, "{tag} gap G4");
        assert_eq!(sh.value(5, 4), Value::Empty, "{tag} gap E6");
    };
    verify_scattered(&app.wb, "after-paste");
    // Multi-selection must be preserved after paste!
    assert_eq!(app.sel, (1, 2));
    assert_eq!(app.doc.view.extra_sel, vec![(3, 4, 4, 5), (4, 5, 5, 6)]);

    // 1-step Undo restores every target cell, style, note, CF, DV; Redo re-applies.
    assert!(app.apply_undo(false), "undo scattered paste: {}", app.status);
    for &(rr, cc) in &expected_targets {
        assert_eq!(app.wb.sheet(0).value(rr, cc), Value::Empty);
        assert!(app.wb.sheet(0).formula_of(rr, cc).is_none());
        assert!(app.wb.sheet(0).notes.get(&CellRef::new(rr, cc)).is_none());
        assert!(sheetcore::dv::find(&app.wb.sheet(0).dv, rr, cc).is_none());
    }
    assert!(app.apply_undo(true), "redo scattered paste: {}", app.status);
    verify_scattered(&app.wb, "after-redo");

    // XLSX save & reopen roundtrip preserves all pasted formulas, styles, notes, CF, DV.
    let xlsx_path = env.path("multi-select-scattered.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&xlsx_path).unwrap();
    verify_scattered(&reopened, "after-xlsx-reopen");

    // 2) Paste rich text via Ctrl+V copies runs to all Ctrl-selected cells; Ctrl+Shift+V strips runs & preserves style.
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let rich_stamp = app.clipboard.clip_stamp.clone();

    app.sel = (0, 8); // I1
    app.sel_end = (0, 8);
    app.doc.view.extra_sel = vec![(2, 8, 2, 8), (4, 9, 4, 9)]; // I3, J5
    app.clip_paste(false, rich_stamp.clone());
    for &(rr, cc) in &[(0, 8), (2, 8), (4, 9)] {
        assert_eq!(app.wb.sheet(0).value(rr, cc), Value::Text("Hi All".into()));
        assert_eq!(app.wb.sheet(0).rich.get(&(rr, cc)), Some(&rich_runs));
        assert_eq!(app.wb.sheet(0).style_of(rr, cc), blue_fill);
    }
    // Now paste values only onto same multi-selection: strips rich runs, preserves style.
    app.clip_paste(true, rich_stamp);
    for &(rr, cc) in &[(0, 8), (2, 8), (4, 9)] {
        assert_eq!(app.wb.sheet(0).value(rr, cc), Value::Text("Hi All".into()));
        assert!(!app.wb.sheet(0).rich.contains_key(&(rr, cc)), "Ctrl+Shift+V must clear rich runs");
        assert_eq!(app.wb.sheet(0).style_of(rr, cc), blue_fill, "Ctrl+Shift+V must keep existing style");
    }

    // 3) Multi-cell 2x2 block with merge + formula pasted to two disjoint non-Cartesian blocks
    //    (exact 2x2 at K1:L2 + tiled 4x2 at N5:O8).
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(10, 0, number(5.0));
        sh.set(10, 1, formula("=A11*3"));
        sh.set(11, 0, Cell { value: Value::Text("MergedHeader".into()), formula: None });
        sh.merges.push((11, 0, 11, 1));
    }
    app.recalc_all_and_deps_adaptive();
    app.sel = (10, 0);
    app.sel_end = (11, 1);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let blk_stamp = app.clipboard.clip_stamp.clone();

    app.sel = (0, 10); // K1:L2 (2x2)
    app.sel_end = (1, 11);
    app.doc.view.extra_sel = vec![(4, 13, 7, 14)]; // N5:O8 (4x2 = 2x1 tiled)
    app.clip_paste(false, blk_stamp);
    assert_eq!(app.wb.sheet(0).value(0, 10), Value::Number(5.0), "{}", app.status);
    assert_eq!(app.wb.sheet(0).formula_of(0, 11), Some("=K1*3"));
    assert_eq!(app.wb.sheet(0).value(0, 11), Value::Number(15.0));
    assert_eq!(app.wb.sheet(0).value(1, 10), Value::Text("MergedHeader".into()));
    assert!(app.wb.sheet(0).merges.contains(&(1, 10, 1, 11)));
    // Second block N5:O8 tiled twice vertically:
    for top in [4u32, 6u32] {
        assert_eq!(app.wb.sheet(0).value(top, 13), Value::Number(5.0));
        assert_eq!(
            app.wb.sheet(0).formula_of(top, 14),
            Some(format!("=N{}*3", top + 1).as_str())
        );
        assert_eq!(app.wb.sheet(0).value(top + 1, 13), Value::Text("MergedHeader".into()));
        assert!(app.wb.sheet(0).merges.contains(&(top + 1, 13, top + 1, 14)));
    }
    assert!(app.apply_undo(false));
    assert!(!app.wb.sheet(0).merges.contains(&(1, 10, 1, 11)));
    assert!(!app.wb.sheet(0).merges.contains(&(5, 13, 5, 14)));
    assert!(app.apply_undo(true));
    assert!(app.wb.sheet(0).merges.contains(&(7, 13, 7, 14)));

    // 4) External TSV, external HTML (`paste_office_block`), and external XMLSS (`paste_sparse_xmlss_ext`)
    //    pasted to Ctrl multi-selected cells.
    app.sel = (15, 0);
    app.sel_end = (15, 0);
    app.doc.view.extra_sel = vec![(15, 2, 15, 2), (17, 4, 17, 4)];
    app.clip_paste(false, Some("777".into()));
    for &(rr, cc) in &[(15, 0), (15, 2), (17, 4)] {
        assert_eq!(app.wb.sheet(0).value(rr, cc), Value::Number(777.0), "TSV multi-select ({rr},{cc})");
    }

    let html_blk = crate::office_clipboard::OfficeBlock {
        rows: vec![vec![crate::office_clipboard::OfficeCell {
            text: "HtmlVal".into(),
            bold: true,
            fill: Some([255, 200, 200]),
            ..Default::default()
        }]],
    };
    app.sel = (18, 0);
    app.sel_end = (18, 0);
    app.doc.view.extra_sel = vec![(18, 3, 18, 3)];
    assert!(app.paste_office_block(&html_blk));
    for &(rr, cc) in &[(18, 0), (18, 3)] {
        assert_eq!(app.wb.sheet(0).value(rr, cc), Value::Text("HtmlVal".into()));
        let st = app.wb.styles.get(app.wb.sheet(0).style_of(rr, cc));
        assert!(st.bold && st.fill == Some([255, 200, 200]));
    }

    let xml = r##"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Worksheet ss:Name="Sheet1">
  <Table ss:ExpandedColumnCount="1" ss:ExpandedRowCount="1">
   <Row>
    <Cell ss:Formula="=RC[-1]+10"><Data ss:Type="Number">10</Data></Cell>
   </Row>
  </Table>
 </Worksheet>
</Workbook>"##;
    let sparse = sheetcore::clipboard_xmlss::parse_sparse_ext(xml, false).unwrap();
    app.wb.sheet_mut(0).set(20, 0, number(5.0));
    app.wb.sheet_mut(0).set(22, 2, number(8.0));
    app.sel = (20, 1); // B21 -> =A21+10 = 15
    app.sel_end = (20, 1);
    app.doc.view.extra_sel = vec![(22, 3, 22, 3)]; // D23 -> =C23+10 = 18
    assert!(app.paste_sparse_xmlss_ext(&sparse, false));
    assert_eq!(app.wb.sheet(0).formula_of(20, 1), Some("=A21+10"));
    assert_eq!(app.wb.sheet(0).value(20, 1), Value::Number(15.0));
    assert_eq!(app.wb.sheet(0).formula_of(22, 3), Some("=C23+10"));
    assert_eq!(app.wb.sheet(0).value(22, 3), Value::Number(18.0));
}

#[test]
fn multi_select_paste_ctrl_g_visible_cells_and_blanks_skip_all_hidden_rows_and_cols() {
    use crate::wps_menus::SpecialTarget;
    use sheetcore::style::CellStyle;

    let _env = TestEnv::new("multi-select-ctrl-g-visible-blanks");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    let accent = app.wb.styles.intern(CellStyle {
        fill: Some([198, 224, 180]),
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        // Seed A1:D6 (rows 0..=5, cols 0..=3) with sentinel values.
        // Hide row 1 (filter), row 3 (manual), and col 1 (B).
        for r in 0..6u32 {
            for c in 0..4u32 {
                sh.set(r, c, number((r * 100 + c) as f64));
            }
        }
        sh.hidden_rows.insert(1);
        sh.hidden_rows_user.insert(3);
        sh.hidden_cols.insert(1);
        // Source 1x1 styled value at F1 (0, 5)
        sh.set(0, 5, number(999.0));
        sh.set_style(0, 5, accent);
    }

    // 1) Ctrl+G -> VisibleCells on A1:D6, then 1x1 Ctrl+V:
    app.sel = (0, 5);
    app.sel_end = (0, 5);
    app.clip_copy(false, &ctx);
    let stamp1 = app.clipboard.clip_stamp.clone();

    app.sel = (0, 0);
    app.sel_end = (5, 3);
    app.doc.view.extra_sel.clear();
    app.select_special(SpecialTarget::VisibleCells);
    assert!(!app.doc.view.extra_sel.is_empty(), "VisibleCells must split across hidden row/col");
    app.clip_paste(false, stamp1);

    let vis_rows = [0u32, 2, 4, 5];
    let vis_cols = [0u32, 2, 3];
    for r in 0..6u32 {
        for c in 0..4u32 {
            let is_vis = vis_rows.contains(&r) && vis_cols.contains(&c);
            if is_vis {
                assert_eq!(app.wb.sheet(0).value(r, c), Value::Number(999.0), "visible ({r},{c})");
                assert_eq!(app.wb.sheet(0).style_of(r, c), accent, "visible style ({r},{c})");
            } else {
                assert_eq!(
                    app.wb.sheet(0).value(r, c),
                    Value::Number((r * 100 + c) as f64),
                    "hidden ({r},{c}) MUST NOT be overwritten"
                );
                assert_eq!(app.wb.sheet(0).style_of(r, c), 0, "hidden style ({r},{c}) untouched");
            }
        }
    }
    // Single-step Undo restores original visible cells cleanly.
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(0.0));
    assert_eq!(app.wb.sheet(0).value(5, 3), Value::Number(503.0));

    // 2) Multi-cell 2x3 clipboard pasted onto Ctrl+G VisibleCells (4 visible rows x 3 visible cols = 2x1 tiled):
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(10, 5, number(11.0));
        sh.set(10, 6, number(12.0));
        sh.set(10, 7, number(13.0));
        sh.set(11, 5, number(21.0));
        sh.set(11, 6, number(22.0));
        sh.set(11, 7, number(23.0));
    }
    app.sel = (10, 5);
    app.sel_end = (11, 7);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let stamp2x3 = app.clipboard.clip_stamp.clone();

    app.sel = (0, 0);
    app.sel_end = (5, 3);
    app.select_special(SpecialTarget::VisibleCells);
    app.clip_paste(false, stamp2x3);
    let expect_rows = [(0u32, 10.0), (2, 20.0), (4, 10.0), (5, 20.0)];
    for &(r, base) in &expect_rows {
        assert_eq!(app.wb.sheet(0).value(r, 0), Value::Number(base + 1.0));
        assert_eq!(app.wb.sheet(0).value(r, 2), Value::Number(base + 2.0));
        assert_eq!(app.wb.sheet(0).value(r, 3), Value::Number(base + 3.0));
    }
    // Hidden rows & col B still untouched!
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(100.0));
    assert_eq!(app.wb.sheet(0).value(3, 3), Value::Number(303.0));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(201.0));

    // 3) Ctrl+G -> Blanks + 1x1 formula paste fills every blank cell with relative formula!
    app.wb.sheets.push(Sheet::new("BlanksTest"));
    app.switch_sheet_view(1);
    {
        let sh = app.wb.sheet_mut(1);
        sh.set(0, 0, number(10.0));
        // (1, 0) blank -> should become =A1
        sh.set(2, 0, number(20.0));
        // (3, 0) blank -> should become =A3
        // (4, 0) blank -> should become =A4
        sh.set(0, 1, number(100.0));
        // (1, 1) blank -> should become =B1
        sh.set(2, 1, number(200.0));
        // Source formula at D2 (1, 3) referencing cell above: =D1
        sh.set(1, 3, formula("=D1"));
    }
    app.sel = (1, 3);
    app.sel_end = (1, 3);
    app.clip_copy(false, &ctx);
    let blank_stamp = app.clipboard.clip_stamp.clone();

    app.sel = (0, 0);
    app.sel_end = (4, 1);
    app.doc.view.extra_sel.clear();
    app.select_special(SpecialTarget::Blanks);
    assert!(!app.doc.view.extra_sel.is_empty(), "Blanks selection should have multiple areas");
    app.clip_paste(false, blank_stamp);

    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheet(1).formula_of(1, 0), Some("=A1"));
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheet(1).value(2, 0), Value::Number(20.0));
    assert_eq!(app.wb.sheet(1).formula_of(3, 0), Some("=A3"));
    assert_eq!(app.wb.sheet(1).value(3, 0), Value::Number(20.0));
    assert_eq!(app.wb.sheet(1).formula_of(4, 0), Some("=A4"));
    assert_eq!(app.wb.sheet(1).value(4, 0), Value::Number(20.0));
    assert_eq!(app.wb.sheet(1).formula_of(1, 1), Some("=B1"));
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(100.0));

    // 4) Background async TSV paste preserves `extra_sel` across async completion!
    app.sel = (10, 0);
    app.sel_end = (10, 0);
    app.doc.view.extra_sel = vec![(10, 2, 10, 2), (12, 1, 12, 1)];
    let tx = app.begin_background_paste_payload(false, None);
    tx.send(Ok(super::sparse::BackgroundPastePayload::Tsv(SheetApp::parse_clip_text(
        "42",
        app.wb.date_system,
    ))))
    .unwrap();
    app.poll_background_paste();
    for &(rr, cc) in &[(10, 0), (10, 2), (12, 1)] {
        assert_eq!(app.wb.sheet(1).value(rr, cc), Value::Number(42.0), "bg paste ({rr},{cc})");
    }
}

#[test]
fn multi_select_paste_special_wps_variants_and_paste_link() {
    use crate::wps_menus::PasteMode;
    use sheetcore::CellRef;
    use sheetcore::dv::{DataValidation, DvKind};
    use sheetcore::notes::Note;
    use sheetcore::protection::{ProtPerms, SheetProtection};
    use sheetcore::style::{Border, CellStyle};

    let _env = TestEnv::new("multi-select-paste-special-wps-link");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    let bordered_fmt = app.wb.styles.intern(CellStyle {
        bold: true,
        format: "0.00%".into(),
        border: [Border { style: 1, color: [0, 0, 0] }; 4],
        locked: false,
        ..Default::default()
    });
    let locked_hidden = app.wb.styles.intern(CellStyle {
        locked: true,
        hidden: true,
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(5.0));
        sh.set_style(0, 0, bordered_fmt);
        sh.cols.set(0, 140.0);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, author: "u".into(), text: "note-a1".into() },
        );
        sh.dv.push(DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: DvKind::List,
            f1: r#""A,B""#.into(),
            ..Default::default()
        });
        // Seed targets for Paste Special -> Add on overlapping rects (C1:D2 + D2:E3)
        for &(r, c, v) in &[(0, 2, 10.0), (0, 3, 20.0), (1, 3, 30.0), (2, 4, 40.0)] {
            sh.set(r, c, number(v));
        }
        // Locked+hidden cells for PasteFormats protection test
        sh.set(5, 2, number(1.0));
        sh.set_style(5, 2, locked_hidden);
        sh.set(5, 4, number(2.0));
        sh.set_style(5, 4, locked_hidden);
    }

    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_copy(false, &ctx);
    let stamp = app.clipboard.clip_stamp.clone();

    // 1) Paste Special -> Add (ps_op = 1) onto overlapping multi-selection: D2 (1,3) must add ONCE (+5 = 35, NOT +10 = 40)!
    app.sel = (0, 2);
    app.sel_end = (1, 3);
    app.doc.view.extra_sel = vec![(1, 3, 2, 4)];
    app.dialogs.cell_sheet.ps_kind = 1; // Values
    app.dialogs.cell_sheet.ps_op = 1; // Add
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_skip_blanks = false;
    app.paste_special_apply_text(&ctx, stamp.clone());
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(15.0));
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(25.0));
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Number(35.0), "overlapping cell must add once");
    assert_eq!(app.wb.sheet(0).value(2, 4), Value::Number(45.0));
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(5.0), "blank target treated as 0 + 5");

    // 2) Paste Special -> Comments (ps_kind = 8) & Validation (ps_kind = 9) & Column Widths (ps_kind = 5)
    app.dialogs.cell_sheet.ps_op = 0;
    app.sel = (0, 6);
    app.sel_end = (0, 6);
    app.doc.view.extra_sel = vec![(2, 8, 2, 8)];
    app.dialogs.cell_sheet.ps_kind = 8; // Comments
    app.paste_special_apply_text(&ctx, stamp.clone());
    assert_eq!(app.wb.sheet(0).notes.get(&CellRef::new(0, 6)).map(|n| n.text.as_str()), Some("note-a1"));
    assert_eq!(app.wb.sheet(0).notes.get(&CellRef::new(2, 8)).map(|n| n.text.as_str()), Some("note-a1"));

    app.dialogs.cell_sheet.ps_kind = 9; // Validation
    app.paste_special_apply_text(&ctx, stamp.clone());
    assert!(sheetcore::dv::find(&app.wb.sheet(0).dv, 0, 6).is_some());
    assert!(sheetcore::dv::find(&app.wb.sheet(0).dv, 2, 8).is_some());

    app.dialogs.cell_sheet.ps_kind = 5; // Column Widths
    app.paste_special_apply_text(&ctx, stamp.clone());
    assert!((app.wb.sheet(0).cols.size(6) - 140.0).abs() < 0.5);
    assert!((app.wb.sheet(0).cols.size(8) - 140.0).abs() < 0.5);
    assert!(app.apply_undo(false));
    assert!((app.wb.sheet(0).cols.size(6) - 140.0).abs() > 1.0);
    assert!((app.wb.sheet(0).cols.size(8) - 140.0).abs() > 1.0);

    // 3) Paste Special -> Formats (ps_kind = 3) on protected sheet with FormatCells = true
    //    formats ALL locked multi-selected cells while preserving locked & hidden flags!
    app.wb.sheet_mut(0).protection = Some(SheetProtection {
        sheet: true,
        perms: ProtPerms { format_cells: true, ..ProtPerms::default() },
        ..SheetProtection::default()
    });
    app.sel = (5, 2);
    app.sel_end = (5, 2);
    app.doc.view.extra_sel = vec![(5, 4, 5, 4)];
    app.dialogs.cell_sheet.ps_kind = 3; // Formats
    app.paste_special_apply_text(&ctx, stamp.clone());
    for &(r, c) in &[(5, 2), (5, 4)] {
        let st = app.wb.styles.get(app.wb.sheet(0).style_of(r, c));
        assert!(st.bold && st.format == "0.00%", "format pasted to ({r},{c}): {}", app.status);
        assert!(st.locked && st.hidden, "locked & hidden preserved on ({r},{c})");
    }
    app.wb.sheet_mut(0).protection = None;

    // 4) Paste Special -> Transpose (1x2 -> 2x1) onto two disjoint 2x1 blocks + Skip Blanks
    app.wb.sheet_mut(0).set(8, 0, number(100.0));
    app.wb.sheet_mut(0).set(8, 1, Cell::default()); // blank
    app.sel = (8, 0);
    app.sel_end = (8, 1);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let tr_stamp = app.clipboard.clip_stamp.clone();

    app.wb.sheet_mut(0).set(9, 2, number(555.0)); // second cell of first 2x1 block
    app.wb.sheet_mut(0).set(11, 5, number(666.0)); // second cell of second 2x1 block
    app.sel = (8, 2);
    app.sel_end = (9, 2);
    app.doc.view.extra_sel = vec![(10, 5, 11, 5)];
    app.dialogs.cell_sheet.ps_kind = 0;
    app.dialogs.cell_sheet.ps_transpose = true;
    app.dialogs.cell_sheet.ps_skip_blanks = true;
    app.paste_special_apply_text(&ctx, tr_stamp);
    assert_eq!(app.wb.sheet(0).value(8, 2), Value::Number(100.0));
    assert_eq!(app.wb.sheet(0).value(9, 2), Value::Number(555.0), "skip blanks kept C10");
    assert_eq!(app.wb.sheet(0).value(10, 5), Value::Number(100.0));
    assert_eq!(app.wb.sheet(0).value(11, 5), Value::Number(666.0), "skip blanks kept F12");
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_skip_blanks = false;

    // 5) WPS Paste Variants (`NoBorders`, `ValuesNumFmt`, `ColWidths`) & `paste_link` on Ctrl multi-selection
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let wps_stamp = app.clipboard.clip_stamp.clone();

    app.sel = (15, 1);
    app.sel_end = (15, 1);
    app.doc.view.extra_sel = vec![(15, 3, 15, 3)];
    app.apply_wps_paste_variant_rich(PasteMode::NoBorders, wps_stamp.clone(), None);
    for &(r, c) in &[(15, 1), (15, 3)] {
        assert_eq!(app.wb.sheet(0).value(r, c), Value::Number(5.0));
        let st = app.wb.styles.get(app.wb.sheet(0).style_of(r, c));
        assert!(st.bold && st.border.iter().all(|b| b.style == 0), "NoBorders cleared borders on ({r},{c})");
    }

    app.sel = (16, 1);
    app.sel_end = (16, 1);
    app.doc.view.extra_sel = vec![(16, 3, 16, 3)];
    app.apply_wps_paste_variant_rich(PasteMode::ColWidths, wps_stamp.clone(), None);
    assert!((app.wb.sheet(0).cols.size(1) - 140.0).abs() < 0.5);
    assert!((app.wb.sheet(0).cols.size(3) - 140.0).abs() < 0.5);

    // Paste Link onto two Ctrl-selected cells
    app.sel = (17, 1);
    app.sel_end = (17, 1);
    app.doc.view.extra_sel = vec![(18, 4, 18, 4)];
    app.paste_link();
    assert_eq!(app.wb.sheet(0).formula_of(17, 1), Some("=A1"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).formula_of(18, 4), Some("=A1"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(17, 1), Value::Number(5.0));
    assert_eq!(app.wb.sheet(0).value(18, 4), Value::Number(5.0));
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).formula_of(17, 1).is_none());
    assert!(app.wb.sheet(0).formula_of(18, 4).is_none());
}

#[test]
fn multi_select_paste_rejections_noop_protection_pivots_arrays_and_partial_merges() {
    use crate::wps_menus::SpecialTarget;
    use sheetcore::CellRef;
    use sheetcore::protection::{ProtPerms, SheetProtection};
    use sheetcore::style::CellStyle;

    let _env = TestEnv::new("multi-select-paste-rejections-guards");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    // Seed redo branch so every rejection & NoOp verifies redo stack is preserved!
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.execute_cell_batch_edit(
        sheetcore::tx::CellBatchIntent::new(0, vec![sheetcore::tx::CellWrite::cell(0, 0, number(1.0))]),
        "seed-1",
        (0, 0, 0),
    )
    .unwrap();
    app.execute_cell_batch_edit(
        sheetcore::tx::CellBatchIntent::new(0, vec![sheetcore::tx::CellWrite::cell(0, 0, number(2.0))]),
        "seed-2",
        (0, 0, 0),
    )
    .unwrap();
    assert!(app.apply_undo(false));
    let redo_before = app.undo.depth().1;
    assert!(redo_before > 0);
    app.wb.dirty = false;

    // 1) Mismatched multi-cell clipboard (2x2) on 3 visible rows (Ctrl+G VisibleCells) -> rejected!
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..2u32 {
            for c in 0..2u32 {
                sh.set(r, c, number((r * 10 + c + 1) as f64));
            }
        }
        sh.set(1, 4, number(999.0)); // hidden row sentinel
        sh.hidden_rows_user.insert(1);
    }
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.clip_copy(false, &ctx);
    let stamp2x2 = app.clipboard.clip_stamp.clone();

    let gen_before = app.doc_gen;
    app.sel = (0, 4);
    app.sel_end = (3, 5); // 3 visible rows (0, 2, 3) x 2 cols -> not divisible by 2 rows!
    app.select_special(SpecialTarget::VisibleCells);
    app.clip_paste(false, stamp2x2.clone());
    assert!(app.status.contains("不匹配"), "{}", app.status);
    assert_eq!(app.doc_gen, gen_before);
    assert!(!app.wb.dirty);
    assert_eq!(app.undo.depth().1, redo_before);
    assert_eq!(app.wb.sheet(0).value(1, 4), Value::Number(999.0), "hidden row untouched");

    // 2) Cut + multi-selection -> rejected cleanly across clip_paste, PasteSpecial, paste_link!
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel.clear();
    app.clip_copy(true, &ctx);
    let cut_stamp = app.clipboard.clip_stamp.clone();

    app.sel = (5, 0);
    app.sel_end = (5, 0);
    app.doc.view.extra_sel = vec![(5, 2, 5, 2)];
    app.clip_paste(false, cut_stamp.clone());
    assert!(app.status.contains("剪切"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0), "cut source intact");
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty);
    assert_eq!(app.undo.depth().1, redo_before);

    app.dialogs.cell_sheet.ps_kind = 1;
    app.paste_special_apply_text(&ctx, cut_stamp.clone());
    assert!(app.status.contains("剪切"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty);

    app.paste_link();
    assert!(app.status.contains("剪切"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty);

    // 3) Partial merge overlap -> rejected atomically!
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let stamp1x1 = app.clipboard.clip_stamp.clone();

    app.wb.sheet_mut(0).merges.push((8, 0, 9, 1)); // A9:B10
    app.sel = (8, 3); // D9
    app.sel_end = (8, 3);
    app.doc.view.extra_sel = vec![(8, 0, 8, 0)]; // partial top-left of A9:B10
    app.clip_paste(false, stamp1x1.clone());
    assert!(app.status.contains("合并"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(8, 3), Value::Empty, "sibling D9 must stay empty");
    assert_eq!(app.undo.depth().1, redo_before);

    // 4) Partial CSE array overlap & pivot overlap -> rejected atomically!
    app.wb.sheet_mut(0).arrays.push((CellRef::new(12, 0), (12, 0, 13, 1)));
    app.sel = (12, 0);
    app.sel_end = (12, 0);
    app.doc.view.extra_sel = vec![(12, 3, 12, 3)];
    app.clip_paste(false, stamp1x1.clone());
    assert_eq!(app.wb.sheet(0).value(12, 3), Value::Empty, "partial array must block whole batch");
    assert_eq!(app.undo.depth().1, redo_before);

    let sheet_id = app.wb.sheet(0).identity;
    app.wb.external_pivots.push(
        sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
            sheet_id,
            "PivotMulti".into(),
            "xl/pivotTables/pivotTable1.xml".into(),
            (14, 0, 14, 1),
        ),
    );
    app.sel = (14, 0);
    app.sel_end = (14, 0);
    app.doc.view.extra_sel = vec![(14, 4, 14, 4)];
    app.clip_paste(false, stamp1x1.clone());
    assert!(app.status.contains("透视表"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(14, 4), Value::Empty, "pivot overlap must block sibling");
    assert_eq!(app.undo.depth().1, redo_before);
    app.wb.external_pivots.clear();

    // 5) Protected sheet:
    //    (a) Unlocked target + locked sibling -> atomic rejection!
    //    (b) Hidden locked row excluded by Ctrl+G VisibleCells -> unlocked visible targets SUCCEED!
    let unlocked = app.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
    let unlocked_red = app.wb.styles.intern(CellStyle {
        locked: false,
        fill: Some([255, 0, 0]),
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(77.0));
        sh.set_style(0, 0, unlocked_red);
        sh.set_style(15, 0, unlocked); // unlocked
        // (15, 2) stays default locked!
        // Visible rows 17 & 19 unlocked, hidden row 18 stays locked!
        sh.set_style(17, 0, unlocked);
        sh.set_style(19, 0, unlocked);
        sh.hidden_rows_user.insert(18);
        sh.protection = Some(SheetProtection {
            sheet: true,
            perms: ProtPerms { format_cells: false, ..ProtPerms::select_only() },
            ..SheetProtection::default()
        });
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let prot_stamp = app.clipboard.clip_stamp.clone();

    // (a) Locked sibling blocks whole batch
    app.sel = (15, 0);
    app.sel_end = (15, 0);
    app.doc.view.extra_sel = vec![(15, 2, 15, 2)];
    app.clip_paste(true, prot_stamp.clone());
    assert!(app.status.contains("受保护"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(15, 0), Value::Empty, "unlocked sibling untouched on reject");

    // (b) Ctrl+G VisibleCells skips locked hidden row 18:
    //     PasteAll (changes fill when FormatCells=false) rejects; PasteValues succeeds!
    app.sel = (17, 0);
    app.sel_end = (19, 0);
    app.doc.view.extra_sel.clear();
    app.select_special(SpecialTarget::VisibleCells);
    app.clip_paste(false, prot_stamp.clone());
    assert!(app.status.contains("受保护"), "FormatCells=false must block style change: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(17, 0), Value::Empty);

    app.clip_paste(true, prot_stamp.clone());
    assert_eq!(app.wb.sheet(0).value(17, 0), Value::Number(77.0), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(18, 0), Value::Empty, "locked hidden row 18 untouched");
    assert_eq!(app.wb.sheet(0).value(19, 0), Value::Number(77.0));

    // 6) Strict No-Op preserves redo branch, dirty flag, and doc_gen!
    app.wb.sheet_mut(0).protection = None;
    app.wb.dirty = false;
    let gen_noop = app.doc_gen;
    let undo_noop = app.undo.depth();
    // Make a redo entry first
    app.execute_cell_batch_edit(
        sheetcore::tx::CellBatchIntent::new(0, vec![sheetcore::tx::CellWrite::cell(25, 0, number(1.0))]),
        "seed-noop",
        (0, 25, 0),
    )
    .unwrap();
    assert!(app.apply_undo(false));
    app.wb.dirty = false;
    let redo_noop = app.undo.depth().1;
    let gen_after_undo = app.doc_gen;
    let undo_after_undo = app.undo.depth();
    let _ = (gen_noop, undo_noop);

    // Paste same 77.0 values again onto (17, 0) & (19, 0) -> strict NoOp!
    app.sel = (17, 0);
    app.sel_end = (17, 0);
    app.doc.view.extra_sel = vec![(19, 0, 19, 0)];
    app.clip_paste(true, prot_stamp);
    assert!(!app.wb.dirty, "strict NoOp must not dirty workbook");
    assert_eq!(app.doc_gen, gen_after_undo, "strict NoOp must not bump doc_gen");
    assert_eq!(app.undo.depth(), undo_after_undo, "strict NoOp must not push undo");
    assert_eq!(app.undo.depth().1, redo_noop, "strict NoOp must preserve redo branch");
}

#[test]
fn multi_select_paste_tcp_collab_convergence_and_hidden_vs_visible_leases() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use crate::wps_menus::SpecialTarget;
    use sheetcore::CellRef;
    use sheetcore::dv::{DataValidation, DvKind};
    use sheetcore::notes::Note;
    use sheetcore::richtext::RichRun;
    use sheetcore::style::CellStyle;

    let env = TestEnv::new("multi-select-paste-tcp-collab");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

    let bold_fill = host.wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([255, 242, 204]),
        ..Default::default()
    });
    let rich_runs = vec![RichRun { bold: true, ..RichRun::plain("CollabRich") }];
    {
        let sh = host.wb.sheet_mut(0);
        sh.set(0, 0, number(50.0));
        sh.set(0, 1, Cell { value: Value::Text("CollabRich".into()), formula: None });
        sh.set_style(0, 1, bold_fill);
        sh.rich.insert((0, 1), rich_runs.clone());
        sh.notes.insert(
            CellRef::new(0, 1),
            Note { r: 0, c: 1, author: "H".into(), text: "shared-note".into() },
        );
        sh.dv.push(DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: DvKind::List,
            f1: r#""CollabRich,Other""#.into(),
            ..Default::default()
        });
        for r in 0..4u32 {
            sh.set(r, 4, number((r + 1) as f64));
        }
        sh.hidden_rows_user.insert(1);
    }
    let seeded: Vec<(usize, u32, u32)> = vec![(0, 0, 0), (0, 0, 1), (0, 0, 4), (0, 1, 4), (0, 2, 4), (0, 3, 4)];
    host.recalc_and_broadcast(&seeded);
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(3, 4) == Value::Number(4.0)
    });

    // 1) Plain multi-select Ctrl+V values converge across TCP + Undo/Redo converge!
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.clip_copy(false, &ctx);
    let plain_stamp = host.clipboard.clip_stamp.clone();

    host.sel = (2, 0);
    host.sel_end = (2, 0);
    host.doc.view.extra_sel = vec![(4, 2, 4, 2), (6, 3, 6, 3)];
    host.clip_paste(true, plain_stamp);
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(2, 0) == Value::Number(50.0)
            && g.wb.sheet(0).value(4, 2) == Value::Number(50.0)
            && g.wb.sheet(0).value(6, 3) == Value::Number(50.0)
    });

    assert!(host.apply_undo(false));
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(2, 0) == Value::Empty
            && g.wb.sheet(0).value(4, 2) == Value::Empty
            && g.wb.sheet(0).value(6, 3) == Value::Empty
    });
    assert!(host.apply_undo(true));
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(6, 3) == Value::Number(50.0)
    });

    // 2) Compound Ctrl multi-select paste (style + rich runs + note + DV) converges via ConditionalPastePatch!
    host.sel = (0, 1);
    host.sel_end = (0, 1);
    host.doc.view.extra_sel.clear();
    host.clip_copy(false, &ctx);
    let comp_stamp = host.clipboard.clip_stamp.clone();

    host.sel = (8, 0);
    host.sel_end = (8, 0);
    host.doc.view.extra_sel = vec![(8, 2, 8, 2)];
    host.clip_paste(false, comp_stamp);
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(8, 0) == Value::Text("CollabRich".into())
            && g.wb.sheet(0).value(8, 2) == Value::Text("CollabRich".into())
            && g.wb.sheet(0).rich.get(&(8, 2)) == Some(&rich_runs)
            && g.wb.sheet(0).notes.get(&CellRef::new(8, 2)).map(|n| n.text.as_str()) == Some("shared-note")
            && sheetcore::dv::find(&g.wb.sheet(0).dv, 8, 2).is_some()
    });
    for &(r, c) in &[(8, 0), (8, 2)] {
        let g_st = guest.wb.styles.get(guest.wb.sheet(0).style_of(r, c));
        assert!(g_st.bold && g_st.fill == Some([255, 242, 204]));
    }

    // 3) Ctrl+G VisibleCells + collab leases:
    //    (a) Guest leases HIDDEN row (1, 4) -> Host pastes to visible cells in E1:E4 -> SUCCEEDS!
    guest.editor.edit_sel = Some((1, 4));
    guest.doc.collab.pending_edit = Some("edit".into());
    guest.net.as_ref().unwrap().request_lock(0, 1, 4, "Guest");
    until(&mut host, &mut guest, |h, g| {
        h.lock_holder_on(0, 1, 4).is_some() && g.doc.collab.my_lock == Some((0, 1, 4))
    });

    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.doc.view.extra_sel.clear();
    host.clip_copy(false, &ctx);
    let v_stamp = host.clipboard.clip_stamp.clone();

    host.sel = (0, 4);
    host.sel_end = (3, 4);
    host.select_special(SpecialTarget::VisibleCells);
    host.clip_paste(true, v_stamp.clone());
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(0, 4) == Value::Number(50.0)
            && g.wb.sheet(0).value(2, 4) == Value::Number(50.0)
            && g.wb.sheet(0).value(3, 4) == Value::Number(50.0)
    });
    assert_eq!(guest.wb.sheet(0).value(1, 4), Value::Number(2.0), "hidden row 1 preserved");

    guest.net.as_ref().unwrap().release_lock(0, 1, 4);
    guest.doc.collab.my_lock = None;
    until(&mut host, &mut guest, |h, _| h.lock_holder_on(0, 1, 4).is_none());

    //    (b) Guest leases VISIBLE target (3, 4) -> Host paste to Ctrl+G VisibleCells REJECTED atomically!
    guest.editor.edit_sel = Some((3, 4));
    guest.doc.collab.pending_edit = Some("edit".into());
    guest.net.as_ref().unwrap().request_lock(0, 3, 4, "G");
    until(&mut host, &mut guest, |h, g| {
        h.lock_holder_on(0, 3, 4).is_some() && g.doc.collab.my_lock == Some((0, 3, 4))
    });

    host.sel = (0, 4);
    host.sel_end = (3, 4);
    host.select_special(SpecialTarget::VisibleCells);
    host.clip_paste(false, Some("999".into()));
    assert!(host.status.contains("正在编辑 E4"), "{}", host.status);
    assert_eq!(host.wb.sheet(0).value(0, 4), Value::Number(50.0), "atomic reject keeps E1");
    assert_eq!(guest.wb.sheet(0).value(0, 4), Value::Number(50.0));
}

#[test]
fn multi_select_paste_fragmented_scale_cow_threshold_and_oversized_cap() {
    use crate::wps_menus::SpecialTarget;

    let _env = TestEnv::new("multi-select-paste-scale-cap");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    // 1) Fragmented alternating hidden/visible rows (5,000 rows -> 2,500 disjoint visible rects)
    //    spanning 2 cols (5,000 visible cells): must resolve & paste in O(N log N) without hanging.
    {
        let sh = app.wb.sheet_mut(0);
        for r in (1..5_000u32).step_by(2) {
            sh.hidden_rows_user.insert(r);
            sh.set(r, 0, number(-1.0));
        }
        sh.set(0, 5, number(123.0));
    }
    app.sel = (0, 5);
    app.sel_end = (0, 5);
    app.clip_copy(false, &ctx);
    let stamp = app.clipboard.clip_stamp.clone();

    app.sel = (0, 0);
    app.sel_end = (4_999, 1);
    app.select_special(SpecialTarget::VisibleCells);
    assert_eq!(app.doc.view.extra_sel.len(), 2_499);
    let t0 = std::time::Instant::now();
    app.clip_paste(true, stamp.clone());
    assert!(t0.elapsed() < std::time::Duration::from_secs(5), "fragmented paste took {:?}", t0.elapsed());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(123.0));
    assert_eq!(app.wb.sheet(0).value(4_998, 1), Value::Number(123.0));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(-1.0));
    assert_eq!(app.wb.sheet(0).value(4_999, 0), Value::Number(-1.0));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(4_998, 1), Value::Empty);
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).value(4_998, 1), Value::Number(123.0));

    // 2) Oversized multi-selection (>500k cells) rejects cleanly without OOM or partial write.
    let undo_before = app.undo.depth();
    app.sel = (0, 10);
    app.sel_end = (300_000, 10);
    app.doc.view.extra_sel = vec![(0, 11, 300_000, 11)]; // 600,002 cells > 500,000 cap
    app.clip_paste(true, stamp);
    assert!(app.status.contains("50 万"), "{}", app.status);
    assert_eq!(app.undo.depth(), undo_before);
    assert_eq!(app.wb.sheet(0).value(0, 10), Value::Empty);
}

#[test]
fn multi_select_paste_preserves_compacted_merges_from_filtered_and_multi_copy() {
    let _env = TestEnv::new("multi-select-compact-merges");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    // 1) Filtered copy with hidden rows 1..=5: visible rows are [0, 6], horizontal merge on row 6 (A7:B7).
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("HdrA".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("HdrB".into()), formula: None });
        for r in 1..=5u32 {
            sh.hidden_rows.insert(r);
            sh.set(r, 0, number(r as f64));
        }
        sh.set(6, 0, Cell { value: Value::Text("MergedVis".into()), formula: None });
        sh.merges.push((6, 0, 6, 1));
    }
    app.sel = (0, 0);
    app.sel_end = (6, 1);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let stamp1 = app.clipboard.clip_stamp.clone();
    {
        let clip = app.clipboard.clip.as_ref().expect("filtered clip");
        assert_eq!(clip.source_rows.as_deref(), Some(&[0, 6][..]));
        // `compact_clip_merges` must yield `(1, 0, 1, 1)`, NOT drop it via double partition_point!
        assert_eq!(SheetApp::compact_clip_merges(clip), vec![(1, 0, 1, 1)]);
    }

    // Paste onto 2 disjoint 2x2 blocks on sheet 1 (`C1:D2` + `F1:G2`).
    app.wb.sheets.push(Sheet::new("Dst"));
    app.switch_sheet_view(1);
    app.sel = (0, 2);
    app.sel_end = (1, 3);
    app.doc.view.extra_sel = vec![(0, 5, 1, 6)];
    app.clip_paste(false, stamp1);
    assert_eq!(app.wb.sheet(1).value(1, 2), Value::Text("MergedVis".into()));
    assert_eq!(app.wb.sheet(1).value(1, 5), Value::Text("MergedVis".into()));
    assert!(app.wb.sheet(1).merges.contains(&(1, 2, 1, 3)), "merges={:?}", app.wb.sheet(1).merges);
    assert!(app.wb.sheet(1).merges.contains(&(1, 5, 1, 6)), "merges={:?}", app.wb.sheet(1).merges);
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(1).merges.is_empty());
    assert!(app.apply_undo(true));
    assert!(app.wb.sheet(1).merges.contains(&(1, 2, 1, 3)));
    assert!(app.wb.sheet(1).merges.contains(&(1, 5, 1, 6)));

    // 2) Multi-selection copy across non-contiguous columns (A1:B1 + E1:F1 where E1:F1 is merged)
    //    pasted into a multi-selection preserves the compacted merge at offset col 2..=3!
    app.switch_sheet_view(0);
    app.wb.sheet_mut(0).hidden_rows.clear();
    app.wb.sheet_mut(0).merges.clear();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 4, Cell { value: Value::Text("RightMerge".into()), formula: None });
        sh.merges.push((0, 4, 0, 5));
    }
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.doc.view.extra_sel = vec![(0, 4, 0, 5)];
    app.clip_copy(false, &ctx);
    let stamp2 = app.clipboard.clip_stamp.clone();
    {
        let clip = app.clipboard.clip.as_ref().expect("multi-sel clip");
        assert_eq!(clip.source_cols.as_deref(), Some(&[0, 1, 4, 5][..]));
        assert_eq!(SheetApp::compact_clip_merges(clip), vec![(0, 2, 0, 3)]);
    }
    app.switch_sheet_view(1);
    app.sel = (5, 0);
    app.sel_end = (5, 3);
    app.doc.view.extra_sel = vec![(8, 0, 8, 3)];
    app.clip_paste(false, stamp2);
    assert!(app.wb.sheet(1).merges.contains(&(5, 2, 5, 3)), "merges={:?}", app.wb.sheet(1).merges);
    assert!(app.wb.sheet(1).merges.contains(&(8, 2, 8, 3)), "merges={:?}", app.wb.sheet(1).merges);
}

#[test]
fn paste_col_widths_single_selection_uses_source_col_and_skips_hidden_cols() {
    let _env = TestEnv::new("paste-col-widths-source-col-hidden");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(1.0));
        sh.set(0, 3, number(2.0));
        sh.cols.set(0, 125.0);
        sh.cols.set(1, 55.0); // unselected column B — MUST NOT be copied!
        sh.cols.set(3, 215.0);
        sh.cols.set(6, 77.0); // destination hidden column G — MUST NOT be overwritten!
        sh.hidden_cols.insert(6);
    }

    // Copy non-contiguous multi-selection A1 + D1 -> `clip.source_cols = Some([0, 3])`.
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(0, 3, 0, 3)];
    app.clip_copy(false, &ctx);
    let stamp = app.clipboard.clip_stamp.clone();

    // Single-selection Paste Special -> Column Widths at F1 (col 5), where col G (6) is hidden.
    app.sel = (0, 5);
    app.sel_end = (0, 5);
    app.doc.view.extra_sel.clear();
    app.dialogs.cell_sheet.ps_kind = 5;
    app.paste_special_apply_text(&ctx, stamp);

    let sh = app.wb.sheet(0);
    assert!((sh.cols.size(5) - 125.0).abs() < 0.5, "col F width={}", sh.cols.size(5));
    assert!((sh.cols.size(6) - 77.0).abs() < 0.5, "hidden col G must stay untouched: {}", sh.cols.size(6));
    assert!((sh.cols.size(7) - 215.0).abs() < 0.5, "col H must get col D width 215, got {}", sh.cols.size(7));

    // 1-step Undo restores both F and H while keeping G untouched.
    assert!(app.apply_undo(false));
    let sh = app.wb.sheet(0);
    assert!((sh.cols.size(5) - 125.0).abs() > 1.0);
    assert!((sh.cols.size(6) - 77.0).abs() < 0.5);
    assert!((sh.cols.size(7) - 215.0).abs() > 1.0);
}

#[test]
fn wrap_row_height_syncs_across_filtered_paste_multi_paste_special_and_replace() {
    use sheetcore::style::CellStyle;

    let _env = TestEnv::new("wrap-row-height-paste-and-replace");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    let wrap_sid = app.wb.styles.intern(CellStyle {
        wrap: true,
        ..Default::default()
    });
    let long_txt = "这是一段用于验证自动换行行高同步的长文本内容需要折成多行显示超过默认行高";
    let def_h = app.wb.sheet(0).rows.default_size();

    // (a) Filtered single-selection paste across >4096 hidden rows (rows 1..=5000 hidden -> dst_rows = [0, 5001]).
    {
        let sh = app.wb.sheet_mut(0);
        sh.cols.set(0, 70.0);
        sh.cols.set(3, 70.0);
        sh.set(0, 0, Cell { value: Value::Text("短".into()), formula: None });
        sh.set_style(0, 0, wrap_sid);
        sh.set(1, 0, Cell { value: Value::Text(long_txt.into()), formula: None });
        sh.set_style(1, 0, wrap_sid);
    }
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clip_copy(false, &ctx);
    let stamp_a = app.clipboard.clip_stamp.clone();
    {
        let sh = app.wb.sheet_mut(0);
        sh.hidden_rows.insert_range(1, 5000);
    }
    app.sel = (0, 3);
    app.sel_end = (0, 3);
    app.clip_paste(false, stamp_a);
    assert_eq!(app.wb.sheet(0).value(5001, 3), Value::Text(long_txt.into()));
    assert!(
        app.wb.sheet(0).rows.size(5001) > def_h + 4.0,
        "filtered paste target row 5001 must grow for wrap: h={}",
        app.wb.sheet(0).rows.size(5001)
    );
    assert!(app.apply_undo(false));
    assert!((app.wb.sheet(0).rows.size(5001) - def_h).abs() < 0.5, "1-step undo restores row 5001 height");
    app.wb.sheet_mut(0).hidden_rows.clear();

    // (b) Multi-selection paste (`paste_multi_selection_exec`) + multi-selection Paste Column Widths.
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let stamp_b = app.clipboard.clip_stamp.clone();
    app.wb.sheet_mut(0).cols.set(4, 70.0);
    app.wb.sheet_mut(0).cols.set(5, 70.0);
    app.sel = (10, 4);
    app.sel_end = (10, 4);
    app.doc.view.extra_sel = vec![(12, 5, 12, 5)];
    app.clip_paste(false, stamp_b);
    assert!(app.wb.sheet(0).rows.size(10) > def_h + 4.0, "multi-paste row 10 grew");
    assert!(app.wb.sheet(0).rows.size(12) > def_h + 4.0, "multi-paste row 12 grew");
    assert!(app.apply_undo(false));
    assert!((app.wb.sheet(0).rows.size(10) - def_h).abs() < 0.5);
    assert!((app.wb.sheet(0).rows.size(12) - def_h).abs() < 0.5);

    // Narrow column width pasted onto multi-selection (cols 6 & 8) expands wrapped rows!
    {
        let sh = app.wb.sheet_mut(0);
        sh.cols.set(9, 48.0); // narrow source column J
        sh.cols.set(6, 360.0);
        sh.cols.set(8, 360.0);
        sh.set(14, 6, Cell { value: Value::Text(long_txt.into()), formula: None });
        sh.set_style(14, 6, wrap_sid);
        sh.set(15, 8, Cell { value: Value::Text(long_txt.into()), formula: None });
        sh.set_style(15, 8, wrap_sid);
    }
    app.sel = (0, 9);
    app.sel_end = (0, 9);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let stamp_w = app.clipboard.clip_stamp.clone();
    app.sel = (14, 6);
    app.sel_end = (14, 6);
    app.doc.view.extra_sel = vec![(15, 8, 15, 8)];
    app.dialogs.cell_sheet.ps_kind = 5;
    app.paste_special_apply_text(&ctx, stamp_w.clone());
    assert!(app.wb.sheet(0).rows.size(14) > def_h + 4.0, "multi col-width paste grew row 14");
    assert!(app.wb.sheet(0).rows.size(15) > def_h + 4.0, "multi col-width paste grew row 15");
    assert!(app.apply_undo(false));
    assert!((app.wb.sheet(0).rows.size(14) - def_h).abs() < 0.5);
    assert!((app.wb.sheet(0).rows.size(15) - def_h).abs() < 0.5);

    // (c) Single-selection Paste Special: Values (ps_kind=1), Formats (ps_kind=3), Column Widths (ps_kind=5).
    {
        let sh = app.wb.sheet_mut(0);
        sh.cols.set(10, 70.0);
        sh.set_style(20, 10, wrap_sid);
        sh.set(21, 10, Cell { value: Value::Text(long_txt.into()), formula: None }); // unwrapped initially
    }
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let stamp_long = app.clipboard.clip_stamp.clone();
    // Paste Special Values into pre-wrapped cell (20, 10)
    app.sel = (20, 10);
    app.sel_end = (20, 10);
    app.dialogs.cell_sheet.ps_kind = 1;
    app.paste_special_apply_text(&ctx, stamp_long.clone());
    assert!(app.wb.sheet(0).rows.size(20) > def_h + 4.0, "paste special values grew row 20");
    assert!(app.apply_undo(false));
    assert!((app.wb.sheet(0).rows.size(20) - def_h).abs() < 0.5);

    // Paste Special Formats (wrap=true) onto existing long text at (21, 10)
    app.sel = (21, 10);
    app.sel_end = (21, 10);
    app.dialogs.cell_sheet.ps_kind = 3;
    app.paste_special_apply_text(&ctx, stamp_long);
    assert!(app.wb.sheet(0).rows.size(21) > def_h + 4.0, "paste special formats grew row 21");
    assert!(app.apply_undo(false));
    assert!((app.wb.sheet(0).rows.size(21) - def_h).abs() < 0.5);

    // Single-selection Paste Special Column Widths (ps_kind=5) narrowing col 6 expands row 14!
    app.sel = (0, 9);
    app.sel_end = (0, 9);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let stamp_w_single = app.clipboard.clip_stamp.clone();
    app.sel = (14, 6);
    app.sel_end = (14, 6);
    app.dialogs.cell_sheet.ps_kind = 5;
    app.paste_special_apply_text(&ctx, stamp_w_single);
    assert!(app.wb.sheet(0).rows.size(14) > def_h + 4.0, "single col-width paste grew row 14");
    assert!(app.apply_undo(false));
    assert!((app.wb.sheet(0).rows.size(14) - def_h).abs() < 0.5);

    // (d) Single Replace (`replace_current`) and Replace All (`start_replace_scan`) sync wrap heights + shrink back!
    {
        let sh = app.wb.sheet_mut(0);
        sh.cols.set(11, 70.0);
        sh.set(30, 11, Cell { value: Value::Text("TOK".into()), formula: None });
        sh.set_style(30, 11, wrap_sid);
        sh.set(31, 11, Cell { value: Value::Text("BATCH_TOK".into()), formula: None });
        sh.set_style(31, 11, wrap_sid);
        sh.set(32, 11, Cell { value: Value::Text("BATCH_TOK".into()), formula: None });
        sh.set_style(32, 11, wrap_sid);
    }
    app.sel = (30, 11);
    app.sel_end = (30, 11);
    app.find.find = "TOK".into();
    app.find.replace = long_txt.into();
    app.find.whole_cell = true;
    app.find.in_formula = false;
    app.find.in_comments = false;
    app.replace_current();
    assert!(app.wb.sheet(0).rows.size(30) > def_h + 4.0, "single replace grew row 30");
    assert!(app.apply_undo(false));
    assert!((app.wb.sheet(0).rows.size(30) - def_h).abs() < 0.5, "undo single replace restored row 30 height");

    app.find.find = "BATCH_TOK".into();
    app.find.replace = long_txt.into();
    app.find.whole_cell = false;
    app.find.scope = 0;
    app.start_replace_scan();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.find_jobs.find_scan.is_some() {
        app.poll_find_scan();
        assert!(std::time::Instant::now() < deadline, "replace_all timed out");
        std::thread::yield_now();
    }
    assert!(app.wb.sheet(0).rows.size(31) > def_h + 4.0, "replace_all grew row 31");
    assert!(app.wb.sheet(0).rows.size(32) > def_h + 4.0, "replace_all grew row 32");
    // Replace long text back with short text -> auto-height shrinks back down!
    app.find.find = long_txt.into();
    app.find.replace = "OK".into();
    app.start_replace_scan();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.find_jobs.find_scan.is_some() {
        app.poll_find_scan();
        assert!(std::time::Instant::now() < deadline, "shrink replace_all timed out");
        std::thread::yield_now();
    }
    assert!((app.wb.sheet(0).rows.size(31) - def_h).abs() < 0.5, "replace_all shrank row 31 back");
    assert!((app.wb.sheet(0).rows.size(32) - def_h).abs() < 0.5, "replace_all shrank row 32 back");
    // Undo restores the tall wrapped heights!
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).rows.size(31) > def_h + 4.0);
    assert!(app.wb.sheet(0).rows.size(32) > def_h + 4.0);
}

#[test]
fn multi_select_paste_col_widths_staggered_hidden_r1_queued_links_and_skip_blanks_merges() {
    use crate::data_reorder::sort_apps_with_baseline;
    use sheetcore::transfer::{
        CellTransferPolicy, MultiPasteOutcome, RowFilterMode, TransferOpKind,
        resolve_multi_selection_paste,
    };

    let env = TestEnv::new("multi-select-paste-edge-47");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::clear_test_clipboard();

    // (a) `paste_multi_selection_col_widths`: staggered rows (`C2` + `D5`) AND filter-hidden `r1` succeed!
    {
        let sh = app.wb.sheet_mut(0);
        sh.cols.set(0, 130.0);
        sh.cols.set(1, 190.0);
        sh.set(0, 0, number(1.0));
        sh.set(0, 1, number(2.0));
        sh.hidden_rows.insert(1); // r1 of C2 (row 1) is filter-hidden!
    }
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.doc.view.extra_sel.clear();
    app.clip_copy(false, &ctx);
    let stamp_w = app.clipboard.clip_stamp.clone();

    app.sel = (1, 2); // C2 (row 1 is filter-hidden!)
    app.sel_end = (1, 2);
    app.doc.view.extra_sel = vec![(4, 3, 4, 3)]; // D5 (staggered row 4!)
    app.dialogs.cell_sheet.ps_kind = 5;
    app.paste_special_apply_text(&ctx, stamp_w);
    assert!((app.wb.sheet(0).cols.size(2) - 130.0).abs() < 0.5, "status={}", app.status);
    assert!((app.wb.sheet(0).cols.size(3) - 190.0).abs() < 0.5, "status={}", app.status);
    assert!(app.apply_undo(false));
    assert!((app.wb.sheet(0).cols.size(2) - 130.0).abs() > 1.0);
    assert!((app.wb.sheet(0).cols.size(3) - 190.0).abs() > 1.0);

    // (b) `paste_multi_selection_exec` on `QueuedInRoom` (guest before Host confirms) must NOT
    //     commit cross-book external links prematurely or overwrite waiting status with "已粘贴"!
    let (mut _host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    let mut ext_book = sheetcore::Workbook::new_blank();
    ext_book.path = Some(std::path::PathBuf::from("C:/temp/other-book.xlsx"));
    ext_book.sheets[0].name = "SrcSheet".into();
    ext_book.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: Some("=SrcSheet!B1".into()) });
    ext_book.sheets[0].notes.insert(
        sheetcore::CellRef::new(0, 0),
        sheetcore::notes::Note { r: 0, c: 0, author: "x".into(), text: "force-compound".into() },
    );
    let range = crate::office_clipboard::delayed::Range::new(&ext_book, 0, (0, 0, 0, 0));
    let target = crate::clipboard::cross_book::CrossBookTargetView {
        doc_uid: guest.doc_uid,
        path: guest.wb.path.as_deref(),
        title: guest.wb.title(),
        links: &guest.wb.links,
        tabs: &guest.workspace.tabs,
        xlink_tab_uids: &guest.app.xlink_tab_uids,
        xlink_resolved: &guest.app.xlink_resolved,
        cell_images: &guest.wb.cell_images,
        cell_image_catalog: &guest.wb.cell_image_catalog,
        retired_cell_images: &guest.wb.retired_cell_images,
    };
    let mut cross_book = crate::clipboard::cross_book::CrossBookPasteSession::for_deferred(
        target,
        Some(guest.doc_uid.wrapping_add(1)),
        &range,
    )
    .expect("cross-book session");
    let matrix = vec![vec![(
        Cell { value: Value::Number(7.0), formula: Some("=SrcSheet!B1".into()) },
        0u16,
    )]];
    let coords = vec![vec![(0u32, 0u32)]];
    let clip_notes = vec![(
        0u32,
        0u32,
        sheetcore::notes::Note { r: 0, c: 0, author: "x".into(), text: "force-compound".into() },
    )];
    let source = crate::clipboard::multi_paste::MultiPasteSource {
        sheet: 0,
        policy: CellTransferPolicy::for_op(TransferOpKind::PasteAll),
        matrix: &matrix,
        text: None,
        pre_transpose_tile: (1, 1),
        source_styles: &guest.wb.styles.clone(),
        styles_already_in_wb: true,
        coords: Some(&coords),
        xmlss_formulas: false,
        ps_op: 0,
        transpose: false,
        skip_blanks: false,
        handle_merges: false,
        compact_merges: &[],
        clear_added_merge_interiors: false,
        dynamic_anchors: None,
        copied_runs: None,
        clip_cf: None,
        clip_dv: None,
        clip_notes: &clip_notes,
        clip_threads: &[],
        comments_only_notes: None,
        comments_only_threads: None,
        src_col_widths: &[],
    };
    guest.sel = (2, 0);
    guest.sel_end = (2, 0);
    guest.doc.view.extra_sel = vec![(4, 0, 4, 0)];
    let links_before = guest.wb.links.clone();
    // Make sure cross_book actually registers a staged external link when rewriting `=SrcSheet!B1`.
    let rewritten = cross_book.translate_and_rewrite(
        "=SrcSheet!B1",
        0,
        0,
        "Sheet1",
        &mut sheetcore::refs::FillFormulas::default(),
    );
    assert!(rewritten.contains('['), "expected external link rewrite: {rewritten}");
    let ok = guest.paste_multi_selection_exec(
        source,
        Some(cross_book),
        "粘贴",
        "已粘贴到",
        "Pasted",
    );
    assert!(ok, "queued room paste returns true");
    assert_eq!(
        guest.wb.links, links_before,
        "QueuedInRoom must NOT prematurely commit cross-book links before Host confirmation"
    );
    assert!(
        guest.status.contains("等待主持人") || guest.status.contains("排队"),
        "QueuedInRoom must NOT overwrite waiting status with applied success: {}",
        guest.status
    );

    // (c) `build_multi_paste` with `skip_blanks == true && handle_merges == true`:
    //     blank-skipped cells must NOT reject as PartialMerge or break existing destination merges!
    let mut wb = sheetcore::Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(1, 2, Cell { value: Value::Text("KeepMerge".into()), formula: None });
        sh.merges.push((1, 2, 1, 3)); // C2:D2 merged!
        sh.set(1, 5, Cell { value: Value::Text("FullMerge".into()), formula: None });
        sh.merges.push((1, 5, 1, 5)); // trivial, make F2:G2 merged:
        sh.merges.pop();
        sh.merges.push((1, 5, 1, 6)); // F2:G2 merged!
    }
    // 2x1 source: row 0 = 42, row 1 = Blank.
    let src_matrix = vec![
        vec![(number(42.0), 0u16)],
        vec![(Cell::default(), 0u16)],
    ];
    let target = match resolve_multi_selection_paste(
        wb.sheet(0),
        2,
        1,
        &[(0, 2, 1, 2), (0, 5, 1, 5)], // C1:C2 (hits left half of C2:D2 on blank row 1!) + F1:F2 (hits F2:G2 on blank row 1!)
        RowFilterMode::FilterHiddenOnly,
        10_000,
    ) {
        MultiPasteOutcome::Target(t) => t,
        other => panic!("expected target, got {other:?}"),
    };
    let src = crate::clipboard::multi_paste::MultiPasteSource {
        sheet: 0,
        policy: CellTransferPolicy::for_op(TransferOpKind::PasteAll),
        matrix: &src_matrix,
        text: None,
        pre_transpose_tile: (2, 1),
        source_styles: &wb.styles,
        styles_already_in_wb: true,
        coords: None,
        xmlss_formulas: false,
        ps_op: 0,
        transpose: false,
        skip_blanks: true,
        handle_merges: true,
        compact_merges: &[],
        clear_added_merge_interiors: false,
        dynamic_anchors: None,
        copied_runs: None,
        clip_cf: None,
        clip_dv: None,
        clip_notes: &[],
        clip_threads: &[],
        comments_only_notes: None,
        comments_only_threads: None,
        src_col_widths: &[],
    };
    let built = crate::clipboard::multi_paste::build_multi_paste(&wb, &src, &target, None)
        .expect("blank-skipped row overlapping C2:D2 and F2:G2 must NOT trigger PartialMerge");
    assert!(built.intent.merges.is_none(), "existing destination merges must stay intact");
    assert_eq!(built.written_cells, 2, "only non-blank row 0 cells (C1 and F1) written");
    assert_eq!(built.req.content_cells, vec![(0, 2), (0, 5)]);
}

#[test]
fn c9_cross_workbook_copy_paste_dispimg_ordinary_collision_undo_and_save_roundtrip() {
    use sheetcore::cell_images::CellImage;
    use std::sync::Arc;

    let env = TestEnv::new("c9-cross-wb-dispimg-ordinary");
    let ctx = egui::Context::default();
    crate::clear_test_clipboard();

    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    let png_src_dup = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let png_src_revive = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 5, 6, 7, 8];
    let png_dst_orig = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9, 9, 9, 9];

    // Tab 0 (Source workbook): A1 = DISPIMG("ID_SHARED",1), A2 = _xlfn.DISPIMG("ID_REVIVE",1)
    app.wb.cell_images.insert(
        "ID_SHARED".into(),
        CellImage {
            data: Arc::new(png_src_dup.clone()),
            ext: "png".into(),
            alt: "src-shared".into(),
            width: 16,
            height: 16,
        },
    );
    app.wb.cell_image_catalog.insert("ID_SHARED".into());
    app.wb.cell_images.insert(
        "ID_REVIVE".into(),
        CellImage {
            data: Arc::new(png_src_revive.clone()),
            ext: "png".into(),
            alt: "src-revive".into(),
            width: 16,
            height: 16,
        },
    );
    app.wb.cell_image_catalog.insert("ID_REVIVE".into());
    app.wb
        .sheet_mut(0)
        .set(0, 0, formula(r#"=DISPIMG("ID_SHARED",1)"#));
    app.wb
        .sheet_mut(0)
        .set(1, 0, formula(r#"=_xlfn.DISPIMG("ID_REVIVE",1)"#));

    // Copy A1:A2 from Tab 0
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clip_copy(false, &ctx);
    let stamp = app.clipboard.clip_stamp.clone();

    // Open Tab 1 (Destination workbook) with colliding ID_SHARED (different bytes) + retired ID_REVIVE
    app.new_document();
    let dst_existing = CellImage {
        data: Arc::new(png_dst_orig),
        ext: "png".into(),
        alt: "dst-orig".into(),
        width: 16,
        height: 16,
    };
    app.wb
        .cell_images
        .insert("ID_SHARED".into(), dst_existing.clone());
    app.wb.cell_image_catalog.insert("ID_SHARED".into());
    app.wb.retired_cell_images.insert("ID_REVIVE".into());

    // 1) Protected sheet rejection must NOT leak any images into destination workbook!
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(false, stamp.clone());
    assert!(!app.wb.cell_images.contains_key("ID_SHARED_2"));
    assert!(!app.wb.cell_images.contains_key("ID_REVIVE"));
    assert!(app.wb.retired_cell_images.contains("ID_REVIVE"));
    app.wb.sheet_mut(0).protection = None;

    // 2) Paste Values must NOT import unused DISPIMG bytes into destination workbook!
    app.sel = (0, 3);
    app.sel_end = (0, 3);
    app.clip_paste(true, stamp.clone());
    assert!(!app.wb.cell_images.contains_key("ID_SHARED_2"));
    assert!(!app.wb.cell_images.contains_key("ID_REVIVE"));

    // 3) Ordinary cross-workbook paste imports & remaps colliding ID, clears retired, updates catalog!
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(false, stamp);
    assert_eq!(app.wb.cell_images.get("ID_SHARED"), Some(&dst_existing));
    assert_eq!(
        app.wb.cell_images.get("ID_SHARED_2").map(|i| i.data.as_slice()),
        Some(png_src_dup.as_slice())
    );
    assert_eq!(
        app.wb.cell_images.get("ID_REVIVE").map(|i| i.data.as_slice()),
        Some(png_src_revive.as_slice())
    );
    assert!(app.wb.cell_image_catalog.contains("ID_SHARED_2"));
    assert!(app.wb.cell_image_catalog.contains("ID_REVIVE"));
    assert!(!app.wb.retired_cell_images.contains("ID_REVIVE"));
    assert_eq!(
        app.wb.sheet(0).formula_of(0, 0),
        Some(r#"=DISPIMG("ID_SHARED_2",1)"#)
    );
    assert_eq!(
        app.wb.sheet(0).formula_of(1, 0),
        Some(r#"=_xlfn.DISPIMG("ID_REVIVE",1)"#)
    );

    // 4) Undo removes newly added images while preserving pre-existing destination ID_SHARED; Redo restores!
    app.do_undo(false);
    assert_eq!(app.wb.cell_images.get("ID_SHARED"), Some(&dst_existing));
    assert!(!app.wb.cell_images.contains_key("ID_SHARED_2"));
    assert!(!app.wb.cell_images.contains_key("ID_REVIVE"));

    app.do_undo(true);
    assert!(app.wb.cell_images.contains_key("ID_SHARED_2"));
    assert!(app.wb.cell_images.contains_key("ID_REVIVE"));
    assert_eq!(
        app.wb.sheet(0).formula_of(0, 0),
        Some(r#"=DISPIMG("ID_SHARED_2",1)"#)
    );

    // 5) Save & reload roundtrip preserves both remapped & original assets cleanly.
    let out_path = env.path("c9_roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&out_path, &app.wb).unwrap();
    let reloaded = sheetcore::xlsx::load(&out_path).unwrap();
    assert!(reloaded.cell_images.contains_key("ID_SHARED"));
    assert!(reloaded.cell_images.contains_key("ID_SHARED_2"));
    assert!(reloaded.cell_images.contains_key("ID_REVIVE"));
    assert_eq!(
        reloaded.sheet(0).formula_of(0, 0),
        Some(r#"=DISPIMG("ID_SHARED_2",1)"#)
    );
}

#[test]
fn c9_cross_workbook_paste_dispimg_multi_area_paste_special_and_collab_room() {
    use sheetcore::cell_images::CellImage;
    use std::sync::Arc;

    let env = TestEnv::new("c9-cross-wb-dispimg-special-room");
    let ctx = egui::Context::default();
    crate::clear_test_clipboard();

    let encode_png = |rgba: [u8; 4]| -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba(rgba));
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        buf.into_inner()
    };
    let png_a = encode_png([220, 40, 40, 255]);
    let png_b = encode_png([40, 80, 220, 255]);

    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb.cell_images.insert(
        "ID_MULTI".into(),
        CellImage {
            data: Arc::new(png_a.clone()),
            ext: "png".into(),
            alt: "multi".into(),
            width: 8,
            height: 8,
        },
    );
    app.wb.cell_image_catalog.insert("ID_MULTI".into());
    app.wb
        .sheet_mut(0)
        .set(0, 0, formula(r#"=DISPIMG("ID_MULTI",1)"#));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_copy(false, &ctx);
    let stamp = app.clipboard.clip_stamp.clone();

    // 1) Multi-area destination paste across workbooks (with collision!).
    app.new_document();
    app.wb.cell_images.insert(
        "ID_MULTI".into(),
        CellImage {
            data: Arc::new(png_b.clone()),
            ext: "png".into(),
            alt: "existing".into(),
            width: 8,
            height: 8,
        },
    );
    app.wb.cell_image_catalog.insert("ID_MULTI".into());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(2, 1, 2, 1)];
    app.clip_paste(false, stamp.clone());
    assert!(app.wb.cell_images.contains_key("ID_MULTI_2"));
    assert_eq!(
        app.wb.sheet(0).formula_of(0, 0),
        Some(r#"=DISPIMG("ID_MULTI_2",1)"#)
    );
    assert_eq!(
        app.wb.sheet(0).formula_of(2, 1),
        Some(r#"=DISPIMG("ID_MULTI_2",1)"#)
    );
    app.doc.view.extra_sel.clear();

    // 2) Paste Special -> Formulas (ps_kind = 2) into a third blank workbook imports ID_MULTI!
    app.new_document();
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.dialogs.cell_sheet.ps_kind = 2;
    app.dialogs.cell_sheet.ps_op = 0;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_skip_blanks = false;
    app.paste_special_apply_text(&ctx, stamp.clone());
    assert_eq!(
        app.wb.cell_images.get("ID_MULTI").map(|i| i.data.as_slice()),
        Some(png_a.as_slice())
    );
    assert_eq!(
        app.wb.sheet(0).formula_of(1, 1),
        Some(r#"=DISPIMG("ID_MULTI",1)"#)
    );
    assert_eq!(
        app.wb.sheet(0).value(1, 1),
        Value::text("multi"),
        "Paste Special -> Formulas must stage cell_images BEFORE recalc so DISPIMG does not evaluate to #REF!"
    );

    // 2b) Paste Special -> All (ps_kind = 0, transpose = true) into a fourth blank workbook also imports ID_MULTI!
    app.new_document();
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.dialogs.cell_sheet.ps_kind = 0;
    app.dialogs.cell_sheet.ps_op = 0;
    app.dialogs.cell_sheet.ps_transpose = true;
    app.dialogs.cell_sheet.ps_skip_blanks = false;
    app.paste_special_apply_text(&ctx, stamp.clone());
    assert_eq!(
        app.wb.cell_images.get("ID_MULTI").map(|i| i.data.as_slice()),
        Some(png_a.as_slice())
    );
    assert_eq!(
        app.wb.sheet(0).formula_of(0, 2),
        Some(r#"=DISPIMG("ID_MULTI",1)"#)
    );
    assert_eq!(
        app.wb.sheet(0).value(0, 2),
        Value::text("multi"),
        "Paste Special -> All (transpose) must stage cell_images BEFORE recalc so DISPIMG does not evaluate to #REF!"
    );

    // 3) Collab room cross-workbook paste via ConditionalPastePatch syncs DISPIMG bytes to Guest!
    let (mut host, mut guest) = crate::data_reorder::sort_apps_with_baseline(&env, |wb| {
        wb.cell_images.insert(
            "ID_MULTI".into(),
            CellImage {
                data: Arc::new(png_b.clone()),
                ext: "png".into(),
                alt: "room-orig".into(),
                width: 8,
                height: 8,
            },
        );
        wb.cell_image_catalog.insert("ID_MULTI".into());
    });
    // Transfer the source clip (from Tab 0, different doc_uid) into Host's clipboard and paste!
    std::mem::swap(&mut host.clipboard, &mut app.clipboard);
    host.sel = (3, 0);
    host.sel_end = (3, 0);
    host.clip_paste(false, stamp);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !(guest.wb.cell_images.contains_key("ID_MULTI_2")
        && guest.wb.sheet(0).formula_of(3, 0) == Some(r#"=DISPIMG("ID_MULTI_2",1)"#))
    {
        host.poll_net();
        guest.poll_net();
        assert!(
            std::time::Instant::now() < deadline,
            "guest did not receive room-pasted DISPIMG: host_status={:?}, guest_status={:?}, host_formula={:?}, guest_formula={:?}, host_imgs={:?}, guest_imgs={:?}",
            host.status,
            guest.status,
            host.wb.sheet(0).formula_of(3, 0),
            guest.wb.sheet(0).formula_of(3, 0),
            host.wb.cell_images.keys().collect::<Vec<_>>(),
            guest.wb.cell_images.keys().collect::<Vec<_>>()
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        guest.wb.cell_images.get("ID_MULTI_2").map(|i| i.data.as_slice()),
        Some(png_a.as_slice())
    );
    assert_eq!(
        guest.wb.cell_images.get("ID_MULTI").map(|i| i.data.as_slice()),
        Some(png_b.as_slice())
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn paste_menu_variants_bring_cell_images_into_another_workbook() {
    use crate::wps_menus::PasteMode;
    let _env = TestEnv::new("paste-variants-cell-images");
    let ctx = egui::Context::default();
    crate::clear_test_clipboard();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let image = |alt: &str, seed: u8| sheetcore::cell_images::CellImage {
        data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', seed, seed, seed, seed]),
        ext: "png".into(),
        alt: alt.into(),
        width: 8,
        height: 8,
    };
    app.wb.cell_images.insert("ID_V".into(), image("source", 1));
    app.wb.cell_image_catalog.insert("ID_V".into());
    app.wb.sheet_mut(0).set(0, 0, formula(r#"=DISPIMG("ID_V",1)"#));
    (app.sel, app.sel_end) = ((0, 0), (0, 0));
    app.clip_copy(false, &ctx);

    for mode in [PasteMode::Formulas, PasteMode::FormulasNumFmt, PasteMode::NoBorders, PasteMode::Transpose] {
        app.new_document();
        app.wb.cell_images.insert("ID_V".into(), image("other", 2));
        app.wb.cell_image_catalog.insert("ID_V".into());
        (app.sel, app.sel_end) = ((1, 1), (1, 1));
        app.paste_mode_exec(mode, &ctx);
        assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some(r#"=DISPIMG("ID_V_2",1)"#), "{mode:?}: {}", app.status);
        assert_eq!(app.wb.cell_images.get("ID_V_2").map(|i| i.alt.as_str()), Some("source"), "{mode:?}");
        assert_eq!(app.wb.cell_images["ID_V"].alt, "other", "{mode:?}");
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).formula_of(1, 1), None, "{mode:?}");
        assert!(!app.wb.cell_images.contains_key("ID_V_2"), "{mode:?}");
    }
}

#[test]
fn several_areas_pasted_as_a_picture_show_the_copied_columns() {
    let _env = TestEnv::new("multi-area-as-picture");
    let ctx = egui::Context::default();
    crate::clear_test_clipboard();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb.cell_images.insert(
        "ID_P".into(),
        sheetcore::cell_images::CellImage {
            data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G']),
            ext: "png".into(),
            alt: "p".into(),
            width: 8,
            height: 8,
        },
    );
    app.wb.cell_image_catalog.insert("ID_P".into());
    app.wb.sheet_mut(0).set(0, 0, formula(r#"=DISPIMG("ID_P",1)"#));
    // Column B is not copied; column D is and is much wider.
    app.wb.sheet_mut(0).set(0, 3, Cell { value: Value::text("D"), formula: None });
    let plain = app.render_range_to_rgba(0, (0, 0, 0, 1)).expect("small control range");
    app.wb.sheet_mut(0).cols.set(3, 300.0);
    (app.sel, app.sel_end) = ((0, 0), (0, 0));
    app.doc.view.extra_sel = vec![(0, 3, 0, 3)];
    app.clip_copy(false, &ctx);
    app.doc.view.extra_sel.clear();
    assert!(app.clipboard.clip.as_ref().unwrap().deferred.is_some());
    (app.sel, app.sel_end) = ((5, 5), (5, 5));
    app.paste_as_picture(&ctx);
    let picture = app.wb.sheet(0).pictures.last().unwrap_or_else(|| panic!("{}", app.status));
    let shown = image::load_from_memory(picture.data.as_ref().unwrap()).unwrap();
    assert!(shown.width() > plain.0 + 100, "{} vs {}", shown.width(), plain.0);
}

mod default_precedence {
    use super::*;
    use crate::test_env::FixtureSheets as _;

    #[test]
    fn deferred_paste_general_over_percent_survives_thresholds_undo_and_file() {
        use sheetcore::style::CellStyle;
        let env = TestEnv::new("deferred-general");
        for height in [1_024, 1_025, 4_096, 4_097, 16_384, 16_385, 25_000] {
            for dest_percent in [false, true] {
                let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
                let percent = app.wb.styles.intern(CellStyle {
                    format: "0%".into(),
                    ..Default::default()
                });
                let sh = app.wb.fixture_sheet_mut(0);
                sh.set_col_style(0, percent);
                if dest_percent {
                    sh.set_col_style(2, percent);
                }
                sh.set_style(0, 0, 0);
                sh.set(0, 0, number(2.));
                sh.set(1, 0, number(2.));
                sh.set(height, 2, number(3.));
                assert_eq!(sh.explicit_style_of(0, 0), Some(0));
                paste(&mut app, (0, 0, height - 1, 0), 0, (0, 2), false);
                let check = |wb: &sheetcore::Workbook| {
                    assert_eq!(
                        wb.display_cell(0, 0, 2),
                        "2",
                        "height={height}, inherited={dest_percent}"
                    );
                    assert_eq!(wb.display_cell(0, 1, 2), "200%");
                    assert_eq!(
                        wb.display_cell(0, height, 2),
                        if dest_percent { "300%" } else { "3" }
                    );
                    for row in 0..2 {
                        assert_eq!(wb.sheet(0).value(row, 2), Value::Number(2.));
                    }
                };
                check(&app.wb);
                assert!(app.apply_undo(false));
                assert!(app.wb.sheet(0).value(0, 2).is_empty());
                assert_eq!(app.wb.sheet(0).explicit_style_of(0, 2), None);
                assert!(app.apply_undo(true));
                check(&app.wb);
                let path = env.path(&format!("general-{height}-{dest_percent}.xlsx"));
                sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
                env.retain_xlsx(&format!("deferred63-{height}-{dest_percent}"), &path);
                check(&sheetcore::xlsx::load(&path).unwrap());
            }
        }
    }

    #[test]
    fn an_equal_format_paste_does_not_pin_an_unlocked_inherited_style() {
        use sheetcore::style::CellStyle;
        let env = TestEnv::new("paste-equal-inherited");
        env.sc("SC_AUTO_SHARE", "0");
        for protected in [false, true] {
            for height in [1, 1_024, 1_025, 16_384, 16_385] {
                let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
                let pct = a.wb.styles.intern(CellStyle {
                    format: "0%".into(),
                    locked: false,
                    ..Default::default()
                });
                let sh = a.wb.fixture_sheet_mut(0);
                sh.set_col_style(0, pct);
                sh.set_col_style(2, pct);
                sh.set(0, 0, number(2.));
                sh.set(0, 2, number(0.5));
                if protected {
                    sh.protection = Some(Default::default());
                }
                paste(&mut a, (0, 0, height - 1, 0), 0, (0, 2), false);
                assert_eq!(a.wb.display_cell(0, 0, 2), "200%", "{height} {}", a.status);
                if protected || height <= 16_384 {
                    assert_eq!(a.wb.sheet(0).explicit_style_of(0, 2), None, "{height}");
                    assert_eq!(a.wb.sheet(0).explicit_style_of(height - 1, 2), None);
                }
                assert!(a.apply_undo(false), "{height} protected={protected}: {}", a.status);
                assert_eq!(a.wb.display_cell(0, 0, 2), "50%");
                assert_eq!(a.wb.sheet(0).explicit_style_of(0, 2), None);
                a.wb.fixture_sheet_mut(0).set_col_style(2, 0);
                assert_eq!(a.wb.display_cell(0, 0, 2), "0.5");
            }
        }
    }

    #[test]
    fn equal_style_overlapping_cut_and_undo_keep_inheritance_on_the_intersection() {
        use sheetcore::style::CellStyle;
        let env = TestEnv::new("cut-keep-inherited-intersection");
        env.sc("SC_AUTO_SHARE", "0");
        for height in [2, 4097] {
            let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
            let pct = a.wb.styles.intern(CellStyle {
                format: "0%".into(),
                ..Default::default()
            });
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set_col_style(0, pct);
            sh.set(0, 0, number(2.));
            sh.set(1, 0, number(0.5));
            // The same inherited percentage at A2 occurs on both sides of the move.
            paste(&mut a, (0, 0, height - 1, 0), 0, (1, 0), true);
            assert_eq!(a.wb.display_cell(0, 1, 0), "200%", "{height}: {}", a.status);
            assert_eq!(a.wb.display_cell(0, 2, 0), "50%");
            assert!(a.wb.sheet(0).value(0, 0).is_empty());
            assert!(a.apply_undo(false), "{height}: {}", a.status);
            assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(0.5));
            assert_eq!(a.wb.sheet(0).explicit_style_of(0, 0), None, "{height}");
            assert_eq!(a.wb.sheet(0).explicit_style_of(1, 0), None, "{height}");
            assert!(a.apply_undo(true), "{height}: {}", a.status);
            assert_eq!(a.wb.sheet(0).explicit_style_of(1, 0), None, "{height}");
            a.wb.fixture_sheet_mut(0).set_col_style(0, 0);
            assert_eq!(a.wb.display_cell(0, 1, 0), "2");
        }
    }

    #[test]
    fn paste_undo_restores_axis_inheritance_and_redo_respects_an_intervening_pin() {
        use sheetcore::style::CellStyle;
        let _env = TestEnv::new("paste-inherited-history");
        for height in [1, 1025, 4097, 16385] {
            let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
            let pct = app.wb.styles.intern(CellStyle {
                format: "0%".into(),
                ..Default::default()
            });
            let plain = app.wb.styles.intern(CellStyle {
                format: "0.00".into(),
                ..Default::default()
            });
            let sh = app.wb.fixture_sheet_mut(0);
            sh.set_col_style(0, pct);
            sh.set_col_style(2, pct);
            sh.set_style(0, 0, 0);
            sh.set(0, 0, number(2.));
            sh.set(0, 2, number(0.5));
            paste(&mut app, (0, 0, height - 1, 0), 0, (0, 2), false);
            assert_eq!(
                app.wb.display_cell(0, 0, 2),
                "2",
                "{height}: {}",
                app.status
            );
            assert!(app.apply_undo(false));
            assert_eq!(app.wb.sheet(0).explicit_style_of(0, 2), None, "{height}");
            app.wb.fixture_sheet_mut(0).set_col_style(2, plain);
            assert_eq!(app.wb.display_cell(0, 0, 2), "0.50");
            // Same effective ID, but a peer has explicitly set this cell.
            let sh = app.wb.fixture_sheet_mut(0);
            sh.set_col_style(2, pct);
            sh.set_style(0, 2, pct);
            let _ = app.apply_undo(true);
            assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(0.5), "{height}");
            assert_eq!(app.wb.sheet(0).explicit_style_of(0, 2), Some(pct));
        }
    }

    #[test]
    fn deferred_paste_explicit_general_matches_permission_prediction() {
        use sheetcore::style::CellStyle;
        use sheetcore::transfer::{CellTransferPlan, CellTransferPolicy, TransferOpKind};
        let _env = TestEnv::new("deferred-general-predict");
        let mut wb = sheetcore::Workbook::new_blank();
        let percent = wb.styles.intern(CellStyle {
            format: "0%".into(),
            ..Default::default()
        });
        let sh = wb.fixture_sheet_mut(0);
        sh.set_col_style(0, percent);
        sh.set_style(0, 0, 0);
        sh.set_col_style(2, percent);
        let rect = (0, 0, 16_384, 0);
        let plan = CellTransferPlan::for_rect_transfer(
            CellTransferPolicy::for_op(TransferOpKind::PasteAll),
            0,
            rect,
            (0, 2),
        )
        .unwrap();
        let changes = |book: &sheetcore::Workbook| {
            super::super::format_access::deferred_styles_change(
                book.sheet(0),
                &book.styles,
                book,
                rect,
                &plan,
                true,
            )
        };
        assert!(changes(&wb));
        wb.fixture_sheet_mut(0).set_style(0, 2, 0);
        assert!(!changes(&wb));
    }

    #[test]
    fn deferred_full_rows_reapply_defaults_before_explicit_cells_and_roundtrip() {
        use sheetcore::style::CellStyle;
        let env = TestEnv::new("deferred-whole-rows");
        let source = [100, 110, 120];
        let prior = [20, 30, 40];
        let other = [160, 170, 180];
        for (h, row, col) in [
            (1, true, true),
            (2, true, false),
            (2, false, true),
            (2, true, true),
            (2, false, false),
        ] {
            let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
            let [src, old, column] = [source, prior, other].map(|fill| {
                app.wb.styles.intern(CellStyle {
                    fill: Some(fill),
                    ..Default::default()
                })
            });
            let sh = app.wb.fixture_sheet_mut(0);
            sh.set_row_style(0, src);
            if row {
                sh.set_row_style(4, old);
            }
            if col {
                sh.set_col_style(12, column);
            }
            sh.set_style(0, 1, 0);
            sh.set_style(0, 2, column);
            sh.set(0, 0, number(5.));
            sh.set(0, 12, number(7.));
            sh.set(4, 0, number(13.));
            sh.set_style(4, 3, old);
            let fill = |book: &sheetcore::Workbook, r, c| {
                book.styles.get(book.sheet(0).style_of(r, c)).fill
            };
            let check = |book: &sheetcore::Workbook| {
                for r in 0..h {
                    for c in [0, 1, 2, 3, 12, 13, sheetcore::sync::MAX_COLS - 1] {
                        assert_eq!(
                            fill(book, r + 4, c),
                            fill(book, r, c),
                            "h={h},row={row},col={col} @ {r},{c}"
                        );
                    }
                }
                assert_eq!(fill(book, 4, 0), Some(source));
                assert_eq!(fill(book, 4, 12), Some(source));
                assert_eq!(fill(book, 4, 1), None);
                assert_eq!(fill(book, 4, 2), Some(other));
                assert_eq!(book.sheet(0).value(4, 0), Value::Number(5.));
            };
            paste(
                &mut app,
                (0, 0, h - 1, sheetcore::sync::MAX_COLS - 1),
                0,
                (4, 0),
                false,
            );
            check(&app.wb);
            assert!(app.apply_undo(false));
            assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(13.));
            assert_eq!(fill(&app.wb, 4, 0), row.then_some(prior));
            assert_eq!(fill(&app.wb, 4, 3), Some(prior));
            assert!(app.apply_undo(true));
            check(&app.wb);
            let path = env.path(&format!("wide-{h}-{row}-{col}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
            env.retain_xlsx(&format!("deferred621-{h}-{row}-{col}"), &path);
            check(&sheetcore::xlsx::load(&path).unwrap());
        }
    }

    #[test]
    fn deferred_cross_tab_explicit_general_keeps_empty_cells_and_protection() {
        use sheetcore::style::CellStyle;
        let _env = TestEnv::new("deferred-cross-general");
        let ctx = egui::Context::default();
        for height in [1_025, 4_097, 16_384, 16_385] {
            for same in [true, false] {
                crate::clear_test_clipboard();
                let mut a = SheetApp::new_with_context(&ctx, None);
                let sid = a.wb.styles.intern(CellStyle {
                    format: "0%".into(),
                    ..Default::default()
                });
                let sh = a.wb.fixture_sheet_mut(0);
                sh.set_col_style(0, sid);
                sh.set_style(0, 0, 0);
                sh.set_style(1, 0, 0);
                sh.set(0, 0, number(2.));
                sh.set(2, 0, number(3.));
                a.sel = (0, 0);
                a.sel_end = (height - 1, 0);
                a.clip_copy(false, &ctx);
                assert!(a.clipboard.clip.as_ref().unwrap().deferred.is_some());
                let stamp = a.clipboard.clip_stamp.clone();
                a.doc_uid = a.doc_uid.wrapping_add(1);
                a.wb = sheetcore::Workbook::new_blank();
                // Match the source's Normal font and size; only protection differs.
                let general = a.wb.styles.intern(CellStyle {
                    locked: false,
                    hidden: true,
                    ..a.wb.styles.get(0).clone()
                });
                let percent = a.wb.styles.intern(CellStyle {
                    locked: false,
                    hidden: true,
                    format: "0%".into(),
                    ..Default::default()
                });
                let sh = a.wb.fixture_sheet_mut(0);
                sh.set_col_style(2, percent);
                sh.set(0, 2, number(77.));
                sh.set_style(0, 2, general);
                if same {
                    sh.set_style(1, 2, general);
                }
                sh.protection = Some(Default::default());
                a.sel = (0, 2);
                a.sel_end = a.sel;
                let before = (a.undo.depth(), a.wb.dirty);
                a.clip_paste(false, stamp.clone());
                if !same {
                    assert!(a.status.contains("受保护"), "{height}: {}", a.status);
                    assert_eq!((a.undo.depth(), a.wb.dirty), before);
                    assert_eq!(a.wb.sheet(0).value(0, 2), Value::Number(77.));
                    assert_eq!(a.wb.sheet(0).style_of(1, 2), percent);
                    a.wb.fixture_sheet_mut(0)
                        .protection
                        .as_mut()
                        .unwrap()
                        .perms
                        .format_cells = true;
                    a.clip_paste(false, stamp);
                }
                assert_eq!(
                    a.wb.display_cell(0, 0, 2),
                    "2",
                    "{height}, same={same}: {}",
                    a.status
                );
                assert_eq!(a.wb.display_cell(0, 2, 2), "300%");
                assert_eq!(a.wb.sheet(0).style_of(1, 2), general);
                for row in 0..=2 {
                    let st = a.wb.styles.get(a.wb.sheet(0).style_of(row, 2));
                    assert!(!st.locked && st.hidden);
                }
                if same {
                    assert_eq!(a.wb.sheet(0).explicit_style_of(2, 2), None, "{height}");
                    assert_eq!(a.wb.sheet(0).explicit_style_of(height - 1, 2), None);
                }
                assert!(a.apply_undo(false), "{height} same={same}: {}", a.status);
                assert_eq!(a.wb.sheet(0).value(0, 2), Value::Number(77.));
                assert_eq!(
                    a.wb.sheet(0).style_of(1, 2),
                    if same { general } else { percent }
                );
                assert!(a.apply_undo(true));
                assert_eq!(a.wb.sheet(0).style_of(1, 2), general);
            }
        }
    }
}
