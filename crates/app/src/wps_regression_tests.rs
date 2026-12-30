//! Regressions covering WPS-style UX/UI Categories 1-4 behaviors.

use super::*;

fn wps_app(ctx: &egui::Context) -> Box<SheetApp> {
    crate::clear_test_clipboard();
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.app.prefs.name_onboarded = true;
    app
}

mod copied_values {
    use super::*;
    use sheetcore::{
        Cell, CellRef, Sheet, Value, Workbook, formula::recalc_all_force, notes::Note,
        sort_filter::Filter, xlsx,
    };

    fn num(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }

    fn ready(ctx: &egui::Context) -> Box<SheetApp> {
        let mut app = wps_app(ctx);
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.local_history = false;
        app
    }

    #[test]
    fn copy_values_975_preserves_literal_fields_and_neighbours_across_books() {
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("values-only-975");
        let ctx = egui::Context::default();
        for (id, raw) in [
            "甲\n乙",
            "甲\t乙",
            "甲\"乙",
            "=1+2",
            "0000000000000000123",
            "TRUE",
        ]
        .iter()
        .copied()
        .enumerate()
        {
            let mut app = ready(&ctx);
            let src = app.doc_uid;
            app.wb.sheets.push(Sheet::new("Other"));
            app.switch_sheet_view(1);
            app.wb.fixture_sheet_mut(1).set(
                0,
                0,
                Cell {
                    value: Value::text(raw),
                    formula: None,
                },
            );
            app.sel = (0, 0);
            app.sel_end = app.sel;
            app.ribbon_action("CopyValuesText", &ctx);
            let tsv = app.clipboard.clip_stamp.clone().unwrap();
            assert_eq!(
                sheetcore::csv::parse_strict(&tsv, '\t').unwrap(),
                vec![vec![raw.to_owned()]]
            );
            app.open_in_new_tab(std::path::PathBuf::new());
            assert_ne!(src, app.doc_uid);
            app.sel = (0, 3);
            app.sel_end = app.sel;
            let out = app.wb.fixture_sheet_mut(0);
            out.set(1, 3, num(441.0));
            out.set(0, 4, num(442.0));
            crate::set_test_clipboard(&tsv);
            app.paste_link();
            assert!(app.wb.sheet(0).value(0, 3).is_empty());
            app.clip_paste(false, Some(tsv));
            assert!(
                app.editor.last_paste.is_none(),
                "纯值来源不能提供源格式切换"
            );
            let check = |w: &Workbook| {
                let s = w.sheet(0);
                assert_eq!(s.value(0, 3), Value::text(raw));
                assert!(s.get(0, 3).unwrap().formula.is_none());
                assert_eq!(s.value(1, 3), Value::Number(441.0));
                assert_eq!(s.value(0, 4), Value::Number(442.0));
            };
            check(&app.wb);
            app.do_undo(false);
            assert!(app.wb.sheet(0).value(0, 3).is_empty());
            app.do_undo(true);
            check(&app.wb);
            let key = format!("values975-{id}");
            let path = env.path(&format!("{key}.xlsx"));
            xlsx::save_atomic(&path, &app.wb).unwrap();
            let mut disk = xlsx::load(&path).unwrap();
            recalc_all_force(&mut disk);
            check(&disk);
            env.retain_xlsx(&key, &path);
        }
        crate::clear_test_clipboard();
    }

    #[test]
    fn values_only_975_never_replaces_destination_format_or_notes_with_an_empty_template() {
        use crate::test_env::FixtureSheets as _;
        use crate::wps_menus::PasteMode;
        let _env = crate::test_env::TestEnv::new("values-only-975-style");
        let ctx = egui::Context::default();
        for (mode, rejected) in [
            (None, false),
            (Some(PasteMode::ValuesSourceFmt), false),
            (Some(PasteMode::NoBorders), false),
            (Some(PasteMode::ValuesNumFmt), false),
            (Some(PasteMode::Formats), true),
            (Some(PasteMode::ColWidths), true),
        ] {
            let mut app = ready(&ctx);
            let percent = app.wb.styles.intern(sheetcore::style::CellStyle {
                format: "0%".into(),
                ..Default::default()
            });
            let sh = app.wb.fixture_sheet_mut(0);
            sh.set(0, 0, num(12.));
            sh.set(0, 1, num(13.));
            sh.set(0, 3, num(7.));
            sh.set_style(0, 3, percent);
            sh.set(1, 4, num(89.));
            sh.notes.insert(
                CellRef::new(0, 3),
                Note {
                    r: 0,
                    c: 3,
                    text: "keep".into(),
                    author: "test".into(),
                },
            );
            app.sel = (0, 0);
            app.sel_end = (0, 1);
            let generation = app.clipboard.clip_generation;
            app.ribbon_action("CopyValuesText", &ctx);
            assert_ne!(generation, app.clipboard.clip_generation);
            assert!(app.clipboard.clip_metadata_captured);
            app.sel = (0, 3);
            app.sel_end = app.sel;
            let stamp = app.clipboard.clip_stamp.clone();
            let before = (app.undo.depth(), app.doc_gen, app.wb.dirty);
            if let Some(kind) = mode {
                app.apply_wps_paste_variant_rich(kind, stamp, None);
            } else {
                app.dialogs.cell_sheet.ps_kind = 0;
                app.dialogs.cell_sheet.ps_transpose = true;
                app.paste_special_apply_text(&ctx, stamp);
            }
            let s = app.wb.sheet(0);
            assert!(app.editor.last_paste.is_none());
            assert_eq!(s.style_of(0, 3), percent);
            assert_eq!(s.notes.get(&CellRef::new(0, 3)).unwrap().text, "keep");
            assert_eq!(s.value(1, 4), Value::Number(89.));
            if rejected {
                assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), before);
                assert!(app.status.contains("仅复制了数值"), "{}", app.status);
            } else {
                assert_eq!(s.value(0, 3), Value::Number(12.));
                let next = if mode.is_none() { (1, 3) } else { (0, 4) };
                assert_eq!(s.value(next.0, next.1), Value::Number(13.));
                assert!(app.apply_undo(false));
            }
            assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(7.));
            assert_eq!(app.wb.sheet(0).style_of(0, 3), percent);
        }
    }

    #[test]
    fn copy_values_975_replaced_os_sequence_expires_even_an_identical_stamp() {
        use crate::test_env::FixtureSheets as _;
        let _env = crate::test_env::TestEnv::new("values-only-expire-975");
        let seq = crate::clipboard::TestOsClipSeqGuard::set(Some(51));
        let ctx = egui::Context::default();
        let mut app = ready(&ctx);
        app.wb.fixture_sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::text("=10+1"),
                formula: None,
            },
        );
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.copy_values_text_only(&ctx);
        let stamp = app.clipboard.clip_stamp.clone().unwrap();
        let words = stamp.encode_utf16().collect::<Vec<_>>();
        app.open_in_new_tab(std::path::PathBuf::new());
        assert!(app.is_cross_doc_clip());
        assert!(app.paste_matrix_for(Some(&stamp), false).is_some());
        assert!(app.internal_clip_matches_utf16(&words));
        seq.update(Some(52));
        assert!(app.paste_matrix_for(Some(&stamp), false).is_none());
        assert!(!app.internal_clip_matches_utf16(&words));
        app.sel = (0, 2);
        app.sel_end = app.sel;
        app.clip_paste(false, Some("93".into()));
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(93.0));
    }

    #[test]
    fn copy_values_599_never_reads_late_notes_and_links_to_filtered_source_rows() {
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("values-only-599");
        let ctx = egui::Context::default();
        let mut app = ready(&ctx);
        let sh = app.wb.fixture_sheet_mut(0);
        sh.set(
            0,
            0,
            Cell {
                value: Value::text("Amount"),
                formula: None,
            },
        );
        for (r, amount) in [(1, 11.0), (2, 22.0), (3, 33.0)] {
            sh.set(r, 0, num(amount));
        }
        let note = |r, text: &str| Note {
            r,
            c: 0,
            text: text.into(),
            author: "test".into(),
        };
        sh.notes.insert(CellRef::new(2, 0), note(2, "hidden"));
        sh.notes.insert(CellRef::new(3, 0), note(3, "original"));
        sh.notes_dirty = true;
        let mut filter = Filter::new(0, 0, 3, 0);
        filter
            .allows
            .insert(0, ["11".into(), "33".into()].into_iter().collect());
        sh.filter = Some(filter);
        app.recalc_filter_hidden_on(0);
        assert!(app.wb.sheet(0).hidden_rows.contains(&2));
        app.wb.sheets.push(Sheet::new("Dst"));
        app.sel = (1, 0);
        app.sel_end = (3, 0);
        app.ribbon_action("CopyValuesText", &ctx);
        let tsv = app.clipboard.clip_stamp.clone().unwrap();
        app.wb
            .fixture_sheet_mut(0)
            .notes
            .insert(CellRef::new(1, 0), note(1, "late"));
        app.wb
            .fixture_sheet_mut(0)
            .notes
            .insert(CellRef::new(3, 0), note(3, "changed"));
        app.switch_sheet_view(1);
        app.sel = (0, 3);
        app.sel_end = app.sel;
        crate::set_test_clipboard(&tsv);
        app.clip_paste(false, Some(tsv));
        app.sel = (0, 5);
        app.sel_end = app.sel;
        app.ribbon_action("PasteLink", &ctx);
        let check = |w: &Workbook| {
            let s = w.sheet(1);
            for (r, amount) in [(0, 11.0), (1, 33.0)] {
                assert_eq!(s.value(r, 3), Value::Number(amount));
                assert_eq!(s.value(r, 5), Value::Number(amount));
                assert!(s.get(r, 5).unwrap().formula.is_some());
            }
            assert!(s.notes.is_empty() && s.threads.is_empty());
            assert_eq!(w.sheet(0).notes.len(), 3);
        };
        recalc_all_force(&mut app.wb);
        check(&app.wb);
        let path = env.path("values599.xlsx");
        xlsx::save_atomic(&path, &app.wb).unwrap();
        let mut disk = xlsx::load(&path).unwrap();
        recalc_all_force(&mut disk);
        check(&disk);
        env.retain_xlsx("values599", &path);
        crate::clear_test_clipboard();
    }
}

fn compact_dialog_frame(
    app: &mut SheetApp, ctx: &egui::Context, dialog: fn(&mut SheetApp, &egui::Context),
    screen: Rect, events: Vec<egui::Event>,
) -> egui::FullOutput {
    let mut input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
    input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(1.5);
    ctx.run(input, |ctx| dialog(app, ctx))
}

fn dialog_control(out: &egui::FullOutput, role: egui::accesskit::Role, label: &str) -> Rect {
    let update = out.platform_output.accesskit_update.as_ref().unwrap();
    let node = update.nodes.iter().map(|(_, n)| n).find(|n| n.role() == role && n.label() == Some(label))
        .unwrap_or_else(|| panic!("找不到 {role:?} 控件 {label}"));
    let b = node.bounds().unwrap();
    Rect::from_min_max(egui::pos2(b.x0 as f32, b.y0 as f32), egui::pos2(b.x1 as f32, b.y1 as f32))
}

mod scenario_join {
    use super::*;
    use crate::{audit_history_tests as h, test_env::TestEnv};
    use sheetcore::{
        Value, Workbook,
        fixups::{read_part_file, write_parts},
        scenarios::build_summary_sheet,
        xlsx,
    };
    use std::path::Path;

    const PART: &str = "xl/worksheets/sheet1.xml";
    const REPLACE: &str = "用此区域的当前值覆盖方案";
    const COMMENT: &str = "保存备注";

    fn open_plan(path: &Path, cell: &str, input: &str, ctx: &egui::Context) -> Box<SheetApp> {
        xlsx::save_atomic(path, &Workbook::new_blank()).unwrap();
        let sheet = format!(
            concat!(
                "<worksheet xmlns='http://schemas.openxmlformats.org/spreadsheetml/2006/main' ",
                "xmlns:mc='http://schemas.openxmlformats.org/markup-compatibility/2006' ",
                "xmlns:v='urn:vendor' mc:Ignorable='v'>",
                "<sheetData><row r='1'>{}</row></sheetData>",
                "<scenarios><scenario name='Plan' v:tag='S1'>{}<v:note/></scenario></scenarios>",
                "</worksheet>"
            ),
            cell, input
        );
        write_parts(path, &[(PART.into(), sheet.into_bytes())]).unwrap();
        let mut a = h::open(path, "Synthetic");
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        a.doc.collab.auto_share = false;
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.sel = (0, 0);
        a.sel_end = a.sel;
        a.ribbon_action("ScenarioManager", ctx);
        assert_eq!(a.dialogs.what_if.scen_range, "A1");
        a.dialogs.what_if.scen_name = "Plan".into();
        assert!(!a.wb.dirty);
        a
    }

    fn click(a: &mut SheetApp, ctx: &egui::Context, caption: &str) {
        fn find(shape: &egui::Shape, caption: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(t) if t.galley.text().trim() == caption => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| find(s, caption)),
                _ => None,
            }
        }
        let mut frame = |events| {
            compact_dialog_frame(
                a,
                ctx,
                SheetApp::scenario_window,
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1520., 1100.)),
                events,
            )
        };
        for _ in 0..6 {
            let _ = frame(vec![]);
        }
        let pos = frame(vec![])
            .shapes
            .iter()
            .find_map(|s| find(&s.shape, caption))
            .unwrap_or_else(|| panic!("missing button {caption}"));
        let _ = frame(vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
    }

    fn assert_no_change(a: &mut SheetApp, ctx: &egui::Context, caption: &str) {
        let before = a.wb.capture_scenario_state(0).unwrap();
        let history = a.undo.depth();
        let generation = a.doc_gen;
        assert!(!a.wb.dirty);
        a.dialogs.what_if.scen_msg.clear();
        click(a, ctx, caption);
        assert!(!a.dialogs.what_if.scen_msg.is_empty(), "button did not fire");
        assert_eq!(a.wb.capture_scenario_state(0).unwrap(), before);
        assert_eq!(a.undo.depth(), history);
        assert_eq!(a.doc_gen, generation);
        assert!(!a.wb.dirty && !a.wb.sheet(0).scenarios_dirty);
    }

    #[test]
    fn replace_1285_same_spelling_changes_type_once_across_save_and_undo() {
        let env = TestEnv::new("scenario-join-type");
        env.sc("SC_AUTO_SHARE", "0");
        let _guard = env.chinese_controls();
        for to_text in [true, false] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let path = env.path(&format!("same-spelling-{to_text}.xlsx"));
            let (cell, input, want, old) = if to_text {
                (
                    "<c r='A1' t='inlineStr'><is><t>42</t></is></c>",
                    "<inputCells r='A1' val='42' v:id='X1'/>",
                    Value::text("42"),
                    Value::Number(42.),
                )
            } else {
                (
                    "<c r='A1'><v>42</v></c>",
                    "<inputCells r='A1' val='42' numFmtId='49' v:id='X1'/>",
                    Value::Number(42.),
                    Value::text("42"),
                )
            };
            let mut a = open_plan(&path, cell, input, &ctx);
            let value = |w: &Workbook| {
                let sc = &w.sheet(0).scenarios;
                assert_eq!(sc[0].cells, vec![((0, 0), "42".to_owned())]);
                build_summary_sheet("Summary", "Plan", &[(0, 0)], &[], sc, &[]).value(2, 1)
            };
            let check_disk = || {
                let xml = String::from_utf8(read_part_file(&path, PART).unwrap()).unwrap();
                for raw in ["v:tag='S1'", "v:id='X1'", "<v:note/>"] {
                    assert!(xml.contains(raw), "{xml}");
                }
                value(&xlsx::load(&path).unwrap())
            };
            assert_eq!(a.wb.sheet(0).value(0, 0), want);
            assert_eq!(value(&a.wb), old);
            let depth = a.undo.depth().0;
            click(&mut a, &ctx, REPLACE);
            h::save(&mut a);
            assert!(!a.wb.dirty, "{}", a.status);
            assert_eq!(check_disk(), want, "same characters, different input type");
            assert_eq!(value(&a.wb), want);
            assert_eq!(a.undo.depth().0, depth + 1);
            assert_no_change(&mut a, &ctx, REPLACE);
            assert!(a.apply_undo(false));
            h::save(&mut a);
            assert_eq!(check_disk(), old);
            assert!(a.apply_undo(true));
            h::save(&mut a);
            assert_eq!(check_disk(), want);
            a.dialogs.what_if.scen_dlg = false;
            h::type_in(&mut a, 0, 0, "11");
            a.show_scenario(0);
            assert_eq!(a.wb.sheet(0).value(0, 0), want);
        }
    }

    #[test]
    fn comment_1286_preserves_range_input_flags_and_vendor_xml_once() {
        let env = TestEnv::new("scenario-join-comment");
        env.sc("SC_AUTO_SHARE", "0");
        let _guard = env.chinese_controls();
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let path = env.path("comment.xlsx");
        let input = "<inputCells r='B2' val='00124' numFmtId='49' deleted='0' undone='0' v:id='X2'/>";
        let mut a = open_plan(&path, "<c r='A1'><v>91</v></c>", input, &ctx);
        let depth = a.undo.depth().0;
        let check = |comment: &str| {
            let xml = String::from_utf8(read_part_file(&path, PART).unwrap()).unwrap();
            for raw in ["v:tag='S1'", input, " deleted=", " undone=", "<v:note/>"] {
                assert_eq!(xml.matches(raw).count(), 1, "{xml}");
            }
            let disk = xlsx::load(&path).unwrap();
            let sc = &disk.sheet(0).scenarios[0];
            assert_eq!(sc.comment, comment);
            assert_eq!(sc.cells, vec![((1, 1), "00124".to_owned())]);
            assert_eq!(sc.input_value((1, 1), "00124"), Value::text("00124"));
        };
        check("");
        a.dialogs.what_if.scen_comment = "plan & note".into();
        click(&mut a, &ctx, COMMENT);
        assert_eq!(a.undo.depth().0, depth + 1);
        h::save(&mut a);
        assert!(!a.wb.dirty, "{}", a.status);
        check("plan & note");
        assert_no_change(&mut a, &ctx, COMMENT);
        assert!(a.apply_undo(false));
        h::save(&mut a);
        check("");
        assert!(a.apply_undo(true));
        h::save(&mut a);
        check("plan & note");
    }
}

#[test]
fn compact_validation_pages_preserve_the_draft_and_cancel_resets_the_next_session() {
    use egui::accesskit::Role;
    let _env = crate::test_env::TestEnv::new("validation-dialog-pages");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    ctx.enable_accesskit();
    let rule = sheetcore::dv::DataValidation {
        kind: sheetcore::dv::DvKind::Whole, f1: "1".into(), f2: "100".into(),
        prompt_title: "提示".into(), error_msg: "超出范围".into(), ..Default::default()
    };
    app.dialogs.data.dv_edit = Some(rule.clone());
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(600.0, 420.0));
    let frame = |app: &mut SheetApp, events| compact_dialog_frame(app, &ctx, SheetApp::dv_dialog, screen, events);
    let click = |app: &mut SheetApp, rect: Rect| {
        let pos = rect.center();
        for pressed in [true, false] {
            let _ = frame(app, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            }]);
        }
        frame(app, vec![])
    };
    let _ = frame(&mut app, vec![]);
    let mut out = frame(&mut app, vec![]);
    let mut expected = rule.clone();
    assert!(screen.contains_rect(dialog_control(&out, Role::TextInput, "最大值")));
    for (page, field) in [("输入提示", "提示内容"), ("出错警告", "出错说明")] {
        out = click(&mut app, dialog_control(&out, Role::Tab, page));
        let input = dialog_control(&out, Role::TextInput, field);
        assert!(screen.contains_rect(input));
        if page == "输入提示" {
            let _ = click(&mut app, input);
            out = frame(&mut app, vec![egui::Event::Text("新提示".into())]);
            expected.prompt_msg = "新提示".into();
        }
        assert!(screen.contains_rect(dialog_control(&out, Role::Button, "确定")));
        assert_eq!(app.dialogs.data.dv_edit.as_ref().unwrap(), &expected);
    }
    let _ = click(&mut app, dialog_control(&out, Role::Button, "取消"));
    assert!(app.dialogs.data.dv_edit.is_none());
    assert!(app.wb.sheet(0).dv.is_empty());
    app.dialogs.data.dv_edit = Some(rule);
    let _ = frame(&mut app, vec![]);
    let out = frame(&mut app, vec![]);
    assert!(screen.contains_rect(dialog_control(&out, Role::TextInput, "最小值")));
}

#[test]
fn compact_cf_manager_keeps_long_formulas_and_rule_actions_inside_the_window() {
    use egui::accesskit::Role;
    use sheetcore::cf::{CfBlock, CfKind, CfRule};
    let _env = crate::test_env::TestEnv::new("cf-manager-long-formula");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    ctx.enable_accesskit();
    let formula = format!("AND({})", ["A1>AVERAGE($A$1:$D$20)"; 6].join(","));
    app.wb.sheet_mut(0).cf.blocks = vec![CfBlock {
        ranges: vec![(0, 0, 2, 2)],
        rules: vec![CfRule { kind: CfKind::Expr { formula, dxf: 0 }, stop: false, priority: 1 }],
        pivot: false,
    }];
    app.dialogs.cell_sheet.cf_mgr = true;
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(520.0, 380.0));
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::cf_manager, screen, vec![]);
    let out = compact_dialog_frame(&mut app, &ctx, SheetApp::cf_manager, screen, vec![]);
    let formula = out.shapes.iter().find_map(|s| match &s.shape {
        egui::Shape::Text(t) if t.galley.text().contains("AVERAGE") => Some(t),
        _ => None,
    }).expect("条件公式应可见");
    assert!(formula.galley.rows.len() > 1 && !formula.galley.elided);
    assert!(screen.contains_rect(formula.visual_bounding_rect()));
    for label in ["新建规则", "编辑", "删除"] {
        let rect = dialog_control(&out, Role::Button, label);
        assert!(screen.contains_rect(rect), "{label}: {rect:?}");
    }
    let tree = out.platform_output.accesskit_update.unwrap();
    for label in ["上移", "下移"] {
        let node = tree.nodes.iter().map(|(_, n)| n).find(|n| n.label() == Some(label)).unwrap();
        assert!(node.is_disabled(), "仅一块规则时应禁用{label}");
    }
}

#[test]
fn compact_right_click_opens_the_row_column_and_sheet_menus_at_native_scale() {
    let _env = crate::test_env::TestEnv::new("compact-context-menu-pointers");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(600.0, 580.0 / 1.5));
    let mut host = eframe::Frame::_new_kittest();
    let mut render = |app: &mut SheetApp, events| {
        let mut input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
        input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(1.5);
        ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut host))
    };
    let _ = render(&mut app, vec![]);
    let out = render(&mut app, vec![]);
    let center_of = |text: &str| out.shapes.iter().find_map(|s| match &s.shape {
        egui::Shape::Text(t) if t.galley.text() == text => Some(t.visual_bounding_rect().center()),
        _ => None,
    }).unwrap_or_else(|| panic!("未绘制 {text}"));
    let sheet = center_of(&app.wb.sheet(0).name);
    for (pos, expected) in [(center_of("2"), CtxKind::Rows), (center_of("F"), CtxKind::Cols), (sheet, CtxKind::Tab)] {
        let _ = render(&mut app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = render(&mut app, vec![egui::Event::PointerButton {
                pos, button: egui::PointerButton::Secondary, pressed, modifiers: egui::Modifiers::NONE,
            }]);
        }
        let _ = render(&mut app, vec![]);
        let menu = app.interaction.ctx_menu.as_ref().expect("右键应打开菜单");
        assert_eq!(menu.kind, expected);
        assert!(app.interaction.ctx_rects.iter().all(|rect| screen.contains_rect(*rect)));
        assert_eq!(app.interaction.ctx_rects.len(), 1, "行、列和工作表菜单不应附加迷你工具栏");
        if expected == CtxKind::Tab {
            for key in [egui::Key::End, egui::Key::ArrowUp, egui::Key::ArrowRight, egui::Key::Escape] {
                let _ = render(&mut app, vec![egui::Event::Key {
                    key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE,
                }]);
                let menu = app.interaction.ctx_menu.as_ref().expect("离开颜色子菜单后仍应显示工作表菜单");
                let rows = ctx_tab_rows();
                if key == egui::Key::End {
                    assert_eq!(menu.key, rows.len() - 1);
                } else {
                    assert_eq!(rows[menu.key].label, "工作表标签颜色");
                    assert_eq!(menu.sub.is_some(), key == egui::Key::ArrowRight);
                }
            }
        }
        app.interaction.ctx_menu = None;
        let _ = render(&mut app, vec![]);
    }
}

fn wps_frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>, modifiers: egui::Modifiers) {
    let _ = wps_frame_output(app, ctx, events, modifiers);
}

fn wps_frame_output(
    app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>, modifiers: egui::Modifiers,
) -> egui::FullOutput {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        modifiers,
        events,
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
}

#[test]
fn command_search_exposes_later_matches_and_executes_the_current_input() {
    let _env = crate::test_env::TestEnv::new("command-search-results");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.chrome.palette_open = true;
    let key = |key| egui::Event::Key {
        key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE,
    };
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(760.0, 420.0));
    let frame = |app: &mut SheetApp, events| ctx.run(egui::RawInput {
        screen_rect: Some(screen), events, ..Default::default()
    }, |ctx| app.command_palette(ctx));
    let mut matches = palette::filter(&palette::entries(&app), "");
    palette::rank_entries(&mut matches, "", &cmdusage::load());
    let _ = frame(&mut app, vec![]);
    let _ = frame(&mut app, vec![]);
    for _ in 0..43 {
        let _ = frame(&mut app, vec![key(Key::ArrowDown)]);
    }
    let after = frame(&mut app, vec![]);
    assert_eq!(app.chrome.palette_idx, 43);
    assert!(after.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t)
        if t.galley.job.text == matches[43].label && s.clip_rect.contains(t.visual_bounding_rect().center()))),
        "选中的命令应滚入视口：{}", matches[43].label);

    let _ = frame(&mut app, vec![key(Key::Enter), egui::Event::Text("冻结首行".into())]);
    assert_eq!(app.chrome.palette_q, "冻结首行", "搜索栏应收到本帧的新查询");
    assert_eq!(app.wb.sheet(0).freeze, Some((1, 0)), "已执行的动作：{:?}", cmdusage::load());
    assert!(!app.chrome.palette_open);

    app.chrome.palette_open = true;
    app.chrome.palette_q.clear();
    let _ = frame(&mut app, vec![]);
    let _ = frame(&mut app, vec![egui::Event::Text("About".into()), key(Key::Enter)]);
    assert!(app.dialogs.collab_chart_app.about_open && !app.chrome.palette_open, "输入与 Enter 同帧应执行当前查询命令");
}

#[test]
fn find_results_show_last_match_beyond_five_hundred_and_only_report_current_count() {
    let _env = crate::test_env::TestEnv::new("find-results-list");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    for row in 0..525 {
        app.wb.sheet_mut(0).set(row, 0, Cell { value: Value::Text("同名".into()), formula: None });
    }
    app.find.find = "同名".into();
    app.find_summary(true);
    assert_eq!(app.current_find_count(), Some(525));
    app.find.find = "其他".into();
    assert_eq!(app.current_find_count(), None);
    app.find.find = "同名".into();
    app.sel = (200, 0);
    app.sel_end = app.sel;
    let frame = |app: &mut SheetApp, events| ctx.run(egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(900.0, 700.0))),
        events, ..Default::default()
    }, |ctx| app.find_all_window(ctx));
    let _ = frame(&mut app, vec![]);
    let initial = frame(&mut app, vec![]);
    let locate = |output: &egui::FullOutput, label: &str| output.shapes.iter().find_map(|s| match &s.shape {
        egui::Shape::Text(t) if t.galley.job.text == label && s.clip_rect.contains_rect(t.visual_bounding_rect()) => {
            Some(t.visual_bounding_rect().center())
        }
        _ => None,
    });
    let click = |app: &mut SheetApp, pos| {
        for pressed in [true, false] {
            let _ = frame(app, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            }]);
        }
        frame(app, vec![])
    };
    let prev = locate(&initial, "上一个").expect("结果窗口应提供上一个按钮");
    let last = click(&mut app, prev);
    assert_eq!(app.sel, (524, 0));
    assert!(locate(&last, "A525").is_some(), "首次上一个应滚动到最后一条");
    let next = locate(&last, "下一个").expect("结果窗口应提供下一个按钮");
    let initial = click(&mut app, next);
    assert_eq!(app.sel, (0, 0));
    let first = locate(&initial, "A1").expect("首条匹配应可见");
    let mut after = frame(&mut app, vec![egui::Event::PointerMoved(first), egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point, delta: Vec2::new(0.0, -30_000.0), modifiers: egui::Modifiers::NONE,
    }]);
    for _ in 0..60 {
        if locate(&after, "A525").is_some() { break; }
        after = frame(&mut app, vec![]);
    }
    assert!(locate(&after, "A525").is_some(), "最后一条结果必须能滚进视口");

    app.find.find = "其他".into();
    let prev = locate(&after, "上一个").unwrap();
    let _ = click(&mut app, prev);
    assert_eq!(app.sel, (0, 0), "查询变化后不能跳到旧列表的末项");
    assert_eq!(app.current_find_count(), Some(0));
}

#[test]
fn cat1_sparse_whole_col_row_sheet_styles_and_clear() {
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    // Whole column C (col = 2)
    app.sel = (0, 2);
    app.sel_end = (1_048_575, 2);
    app.apply_fill_color(Some([255, 240, 200]));
    app.ribbon_action("Bold", &ctx);

    {
        let sh = app.wb.sheet(0);
        assert!(sh.col_styles.contains_key(&2), "整列样式应写入 col_styles");
        assert!(sh.is_empty(), "整列设色不得实例化 104 万格");
        let st = app.wb.styles.get(sh.style_of(500_000, 2));
        assert_eq!(st.fill, Some([255, 240, 200]));
        assert!(st.bold);
    }

    // Whole row 6 (row = 5)
    app.sel = (5, 0);
    app.sel_end = (5, 16_383);
    app.ribbon_action("Italic", &ctx);
    {
        let sh = app.wb.sheet(0);
        assert!(sh.row_styles.contains_key(&5), "整行样式应写入 row_styles");
        assert!(sh.is_empty(), "整行设斜体不得实例化 1.6 万格");
        let st = app.wb.styles.get(sh.style_of(5, 10_000));
        assert!(st.italic);
    }

    // Whole sheet clear formats must clear col_styles/row_styles sparsely
    app.sel = (0, 0);
    app.sel_end = (1_048_575, 16_383);
    app.clear_rects(ClearPart::Formats);
    {
        let sh = app.wb.sheet(0);
        assert!(sh.col_styles.is_empty(), "全表清格式应清空 col_styles");
        assert!(sh.row_styles.is_empty(), "全表清格式应清空 row_styles");
        assert_eq!(sh.style_of(500_000, 2), 0);
    }
}

#[test]
fn cat1_remembered_colors_black_borders_percent_and_alignment() {
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    // Remembered fill & font color
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.apply_fill_color(Some([12, 34, 56]));
    assert_eq!(app.clipboard.last_fill_color, [12, 34, 56]);
    assert!(app.clipboard.recent_colors.contains(&[12, 34, 56]));

    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.ribbon_action("FillColor", &ctx);
    let st_b2 = app.wb.styles.get(app.wb.sheet(0).style_of(1, 1));
    assert_eq!(st_b2.fill, Some([12, 34, 56]), "主按钮直接复用记忆填充色");

    app.apply_font_color([200, 40, 20]);
    assert_eq!(app.clipboard.last_font_color, [200, 40, 20]);
    app.sel = (2, 2);
    app.sel_end = (2, 2);
    app.ribbon_action("FontColor", &ctx);
    let st_c3 = app.wb.styles.get(app.wb.sheet(0).style_of(2, 2));
    assert_eq!(st_c3.color, [200, 40, 20], "主按钮直接复用记忆字体色");

    // Black default border & BordersDefault
    app.ribbon_action("BordersAll", &ctx);
    assert_eq!(app.clipboard.last_border_action, "BordersAll");
    let st_b = app.wb.styles.get(app.wb.sheet(0).style_of(2, 2));
    assert_eq!(st_b.border[0].color, [0, 0, 0], "默认边框色应为纯黑");
    assert!(st_b.border[0].style > 0);

    app.sel = (3, 3);
    app.sel_end = (3, 3);
    app.ribbon_action("BordersDefault", &ctx);
    let st_d4 = app.wb.styles.get(app.wb.sheet(0).style_of(3, 3));
    assert!(st_d4.border.iter().all(|b| b.style > 0 && b.color == [0, 0, 0]));

    // Percent 0%, CenterAcross (halign=4), StrikeThrough, DoubleUnderline, TextVertical
    app.ribbon_action("PercentStyle", &ctx);
    app.ribbon_action("CenterAcross", &ctx);
    app.ribbon_action("StrikeThrough", &ctx);
    app.ribbon_action("DoubleUnderline", &ctx);
    app.ribbon_action("TextVertical", &ctx);
    let st_d4 = app.wb.styles.get(app.wb.sheet(0).style_of(3, 3));
    assert_eq!(st_d4.format, "0%");
    assert_eq!(st_d4.halign, 4);
    assert!(st_d4.strikethrough);
    assert!(st_d4.double_underline);
    assert!(st_d4.vertical_text);
}

#[test]
fn cat1_backspace_edits_immediately_and_autosum_probes_left() {
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("旧文本".into()), formula: None });
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    // Warm frame so grid has focus/bounds, then send Backspace
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    let bksp = egui::Event::Key {
        key: egui::Key::Backspace,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    wps_frame(&mut app, &ctx, vec![bksp], egui::Modifiers::NONE);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("旧文本".into()), "Backspace 仅进入空编辑草稿，提交前不得预清除原值");
    assert!(app.editing.is_some(), "Backspace 后应立刻进入编辑态");
    assert_eq!(app.editing.as_ref().unwrap().buf, "");
    app.commit_edit(None);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty, "提交空白编辑后原值应被清空");

    // AutoSum left-probe: B1=10, C1=20, D1 empty (nothing above) -> =SUM(B1:C1) in edit preview
    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(10.0), formula: None });
    app.wb.sheet_mut(0).set(0, 2, Cell { value: Value::Number(20.0), formula: None });
    app.sel = (0, 3);
    app.sel_end = (0, 3);
    app.auto_sum();
    let ed = app.editing.as_ref().expect("单格自动求和应先进入公式确认编辑态");
    assert_eq!(ed.buf.to_uppercase(), "=SUM(B1:C1)");
}

#[test]
fn cat1_four_way_smart_fill_and_reapply_fill_mode() {
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    // Downward weekday sequence
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("星期一".into()), formula: None });
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.smart_fill_to_mode(3, true, fill_seq::FillMode::Smart, true);
    assert_eq!(app.wb.sheet(0).value(1, 0).display(), "星期二");
    assert_eq!(app.wb.sheet(0).value(2, 0).display(), "星期三");
    assert_eq!(app.wb.sheet(0).value(3, 0).display(), "星期四");

    // Floating fill options switch to CopyCells -> reverts sequence to copies
    app.reapply_last_fill(fill_seq::FillMode::CopyCells);
    assert_eq!(app.wb.sheet(0).value(2, 0).display(), "星期一");
    assert_eq!(app.wb.sheet(0).value(3, 0).display(), "星期一");

    // A lease acquired after the first fill must leave the filled cells intact.
    let now = app.lock_now();
    app.doc.collab.locks.request(0, 0, 0, 93, "协作者", now);
    app.reapply_last_fill(fill_seq::FillMode::Smart);
    assert_eq!(app.wb.sheet(0).value(3, 0).display(), "星期一");
    assert!(app.status.contains("协作者"));

    // Upward fill reverse sequence: row 5="第2组", row 6="第3组" -> fill up to row 3
    app.wb.sheet_mut(0).set(5, 1, Cell { value: Value::Text("第2组".into()), formula: None });
    app.wb.sheet_mut(0).set(6, 1, Cell { value: Value::Text("第3组".into()), formula: None });
    app.sel = (5, 1);
    app.sel_end = (6, 1);
    app.smart_fill_to_mode(4, true, fill_seq::FillMode::Smart, true);
    assert_eq!(app.wb.sheet(0).value(4, 1).display(), "第1组");

    // Rightward & Leftward fill
    app.wb.sheet_mut(0).set(8, 2, Cell { value: Value::Number(10.0), formula: None });
    app.wb.sheet_mut(0).set(8, 3, Cell { value: Value::Number(20.0), formula: None });
    app.sel = (8, 2);
    app.sel_end = (8, 3);
    app.smart_fill_to_mode(4, false, fill_seq::FillMode::Smart, true);
    assert_eq!(app.wb.sheet(0).value(8, 4), Value::Number(30.0));
    app.sel = (8, 2);
    app.sel_end = (8, 3);
    app.smart_fill_to_mode(1, false, fill_seq::FillMode::Smart, true);
    assert_eq!(app.wb.sheet(0).value(8, 1), Value::Number(0.0));
}

#[test]
fn cat1_wheel_zoom_vs_horizontal_scroll() {
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    let inside = egui::pos2(500.0, 500.0);
    wps_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(inside)], egui::Modifiers::NONE);
    let z0 = app.doc.view.zoom;
    let s0 = app.doc.view.scroll;

    // Ctrl+wheel: zoom changes, scroll stays unchanged
    let ctrl_mod = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    wps_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(inside),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 120.0),
                modifiers: ctrl_mod,
            },
        ],
        ctrl_mod,
    );
    assert!(app.doc.view.zoom > z0, "Ctrl+滚轮应放大视图");
    assert_eq!(app.doc.view.scroll, s0, "Ctrl+滚轮松手前不得连带滚动网格");

    // Shift+wheel: horizontal scroll changes
    let shift_mod = egui::Modifiers {
        shift: true,
        ..Default::default()
    };
    wps_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(inside),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -40.0),
                modifiers: shift_mod,
            },
        ],
        shift_mod,
    );
    assert!(app.doc.view.scroll.x > 0.0, "Shift+滚轮应触发横向滚动：scroll={:?}", app.doc.view.scroll);
}

#[test]
fn cat2_and_cat3_chrome_tokens_ribbon_structure_and_format_dialog() {
    assert_eq!(ui_kit::TITLE_H, 38.0);
    assert_eq!(ui_kit::TAB_H, 30.0);
    assert_eq!(tokens::size::SHEET_TAB_H, 32.0);

    let rib = ribbon::load();
    let home = rib.tabs.iter().find(|t| t.id == "TabHome").expect("TabHome");
    let group_ids: Vec<&str> = home.groups.iter().map(|g| g.id.as_str()).collect();
    assert!(group_ids.contains(&"GroupFreeze"), "开始页应含 GroupFreeze");
    assert!(!group_ids.contains(&"GroupAddIns"), "开始页应已移除 GroupAddIns");

    let mut ids = Vec::new();
    fn walk(nodes: &[ribbon::Node], out: &mut Vec<String>) {
        for n in nodes {
            match n {
                ribbon::Node::Button(c)
                | ribbon::Node::Toggle(c)
                | ribbon::Node::Split { ctl: c, .. }
                | ribbon::Node::DropDown { ctl: c, .. }
                | ribbon::Node::Gallery { ctl: c, .. }
                | ribbon::Node::ComboBox { ctl: c, .. }
                | ribbon::Node::EditBox { ctl: c, .. }
                | ribbon::Node::Slider { ctl: c, .. } => out.push(c.id.clone()),
                ribbon::Node::Menu(m) => out.push(m.ctl.id.clone()),
                ribbon::Node::Box { children, .. } => walk(children, out),
                _ => {}
            }
        }
    }
    for t in &rib.tabs {
        for g in &t.groups {
            walk(&g.children, &mut ids);
        }
    }
    for req in [
        "StrikeThrough",
        "HighlightDuplicates",
        "RejectDuplicates",
        "MergeSameCells",
        "ToggleSpotlight",
        "HomeSplitPanes",
        "ViewSplitPanes",
    ] {
        assert!(ids.iter().any(|id| id == req), "Ribbon 缺少控件 {req}");
    }
    assert!(!ids.iter().any(|id| id == "PhoneticSplit"), "应已移除 PhoneticSplit");

    // Format dialog: [DBNum2], shrink_to_fit, halign=4, preserves untouched border color
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    let mut init_st = sheetcore::style::CellStyle::default();
    init_st.border[2] = sheetcore::style::Border { style: 2, color: [220, 30, 30] };
    let sid = app.wb.styles.intern(init_st);
    app.wb.sheet_mut(0).set_style(0, 0, sid);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(123.0), formula: None });
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    app.open_format_dialog();
    app.dialogs.format.fmt_state.format = "[DBNum2]G/通用格式".into();
    app.dialogs.format.fmt_state.shrink_to_fit = true;
    app.dialogs.format.fmt_state.halign = 4;
    app.apply_format_dialog();

    let applied = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
    assert_eq!(applied.border[2].color, [220, 30, 30], "未改动边框应保留原色与粗细");
    assert!(applied.shrink_to_fit);
    assert_eq!(applied.halign, 4);
    let shown = sheetcore::style::format_value_in(
        app.wb.date_system,
        &Value::Number(123.0),
        &applied.format,
    );
    assert_eq!(shown, "壹佰贰拾叁");
}

#[test]
fn cat4_spotlight_split_duplicates_merge_same_datetime_and_paste_reapply() {
    let _env = crate::test_env::TestEnv::new("wps_cat4");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.app.prefs.spotlight = false;
    app.app.prefs.save();

    // Spotlight toggles & persists into UiPrefs
    app.toggle_spotlight();
    assert!(app.app.prefs.spotlight);
    assert!(ui_prefs::UiPrefs::load().spotlight, "聚光灯状态应持久化到 ui.ini");
    app.toggle_spotlight();
    assert!(!app.app.prefs.spotlight);

    // Split Panes <-> Freeze Panes mutual exclusion
    app.sel = (3, 2);
    app.sel_end = (3, 2);
    app.toggle_split_panes();
    assert_eq!(app.doc.view.split_panes, Some((3, 2)));
    assert_eq!(app.wb.sheet(0).freeze, None);

    app.ribbon_action("FreezePanes", &ctx);
    assert_eq!(app.doc.view.split_panes, None, "冻结窗格应互斥关闭拆分窗格");
    assert_eq!(app.wb.sheet(0).freeze, Some((3, 2)));

    app.toggle_split_panes();
    assert_eq!(app.doc.view.split_panes, Some((3, 2)));
    assert_eq!(app.wb.sheet(0).freeze, None, "拆分窗格应互斥取消冻结");
    app.toggle_split_panes();

    // Duplicates highlight & reject + MergeSameCells
    for (r, v) in ["甲", "甲", "乙", "甲"].iter().enumerate() {
        app.wb.sheet_mut(0).set(r as u32, 0, Cell { value: Value::Text((*v).into()), formula: None });
    }
    app.sel = (0, 0);
    app.sel_end = (3, 0);
    app.highlight_duplicates();
    assert!(!app.wb.sheet(0).cf.blocks.is_empty(), "应添加重复值条件格式规则");
    app.reject_duplicates();
    assert!(
        app.wb.sheet(0).dv.iter().any(|d| d.f1.contains("COUNTIF")),
        "拒绝录入重复项应写入 COUNTIF 自定义数据验证"
    );

    // Merge consecutive identical rows: A1:A2 ("甲") -> merge (0,0,1,0)
    app.merge_same_cells();
    assert!(
        app.wb.sheet(0).merges.contains(&(0, 0, 1, 0)),
        "相同连续值 A1:A2 应合并：{:?}",
        app.wb.sheet(0).merges
    );

    // Insert current date (Ctrl+;) & time (Ctrl+Shift+;)
    app.sel = (5, 0);
    app.sel_end = (5, 0);
    app.insert_current_datetime(false);
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(5, 0)).format, "yyyy-mm-dd");
    app.sel = (5, 1);
    app.sel_end = (5, 1);
    app.insert_current_datetime(true);
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(5, 1)).format, "hh:mm");

    // Post-paste floating options switch (values vs formulas)
    app.wb.sheet_mut(0).set(
        6,
        0,
        Cell {
            value: Value::Number(42.0),
            formula: Some("40+2".into()),
        },
    );
    app.sel = (6, 0);
    app.sel_end = (6, 0);
    app.clip_copy(false, &ctx);
    app.clipboard.clip_stamp = None;
    app.sel = (7, 0);
    app.sel_end = (7, 0);
    app.clip_paste(false, None);
    assert_eq!(
        app.wb.sheet(0).formula_of(7, 0),
        Some("40+2")
    );
    app.reapply_last_paste(1);
    let pasted_val_only = app.wb.sheet(0).get(7, 0).map(|c| c.into_owned()).unwrap();
    assert!(pasted_val_only.formula.is_none(), "切换为仅值应剥离公式");
    assert_eq!(pasted_val_only.value, Value::Number(42.0));
    app.reapply_last_paste(2);
    assert_eq!(
        app.wb.sheet(0).formula_of(7, 0),
        Some("40+2"),
        "切回仅公式应恢复公式"
    );
}

#[test]
fn terminology_has_no_colleague_or_slang_in_ribbon() {
    let rib = ribbon::load();
    fn check_ctl(c: &ribbon::Ctl) {
        for field in [c.label.as_deref(), c.screentip.as_deref(), c.supertip.as_deref()]
            .into_iter()
            .flatten()
        {
            assert!(
                !field.contains("同事") && !field.contains("开房"),
                "功能区控件 {} 文案包含禁用词：{field}",
                c.id
            );
        }
    }
    fn walk_menu_nodes(nodes: &[ribbon::MenuNode]) {
        for n in nodes {
            match n {
                ribbon::MenuNode::Button(c) | ribbon::MenuNode::Toggle(c) => check_ctl(c),
                ribbon::MenuNode::Menu(m) => {
                    check_ctl(&m.ctl);
                    walk_menu_nodes(&m.items);
                }
                ribbon::MenuNode::Separator => {}
            }
        }
    }
    fn walk_nodes(nodes: &[ribbon::Node]) {
        for n in nodes {
            match n {
                ribbon::Node::Button(c)
                | ribbon::Node::Toggle(c)
                | ribbon::Node::Split { ctl: c, .. }
                | ribbon::Node::DropDown { ctl: c, .. }
                | ribbon::Node::Gallery { ctl: c, .. }
                | ribbon::Node::ComboBox { ctl: c, .. }
                | ribbon::Node::EditBox { ctl: c, .. }
                | ribbon::Node::Slider { ctl: c, .. } => {
                    check_ctl(c);
                    if let ribbon::Node::Split { menu, .. } = n {
                        walk_menu_nodes(&menu.items);
                    }
                }
                ribbon::Node::Menu(m) => {
                    check_ctl(&m.ctl);
                    walk_menu_nodes(&m.items);
                }
                ribbon::Node::Box { children, .. } => walk_nodes(children),
                _ => {}
            }
        }
    }
    for t in &rib.tabs {
        assert!(!t.label.contains("同事") && !t.label.contains("开房"));
        for g in &t.groups {
            assert!(!g.label.contains("同事") && !g.label.contains("开房"));
            walk_nodes(&g.children);
        }
    }
}

#[test]
fn ai_config_defaults_and_roundtrip() {
    let def = ai_agent::AiConfig::default();
    assert_eq!(def.provider_id, "deepseek-local");
    assert_eq!(def.display_name, "AI 助手");
    assert_eq!(def.base_url, "https://deepseek.hollantex.net/v1");
    assert_eq!(def.model, "deepseek-v4.1-flash");
    assert!(def.native_tools);
    assert!(!def.allow_unframed_text);
    assert!(def.api_key.is_empty());

    let dir = crate::test_env::scratch("ai-cfg-test");
    let builtin_file = dir.join("builtin_ai.ini");
    std::fs::write(&builtin_file, "api_key=@builtin\n").unwrap();
    assert_eq!(ai_agent::AiConfig::load_from(&builtin_file), def);

    let file = dir.join("ai.ini");
    let custom = ai_agent::AiConfig {
        provider_id: "custom".into(),
        display_name: "测试节点".into(),
        base_url: "http://127.0.0.1:8080/v1".into(),
        api_key: "secret-key".into(),
        model: "deepseek-v4".into(),
        trusted_lan_endpoint: String::new(),
        native_tools: false,
        confirm_blank_writes: true,
        execution_mode: ai_agent::AiExecutionMode::Confirm,
        allow_unframed_text: true,
        ..Default::default()
    };
    custom.save_to(&file);
    let loaded = ai_agent::AiConfig::load_from(&file);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(loaded, custom);
}

#[test]
fn ai_micro_harness_executes_multi_turn_sse_tool_loop_and_supports_undo() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Shutdown, TcpListener};

    let _env = crate::test_env::TestEnv::new("ai-multiturn-sse-undo");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        for round_idx in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(&mut stream);
            let mut length = None;
            let mut expect_continue = false;
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0, "请求头意外截断");
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("Content-Length") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    } else if name.eq_ignore_ascii_case("Expect") {
                        expect_continue = value.trim().eq_ignore_ascii_case("100-continue");
                    }
                }
            }
            if expect_continue {
                reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
            }
            let mut body = vec![0; length.expect("工具请求应有 Content-Length")];
            reader.read_exact(&mut body).unwrap();
            let body_txt = String::from_utf8(body).unwrap();
            if round_idx == 1 {
                let body: serde_json::Value = serde_json::from_str(&body_txt).unwrap();
                let messages = body["messages"].as_array().unwrap();
                let observation = messages.last().unwrap();
                let call = &messages[messages.len() - 2]["tool_calls"][0];
                assert_eq!(observation["role"], "tool");
                assert_eq!(call["function"]["name"], "fill_formula_range");
                assert_eq!(observation["tool_call_id"], call["id"]);
                assert!(body["tools"].as_array().is_some_and(|tools| !tools.is_empty()));
                assert!(body_txt.contains("120"), "工具返回应包含 C3 重算结果 120：{body_txt}");
            }
            let sse_payload = if round_idx == 0 {
                let c1 = serde_json::json!({"choices":[{"delta":{"reasoning_content":"先计算C列乘积","content":""}}]}).to_string();
                let arguments = r#"{"range":"C1:C3","top_left_formula":"=A1*B1"}"#;
                let c2 = serde_json::json!({"choices":[{"delta":{"tool_calls":[{
                    "index": 0, "id": "call_fill", "type": "function",
                    "function": {"name": "fill_formula_range", "arguments": arguments},
                }]}}]}).to_string();
                let c3 = serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string();
                format!("data: {c1}\n\ndata: {c2}\n\ndata: {c3}\n\ndata: [DONE]\n\n")
            } else {
                let c1 = serde_json::json!({"choices":[{"delta":{"content":"已完成 C1:C3 公式填充，计算结果分别为 20、60、120。"}}]}).to_string();
                format!("data: {c1}\n\ndata: [DONE]\n\n")
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                sse_payload.len(),
                sse_payload
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Both);
        }
    });

    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    for (r, a, b) in [(0u32, 10.0, 2.0), (1, 20.0, 3.0), (2, 30.0, 4.0)] {
        app.wb.sheet_mut(0).set(r, 0, Cell { value: Value::Number(a), formula: None });
        app.wb.sheet_mut(0).set(r, 1, Cell { value: Value::Number(b), formula: None });
    }
    app.ai.cfg.base_url = format!("http://127.0.0.1:{port}/v1");
    app.ai.cfg.api_key = "test-key".into();
    app.start_ai_prompt("把 C1:C3 设为 A*B".into());

    // Two real WinHTTP requests, a user confirmation and a recalculation run in this test.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.ai.busy && std::time::Instant::now() < deadline {
        app.poll_ai(&ctx);
        if app.ai.pending_preview.is_some() { app.answer_ai_confirmation(true,&ctx); }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert!(!app.ai.busy, "AI 多轮闭环未结束：status={}", app.ai.status_hint);
    let last = app.ai.messages.last().expect("assistant msg");
    assert_eq!(last.error, None, "不应有错误：{:?}", last.error);
    let reasoning: String = last
        .timeline
        .iter()
        .filter_map(|entry| match &entry.kind {
            crate::ai_agent::AiTimelineKind::Reasoning { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(reasoning.contains("先计算C列乘积"), "应保留思考链：{:?}", last.timeline);
    assert!(last.content.contains("已完成 C1:C3 公式填充"), "应返回汇总回复：{}", last.content);
    assert_eq!(last.undo_ids.len(), 1);

    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(20.0));
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(60.0));
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::Number(120.0));
    assert_eq!(app.wb.sheet(0).formula_of(1, 2), Some("A2*B2"));

    app.undo_last_ai_change();
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty, "一键撤销应恢复 C1");
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::Empty, "一键撤销应恢复 C3");

    srv.join().expect("本地 SSE 服务应完整处理两轮工具请求");
}

#[test]
fn menu_enrichment_paste_suite() {
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.add_sheet();
    app.switch_sheet_view(0);

    // 准备源格 A1: 数值 1234.5，带公式 =1000+234.5，货币格式 + 蓝色底纹 + 红色字体 + 四周边框，列宽 118
    let src_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "¥#,##0.00".into(),
        fill: Some([220, 235, 250]),
        color: [200, 30, 30],
        border: [sheetcore::style::Border { style: 1, color: [0, 0, 0] }; 4],
        ..Default::default()
    }) as u16;
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(1234.5), formula: Some("1000+234.5".into()) });
        sh.set_style(0, 0, src_sid);
        sh.cols.set(0, 118.0);
    }

    // 目标 B1 预先设定灰色填充（用于验证 ValuesNumFmt 只复制数字格式而保留目标填充）
    let dst_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([240, 240, 240]),
        ..Default::default()
    }) as u16;
    app.wb.sheet_mut(0).set_style(0, 1, dst_sid);

    // 复制 A1
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clipboard.clip = Some(Clip { deferred: None,
        source_rows: None,
        source_cols: None,
        sheet: 0,
        rect: (0, 0, 0, 0),
        cells: vec![vec![(app.wb.sheet(0).get(0, 0).unwrap().into_owned(), src_sid)]],
        merges: Vec::new(),
        cut: false,
    });
    app.clipboard.clip_stamp = None;

    // 1. 值和数字格式 -> B1
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.ribbon_action("PasteValuesNumFmt", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(1234.5));
    assert_eq!(app.wb.sheet(0).formula_of(0, 1), None);
    let st_b1 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 1));
    assert_eq!(st_b1.format, "¥#,##0.00");
    assert_eq!(st_b1.fill, Some([240, 240, 240]), "ValuesNumFmt 应保留目标原有底纹");

    // 2. 值和源格式 -> C1
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.ribbon_action("PasteValuesSourceFmt", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(1234.5));
    assert_eq!(app.wb.sheet(0).formula_of(0, 2), None);
    let st_c1 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 2));
    assert_eq!(st_c1.fill, Some([220, 235, 250]));
    assert_eq!(st_c1.color, [200, 30, 30]);

    // 3. 无边框粘贴 -> D1
    app.sel = (0, 3);
    app.sel_end = (0, 3);
    app.ribbon_action("PasteNoBorders", &ctx);
    let st_d1 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 3));
    assert_eq!(st_d1.fill, Some([220, 235, 250]));
    assert!(st_d1.border.iter().all(|b| b.is_none()), "无边框粘贴必须清除边框");

    // 4. 保留源列宽 -> E1
    app.sel = (0, 4);
    app.sel_end = (0, 4);
    app.ribbon_action("PasteColWidths", &ctx);
    assert!((app.wb.sheet(0).cols.size(4) - 118.0).abs() < 0.1, "应复制源列宽 118px");

    // 5. 公式和数字格式 -> F1
    app.sel = (0, 5);
    app.sel_end = (0, 5);
    app.ribbon_action("PasteFormulasNumFmt", &ctx);
    assert_eq!(app.wb.sheet(0).formula_of(0, 5), Some("1000+234.5"));
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 5)).format, "¥#,##0.00");

    // 6. 粘贴链接（同表 & 跨表）
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.ribbon_action("PasteLink", &ctx);
    assert_eq!(app.wb.sheet(0).formula_of(1, 0), Some("=A1"));
    app.switch_sheet_view(1);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.ribbon_action("PasteLink", &ctx);
    let cross_f = app.wb.sheet(1).formula_of(0, 0).unwrap_or("");
    assert!(cross_f.ends_with("!A1"), "跨表粘贴链接应带工作表名：{cross_f}");

    // 7. 跳过空单元格（ps_skip_blanks）
    app.switch_sheet_view(0);
    app.wb.sheet_mut(0).set(2, 0, Cell { value: Value::Text("保留原字".into()), formula: None });
    app.clipboard.clip = Some(Clip { deferred: None,
        source_rows: None,
        source_cols: None,
        sheet: 0,
        rect: (0, 0, 0, 0),
        cells: vec![vec![(Cell::default(), 0)]],
        merges: Vec::new(),
        cut: false,
    });
    app.clipboard.clip_stamp = None;
    app.dialogs.cell_sheet.ps_kind = 0;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_op = 0;
    app.dialogs.cell_sheet.ps_skip_blanks = true;
    app.sel = (2, 0);
    app.paste_special_apply(&ctx);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("保留原字".into()), "开启跳过空单元格时不得覆盖目标值");
    app.dialogs.cell_sheet.ps_skip_blanks = false;

    // 8. 复制为图片 & 粘贴为图片
    app.sel = (0, 0);
    app.sel_end = (0, 2);
    app.ribbon_action("CopyAsPicture", &ctx);
    let (pw, ph, ref png_bytes) = app.clipboard.clip_pic.clone().expect("复制为图片应生成 PNG 缓存");
    assert!(pw > 40 && ph > 20, "图片尺寸异常：{pw}x{ph}");
    let decoded = image::load_from_memory(png_bytes).expect("生成的 PNG 必须可被标准图像库解码");
    assert_eq!(decoded.width(), pw);
    assert_eq!(decoded.height(), ph);

    app.sel = (4, 0);
    app.sel_end = (4, 0);
    app.ribbon_action("PasteAsPicture", &ctx);
    assert_eq!(app.wb.sheet(0).pictures.len(), 1, "粘贴为图片应写入工作表 pictures");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).pictures.len(), 0, "撤销应移除刚粘贴的图片");
}

#[test]
fn menu_enrichment_fill_goto_cf_table_and_styles() {
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    // 1. FillUp & FillLeft
    app.wb.sheet_mut(0).set(2, 0, Cell { value: Value::Number(99.0), formula: None });
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    app.ribbon_action("FillUp", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(99.0));

    app.wb.sheet_mut(0).set(0, 3, Cell { value: Value::Number(77.0), formula: None });
    app.sel = (0, 0);
    app.sel_end = (0, 3);
    app.ribbon_action("FillLeft", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(77.0));

    // 2. 快速序列填充 (Linear & Weekday)
    app.wb.sheet_mut(0).set(3, 0, Cell { value: Value::Number(10.0), formula: None });
    app.sel = (3, 0);
    app.sel_end = (6, 0);
    app.ribbon_action("FillSeqLinear", &ctx);
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(11.0));
    assert_eq!(app.wb.sheet(0).value(6, 0), Value::Number(13.0));

    // 3. 定位条件 (Blanks / Formulas / Errors / Comments)
    app.wb.sheet_mut(0).set(8, 0, Cell { value: Value::Number(10.0), formula: None });
    app.wb.sheet_mut(0).set(8, 1, Cell::default()); // 空值
    app.wb.sheet_mut(0).set(8, 2, Cell { value: Value::Number(20.0), formula: Some("=A9*2".into()) });
    app.wb.sheet_mut(0).set(8, 3, Cell { value: Value::Error(sheetcore::formula::ErrKind::Div0), formula: None });
    app.wb.sheet_mut(0).notes.insert(
        sheetcore::model::CellRef::new(8, 0),
        sheetcore::notes::Note { r: 8, c: 0, author: "u".into(), text: "备注".into() },
    );

    app.sel = (8, 0);
    app.sel_end = (8, 3);
    app.ribbon_action("SelectFormulas", &ctx);
    assert_eq!(app.sel, (8, 2));

    app.sel = (8, 0);
    app.sel_end = (8, 3);
    app.ribbon_action("SelectErrors", &ctx);
    assert_eq!(app.sel, (8, 3));

    app.sel = (8, 0);
    app.sel_end = (8, 3);
    app.ribbon_action("SelectBlanks", &ctx);
    assert_eq!(app.sel, (8, 1));

    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.ribbon_action("SelectComments", &ctx);
    assert_eq!(app.sel, (8, 0));

    // 4. 条件格式三色阶阈值（最高点必须是 Max，不能错写成 Min）
    app.sel = (3, 0);
    app.sel_end = (6, 0);
    app.ribbon_action("CfScaleGYR", &ctx);
    let blk = app.wb.sheet(0).cf.blocks.last().expect("应生成色阶规则");
    if let sheetcore::cf::CfKind::Scale { points } = &blk.rules[0].kind {
        assert_eq!(points[0].0.kind, sheetcore::cf::CfvoKind::Min);
        assert_eq!(points[2].0.kind, sheetcore::cf::CfvoKind::Max);
    } else {
        panic!("不是色阶规则");
    }

    // 5. 套用表格主题 + 清除批注/超链接 + 单元格样式预设
    app.wb.sheet_mut(0).set(10, 0, Cell { value: Value::Text("列A".into()), formula: None });
    app.wb.sheet_mut(0).set(10, 1, Cell { value: Value::Text("列B".into()), formula: None });
    app.wb.sheet_mut(0).set(11, 0, Cell { value: Value::Text("甲".into()), formula: None });
    app.wb.sheet_mut(0).set(11, 1, Cell { value: Value::Number(42.0), formula: None });
    app.sel = (10, 0);
    app.sel_end = (11, 1);
    app.ribbon_action("TableThemeGreen", &ctx);
    assert_eq!(app.wb.sheet(0).tables.len(), 1);
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(10, 0)).fill, Some([33, 115, 70]));

    app.sel = (8, 0);
    app.sel_end = (8, 0);
    app.ribbon_action("ClearComments", &ctx);
    assert!(app.wb.sheet(0).notes.is_empty(), "清除批注应移除选中单元格批注");

    app.ribbon_action("StyleInput", &ctx);
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(8, 0)).fill, Some([255, 204, 153]));
    assert!(app.app.unhandled_action.is_none(), "不应存在未处理动作");
}

#[test]
fn ai_requires_own_key_and_secure_remote_endpoint_before_sending() {
    let env = crate::test_env::TestEnv::new("ai_key_consent");

    // 旧版本写下的「@builtin」占位符不再换成任何内置密钥
    let ini = env.path("cfg").join("ai.ini");
    std::fs::create_dir_all(ini.parent().unwrap()).unwrap();
    std::fs::write(&ini, "base_url=https://example.invalid/v1\napi_key=@builtin\n").unwrap();
    let legacy = ai_agent::AiConfig::load_from(&ini);
    assert!(!legacy.has_api_key(), "旧占位符必须读成「未填写」");

    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.ai.open = true;

    // 没有密钥：不发请求，打开设置
    app.ai.cfg = ai_agent::AiConfig::default();
    app.ai.cfg.api_key.clear();
    app.start_ai_prompt("hi".into());
    assert!(!app.ai.busy && app.ai.settings_open && app.ai.messages.is_empty());

    // 非本机地址的明文 http 必须被拒绝（密钥与表格内容不能裸传）
    app.ai.settings_open = false;
    app.ai.cfg.api_key = "test-key".into();
    app.ai.cfg.base_url = "http://10.0.0.5:8080/v1".into();
    app.start_ai_prompt("hi".into());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.ai.busy && std::time::Instant::now() < deadline {
        app.poll_ai(&ctx);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!app.ai.busy);
    let err = app.ai.messages.last().and_then(|m| m.error.clone()).unwrap_or_default();
    assert!(err.contains("https"), "应提示必须用 https：{err:?}");
}

#[test]
fn ai_aborts_tool_calls_if_user_switches_tab_mid_round() {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let (accepted, request_arrived) = std::sync::mpsc::channel();
    let srv = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf);
        accepted.send(()).unwrap();
        let sse = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({
                "choices": [{
                    "delta": {
                        "content": "<tool_call>{\"name\":\"set_cells\",\"arguments\":{\"edits\":[{\"cell\":\"A1\",\"value\":999}]}}</tool_call>"
                    }
                }]
            })
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
            sse.len(),
            sse
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        let _ = stream.shutdown(Shutdown::Both);
    });

    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.ai.cfg.base_url = format!("http://127.0.0.1:{port}/v1");
    app.ai.cfg.api_key = "test".into();
    app.start_ai_prompt("把 A1 改成 999".into());

    // 在模型推理尚未返回工具执行阶段前切换到新标签页
    request_arrived.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    app.open_in_new_tab(PathBuf::new());

    let start = std::time::Instant::now();
    while app.ai.busy && start.elapsed() < std::time::Duration::from_secs(6) {
        app.poll_ai(&ctx);
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert!(!app.ai.busy, "切换标签页后 AI 回合必须及时终止");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty, "新切入的标签页不得被误改");
    let last = app.ai.messages.last().expect("assistant message");
    assert!(
        last.error.as_deref().is_some_and(|e| e.contains("已切换")),
        "应提示工作簿已切换并中止写入：{:?}",
        last.error
    );
    let _ = srv.join();
}

#[test]
fn ai_composer_menu_owns_enter_tab_and_escape_without_sending() {
    let _env = crate::test_env::TestEnv::new("ai-composer-menu-keys");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.ai.open = true;
    app.ai.cfg.base_url = "http://127.0.0.1:9/v1".into();
    app.ai.cfg.api_key.clear();
    app.ai.draft = "保留这份草稿".into();
    let id = egui::Id::new("wps_ai_draft_input");
    let tick = |a: &mut SheetApp, ev| wps_frame(a, &ctx, ev, egui::Modifiers::NONE);
    tick(&mut app, vec![]);
    ctx.memory_mut(|m| m.request_focus(id));
    for _ in 0..3 {
        tick(&mut app, vec![]);
    }
    let pos = ctx.read_response(id).unwrap().rect.center();
    for pressed in [true, false] {
        tick(&mut app, vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos, button: egui::PointerButton::Secondary, pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
    }
    tick(&mut app, vec![]);
    for (key, modifiers) in [
        (Key::Enter, egui::Modifiers::NONE),
        (Key::Enter, egui::Modifiers::SHIFT),
        (Key::Tab, egui::Modifiers::NONE),
        (Key::Tab, egui::Modifiers::SHIFT),
        (Key::Escape, egui::Modifiers::NONE),
    ] {
        assert!(ui_kit::text_edit_context_menu_open(&ctx, id));
        let key_event = |pressed| egui::Event::Key {
            key, physical_key: Some(key), pressed, repeat: false, modifiers,
        };
        wps_frame(&mut app, &ctx, vec![key_event(true), key_event(false)], modifiers);
        tick(&mut app, vec![]);
        assert!(ctx.memory(|m| m.has_focus(id)), "{modifiers:?} + {key:?}");
        assert_eq!(app.ai.draft, "保留这份草稿", "{key:?}");
        assert!(app.ai.messages.is_empty() && !app.ai.busy, "{key:?}");
        assert!(app.ai.open);
    }
    assert!(!ui_kit::text_edit_context_menu_open(&ctx, id));
    // Shift 在同帧松开，帧末修饰键为空。按键仍应只换行。
    tick(&mut app, vec![egui::Event::Key {
        key: Key::Enter, physical_key: Some(Key::Enter), pressed: true, repeat: false,
        modifiers: egui::Modifiers::SHIFT,
    }]);
    assert!(app.ai.draft.contains('\n'));
    assert!(app.ai.messages.is_empty() && !app.ai.busy);
}

#[test]
fn ai_composer_ime_commit_enter_does_not_prematurely_send() {
    let _env = crate::test_env::TestEnv::new("ai-composer-ime");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.ai.open = true;
    app.ai.cfg.base_url = "http://127.0.0.1:9/v1".into();
    app.ai.cfg.api_key = "test-key".into();
    app.ai.draft = "请帮我用 ".into();

    let enter_ev = |modifiers: egui::Modifiers, pressed: bool| egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: Some(egui::Key::Enter),
        pressed,
        repeat: false,
        modifiers,
    };

    // 第 0 帧渲染出输入框并赋予焦点
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    ctx.memory_mut(|m| m.request_focus(egui::Id::new("wps_ai_draft_input")));

    // 第 1 帧：中文输入法组字态 Preedit + 组字期内 Enter，既不得发送也不得插入换行
    wps_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit("vlookup".into())),
            enter_ev(egui::Modifiers::NONE, true),
            enter_ev(egui::Modifiers::NONE, false),
        ],
        egui::Modifiers::NONE,
    );
    assert!(!app.ai.busy);
    assert!(app.ai.messages.is_empty(), "组字期 Enter 不得触发发送");
    assert!(
        !app.ai.draft.contains('\n'),
        "中文输入法组字期按 Enter 不得插入换行：{:?}",
        app.ai.draft
    );

    // 第 2 帧：输入法按 Enter 确认上屏（Commit + Enter），不得误发送请求，也不得自动换行
    wps_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Commit("vlookup".into())),
            enter_ev(egui::Modifiers::NONE, true),
            enter_ev(egui::Modifiers::NONE, false),
        ],
        egui::Modifiers::NONE,
    );
    assert!(!app.ai.busy);
    assert!(app.ai.messages.is_empty(), "IME 上屏时的 Enter 不得触发发送");
    assert_eq!(
        app.ai.draft, "请帮我用 vlookup",
        "IME 上屏按 Enter 应仅上屏文本且不插入换行：{:?}",
        app.ai.draft
    );

    // 第 2b 帧：非输入法态按 Shift+Enter 仍可正常换行
    ctx.memory_mut(|m| m.request_focus(egui::Id::new("wps_ai_draft_input")));
    wps_frame(
        &mut app,
        &ctx,
        vec![enter_ev(egui::Modifiers::SHIFT, true), enter_ev(egui::Modifiers::SHIFT, false)],
        egui::Modifiers::SHIFT,
    );
    assert!(app.ai.messages.is_empty(), "Shift+Enter 应换行而不发送");
    assert_eq!(app.ai.draft, "请帮我用 vlookup\n");

    // 第 2c 帧：若 ime_composing 因系统输入法静默退出而卡住，普通文本事件应解锁
    let id = egui::Id::new("wps_ai_draft_input");
    wps_frame(
        &mut app, &ctx,
        vec![egui::Event::Ime(egui::ImeEvent::Preedit("d".into()))],
        egui::Modifiers::NONE,
    );
    assert!(ui_kit::text_edit_ime_busy(&ctx, id));
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Text("第二行".into())],
        egui::Modifiers::NONE,
    );
    assert!(!ui_kit::text_edit_ime_busy(&ctx, id), "普通文本应自动解锁卡住的 ime_composing");
    assert_eq!(app.ai.draft, "请帮我用 vlookup\n第二行");

    // 第 3 帧：非输入法状态直接按 Enter，正常发送
    ctx.memory_mut(|m| m.request_focus(egui::Id::new("wps_ai_draft_input")));
    wps_frame(
        &mut app,
        &ctx,
        vec![enter_ev(egui::Modifiers::NONE, true), enter_ev(egui::Modifiers::NONE, false)],
        egui::Modifiers::NONE,
    );
    assert_eq!(app.ai.messages.len(), 2, "普通 Enter 应正常提交消息");
    assert!(app.ai.draft.is_empty());
    app.stop_ai_generation();

    // 第 4 帧：空草稿按普通 Enter 也不应塞入空换行
    ctx.memory_mut(|m| m.request_focus(egui::Id::new("wps_ai_draft_input")));
    wps_frame(
        &mut app,
        &ctx,
        vec![enter_ev(egui::Modifiers::NONE, true), enter_ev(egui::Modifiers::NONE, false)],
        egui::Modifiers::NONE,
    );
    assert!(
        app.ai.draft.is_empty(),
        "空草稿按 Enter 不得插入换行：{:?}",
        app.ai.draft
    );
}

#[test]
fn ai_composer_and_settings_inputs_support_right_click_paste() {
    fn find_last_text_center(
        shapes: &[egui::epaint::Shape],
        needle: &str,
        out: &mut Option<egui::Pos2>,
    ) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Text(ts) => {
                    if ts.galley.job.text == needle {
                        *out = Some(ts.visual_bounding_rect().center());
                    }
                }
                egui::epaint::Shape::Vec(inner) => find_last_text_center(inner, needle, out),
                _ => {}
            }
        }
    }

    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.ai.open = true;
    app.ai.settings_open = true;
    app.ai.draft.clear();
    app.ai.draft_cfg.api_key.clear();

    let mut frame = eframe::Frame::_new_kittest();
    let mut run_ai_frame = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            events,
            ..Default::default()
        };
        ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
    };

    // 1) 在 AI 助手对话框输入框右键粘贴多行文本
    crate::clipboard::set_test_clipboard("第一行需求\r\n第二行补充");
    let mut out = None;
    for _ in 0..3 {
        out = Some(run_ai_frame(&mut app, vec![]));
    }
    let mut draft_hint_pos = None;
    for cs in &out.as_ref().unwrap().shapes {
        find_last_text_center(
            std::slice::from_ref(&cs.shape),
            "输入需求，可拖入文件或粘贴路径…（Enter 发送）",
            &mut draft_hint_pos,
        );
    }
    let draft_pos = draft_hint_pos.expect("AI 输入框应渲染");
    let mut menu_out = None;
    for pressed in [true, false] {
        menu_out = Some(run_ai_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(draft_pos),
                egui::Event::PointerButton {
                    pos: draft_pos,
                    button: egui::PointerButton::Secondary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        ));
    }
    let mut paste_pos = None;
    for cs in &menu_out.as_ref().unwrap().shapes {
        find_last_text_center(std::slice::from_ref(&cs.shape), "粘贴", &mut paste_pos);
    }
    let paste_pos = paste_pos.expect("右键菜单应显示「粘贴」项");
    for pressed in [true, false] {
        let _ = run_ai_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(paste_pos),
                egui::Event::PointerButton {
                    pos: paste_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
    assert_eq!(app.ai.draft, "第一行需求\n第二行补充");

    // 2) 在 AI 设置里的 API Key 密文输入框右键粘贴（自动去末尾换行）
    crate::clipboard::set_test_clipboard("sk-cellan-test-123456\r\n");
    let mut settings_out = None;
    for _ in 0..2 {
        settings_out = Some(run_ai_frame(&mut app, vec![]));
    }
    let mut api_key_pos = None;
    for cs in &settings_out.as_ref().unwrap().shapes {
        find_last_text_center(
            std::slice::from_ref(&cs.shape),
            "输入访问密钥",
            &mut api_key_pos,
        );
    }
    let api_key_pos = api_key_pos.expect("API Key 输入框应渲染");
    let mut key_menu_out = None;
    for pressed in [true, false] {
        key_menu_out = Some(run_ai_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(api_key_pos),
                egui::Event::PointerButton {
                    pos: api_key_pos,
                    button: egui::PointerButton::Secondary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        ));
    }
    let mut key_paste_pos = None;
    for cs in &key_menu_out.as_ref().unwrap().shapes {
        find_last_text_center(std::slice::from_ref(&cs.shape), "粘贴", &mut key_paste_pos);
    }
    let key_paste_pos = key_paste_pos.expect("API Key 右键菜单应显示「粘贴」项");
    for pressed in [true, false] {
        let _ = run_ai_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(key_paste_pos),
                egui::Event::PointerButton {
                    pos: key_paste_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
    assert_eq!(app.ai.draft_cfg.api_key, "sk-cellan-test-123456");
    crate::clipboard::clear_test_clipboard();
}

#[test]
fn ai_composer_retains_focus_and_types_even_when_cell_was_in_edit_mode() {
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.begin_edit(Some("123".into()));

    // 第 1 帧：单元格格内编辑器 grid_edit 持有焦点
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("grid_edit"))),
        "进入格内编辑后 grid_edit 应获得焦点"
    );

    // 1) 通过入口打开 AI 助手：应自动提交单元格并把焦点安全交给 AI 输入框
    app.toggle_ai_assistant(Some(true));
    assert!(app.editing.is_none(), "打开 AI 助手应提交当前单元格草稿");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(123.0));

    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    let ai_id = egui::Id::new("wps_ai_draft_input");
    assert!(
        ctx.memory(|m| m.has_focus(ai_id)),
        "打开 AI 助手后输入框应获得焦点"
    );

    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Text("你好".into())],
        egui::Modifiers::NONE,
    );
    assert!(ctx.memory(|m| m.has_focus(ai_id)), "打字第 1 帧后不得失焦");
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Text("AI".into())],
        egui::Modifiers::NONE,
    );
    assert!(ctx.memory(|m| m.has_focus(ai_id)), "打字第 2 帧后仍不得失焦");
    assert_eq!(app.ai.draft, "你好AI");
    assert!(app.editing.is_none(), "向 AI 助手打字不得误触表格输入");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(123.0));

    // 2) AI 面板已打开时先双击编辑 A2，再点击 AI 面板区域：不得被 grid_edit 抢回焦点
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.begin_edit(Some("456".into()));
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    assert!(ctx.memory(|m| m.has_focus(egui::Id::new("grid_edit"))));

    let p = egui::pos2(1260.0, 260.0);
    wps_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(p),
            egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        egui::Modifiers::NONE,
    );
    assert!(app.editing.is_none(), "点击 AI 面板时应完成单元格编辑");
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(456.0));
}

#[test]
fn home_page_clean_minimal_layout_without_subtitle_sidecards_or_preset_templates() {
    let _env = crate::test_env::TestEnv::new("home-page-layout");
    fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                _ => {}
            }
        }
    }

    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.workspace.show_start = true;

    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let out = ctx.run(raw, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));

    let mut texts = Vec::new();
    for cs in &out.shapes {
        collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
    }
    let joined = texts.join("\n");

    assert!(joined.contains("开始使用"), "主页应保留『开始使用』标题");
    assert!(joined.contains("空白工作簿"), "主页应保留『空白工作簿』入口卡片");
    assert!(joined.contains("打开本地文件"), "主页应包含『打开本地文件』快捷卡片");
    assert!(joined.contains("最近打开"), "主页应保留『最近打开』列表卡片");

    for removed in [
        "从商用级财务与项目管理模板快速创建",
        "从干净的工作表开始",
        "支持直接拖入本地或共享盘",
        "Local-first",
        "工作区",
        "点击新建空白工作簿",
        "本地优先 · 无锁异步协同",
        "常用快捷键",
        "销售回款台账",
        "部门经营预算",
        "项目里程碑排期",
        "精选模板",
        "常用财务模板",
        "常用模板",
        "科目余额表",
        "利润表",
        "现金流量表",
        "固定资产折旧台账",
    ] {
        assert!(
            !joined.contains(removed),
            "主页不应再渲染已删除文案 `{removed}`，实际文本：\n{joined}"
        );
    }
    for tpl in templates::ALL.iter().skip(1) {
        assert!(
            !joined.contains(tpl.name),
            "主页应保持极简，不应再展开模板快捷条 `{}`，实际文本：\n{joined}",
            tpl.name
        );
    }

    // 验证超过 5 个最近打开文件时不会被硬截断为 5 行
    app.app.recent_cache = Some(
        (1..=8)
            .map(|k| HomeRecentEntry {
                path: PathBuf::from(format!("F:\\docs\\report_{k}.xlsx")),
                lower_haystack: format!("f:\\docs\\report_{k}.xlsx"),
                name: format!("report_{k}.xlsx"),
                short_dir: "F:\\docs".to_string(),
                size_txt: "12.0 KB".to_string(),
                modified_ms: Some(sheetcore::revision::now_ms() - 3_600_000),
                pinned: false,
            })
            .collect(),
    );
    let raw2 = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let out2 = ctx.run(raw2, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    let mut texts2 = Vec::new();
    for cs in &out2.shapes {
        collect_texts(std::slice::from_ref(&cs.shape), &mut texts2);
    }
    let joined2 = texts2.join("\n");
    assert!(
        joined2.contains("report_8.xlsx"),
        "900p 高度下最近打开卡片应自适应铺满并显示第 8 条记录，实际：\n{joined2}"
    );
    // 主页保持极简（只展示快捷入口卡片 + 最近打开），后台「新建」内置 1 个空白 + 6 套通用模板
    assert_eq!(templates::ALL.len(), 7);
    assert_eq!(templates::ALL[0].name, "空白工作簿");
}

#[test]
fn compact_home_keeps_recent_file_visible_and_fits_long_text_in_its_column() {
    let _env = crate::test_env::TestEnv::new("compact-home");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.workspace.show_start = true;
    app.app.prefs.theme = theme::AppTheme::Dark as u8;
    let name = format!("{}.xlsx", "跨部门年度财务计划".repeat(8));
    let path = PathBuf::from(r"F:\一组名称很长的财务目录\新年度预算执行情况跟踪").join(&name);
    app.app.recent_cache = Some(vec![HomeRecentEntry {
        path, name: name.clone(), lower_haystack: name.to_lowercase(),
        short_dir: String::new(), size_txt: "共享盘".into(), modified_ms: None, pinned: false,
    }]);
    let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 420.0));
    let raw = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
    let mut frame = eframe::Frame::_new_kittest();
    let output = ctx.run(raw, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    let drawn_text = |label: &str| {
        output.shapes.iter().find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(t) if t.galley.job.text == label => Some((clipped.clip_rect, t)),
            _ => None,
        }).unwrap_or_else(|| panic!("缺少文字 {label}"))
    };
    let (clip, filename) = drawn_text(&name);
    assert!(filename.galley.elided, "超长文件名应以省略号结尾");
    assert!(screen.contains_rect(filename.visual_bounding_rect()), "窄窗口也必须显示最近文件的第一行");
    assert!(clip.right() <= drawn_text("所在位置").1.pos.x + 1.0, "文件名不能占用目录列");
    assert!(drawn_text("局域网协作").1.pos.y < filename.pos.y);
    assert_eq!(filename.galley.job.sections[0].format.color, theme::palette_for(theme::AppTheme::Dark).text);
}

#[test]
fn workbook_chrome_exposes_formula_controls_and_the_active_view_at_high_dpi() {
    use egui::accesskit::{Role, Toggled};
    let _env = crate::test_env::TestEnv::new("workbook-chrome");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(640.0, 400.0));
    let mut render = || {
        let mut input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
        input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(1.5);
        ctx.run(input, |ctx| eframe::App::update(&mut *app, ctx, &mut frame))
    };
    render();
    let output = render();
    for label in ["名称列表", "插入函数", "展开编辑栏", "切换主题"] {
        assert!(screen.contains_rect(dialog_control(&output, Role::Button, label)), "{label}");
    }
    let tree = output.platform_output.accesskit_update.as_ref().unwrap();
    let view = |label| tree.nodes.iter().map(|(_, n)| n)
        .find(|n| n.role() == Role::Button && n.label() == Some(label)).unwrap();
    assert_eq!(view("普通").toggled(), Some(Toggled::True));
    assert_eq!(view("分页预览").toggled(), Some(Toggled::False));
}

#[test]
fn narrow_status_message_fits_between_mode_and_selection_statistics() {
    let _env = crate::test_env::TestEnv::new("narrow-status");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(123.0), formula: None });
    app.status = "已打开并重新计算完成，工作簿包含多张表格和多个非空单元格".into();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 400.0));
    let mut frame = eframe::Frame::_new_kittest();
    let mut render = || ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() },
        |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    render();
    let output = render();
    let visible_bounds = |predicate: &dyn Fn(&str) -> bool| {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if predicate(&text.galley.job.text) => {
                Some(text.visual_bounding_rect().intersect(shape.clip_rect))
            }
            _ => None,
        }).unwrap_or_else(|| panic!("状态栏文字应可见：{:?}", output.shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.pos.y > screen.bottom() - 26.0 => Some((&t.galley.job.text, t.pos, s.clip_rect)),
            _ => None
        }).collect::<Vec<_>>()))
    };
    let mode = visible_bounds(&|s| s == "就绪");
    let message = visible_bounds(&|s| s == app.status);
    let stats = visible_bounds(&|s| s.contains("计数"));
    assert!(message.is_positive() && stats.is_positive());
    assert!(mode.right() <= message.left() && message.right() <= stats.left());
}

#[test]
fn right_click_insert_comment_no_click_through_autofocus_and_callout_visible() {
    fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
        for sh in shapes {
            match sh {
                egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::epaint::Shape::Vec(v) => collect_texts(v, out),
                _ => {}
            }
        }
    }

    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();

    // 先跑一帧完成常规版面测量
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);

    // 计算 B2 (1, 1) 在屏幕上的真实像素中心（标题栏 38 + 功能区 147 + 编辑栏 40 + 列头 19 ≈ 244 起）
    let b2_pos = egui::pos2(8.0 + crate::HEAD_W + 72.0 + 30.0, 38.0 + 147.0 + 40.0 + 19.0 + 19.0 + 9.0);

    // 先悬停到 B2 再右键单击打开单元格菜单（与真实鼠标事件序列一致）
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(b2_pos)],
        egui::Modifiers::NONE,
    );
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerButton {
            pos: b2_pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerButton {
            pos: b2_pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert_eq!(app.sel, (1, 1), "右键 B2 应选中 B2");
    assert!(app.interaction.ctx_menu.is_some(), "右键后菜单应打开");

    // 跑一帧让 ctx_menu_window 画出菜单并登记 ctx_rects 与各菜单行响应区域
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    let menu_rect = app.interaction.ctx_rects.first().copied().expect("右键菜单矩形必须已登记");

    // 定位菜单中「插入/编辑批注」行的真实屏幕中心点（该位置位于菜单下半部，正压在底层第 18~20 行网格之上）
    let rows = app.cell_ctx_menu_rows();
    let comment_idx = rows
        .iter()
        .position(|r| r.label == "插入/编辑批注")
        .expect("必须存在插入/编辑批注菜单项");
    let row_y = crate::ctx_row_top(&rows, comment_idx, menu_rect.top() + 4.0) + crate::CTX_ROW_H * 0.5;
    let click_comment_pos = egui::pos2(menu_rect.center().x, row_y);

    // 模拟真实鼠标移入菜单项 -> 按下左键 -> 松开左键：验证底层网格绝不穿透抢走选区！
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(click_comment_pos)],
        egui::Modifiers::NONE,
    );
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerButton {
            pos: click_comment_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert_eq!(
        app.sel,
        (1, 1),
        "在右键菜单上按下左键绝不能穿透到底层单元格篡改选区"
    );
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerButton {
            pos: click_comment_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert_eq!(app.sel, (1, 1), "点击菜单项松开后选区仍为 B2");
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((1, 1)),
        "批注对话框必须精确绑定到右键的 B2 单元格"
    );

    // 渲染一帧使批注对话框挂载并自动获得输入焦点
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    assert!(app.editing.is_none(), "弹窗打开期间不应触发底层单元格编辑");

    // 直接打字（不额外用鼠标点输入框）并按 Ctrl+Enter 提交
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Text("核对本笔往来款".into())],
        egui::Modifiers::NONE,
    );
    assert!(
        app.editing.is_none(),
        "批注弹窗开启时打字必须落入批注框，绝不能泄漏到背景单元格"
    );
    assert_eq!(
        app.wb.sheet(0).value(1, 1),
        sheetcore::model::Value::Empty,
        "背景 B2 单元格内容不得被污染"
    );

    let ctrl_mod = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let gen_before = app.doc_gen;
    let out_saved = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1440.0, 900.0),
            )),
            modifiers: ctrl_mod,
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: Some(egui::Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: ctrl_mod,
            }],
            ..Default::default()
        },
        |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
    );
    let _ = out_saved;
    assert!(app.dialogs.note.note_edit.is_none(), "Ctrl+Enter 后应保存并关闭批注窗口");
    let saved = app
        .wb
        .sheet(0)
        .notes
        .get(&sheetcore::model::CellRef::new(1, 1))
        .expect("B2 必须成功写入批注");
    assert_eq!(saved.text, "核对本笔往来款");
    assert_eq!((saved.r, saved.c), (1, 1));
    assert!(app.wb.sheet(0).notes_dirty);
    assert!(app.doc_gen > gen_before, "保存批注必须递增 doc_gen 防止后台重算回写冲掉批注");

    // 下一帧即使鼠标未移回 B2，由于 B2 处于选中态，屏幕必须立即可见批注浮签内容！
    let out_vis = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        },
        |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
    );
    let mut texts = Vec::new();
    for cs in &out_vis.shapes {
        collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
    }
    let joined = texts.join("\n");
    assert!(
        joined.contains("核对本笔往来款"),
        "新增批注保存后界面应立即显示批注浮签内容，实际渲染文本：\n{joined}"
    );

    // 合并单元格 C3:D4 上的批注锚点归一化与右键删除测试
    app.sel = (2, 2);
    app.sel_end = (3, 3);
    app.toggle_merge(true);
    app.sel = (3, 3);
    app.sel_end = (3, 3);
    app.open_note_editor(Some(&ctx));
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((2, 2)),
        "合并区域内部任意坐标新建批注都必须归一到左上角锚点 C3"
    );
}

#[test]
fn unmerge_disabled_when_unmerged_and_zero_lag_noop() {
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    // 种入 2000 条公式，放大一旦误触发同步 Deps::build + recalc_all 的耗时特征
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(10.0),
                formula: None,
            },
        );
        for r in 1..=2000u32 {
            sh.set(
                r,
                0,
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::Number(r as f64),
                    formula: Some(format!("=A{}+1", r).into()),
                },
            );
        }
    }
    app.wb.dirty = false;
    let gen0 = app.doc_gen;
    let undo0 = app.undo.depth();

    // 1) 单格未合并时：右键菜单「取消合并」「合并单元格」「删除批注」均应置灰禁用，功能区「取消合并」亦禁用
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let rows = app.cell_ctx_menu_rows();
    let row_merge = rows.iter().find(|r| r.label == "合并单元格").unwrap();
    let row_unmerge = rows.iter().find(|r| r.label == "取消合并").unwrap();
    let row_del_note = rows.iter().find(|r| r.label == "删除批注").unwrap();
    assert!(!row_merge.enabled, "单格选区下『合并单元格』应置灰禁用");
    assert!(!row_unmerge.enabled, "无合并选区下『取消合并』必须置灰禁用");
    assert!(!row_del_note.enabled, "无批注选区下『删除批注』应置灰禁用");
    assert!(!app.ctl_state("UnmergeCellsItem").enabled, "功能区下拉『取消合并』也必须置灰禁用");

    // 在右键菜单中真实点击已禁用的「取消合并」行：不得关闭菜单触发动作，不得标脏
    app.interaction.ctx_menu = Some(CtxMenuState {
        pos: egui::pos2(200.0, 200.0),
        frame: 0,
        sub: None,
        kind: CtxKind::Cell,
        idx: 0,
        key: 0,
        sub_key: 0,
    });
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    let menu_rect = app.interaction.ctx_rects.first().copied().expect("菜单已绘制");
    let unmerge_idx = rows.iter().position(|r| r.label == "取消合并").unwrap();
    let unmerge_pt = egui::pos2(
        menu_rect.center().x,
        crate::ctx_row_top(&rows, unmerge_idx, menu_rect.top() + 4.0) + crate::CTX_ROW_H * 0.5,
    );
    wps_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(unmerge_pt),
            egui::Event::PointerButton {
                pos: unmerge_pt,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: unmerge_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        egui::Modifiers::NONE,
    );
    assert!(!app.wb.dirty, "点击禁用的『取消合并』绝不能标脏工作簿");
    assert_eq!(app.doc_gen, gen0, "点击禁用的『取消合并』绝不能递增 doc_gen 引发全表扫描");
    assert_eq!(app.undo.depth(), undo0);
    app.interaction.ctx_menu = None;

    // 2) 选中整列 1,048,576 格（无合并）直接调用 toggle_merge(false)：必须微秒级零分配返回！
    app.sel = (0, 2);
    app.sel_end = (1_048_575, 2);
    let t0 = std::time::Instant::now();
    app.toggle_merge(false);
    let elapsed = t0.elapsed();
    assert!(!app.wb.dirty, "无合并选区执行取消合并不得标脏");
    assert_eq!(app.doc_gen, gen0, "无合并选区执行取消合并不得递增 doc_gen");
    assert_eq!(app.undo.depth(), undo0);
    assert!(
        elapsed.as_millis() < 25,
        "整列无合并执行 toggle_merge(false) 必须零重算瞬间返回，实际耗时 {:?}",
        elapsed
    );

    // 3) 真实合并 B2:C3 后，单击锚点 B2 (1,1)：取消合并必须亮起、MergeCenter 勾选，且取消合并无卡顿
    app.sel = (1, 1);
    app.sel_end = (2, 2);
    app.toggle_merge(true);
    assert_eq!(app.wb.sheet(0).merges, vec![(1, 1, 2, 2)]);
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    assert!(app.selection_has_merge());
    assert!(app.ctl_state("MergeCenter").checked, "单击合并单元格锚点时『合并后居中』应处于激活勾选态");
    let rows_merged = app.cell_ctx_menu_rows();
    assert!(
        rows_merged.iter().find(|r| r.label == "取消合并").unwrap().enabled,
        "选中合并单元格时右键『取消合并』必须可用"
    );
    let t1 = std::time::Instant::now();
    app.toggle_merge(false);
    let elapsed_unmerge = t1.elapsed();
    assert!(app.wb.sheet(0).merges.is_empty(), "取消合并后合并区应清空");
    assert_eq!((app.sel, app.sel_end), ((1, 1), (2, 2)), "取消合并后选区应保留原合并块范围");
    assert!(
        elapsed_unmerge.as_millis() < 25,
        "含 2000 条公式的工作表取消合并不得阻塞 UI 线程全量重算，实际耗时 {:?}",
        elapsed_unmerge
    );
}

#[test]
fn bottom_horizontal_scrollbar_mouse_wheel_moves_scroll_and_thumb() {
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();

    // 首帧布局（1440×900 窗口下：底部状态栏 22px，倒数第二栏 32px 合体底栏 y ∈ [846, 878]，右侧横向滚动条 x ∈ [800, 1420]）
    let out0 = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        },
        |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
    );
    assert_eq!(app.doc.view.scroll.x, 0.0);

    let find_hsb_thumb_left = |shapes: &[egui::epaint::ClippedShape]| -> f32 {
        let mut candidates = Vec::new();
        for cs in shapes {
            if let egui::epaint::Shape::Rect(r) = &cs.shape {
                // 滑块位于底栏内；空闲时 4.5 点，悬停时平滑扩展至 8 点。
                if r.rect.top() >= 850.0
                    && r.rect.bottom() <= 876.0
                    && (4.4..=8.1).contains(&r.rect.height())
                    && r.rect.width() >= 24.0
                    && r.rect.width() < 520.0
                    && r.rect.left() > 700.0
                {
                    candidates.push(r.rect.left());
                }
            }
        }
        *candidates.last().expect("应能找到底部横向滚动条滑块矩形")
    };

    let thumb_x0 = find_hsb_thumb_left(&out0.shapes);
    let hsb_hover_pos = egui::pos2(1100.0, 862.0);

    // 不按 Shift，直接把鼠标放在下方横向滚动条上向下滚轮：scroll.x 与滑块视觉位置都必须向右移动！
    let out1 = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1440.0, 900.0),
            )),
            events: vec![
                egui::Event::PointerMoved(hsb_hover_pos),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -80.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
    );
    let thumb_x1 = find_hsb_thumb_left(&out1.shapes);
    assert!(
        app.doc.view.scroll.x > 100.0,
        "光标悬停横向滚动条滚动滚轮应推动横向偏移，实际 scroll.x={}",
        app.doc.view.scroll.x
    );
    assert!(
        thumb_x1 > thumb_x0 + 5.0,
        "横向滚动条滑块也必须同步向右显著移动：before={thumb_x0}, after={thumb_x1}"
    );

    // 反向向上滚轮回到最左端
    let out2 = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1440.0, 900.0),
            )),
            events: vec![
                egui::Event::PointerMoved(hsb_hover_pos),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, 200.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
    );
    let thumb_x2 = find_hsb_thumb_left(&out2.shapes);
    assert_eq!(app.doc.view.scroll.x, 0.0, "向上滚轮滚到底应回到 0");
    assert!(
        (thumb_x2 - thumb_x0).abs() < 1.0,
        "回到最左端后滑块应归位：init={thumb_x0}, now={thumb_x2}"
    );
}

#[test]
fn external_links_auto_sync_on_open_disk_change_and_open_tabs() {
    let env = crate::test_env::TestEnv::new("auto_xlinks_e2e");
    let dir = env.path("proj");
    let sub_dir = dir.join("分表");
    std::fs::create_dir_all(&sub_dir).unwrap();

    // 1) 创建源工作簿放在子文件夹 `./分表/260509_总表.xlsx`（测试子目录自动发现能力！）
    let src_path = sub_dir.join("260509_总表.xlsx");
    let write_src = |val: f64| {
        let mut s = sheetcore::model::Workbook::new_blank();
        s.sheets[0].name = "总表".into();
        s.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(val),
                formula: None,
            },
        );
        sheetcore::xlsx::save(&src_path, &s).unwrap();
    };
    write_src(10.0);

    // 创建汇总表（仅记录文件名，旧缓存值 10.0）
    let main_path = dir.join("汇总.xlsx");
    {
        let mut wb = sheetcore::model::Workbook::new_blank();
        wb.path = Some(main_path.clone());
        wb.sheets[0].name = "汇总".into();
        let mut link = sheetcore::xlinks::ExternalBook {
            index: 1,
            target: "260509_总表.xlsx".into(),
            sheets: vec!["总表".into()],
            ..Default::default()
        };
        link.cache.insert((0, 0, 0), sheetcore::model::Value::Number(10.0));
        wb.links.push(link);
        wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(10.0),
                formula: Some("=[1]总表!A1*2".into()),
            },
        );
        sheetcore::xlsx::save(&main_path, &wb).unwrap();
    }

    // 在打开汇总表前，外部修改源工作簿为 88.0 -> 打开汇总表应全自动同步算出 176.0！
    write_src(88.0);
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    app.open_path(main_path.clone());
    for _ in 0..80 {
        wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
        if app.tasks.open_rx.is_none() && !app.tasks.busy {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        sheetcore::model::Value::Number(176.0),
        "打开工作簿时应全自动定位子目录源文件并更新重算"
    );
    assert!(
        !app.wb.dirty,
        "仅打开工作簿并同步外部链接不得将未编辑的原文件误标为脏"
    );

    // 2) 工作簿保持打开状态下，磁盘源文件在外部被修改保存为 250.0 -> 后台监控应自动感知并重算为 500.0！
    write_src(250.0);
    std::thread::sleep(std::time::Duration::from_millis(180));
    app.app.xlink_last_check = None;
    for _ in 0..80 {
        wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
        if app.wb.sheet(0).value(0, 0) == sheetcore::model::Value::Number(500.0) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        sheetcore::model::Value::Number(500.0),
        "打开期间外部磁盘修改源文件后应零点击全自动同步并更新公式结果"
    );

    // 3) 在同一窗口第二个标签页打开源工作簿，不保存直接把内存值改为 600.0，切回汇总表标签页 -> 立即实时联动为 1200.0！
    app.open_in_new_tab(src_path.clone());
    for _ in 0..80 {
        wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
        if app.tasks.open_rx.is_none() && !app.tasks.busy {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("600".into()));
    app.commit_edit(None);
    assert!(app.wb.dirty, "源表在标签页内修改但尚未落盘");

    app.switch_tab(0);
    for _ in 0..80 {
        wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
        if app.wb.sheet(0).value(0, 0) == sheetcore::model::Value::Number(1200.0) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        sheetcore::model::Value::Number(1200.0),
        "同窗口多标签页修改源工作簿（未保存）切回汇总表时应内存级实时自动联动"
    );
    drop(env);
}

#[test]
fn vlookup_full_column_wide_table_materializes_only_first_column_and_shares_index() {
    let mut wb = sheetcore::model::Workbook::new_blank();
    wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
    // Sheet2 造一张 500 行 × 26 列（A:Z）宽表
    for r in 0..500u32 {
        wb.sheet_mut(1).set(
            r,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text(format!("K{r}").into()),
                formula: None,
            },
        );
        for c in 1..26u32 {
            wb.sheet_mut(1).set(
                r,
                c,
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::Number((r * 100 + c) as f64),
                    formula: None,
                },
            );
        }
    }
    // Sheet1 同时查 A:B, A:C, ..., A:Z 共 25 列
    let mut calc = sheetcore::formula::Calc::new(&wb);
    for c in 2..=26usize {
        let expr = format!("VLOOKUP(\"K499\",Sheet2!A:Z,{c},FALSE)");
        let node = sheetcore::formula::parse(&expr).unwrap();
        let v = calc.eval_node(&node, 0);
        assert_eq!(
            v.to_number().unwrap(),
            (499 * 100 + (c as u32 - 1)) as f64,
            "第 {c} 列 VLOOKUP 返回值应精确匹配"
        );
    }
    assert_eq!(
        calc.range_reads, 500,
        "25 条跨 26 列 VLOOKUP 只应物化首列 500 格，绝不能展开 26 列（13000 格）或重复建索引"
    );
}

#[test]
fn giant_ctrl_a_and_whole_column_operations_do_not_oom_or_freeze() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for (r, txt, num) in [(0u32, "部门", 0.0), (1, "财务", 10.0), (2, "财务", 10.0), (3, "研发", 20.0)] {
        let val = if r == 0 {
            sheetcore::model::Value::Text(txt.into())
        } else {
            sheetcore::model::Value::Text(txt.into())
        };
        app.wb.sheet_mut(0).set(r, 0, sheetcore::model::Cell { value: val, formula: None });
        app.wb.sheet_mut(0).set(
            r,
            1,
            sheetcore::model::Cell {
                value: if r == 0 {
                    sheetcore::model::Value::Text("金额".into())
                } else {
                    sheetcore::model::Value::Number(num)
                },
                formula: None,
            },
        );
    }

    let t0 = std::time::Instant::now();

    // 1) Ctrl+A 全选点「格式刷」绝不能触发 34GB OOM，应自动裁剪到实际使用范围
    app.sel = (0, 0);
    app.sel_end = (1_048_575, 16_383);
    app.ribbon_action("FormatPainter", &ctx);
    assert!(app.clipboard.format_painter.is_some());
    assert_eq!(app.clipboard.format_painter.as_ref().unwrap().rect, (0, 0, 3, 1));
    app.clipboard.format_painter = None;

    // 2) 整列选中（A:B = 0..=1_048_575）执行「去重」：绝不展开百万格，且正确删掉重复行
    app.sel = (0, 0);
    app.sel_end = (1_048_575, 1);
    app.run_dedup();
    assert!(app.status.contains("删除了 1 行重复"), "status={}", app.status);
    assert_eq!(app.wb.sheet(0).value(2, 0).display(), "研发");

    // 3) 整列选中（B 列 = 0..=1_048_575）执行「自动求和」：绝不越界到 1048576 行，应汇总到数据下方 B4
    app.sel = (1, 1);
    app.sel_end = (1_048_575, 1);
    app.auto_func_wps("SUM");
    assert_eq!(app.sel, (3, 1));
    assert_eq!(app.wb.sheet(0).value(3, 1), sheetcore::model::Value::Number(30.0));

    // 4) 部分超大列选区（B2:B1048576, r1=1 > 0）按清除内容：稀疏清除，不漏删也不分配百万格
    app.sel = (1, 1);
    app.sel_end = (1_048_575, 1);
    app.clear_values();
    assert!(app.wb.sheet(0).value(1, 1).is_empty());
    assert!(app.wb.sheet(0).value(3, 1).is_empty());

    // 5) 序列填充（工作日 SeriesPreset::Weekday）在 Ctrl+A 下秒级拦截，正常区域 O(1) 精准推算工作日
    app.sel = (0, 0);
    app.sel_end = (1_048_575, 16_383);
    app.fill_quick_series(crate::wps_menus::SeriesPreset::Weekday);
    assert!(app.status.contains("20 万格"), "status={}", app.status);

    // 验证 O(1) 工作日整周跳过：2025-01-03(周五, 45660) 向下填 4 格应得 周五(45660), 周一(45663), 周二(45664), 周三(45665)
    app.wb.sheet_mut(0).set(
        0,
        2,
        sheetcore::model::Cell {
            value: sheetcore::model::Value::Number(45660.0),
            formula: None,
        },
    );
    app.sel = (0, 2);
    app.sel_end = (3, 2);
    app.fill_quick_series(crate::wps_menus::SeriesPreset::Weekday);
    assert_eq!(app.wb.sheet(0).value(0, 2), sheetcore::model::Value::Number(45660.0));
    assert_eq!(app.wb.sheet(0).value(1, 2), sheetcore::model::Value::Number(45663.0));
    assert_eq!(app.wb.sheet(0).value(2, 2), sheetcore::model::Value::Number(45664.0));
    assert_eq!(app.wb.sheet(0).value(3, 2), sheetcore::model::Value::Number(45665.0));

    // 6) ExternalBook.cache 的 Arc CoW 零拷贝克隆验证
    let mut link = sheetcore::xlinks::ExternalBook::default();
    link.sheets = vec!["Sheet1".into()];
    link.cache.insert((0, 0, 0), sheetcore::model::Value::Number(99.0));
    app.wb.links.push(link);
    let cloned_wb = app.wb.clone();
    assert!(
        std::sync::Arc::ptr_eq(&app.wb.links[0].cache.0, &cloned_wb.links[0].cache.0),
        "Workbook::clone() 应零拷贝共享 ExternalBook.cache"
    );

    assert!(
        t0.elapsed().as_millis() < 500,
        "全套超大选区操作应在毫秒级完成，实际耗时 {:?}",
        t0.elapsed()
    );
}

#[test]
fn frozen_grid_background_follows_theme_switches() {
    let _env = crate::test_env::TestEnv::new("frozen-grid-theme");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.new_document();
    app.wb.sheet_mut(0).freeze = Some((1, 1));

    for theme in crate::theme::AppTheme::ALL {
        app.app.prefs.theme = theme as u8;
        wps_frame(&mut app, &ctx, Vec::new(), egui::Modifiers::NONE);
        let background = crate::theme::palette_for(theme).grid_bg;
        let mut panels = 0;
        for (clip, shapes) in &app.caches.cf_inputs.grid.viewport.frozen_batches {
            let Some(egui::Shape::Mesh(mesh)) = shapes.first() else { continue };
            let Some(quad) = mesh.vertices.get(..4) else { continue };
            let corners = [clip.left_top(), clip.right_top(), clip.left_bottom(), clip.right_bottom()];
            if corners.iter().all(|corner| quad.iter().any(|v| v.pos == *corner)) {
                assert!(quad.iter().all(|v| v.color == background), "{theme:?} {clip:?}");
                panels += 1;
            }
        }
        assert_eq!(panels, 3, "expected frozen row, column and corner in {theme:?}");
    }
}

#[test]
fn grid_rulers_use_physical_pixel_lines_and_selected_range_tracks_the_theme() {
    let _env = crate::test_env::TestEnv::new("sheet-grid-chrome");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.new_document();
    app.wb.sheet_mut(0).freeze = Some((1, 1));
    app.sel = (1, 1);
    app.sel_end = (3, 2);
    for theme in crate::theme::AppTheme::ALL {
        app.app.prefs.theme = theme as u8;
        let pal = crate::theme::palette_for(theme);
        let line = if theme == crate::theme::AppTheme::HighContrast {
            pal.grid_line
        } else {
            pal.grid_bg.lerp_to_gamma(pal.grid_line, 0.82)
        };
        for ppp in [1.0_f32, 1.5] {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(720.0, 440.0))),
                ..Default::default()
            };
            input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(ppp);
            let mut frame = eframe::Frame::_new_kittest();
            let output = ctx.run(input, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
            // The frozen grid uses stronger selection tints on dark and high-contrast backgrounds.
            let alpha = match theme {
                crate::theme::AppTheme::HighContrast => 0.22,
                crate::theme::AppTheme::Dark => 0.18,
                _ => 0.13,
            };
            assert!(output.shapes.iter().any(|s| matches!(
                &s.shape, egui::Shape::Rect(r) if r.fill == pal.accent.gamma_multiply(alpha)
            )), "missing range fill in {theme:?}");
            assert!(output.shapes.iter().any(|s| matches!(
                &s.shape, egui::Shape::Rect(r) if r.stroke == Stroke::new(2.0_f32, pal.accent)
            )), "missing selection border in {theme:?}");
            let mut saw_row = false;
            let mut saw_col = false;
            for shape in &output.shapes {
                let egui::Shape::Mesh(mesh) = &shape.shape else { continue };
                for quad in mesh.vertices.chunks_exact(4) {
                    if !quad.iter().all(|v| v.color == line) { continue; }
                    let size = quad[3].pos - quad[0].pos;
                    let edge = if size.x < size.y { &mut saw_col } else { &mut saw_row };
                    let width = size.x.min(size.y);
                    assert!((width * ppp - 1.0).abs() < 0.001, "{theme:?} @{ppp} {width}");
                    let start = if size.x < size.y { quad[0].pos.x } else { quad[0].pos.y };
                    assert!((start * ppp - (start * ppp).round()).abs() < 0.001);
                    *edge = true;
                }
            }
            assert!(saw_row && saw_col, "{theme:?} @{ppp}");
            let viewport = app.caches.cf_inputs.grid.viewport.key.as_ref().unwrap();
            assert_eq!(viewport.pixels_per_point_bits, ppp.to_bits());
        }
    }
}

#[test]
fn frozen_corner_and_cross_freeze_merge_never_overlap_scrolled_rows() {
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    {
        let mut big_hdr = app.wb.styles.get(0).clone();
        big_hdr.size = 22.0;
        big_hdr.bold = true;
        let big_sid = app.wb.styles.intern(big_hdr);
        let sh = app.wb.sheet_mut(0);
        sh.freeze = Some((11, 2));
        sh.rows.set(1, 36.0);
        sh.set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text("预收款".into()),
                formula: None,
            },
        );
        sh.set(
            0,
            1,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text("4296800,万元".into()),
                formula: None,
            },
        );
        sh.set(
            1,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text("货柜跟踪表-客户销售明细".into()),
                formula: None,
            },
        );
        sh.set_style(1, 0, big_sid);
        sh.merges.push((1, 0, 1, 4)); // A2:E2 跨越第 2 列竖向冻结线

        for r in 195..210u32 {
            sh.set(
                r,
                1,
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::Text(format!("愉悦-F{}", 6800 + r).into()),
                    formula: None,
                },
            );
        }
    }
    app.sel = (202, 2);
    app.sel_end = (202, 2);
    app.doc.view.scroll = egui::vec2(0.0, 4200.0);

    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let out = ctx.run(raw, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));

    fn collect_texts(
        shapes: &[egui::epaint::ClippedShape],
        acc: &mut Vec<(String, egui::Rect, egui::Rect)>,
    ) {
        for cs in shapes {
            match &cs.shape {
                egui::Shape::Text(t) => {
                    acc.push((
                        t.galley.job.text.clone(),
                        t.visual_bounding_rect(),
                        cs.clip_rect,
                    ));
                }
                egui::Shape::Vec(v) => {
                    let sub: Vec<egui::epaint::ClippedShape> = v
                        .iter()
                        .cloned()
                        .map(|s| egui::epaint::ClippedShape {
                            clip_rect: cs.clip_rect,
                            shape: s,
                        })
                        .collect();
                    collect_texts(&sub, acc);
                }
                _ => {}
            }
        }
    }

    let mut texts = Vec::new();
    collect_texts(&out.shapes, &mut texts);

    let (_, corner_b1, corner_clip) = texts
        .iter()
        .find(|(s, _, _)| s == "4296800,万元")
        .expect("左上冻结角 B1 应正常绘制");
    let body_y_bound = corner_clip.max.y;
    assert!(corner_b1.top() < body_y_bound);

    // 核心不变量 1：滚动到 ~200 行的货柜号绝不能出现在冻结行上沿区域 (y < body_y_bound)
    for (txt, bounds, clip) in &texts {
        if txt.starts_with("愉悦-F") {
            let visible = bounds.intersect(*clip);
            if visible.width() > 0.5 && visible.height() > 0.5 {
                assert!(
                    visible.top() >= body_y_bound - 0.5,
                    "滚动行文本 {txt:?} 泄漏到了冻结顶栏内部！visible={visible:?}, body_y={body_y_bound}"
                );
            }
        }
    }

    // 核心不变量 2：横跨冻结线的 A2:E2 合并标题必须在左上冻结角 (clip_corner) 与上方冻结栏 (clip_top) 两侧无缝衔接绘制
    let title_clips: Vec<(egui::Rect, egui::Rect)> = texts
        .iter()
        .filter(|(txt, _, _)| txt == "货柜跟踪表-客户销售明细")
        .map(|(_, bounds, clip)| (*bounds, *clip))
        .collect();
    assert!(
        title_clips.len() >= 2,
        "跨冻结线合并标题应在左上冻结角与上方冻结栏两个象限同时绘制，实际仅绘制 {} 次",
        title_clips.len()
    );
    // 左半象限裁剪右边界即竖向冻结分界线 body_x，右半象限裁剪左边界紧接同一条 body_x
    let freeze_x = title_clips
        .iter()
        .map(|(_, clip)| clip.max.x)
        .fold(f32::INFINITY, f32::min);
    let title_spans_left = title_clips.iter().any(|(bounds, clip)| {
        let vis = bounds.intersect(*clip);
        vis.width() > 1.0 && vis.height() > 1.0 && vis.left() < freeze_x - 2.0 && (clip.max.x - freeze_x).abs() < 1.0
    });
    let title_spans_right = title_clips.iter().any(|(bounds, clip)| {
        let vis = bounds.intersect(*clip);
        vis.width() > 1.0 && vis.height() > 1.0 && vis.right() > freeze_x + 2.0 && (clip.min.x - freeze_x).abs() < 1.0
    });
    assert!(
        title_spans_left && title_spans_right,
        "跨冻结线合并标题应完整跨越冻结分界线 x={freeze_x} 无缝渲染：left={title_spans_left}, right={title_spans_right}, clips={title_clips:?}"
    );
}

#[test]
fn top_left_home_and_tab_close_preserve_edits_and_save_silently() {
    let env = crate::test_env::TestEnv::new("top_left_tab_close_save_prompt");
    let path = env.path("愉悦定金.xlsx");
    {
        let mut wb = sheetcore::model::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(100.0),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    }

    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    app.open_path(path.clone());
    let open_deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while app.tasks.open_rx.is_some() || app.tasks.busy {
        assert!(std::time::Instant::now() < open_deadline, "工作簿未能打开：{}", app.status);
        wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // 1) 编辑单元格 A1 为 777（尚未按 Ctrl+S 保存）
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("777".into()));
    assert!(app.commit_edit(None));
    assert!(app.wb.dirty);

    // 2) 点左上角「主页」切到开始页：顶栏必须仍然绘制已打开的「愉悦定金.xlsx」文档标签，
    //    且在开始页「最近打开」再次点击同一文件时必须直接切回内存中的脏标签而非重读磁盘旧文件！
    app.workspace.show_start = true;
    fn collect_shape_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Text(t) => out.push(t.galley.job.text.clone()),
                egui::epaint::Shape::Vec(v) => collect_shape_texts(v, out),
                _ => {}
            }
        }
    }
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let out = ctx.run(raw, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    let mut texts = Vec::new();
    for cs in &out.shapes {
        collect_shape_texts(std::slice::from_ref(&cs.shape), &mut texts);
    }
    assert!(
        texts.iter().any(|t| t.contains("愉悦定金.xlsx")),
        "切到主页时左上角顶栏仍须显示已打开的文档标签，不得像被关闭一样消失"
    );

    app.open_any(path.clone());
    assert!(!app.workspace.show_start, "再次点击已打开文件应直接回到该工作簿界面");
    assert_eq!(app.workspace.tabs.len(), 1, "不得为同一路径重复新开第二个磁盘副本标签");
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        sheetcore::model::Value::Number(777.0),
        "回到已打开文档后未保存的内存修改必须完好无损"
    );

    // 点击含未保存修改文档的 × 后先弹出「保存 / 不保存 / 取消」确认框，用户确认保存（回车）后后台写完再关闭。
    app.request_close_tab(0);
    assert!(app.workspace.has_open_workbook, "有未保存修改时点击标签 × 不得直接关闭文件");
    assert_eq!(app.workspace.tab_close_confirm, Some(app.doc_uid), "关闭脏工作簿应先询问保存/不保存/取消");
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert!(app.workspace.tab_close_confirm.is_none(), "确认保存后应关闭确认框");
    // Drive frames until the worker confirms the file is durable and the UI closes its tab.
    let close_deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while app.workspace.has_open_workbook || app.tasks.saving.is_some() {
        assert!(std::time::Instant::now() < close_deadline,
            "关闭保存未完成：{}（仍在写入：{}）", app.status, app.tasks.saving.is_some());
        wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert!(!app.workspace.has_open_workbook && app.workspace.show_start, "保存完成后应干净关闭标签页回到主页");
    let reloaded = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(
        reloaded.sheets[0].value(0, 0),
        sheetcore::model::Value::Number(777.0),
        "确认保存关闭后再打开文件，修改内容必须已落盘保留"
    );
}

#[test]
fn audit_fixes_ai_config_dpapi_redaction_and_html_rowspan_paste() {
    let env = crate::test_env::TestEnv::new("audit_app_fixes");
    let cfg_path = env.path("ai.ini");
    let cfg = ai_agent::AiConfig {
        provider_id: "p".into(),
        display_name: "Test".into(),
        base_url: "http://[::1]:8080/v1?api-version=2024#frag".into(),
        api_key: "sk-super-secret-value-12345".into(),
        trusted_lan_endpoint: String::new(),
        model: "m".into(),
        confirm_blank_writes: true,
        execution_mode: ai_agent::AiExecutionMode::Confirm,
        native_tools: true,
        allow_unframed_text: false,
        ..Default::default()
    };
    cfg.try_save_to(&cfg_path).expect("atomic save must succeed");
    let raw_disk = std::fs::read_to_string(&cfg_path).unwrap();
    #[cfg(windows)]
    assert!(
        !raw_disk.contains("sk-super-secret-value-12345") && raw_disk.contains("api_key=dpapi:"),
        "api_key must be DPAPI-encrypted on disk, got: {raw_disk}"
    );
    assert!(
        !format!("{cfg:?}").contains("sk-super-secret-value-12345"),
        "Debug output must redact api_key"
    );
    let loaded = ai_agent::AiConfig::load_from(&cfg_path);
    assert_eq!(loaded, cfg);

    // HTML rowspan="2" paste must shift the second row's cell to col B instead of overwriting col A
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    let block = crate::office_clipboard::parse_html(
        "<table><tr><td rowspan=\"2\">MergedA</td><td>B1</td></tr><tr><td>B2</td></tr></table>",
    );
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.paste_office_block(&block));
    assert_eq!(app.wb.sheet(0).value(0, 0).display(), "MergedA");
    assert_eq!(app.wb.sheet(0).value(0, 1).display(), "B1");
    assert_eq!(app.wb.sheet(0).value(1, 0).display(), "");
    assert_eq!(app.wb.sheet(0).value(1, 1).display(), "B2");
    assert!(app.wb.sheet(0).merges.contains(&(0, 0, 1, 0)));
    drop(env);
}

mod large_paste_comments {
    use super::*;
    use sheetcore::{Cell, CellRef, Sheet, Value, Workbook, xlsx, notes::Note, sync::MAX_ROWS};

    fn mark(sh: &mut Sheet, r: u32, c: u32, text: &str) {
        sh.notes.insert(
            CellRef::new(r, c),
            Note {
                r,
                c,
                text: text.into(),
                author: "test".into(),
            },
        );
        sh.notes_dirty = true;
    }

    fn thread(sh: &mut Sheet, r: u32, c: u32, text: &str) {
        sh.threads
            .insert(CellRef::new(r, c), mk_test_thread(r, c, "member", text));
        sh.threads_dirty = true;
    }

    fn n(x: f64) -> Cell {
        Cell {
            value: Value::Number(x),
            formula: None,
        }
    }

    fn note(s: &Sheet, r: u32, c: u32) -> Option<&str> {
        s.notes
            .get(&CellRef::new(r, c))
            .map(|entry| entry.text.as_str())
    }

    fn discussion(s: &Sheet, r: u32, c: u32) -> Option<&str> {
        s.threads
            .get(&CellRef::new(r, c))
            .map(|entry| entry.entries[0].text.as_str())
    }

    #[test]
    fn ordinary_598_equal_note_and_discussion_summary_survive_undo_and_redo() {
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("paste-598-baseline");
        for (copy_thread, amount) in [(true, 33.), (false, 33.), (true, 77.), (false, 77.)] {
            let ctx = egui::Context::default();
            let mut a = wps_app(&ctx);
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set(0, 0, n(amount));
            sh.set(0, 2, n(77.));
            mark(sh, 0, 0, "same");
            mark(sh, 0, 2, "same");
            let col = if copy_thread { 0 } else { 2 };
            let thread = mk_test_thread(0, col, "test", "same");
            let key = CellRef::new(0, col);
            assert_eq!(sh.notes.get(&key), Some(&thread.summary_note()));
            sh.threads.insert(key, thread);
            sh.threads_dirty = true;
            let check = |sh: &Sheet, pasted: bool| {
                assert_eq!(sh.value(0, 0), Value::Number(amount));
                assert_eq!(sh.value(0, 2), Value::Number(if pasted { amount } else { 77. }));
                assert_eq!(note(sh, 0, 0), Some("same"));
                assert_eq!(note(sh, 0, 2), Some("same"));
                assert_eq!(discussion(sh, 0, 0), copy_thread.then_some("same"));
                let threaded = if pasted { copy_thread } else { !copy_thread };
                assert_eq!(discussion(sh, 0, 2), threaded.then_some("same"));
            };
            check(a.wb.sheet(0), false);
            a.sel = (0, 0);
            a.sel_end = a.sel;
            a.clip_copy(false, &ctx);
            a.sel = (0, 2);
            a.sel_end = a.sel;
            let before = a.undo.depth().0;
            a.clip_paste(false, a.clipboard.clip_stamp.clone());
            assert_eq!(a.undo.depth().0, before + 1);
            check(a.wb.sheet(0), true);
            let once = (a.undo.depth(), a.wb.dirty, a.doc_gen);
            a.clip_paste(false, a.clipboard.clip_stamp.clone());
            assert_eq!(once, (a.undo.depth(), a.wb.dirty, a.doc_gen));
            assert!(a.apply_undo(false));
            check(a.wb.sheet(0), false);
            let path = env.path(&format!("undo598-{copy_thread}-{amount}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            check(xlsx::load(&path).unwrap().sheet(0), false);
            assert!(a.apply_undo(true));
            check(a.wb.sheet(0), true);
        }
    }

    #[test]
    fn columns_562_replace_only_copied_comments_with_history_and_preserve_on_values() {
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("columns-comments-562");
        for values in [false, true] {
            let ctx = egui::Context::default();
            let mut a = wps_app(&ctx);
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set(0, 0, n(33.));
            sh.set(0, 2, n(99.));
            mark(sh, 0, 0, "source");
            mark(sh, 0, 2, "prior");
            mark(sh, 1, 2, "clear");
            thread(sh, 8, 0, "discussion");
            thread(sh, 8, 2, "obsolete");
            thread(sh, 27, 2, "remove");
            mark(sh, 5, 3, "side");
            a.sel = (0, 0);
            a.sel_end = (MAX_ROWS - 1, 0);
            a.clip_copy(false, &ctx);
            mark(a.wb.fixture_sheet_mut(0), 0, 0, "late");
            a.sel = (0, 2);
            a.sel_end = a.sel;
            a.clip_paste(values, None);
            let check = |book: &Workbook| {
                let s = book.sheet(0);
                assert_eq!(s.value(0, 2), Value::Number(33.));
                assert_eq!(note(s, 0, 0), Some("late"));
                assert_eq!(note(s, 0, 2), Some(if values { "prior" } else { "source" }));
                assert_eq!(note(s, 1, 2), values.then_some("clear"));
                assert_eq!(
                    discussion(s, 8, 2),
                    Some(if values { "obsolete" } else { "discussion" })
                );
                assert_eq!(discussion(s, 27, 2), values.then_some("remove"));
                assert_eq!(note(s, 5, 3), Some("side"));
            };
            check(&a.wb);
            assert!(a.apply_undo(false));
            assert_eq!(note(a.wb.sheet(0), 0, 2), Some("prior"));
            assert_eq!(discussion(a.wb.sheet(0), 27, 2), Some("remove"));
            assert_eq!(a.wb.sheet(0).value(0, 2), Value::Number(99.));
            assert!(a.apply_undo(true));
            check(&a.wb);
            let key = format!("col562-{values}");
            let path = env.path(&format!("{key}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            check(&xlsx::load(&path).unwrap());
            env.retain_xlsx(&key, &path);
        }
    }

    #[test]
    fn large_tile_601_clears_only_visible_comments_and_keeps_values_mode() {
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("comments-tile-601");
        for (height, values, filter) in [
            (500_001, false, false),
            (MAX_ROWS, false, true),
            (MAX_ROWS, true, false),
        ] {
            let ctx = egui::Context::default();
            let mut a = wps_app(&ctx);
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set(49, 0, n(333.));
            mark(sh, 49, 0, "333");
            mark(sh, 50, 0, "hidden");
            thread(sh, 99, 0, "reply");
            mark(sh, 49, 1, "side");
            if filter {
                sh.hidden_rows.insert(50);
            }
            a.sel = (0, 3);
            a.sel_end = a.sel;
            a.clip_copy(false, &ctx);
            a.sel = (0, 0);
            a.sel_end = (height - 1, 0);
            a.clip_paste(values, a.clipboard.clip_stamp.clone());
            let check = |s: &Sheet| {
                assert!(s.value(49, 0).is_empty());
                assert_eq!(note(s, 49, 0), values.then_some("333"));
                assert_eq!(note(s, 50, 0), (values || filter).then_some("hidden"));
                assert_eq!(discussion(s, 99, 0), values.then_some("reply"));
                assert_eq!(note(s, 49, 1), Some("side"));
            };
            check(a.wb.sheet(0));
            assert!(a.apply_undo(false));
            assert_eq!(a.wb.sheet(0).value(49, 0), Value::Number(333.));
            assert_eq!(note(a.wb.sheet(0), 49, 0), Some("333"));
            assert_eq!(discussion(a.wb.sheet(0), 99, 0), Some("reply"));
            assert!(a.apply_undo(true));
            check(a.wb.sheet(0));
            let key = format!("tile601-{height}-{values}");
            let path = env.path(&format!("{key}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            check(xlsx::load(&path).unwrap().sheet(0));
            env.retain_xlsx(&key, &path);
        }
    }

    #[test]
    fn large_paste_562_601_needs_edit_objects_before_removing_any_comment() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::{
            protection::{ProtPerms, SheetProtection},
            style::CellStyle,
        };
        let _env = crate::test_env::TestEnv::new("large-comments-denied");
        for columns in [false, true] {
            let ctx = egui::Context::default();
            let mut a = wps_app(&ctx);
            let id = a.wb.styles.intern(CellStyle {
                locked: false,
                ..Default::default()
            });
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set_col_style(2, id);
            sh.set_col_style(4, id);
            mark(sh, 4, 2, "keep");
            sh.set(4, 2, n(33.));
            sh.protection = Some(SheetProtection {
                sheet: true,
                objects: true,
                perms: ProtPerms {
                    edit_objects: false,
                    format_cells: true,
                    ..Default::default()
                },
                ..Default::default()
            });
            a.sel = (0, 4);
            a.sel_end = (if columns { MAX_ROWS - 1 } else { 0 }, 4);
            a.clip_copy(false, &ctx);
            assert!(a.clipboard.clip.is_some());
            let before = (a.undo.depth(), a.wb.dirty, a.doc_gen);
            a.sel = (0, 2);
            a.sel_end = (if columns { 0 } else { 500_000 }, 2);
            a.clip_paste(false, a.clipboard.clip_stamp.clone());
            assert_eq!(before, (a.undo.depth(), a.wb.dirty, a.doc_gen));
            assert_eq!(a.wb.sheet(0).value(4, 2), Value::Number(33.));
            assert_eq!(note(a.wb.sheet(0), 4, 2), Some("keep"));
        }
    }

    fn unlocked_comment_columns(a: &mut SheetApp, allow: bool) {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::{
            protection::{ProtPerms, SheetProtection},
            style::CellStyle,
        };
        let id = a.wb.styles.intern(CellStyle {
            locked: false,
            ..Default::default()
        });
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set_col_style(2, id);
        sh.set_col_style(4, id);
        sh.protection = Some(SheetProtection {
            sheet: true,
            objects: !allow,
            perms: ProtPerms {
                edit_objects: allow,
                format_cells: true,
                ..Default::default()
            },
            ..Default::default()
        });
    }

    #[test]
    fn cow_601_blank_tile_checks_notes_and_threads_before_changing_amounts() {
        use crate::test_env::FixtureSheets as _;
        let _env = crate::test_env::TestEnv::new("cow-comments-601-blank");
        let edge = sheetcore::undo::COW_BATCH_THRESHOLD as u32;
        // Dense control, then the same operation one row past the CoW cutoff.
        for (height, with_note, with_thread, allow, values) in [
            (edge, true, false, false, false),
            (edge + 1, true, false, false, false),
            (edge + 1, false, true, false, false),
            (edge + 1, true, true, true, false),
            (edge + 1, true, true, false, true),
            (edge + 1, false, false, false, false),
        ] {
            let ctx = egui::Context::default();
            let mut a = wps_app(&ctx);
            unlocked_comment_columns(&mut a, allow);
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set(4, 2, n(33.));
            if with_note {
                mark(sh, 4, 2, "original");
            }
            if with_thread {
                thread(sh, 5, 2, "prior discussion");
            }
            mark(sh, height, 2, "outside");
            a.sel = (0, 4);
            a.sel_end = a.sel;
            a.clip_copy(false, &ctx);
            assert!(a.clipboard.clip.is_some());
            let before = (a.undo.depth(), a.wb.dirty, a.doc_gen);
            a.sel = (0, 2);
            a.sel_end = (height - 1, 2);
            a.clip_paste(values, a.clipboard.clip_stamp.clone());
            let allowed = allow || values || !(with_note || with_thread);
            if allowed {
                assert!(a.wb.sheet(0).value(4, 2).is_empty(), "{}", a.status);
                assert_eq!(a.undo.depth().0, (before.0).0 + 1);
                assert_eq!(note(a.wb.sheet(0), 4, 2), (values && with_note).then_some("original"));
                assert_eq!(discussion(a.wb.sheet(0), 5, 2), (values && with_thread).then_some("prior discussion"));
                assert_eq!(note(a.wb.sheet(0), height, 2), Some("outside"));
                assert!(a.apply_undo(false));
            } else {
                assert_eq!(before, (a.undo.depth(), a.wb.dirty, a.doc_gen), "height={height}");
            }
            let sh = a.wb.sheet(0);
            assert_eq!(sh.value(4, 2), Value::Number(33.));
            assert_eq!(note(sh, 4, 2), with_note.then_some("original"));
            assert_eq!(discussion(sh, 5, 2), with_thread.then_some("prior discussion"));
            assert_eq!(note(sh, height, 2), Some("outside"));
        }
    }

    #[test]
    fn cow_601_incoming_comment_repeat_and_cut_keep_their_own_history() {
        use crate::test_env::FixtureSheets as _;
        let _env = crate::test_env::TestEnv::new("cow-comments-601-source");
        // 129*128 cells select CoW without materializing 16K copies of the same note.
        let height = 129 * 128;
        assert!(height > sheetcore::undo::COW_BATCH_THRESHOLD as u32);
        for (cut, allow) in [(false, false), (false, true), (true, false), (true, true)] {
            let ctx = egui::Context::default();
            let mut a = wps_app(&ctx);
            unlocked_comment_columns(&mut a, allow);
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set(4, 4, n(17.));
            mark(sh, 4, 4, "source");
            sh.set(4, 2, n(33.));
            a.sel = (0, 4);
            a.sel_end = (128, 4);
            a.clip_copy(cut, &ctx);
            assert!(a.clipboard.clip.is_some());
            let before = (a.undo.depth(), a.wb.dirty, a.doc_gen);
            a.sel = (0, 2);
            a.sel_end = (if cut { 0 } else { height - 1 }, 2);
            a.clip_paste(false, a.clipboard.clip_stamp.clone());
            if allow {
                assert_eq!(a.undo.depth().0, (before.0).0 + 1, "{}", a.status);
                let sh = a.wb.sheet(0);
                assert_eq!(sh.value(4, 2), Value::Number(17.));
                assert_eq!(note(sh, 4, 2), Some("source"));
                assert_eq!(note(sh, 4, 4), (!cut).then_some("source"));
                assert_eq!(sh.value(4, 4).is_empty(), cut);
                if !cut {
                    assert_eq!(note(sh, 127 * 129 + 4, 2), Some("source"));
                    let once = (a.undo.depth(), a.wb.dirty, a.doc_gen);
                    a.sel = (0, 2);
                    a.sel_end = (height - 1, 2);
                    a.clip_paste(false, a.clipboard.clip_stamp.clone());
                    assert_eq!(once, (a.undo.depth(), a.wb.dirty, a.doc_gen));
                }
                assert!(a.apply_undo(false));
            } else {
                assert_eq!(before, (a.undo.depth(), a.wb.dirty, a.doc_gen), "cut={cut}");
            }
            let sh = a.wb.sheet(0);
            assert_eq!(sh.value(4, 4), Value::Number(17.));
            assert_eq!(note(sh, 4, 4), Some("source"));
            assert_eq!(sh.value(4, 2), Value::Number(33.));
            assert_eq!(note(sh, 4, 2), None);
            assert_eq!(note(sh, 127 * 129 + 4, 2), None);
        }
    }

    #[test]
    fn large_tile_601_sparse_comment_only_room_edit_and_undo_reach_both_clients() {
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("large-comments-room");
        let (mut host, mut guest) = crate::data_reorder::sort_apps_with_baseline(&env, |book| {
            mark(book.fixture_sheet_mut(0), 49, 3, "remove");
            mark(book.fixture_sheet_mut(0), 49, 4, "adjacent");
        });
        assert_eq!(note(guest.wb.sheet(0), 49, 3), Some("remove"));
        let ctx = egui::Context::default();
        host.sel = (0, 5);
        host.sel_end = host.sel;
        host.clip_copy(false, &ctx);
        host.sel = (0, 3);
        host.sel_end = (500_000, 3);
        let stamp = host.clipboard.clip_stamp.clone();
        host.clip_paste(false, stamp);
        crate::data_reorder::until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|a| note(a.wb.sheet(0), 49, 3).is_none())
        });
        assert!(host.apply_undo(false));
        crate::data_reorder::until(&mut host, &mut guest, |h, g| {
            [h, g]
                .iter()
                .all(|a| note(a.wb.sheet(0), 49, 3) == Some("remove"))
        });
        assert_eq!(note(guest.wb.sheet(0), 49, 4), Some("adjacent"));
    }
}

fn mk_test_thread(r: u32, c: u32, author: &str, text: &str) -> sheetcore::notes::ThreadedComment {
    sheetcore::notes::ThreadedComment {
        r,
        c,
        resolved: false,
        entries: vec![sheetcore::notes::ThreadEntry {
            id: sheetcore::notes::new_ooxml_guid(),
            author: author.into(),
            timestamp: "2026-11-26T08:00:00Z".into(),
            text: text.into(),
        }],
    }
}

fn collect_shape_texts_with_pos(
    shapes: &[egui::epaint::Shape],
    out: &mut Vec<(String, egui::Pos2)>,
) {
    for sh in shapes {
        match sh {
            egui::epaint::Shape::Text(t) => out.push((t.galley.text().to_owned(), t.pos)),
            egui::epaint::Shape::Vec(v) => collect_shape_texts_with_pos(v, out),
            _ => {}
        }
    }
}

#[test]
fn comments_phase1_copy_cut_paste_tile_clear_move_and_copy_sheet() {
    use sheetcore::model::{Cell, CellRef, Value};
    use sheetcore::notes::Note;

    let env = crate::test_env::TestEnv::new("comments_p1_copy_cut_clear_sheet");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        sh.set(0, 1, Cell { value: Value::Number(200.0), formula: None });
        sh.notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, text: "A1传统批注".into(), author: "财务甲".into() },
        );
        sh.threads.insert(CellRef::new(0, 1), mk_test_thread(0, 1, "审阅乙", "B1线程批注"));
        // 目标区已有旧批注，复制覆盖后撤销必须完整还原
        sh.notes.insert(
            CellRef::new(2, 0),
            Note { r: 2, c: 0, text: "目标原批注".into(), author: "原主".into() },
        );
    }

    // 1) Ctrl+C A1:B1 -> 平铺粘贴到 A3:B4（2x2 块中平铺 2 行）
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clip_copy(false, &ctx);
    app.sel = (2, 0);
    app.sel_end = (3, 1);
    app.clip_paste(false, None);
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.notes.get(&CellRef::new(2, 0)).map(|n| (n.r, n.c, n.text.as_str())), Some((2, 0, "A1传统批注")));
        assert_eq!(sh.notes.get(&CellRef::new(3, 0)).map(|n| (n.r, n.c, n.text.as_str())), Some((3, 0, "A1传统批注")));
        assert_eq!(sh.threads.get(&CellRef::new(2, 1)).map(|t| (t.r, t.c, t.entries[0].text.as_str())), Some((2, 1, "B1线程批注")));
        assert_eq!(sh.threads.get(&CellRef::new(3, 1)).map(|t| (t.r, t.c, t.entries[0].text.as_str())), Some((3, 1, "B1线程批注")));
    }
    // 单步撤销：恢复 A3 原批注并移除平铺产生的新批注/线程
    assert!(app.apply_undo(false));
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.notes.get(&CellRef::new(2, 0)).map(|n| n.text.as_str()), Some("目标原批注"));
        assert!(sh.notes.get(&CellRef::new(3, 0)).is_none());
        assert!(sh.threads.get(&CellRef::new(2, 1)).is_none());
        assert!(sh.threads.get(&CellRef::new(3, 1)).is_none());
    }

    // 2) Ctrl+X A1:B1 -> Ctrl+V D1：源格批注与线程清空、目标格到位，单步撤销同时还原源与目标
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clip_copy(true, &ctx);
    app.sel = (0, 3);
    app.sel_end = (0, 3);
    app.clip_paste(false, None);
    {
        let sh = app.wb.sheet(0);
        assert!(sh.notes.get(&CellRef::new(0, 0)).is_none(), "剪切后源批注应清除");
        assert!(sh.threads.get(&CellRef::new(0, 1)).is_none(), "剪切后源线程应清除");
        assert_eq!(sh.notes.get(&CellRef::new(0, 3)).map(|n| (n.r, n.c, n.text.as_str())), Some((0, 3, "A1传统批注")));
        assert_eq!(sh.threads.get(&CellRef::new(0, 4)).map(|t| (t.r, t.c, t.entries[0].text.as_str())), Some((0, 4, "B1线程批注")));
    }
    assert!(app.apply_undo(false));
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()), Some("A1传统批注"));
        assert!(sh.threads.get(&CellRef::new(0, 1)).is_some());
        assert!(sh.notes.get(&CellRef::new(0, 3)).is_none());
        assert!(sh.threads.get(&CellRef::new(0, 4)).is_none());
    }

    // 3) 拖拽移动 move_selection_by 与 Ctrl 拖拽复制 copy_selection_by：同时携带传统批注与线程，且可撤销
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.move_selection_by(5, 0);
    {
        let sh = app.wb.sheet(0);
        assert!(sh.notes.get(&CellRef::new(0, 0)).is_none());
        assert!(sh.threads.get(&CellRef::new(0, 1)).is_none());
        assert_eq!(sh.notes.get(&CellRef::new(5, 0)).map(|n| (n.r, n.c, n.text.as_str())), Some((5, 0, "A1传统批注")));
        assert_eq!(sh.threads.get(&CellRef::new(5, 1)).map(|t| (t.r, t.c)), Some((5, 1)));
    }
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(0, 0)));
    assert!(app.wb.sheet(0).threads.contains_key(&CellRef::new(0, 1)));

    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.copy_selection_by(6, 0);
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(6, 0)));
    assert!(app.wb.sheet(0).threads.contains_key(&CellRef::new(6, 1)));
    assert!(app.apply_undo(false));
    assert!(!app.wb.sheet(0).notes.contains_key(&CellRef::new(6, 0)));
    assert!(!app.wb.sheet(0).threads.contains_key(&CellRef::new(6, 1)));

    // 4) ClearAll 同时清除批注与线程且可撤销
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clear_rects(ClearPart::All);
    assert!(app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).is_none());
    assert!(app.wb.sheet(0).threads.get(&CellRef::new(0, 1)).is_none());
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).is_some());
    assert!(app.wb.sheet(0).threads.get(&CellRef::new(0, 1)).is_some());

    // 5) 复制工作表 copy_sheet_to 克隆批注与线程并标记 dirty，落盘重载不丢失
    assert!(app.copy_sheet_to(0, 1));
    assert_eq!(app.wb.sheets.len(), 2);
    assert!(app.wb.sheet(1).notes_dirty, "复制带批注的工作表必须标记 notes_dirty");
    assert!(app.wb.sheet(1).threads_dirty, "复制带线程批注的工作表必须标记 threads_dirty");
    let out_path = env.path("copied_sheet_comments.xlsx");
    sheetcore::xlsx::save(&out_path, &app.wb).expect("保存复制工作表后的文件");
    let reloaded = sheetcore::xlsx::load(&out_path).expect("重新加载");
    assert_eq!(
        reloaded.sheet(1).notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
        Some("A1传统批注")
    );
    assert_eq!(
        reloaded.sheet(1).threads.get(&CellRef::new(0, 1)).map(|t| t.entries[0].text.as_str()),
        Some("B1线程批注")
    );
    drop(env);
}

#[test]
fn comments_phase1_delete_and_clear_comments_cover_threads_and_remote_meta() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;
    use sheetcore::sync::SheetMetaKind;

    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(1, 1),
            Note { r: 1, c: 1, text: "B2旧批注".into(), author: "甲".into() },
        );
        sh.threads.insert(CellRef::new(1, 2), mk_test_thread(1, 2, "乙", "C2纯线程"));
    }

    // 框选 B2:C2 执行清除批注：传统批注与纯线程必须一并清除且可单步撤销
    app.sel = (1, 1);
    app.sel_end = (1, 2);
    app.clear_comments_in_sel();
    assert!(app.wb.sheet(0).notes.is_empty());
    assert!(app.wb.sheet(0).threads.is_empty());
    assert!(app.wb.sheet(0).notes_dirty);
    assert!(app.wb.sheet(0).threads_dirty);
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(1, 1)));
    assert!(app.wb.sheet(0).threads.contains_key(&CellRef::new(1, 2)));

    // 远端 SheetMetaKind::Thread 写入与删除应用
    let remote_tc = mk_test_thread(4, 4, "远端", "远端同步线程");
    app.apply_remote_sheet_meta(
        0,
        SheetMetaKind::Thread {
            row: 4,
            col: 4,
            thread: Some(remote_tc.clone()),
        },
        false,
        false,
        false,
    );
    assert_eq!(app.wb.sheet(0).threads.get(&CellRef::new(4, 4)), Some(&remote_tc));
    app.apply_remote_sheet_meta(
        0,
        SheetMetaKind::Thread {
            row: 4,
            col: 4,
            thread: None,
        },
        false,
        false,
        false,
    );
    assert!(app.wb.sheet(0).threads.get(&CellRef::new(4, 4)).is_none());
}

#[test]
fn comments_phase1_sort_moves_notes_and_threads_end_to_end() {
    use sheetcore::model::{Cell, CellRef, Value};
    use sheetcore::notes::Note;

    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("金额".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("摘要".into()), formula: None });
        for (r, amt, desc) in [(1u32, 300.0, "第三"), (2, 100.0, "第一"), (3, 200.0, "第二")] {
            sh.set(r, 0, Cell { value: Value::Number(amt), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(desc.into()), formula: None });
        }
        sh.notes.insert(
            CellRef::new(1, 1),
            Note { r: 1, c: 1, text: "300元批注".into(), author: "财务".into() },
        );
        sh.threads.insert(CellRef::new(2, 0), mk_test_thread(2, 0, "审计", "100元线程"));
    }

    app.sort_region((0, 0, 3, 1), 0, true);
    {
        let sh = app.wb.sheet(0);
        // 升序后：行1=100(原行2), 行2=200(原行3), 行3=300(原行1)
        assert_eq!(sh.value(1, 0), Value::Number(100.0));
        assert_eq!(sh.value(3, 0), Value::Number(300.0));
        assert_eq!(
            sh.notes.get(&CellRef::new(3, 1)).map(|n| (n.r, n.c, n.text.as_str())),
            Some((3, 1, "300元批注"))
        );
        assert!(sh.notes.get(&CellRef::new(1, 1)).is_none());
        assert_eq!(
            sh.threads.get(&CellRef::new(1, 0)).map(|t| (t.r, t.c, t.entries[0].text.as_str())),
            Some((1, 0, "100元线程"))
        );
        assert!(sh.threads.get(&CellRef::new(2, 0)).is_none());
    }

    // 撤销与重做排序：单元格、传统批注、线程批注必须完全同步回滚/重放
    assert!(app.apply_undo(false));
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(1, 0), Value::Number(300.0));
        assert_eq!(sh.notes.get(&CellRef::new(1, 1)).map(|n| n.text.as_str()), Some("300元批注"));
        assert!(sh.notes.get(&CellRef::new(3, 1)).is_none());
        assert!(sh.threads.get(&CellRef::new(2, 0)).is_some());
        assert!(sh.threads.get(&CellRef::new(1, 0)).is_none());
    }
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).notes.get(&CellRef::new(3, 1)).map(|n| n.text.as_str()), Some("300元批注"));
    assert!(app.wb.sheet(0).threads.get(&CellRef::new(1, 0)).is_some());
}

#[test]
fn comments_phase1_editor_shortcuts_reply_and_continuous_review() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, text: "第一条批注".into(), author: "甲".into() },
        );
        sh.threads.insert(CellRef::new(2, 1), mk_test_thread(2, 1, "乙", "第二条纯线程"));
    }

    // 右键菜单应带 Shift+F2 快捷键提示；导航列表必须覆盖纯线程格 B3
    let rows = app.cell_ctx_menu_rows();
    let comment_row = rows.iter().find(|r| r.label == "插入/编辑批注").expect("批注菜单项");
    assert_eq!(comment_row.shortcut, "Shift+F2");
    assert_eq!(app.sheet_comment_keys(0), vec![(0, 0), (2, 1)]);

    // 1) 在 A1 打开批注编辑器，输入草稿后按 Esc 取消 -> 不保存、关闭窗口
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_note_editor(Some(&ctx));
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    if let Some((_, _, ref mut buf)) = app.dialogs.note.note_edit {
        buf.push_str("-临时草稿");
    }
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert!(app.dialogs.note.note_edit.is_none(), "Esc 应直接取消并关闭批注编辑器");
    assert_eq!(
        app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
        Some("第一条批注"),
        "Esc 取消不得保存临时修改"
    );

    // 2) 重新打开 A1，修改内容后按 Alt+↓：保存 A1 并连续跳转到下一条批注 B3
    app.open_note_editor(Some(&ctx));
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    if let Some((_, _, ref mut buf)) = app.dialogs.note.note_edit {
        *buf = "第一条已更新".into();
    }
    let alt_mod = egui::Modifiers {
        alt: true,
        ..Default::default()
    };
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: Some(egui::Key::ArrowDown),
            pressed: true,
            repeat: false,
            modifiers: alt_mod,
        }],
        alt_mod,
    );
    assert_eq!(
        app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
        Some("第一条已更新"),
        "Alt+↓ 切换前必须自动保存当前批注"
    );
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((2, 1)),
        "Alt+↓ 应无缝连续打开下一条批注 B3"
    );

    // 3) 在 B3 的线程回复框中输入回复并按 Enter 直接发送，且可撤销
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    app.dialogs.note.note_reply_buf = "收到，已核验".into();
    ctx.memory_mut(|m| m.request_focus(crate::note_editor_dialog::note_editor_reply_id(0, 2, 1)));
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    let gen_before = app.doc_gen;
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    let tc_b3 = app.wb.sheet(0).threads.get(&CellRef::new(2, 1)).expect("B3 线程存在");
    assert_eq!(tc_b3.entries.len(), 2, "回复框按 Enter 必须追加新回复");
    assert_eq!(tc_b3.entries[1].text, "收到，已核验");
    assert!(app.doc_gen > gen_before);
    assert!(app.dialogs.note.note_reply_buf.is_empty());

    // 撤销回复：B3 线程恢复为 1 条
    assert!(app.apply_undo(false));
    assert_eq!(
        app.wb.sheet(0).threads.get(&CellRef::new(2, 1)).map(|t| t.entries.len()),
        Some(1)
    );
}

#[test]
fn comments_phase1_pin_toggle_and_auto_show_selected_pref() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, text: "A1固定常显批注".into(), author: "甲".into() },
        );
        sh.notes.insert(
            CellRef::new(2, 2),
            Note { r: 2, c: 2, text: "C3按需批注".into(), author: "乙".into() },
        );
    }

    // 选中 A1 点击「显示/隐藏批注」（note_show）：固定常显，不弹出编辑窗
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.note_show();
    assert!(app.dialogs.note.note_edit.is_none(), "ShowComment 应切换固定显示而非强制打开编辑弹窗");
    let sid = app.wb.sheet(0).identity;
    assert!(app.doc.comments.pinned_comments.contains(&(sid, CellRef::new(0, 0))));

    // 把选区移到无批注的 B5，A1 的固定浮签仍持续显示
    app.sel = (4, 1);
    app.sel_end = (4, 1);
    let out = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1440.0, 900.0))),
            ..Default::default()
        },
        |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
    );
    let mut items = Vec::new();
    for cs in &out.shapes {
        collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut items);
    }
    assert!(
        items.iter().any(|(t, _)| t.contains("A1固定常显批注")),
        "固定常显批注在选区移走后必须继续显示"
    );

    // 再次切换取消固定，并关闭「选中自动展开」后选中 C3：C3 不应自动弹出浮签
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.note_show();
    assert!(!app.doc.comments.pinned_comments.contains(&(sid, CellRef::new(0, 0))));

    app.app.auto_show_selected_comment = false;
    app.sel = (2, 2);
    app.sel_end = (2, 2);
    let out2 = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1440.0, 900.0))),
            ..Default::default()
        },
        |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
    );
    let mut items2 = Vec::new();
    for cs in &out2.shapes {
        collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut items2);
    }
    assert!(
        !items2.iter().any(|(t, _)| t.contains("C3按需批注")),
        "关闭选中自动展开后，普通选中未固定的批注格不应自动弹出浮签"
    );
}

#[test]
fn find_dialog_stays_above_a_visible_comment_and_receives_the_click() {
    use sheetcore::{model::CellRef, notes::Note};

    let _env = crate::test_env::TestEnv::new("comment-find-overlap");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    let key = CellRef::new(0, 0);
    let sid = app.wb.sheet(0).identity;
    app.wb.sheet_mut(0).notes.insert(key, Note {
        r: 0, c: 0, text: "Visible note".into(), author: "Reviewer".into(),
    });
    app.app.auto_show_selected_comment = true;
    let render = |app: &mut SheetApp, events| wps_frame(app, &ctx, events, egui::Modifiers::NONE);
    app.ribbon_action("FindOpen", &ctx);
    for _ in 0..4 {
        render(&mut app, vec![]);
    }
    let query = ctx.data(|d| d.get_temp::<egui::Id>(egui::Id::new(find_replace::FIND_INPUT_ID_KEY)))
        .expect("查找框应已显示");
    let field = ctx.read_response(query).unwrap();
    let pos = field.rect.center();
    let card = app.interaction.last_comment_callout_rects[0];
    app.doc.comments.comment_card_offsets.insert((sid, key), pos - card.center());
    for _ in 0..3 {
        render(&mut app, vec![egui::Event::PointerMoved(pos)]);
    }
    assert!(app.interaction.last_comment_callout_rects[0].contains(pos));
    assert_eq!(ctx.layer_id_at(pos), Some(field.layer_id), "批注浮签不能挡住查找框");
    ctx.memory_mut(|m| m.surrender_focus(query));
    for pressed in [true, false] {
        render(&mut app, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
        }]);
    }
    assert!(ctx.memory(|m| m.has_focus(query)));
    assert!(app.find.open && app.dialogs.note.note_edit.is_none());
    assert_eq!(app.wb.sheet(0).notes.get(&key).unwrap().text, "Visible note");
}

// 独立画笔没有点击区域。必须看最终图元顺序，layer_id_at 不能证明引线被窗口盖住。
fn assert_comment_leader_behind(app: &SheetApp, out: &egui::FullOutput, window: Rect, editor: bool) {
    use egui::Shape;
    fn is_frame(shape: &Shape, window: Rect) -> bool {
        match shape {
            Shape::Vec(children) => children.iter().any(|s| is_frame(s, window)),
            Shape::Rect(r) => r.fill.a() == 255 && r.rect.min.distance(window.min) < 2.0
                && r.rect.max.distance(window.max) < 2.0,
            _ => false,
        }
    }
    let anchor = app.interaction.last_sel_cell_rect.unwrap().right_top();
    let pane = app.interaction.last_grid_hit.as_ref().unwrap().rect;
    let border = comments_panel::comment_surface_palette(
        theme::palette(), comments_panel::CommentCardKind::LegacyNote,
    ).border;
    let shapes = &out.shapes;
    let grid = shapes.iter().rposition(|s| matches!(&s.shape, Shape::Rect(r)
        if r.fill.a() == 255 && r.rect == pane && r.rect.contains(anchor)))
        .expect("应画出锚点所在的网格背景");
    let frame = shapes.iter().position(|s| is_frame(&s.shape, window))
        .unwrap_or_else(|| panic!("未找到窗口底色 {window:?}"));
    let line = shapes.iter().position(|s| matches!(&s.shape, Shape::LineSegment { points, stroke }
        if points[0] == anchor && stroke.color == border && s.clip_rect.contains(anchor)
            && window.contains(points[0].lerp(points[1], 0.5))))
        .unwrap_or_else(|| panic!("应有穿过窗口 {window:?} 的批注引线，锚点 {anchor:?}"));
    assert!(grid < line && line < frame, "绘制顺序应为网格、引线、窗口，实际为 {grid}、{line}、{frame}");
    if editor {
        let dot = shapes.iter().position(|s| matches!(&s.shape, Shape::Circle(c)
            if c.center == anchor && c.fill == border && s.clip_rect.contains(anchor)))
            .expect("编辑批注时应画出锚点圆点");
        assert!(grid < dot && dot < frame, "锚点圆点也应位于网格和窗口之间");
    }
}

#[test]
fn comment_leader_and_anchor_stay_behind_find_replace() {
    let _env = crate::test_env::TestEnv::new("comment-leader-find");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.sel = (5, 7);
    app.sel_end = app.sel;
    app.ribbon_action("ReplaceOpen", &ctx);
    for _ in 0..12 {
        wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    }
    let anchor = app.interaction.last_sel_cell_rect.unwrap().right_top();
    app.ribbon_action("InsertComment", &ctx);
    for _ in 0..3 {
        wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    }
    let out = wps_frame_output(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    let query = ctx.data(|d| d.get_temp::<egui::Id>(egui::Id::new(find_replace::FIND_INPUT_ID_KEY))).unwrap();
    let field = ctx.read_response(query).unwrap();
    let window = ctx.memory(|m| m.area_rect(field.layer_id.id)).unwrap();
    assert!(window.contains(anchor), "查找与替换窗口 {window:?} 应覆盖原格右上角 {anchor:?}");
    assert_comment_leader_behind(&app, &out, window, true);
}

#[test]
fn comment_leader_stays_behind_neighboring_callout() {
    use sheetcore::{model::CellRef, notes::Note};
    let _env = crate::test_env::TestEnv::new("comment-leader-cards");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    for c in 0..2 {
        app.wb.sheet_mut(0).notes.insert(CellRef::new(0, c), Note {
            r: 0, c, text: "Review".into(), author: "A".into(),
        });
    }
    app.sel = (0, 1);
    app.sel_end = app.sel;
    app.ribbon_action("ShowAllComments", &ctx);
    for _ in 0..3 {
        let out = wps_frame_output(&mut app, &ctx, vec![], egui::Modifiers::NONE);
        let first = app.interaction.last_comment_callout_rects[0];
        assert_comment_leader_behind(&app, &out, first, false);
    }
}

#[test]
fn comment_callout_close_button_hides_display_without_deleting() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::{new_ooxml_guid, Note, ThreadEntry, ThreadedComment};

    let _env = crate::test_env::TestEnv::new("comment_callout_close_hides");
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note {
                r: 0,
                c: 0,
                text: "A1重要批注".into(),
                author: "甲".into(),
            },
        );
        sh.threads.insert(
            CellRef::new(1, 4),
            ThreadedComment {
                r: 1,
                c: 4,
                resolved: false,
                entries: vec![ThreadEntry {
                    id: new_ooxml_guid(),
                    author: "乙".into(),
                    timestamp: "2026-12-11T10:00:00Z".into(),
                    text: "E2线程讨论".into(),
                }],
            },
        );
        sh.merges.push((4, 0, 5, 1));
        sh.notes.insert(
            CellRef::new(4, 0),
            Note {
                r: 4,
                c: 0,
                text: "合并格保护批注".into(),
                author: "丙".into(),
            },
        );
    }
    app.wb.dirty = false;
    let sid = app.wb.sheet(0).identity;
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1440.0, 900.0));
    let mut fake_time = 1.0_f64;

    let run_frame = |app: &mut SheetApp,
                     ctx: &egui::Context,
                     frame: &mut eframe::Frame,
                     time: &mut f64,
                     events: Vec<egui::Event>| {
        *time += 0.05;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(*time),
                events,
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, frame),
        );
        let mut items = Vec::new();
        for cs in &out.shapes {
            collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut items);
        }
        items
    };
    let close_btn_pos = |card_rect: egui::Rect| -> egui::Pos2 {
        egui::pos2(card_rect.right() - 18.0, card_rect.top() + 15.0)
    };
    let click_at = |app: &mut SheetApp,
                    ctx: &egui::Context,
                    frame: &mut eframe::Frame,
                    time: &mut f64,
                    pos: egui::Pos2| {
        let _ = run_frame(app, ctx, frame, time, vec![egui::Event::PointerMoved(pos)]);
        let _ = run_frame(
            app,
            ctx,
            frame,
            time,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let _ = run_frame(
            app,
            ctx,
            frame,
            time,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        run_frame(app, ctx, frame, time, vec![egui::Event::PointerMoved(pos)])
    };

    // 1) 选中自动展开态：悬停右上角 × 提示「关闭显示」（非「删除批注」），点击后仅关闭显示且不删除批注
    app.app.auto_show_selected_comment = true;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    let items = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    assert_eq!(app.interaction.last_comment_callout_rects.len(), 1);
    assert!(items.iter().any(|(t, _)| t.contains("A1重要批注")));
    let _a1_cell_rect = app
        .interaction
        .last_sel_cell_rect
        .expect("应记录 A1 屏幕矩形");
    let a1_close = close_btn_pos(app.interaction.last_comment_callout_rects[0]);

    // 悬停若干帧触发 tooltip，确认文案为「关闭显示」而非「删除批注」
    let _ = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        &mut fake_time,
        vec![egui::Event::PointerMoved(a1_close)],
    );
    fake_time += 1.0;
    let tip_items = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        &mut fake_time,
        vec![egui::Event::PointerMoved(a1_close)],
    );
    assert!(
        tip_items.iter().any(|(t, _)| t.contains("关闭显示")),
        "批注浮签右上角 × 悬停提示应为「关闭显示」: {tip_items:?}"
    );
    assert!(
        !tip_items.iter().any(|(t, _)| t.contains("删除批注")),
        "批注浮签右上角 × 不应再提示「删除批注」"
    );

    let after_close = click_at(&mut app, &ctx, &mut frame, &mut fake_time, a1_close);
    assert!(
        app.interaction.last_comment_callout_rects.is_empty()
            && !after_close.iter().any(|(t, _)| t.contains("A1重要批注")),
        "点击右上角 × 后，当前选中格的批注浮签应立即关闭显示"
    );
    assert_eq!(
        app.wb
            .sheet(0)
            .notes
            .get(&CellRef::new(0, 0))
            .map(|n| n.text.as_str()),
        Some("A1重要批注"),
        "点击右上角 × 绝不得删除批注内容"
    );
    assert!(!app.wb.dirty, "关闭批注显示不应标记工作簿为已修改");
    assert!(!app.undo.can_undo(), "关闭批注显示不应产生撤销记录");
    assert_eq!(app.sel, (0, 0), "关闭批注显示不应改动当前选区");

    // 切离 A1 再切回 A1，自动展开恢复正常
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    let reopened = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    assert!(
        reopened.iter().any(|(t, _)| t.contains("A1重要批注")),
        "离开单元格再返回后，A1 批注应可重新自动显示"
    );

    // 2) 固定常显态（且另有其他多格选区）：点击 × 取消固定隐藏，且保留原选区与批注
    assert!(app.toggle_pin_comment(0, 0, 0));
    app.sel = (3, 3);
    app.sel_end = (4, 4);
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    assert_eq!(app.interaction.last_comment_callout_rects.len(), 1);
    let pin_close = close_btn_pos(app.interaction.last_comment_callout_rects[0]);
    let after_pin_close = click_at(&mut app, &ctx, &mut frame, &mut fake_time, pin_close);
    assert!(!app.doc.comments.pinned_comments.contains(&(sid, CellRef::new(0, 0))));
    assert!(
        app.interaction.last_comment_callout_rects.is_empty()
            && !after_pin_close.iter().any(|(t, _)| t.contains("A1重要批注")),
        "固定常显批注点击 × 后应取消固定并立即关闭显示"
    );
    assert_eq!((app.sel, app.sel_end), ((3, 3), (4, 4)), "关闭固定批注不应破坏用户选区");
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(0, 0)));

    // 3) 既固定又选中态：点击 × 应同时取消固定与本次选中自动展开，不会下一帧反弹
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.toggle_pin_comment(0, 0, 0));
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    let both_close = close_btn_pos(app.interaction.last_comment_callout_rects[0]);
    let after_both = click_at(&mut app, &ctx, &mut frame, &mut fake_time, both_close);
    assert!(!app.doc.comments.pinned_comments.contains(&(sid, CellRef::new(0, 0))));
    assert!(
        app.interaction.last_comment_callout_rects.is_empty()
            && !after_both.iter().any(|(t, _)| t.contains("A1重要批注")),
        "既固定又选中的批注点击 × 后不应因自动展开立即复现"
    );

    // 4) 「显示全部批注」模式：先关 A1 只隐 A1（E2 与合并格继续显示）；全部关闭后自动退出全部显示，所有批注完好
    app.sel = (3, 4);
    app.sel_end = (3, 4);
    app.ribbon_action("ShowAllComments", &ctx);
    assert!(app.app.show_all_comments);
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    let all_items = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    assert_eq!(app.interaction.last_comment_callout_rects.len(), 3);
    assert!(all_items.iter().any(|(t, _)| t.contains("A1重要批注")));
    assert!(all_items.iter().any(|(t, _)| t.contains("E2线程讨论")));
    assert!(all_items.iter().any(|(t, _)| t.contains("合并格保护批注")));

    let first_close = close_btn_pos(app.interaction.last_comment_callout_rects[0]);
    let after_one = click_at(&mut app, &ctx, &mut frame, &mut fake_time, first_close);
    assert_eq!(
        app.interaction.last_comment_callout_rects.len(),
        2,
        "全部显示模式下关闭单张浮签后，其余批注应继续显示"
    );
    assert!(!after_one.iter().any(|(t, _)| t.contains("A1重要批注")));
    assert!(after_one.iter().any(|(t, _)| t.contains("E2线程讨论")));
    assert!(app.app.show_all_comments);

    for _ in 0..2 {
        let next_close = close_btn_pos(app.interaction.last_comment_callout_rects[0]);
        let _ = click_at(&mut app, &ctx, &mut frame, &mut fake_time, next_close);
    }
    assert!(app.interaction.last_comment_callout_rects.is_empty());
    assert!(
        !app.app.show_all_comments,
        "全部显示模式下逐个关闭最后一张浮签后，应自动复位全部显示开关"
    );
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(0, 0)));
    assert!(app.wb.sheet(0).threads.contains_key(&CellRef::new(1, 4)));
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(4, 0)));

    // 5) 受保护工作表（只读编辑禁写态）+ 合并单元格非锚点选中：右上角 × 仍可关闭显示且保留批注
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    assert!(app.is_edit_blocked());
    app.sel = (5, 1);
    app.sel_end = (5, 1);
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    let prot_items = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    assert_eq!(app.interaction.last_comment_callout_rects.len(), 1);
    assert!(prot_items.iter().any(|(t, _)| t.contains("合并格保护批注")));
    let prot_close = close_btn_pos(app.interaction.last_comment_callout_rects[0]);
    let after_prot = click_at(&mut app, &ctx, &mut frame, &mut fake_time, prot_close);
    assert!(
        app.interaction.last_comment_callout_rects.is_empty()
            && !after_prot.iter().any(|(t, _)| t.contains("合并格保护批注")),
        "受保护工作表中的合并格批注浮签也应能通过右上角 × 关闭显示"
    );
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(4, 0)));
    app.wb.sheet_mut(0).protection = None;

    // 6) 悬停触发且浮签拖到覆盖原格 E2：点击 × 后即使指针直接落回 E2 也不立即反弹，移开再悬停可复现
    app.app.auto_show_selected_comment = false;
    app.sel = (1, 4);
    app.sel_end = (1, 4);
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    let e2_cell_rect = app
        .interaction
        .last_sel_cell_rect
        .expect("应记录 E2 屏幕矩形");
    app.sel = (3, 4);
    app.sel_end = (3, 4);
    let _ = run_frame(&mut app, &ctx, &mut frame, &mut fake_time, vec![]);
    let _ = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        &mut fake_time,
        vec![egui::Event::PointerMoved(e2_cell_rect.center())],
    );
    let hover_items = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        &mut fake_time,
        vec![egui::Event::PointerMoved(e2_cell_rect.center())],
    );
    assert_eq!(app.interaction.last_comment_callout_rects.len(), 1);
    assert!(hover_items.iter().any(|(t, _)| t.contains("E2线程讨论")));
    let cur_card = app.interaction.last_comment_callout_rects[0];
    let cur_close = close_btn_pos(cur_card);
    // 将浮签偏移到右上角 × 正好压在 E2 格中心上方
    app.doc
        .comments
        .comment_card_offsets
        .insert((sid, CellRef::new(1, 4)), e2_cell_rect.center() - cur_close);
    let _ = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        &mut fake_time,
        vec![egui::Event::PointerMoved(e2_cell_rect.center())],
    );
    let shifted_close = close_btn_pos(app.interaction.last_comment_callout_rects[0]);
    assert!(
        e2_cell_rect.contains(shifted_close),
        "测试前提：偏移后的 × 应位于 E2 单元格内部: e2={e2_cell_rect:?}, close={shifted_close:?}"
    );
    let after_hover_close = click_at(&mut app, &ctx, &mut frame, &mut fake_time, shifted_close);
    assert!(
        app.interaction.last_comment_callout_rects.is_empty()
            && !after_hover_close.iter().any(|(t, _)| t.contains("E2线程讨论")),
        "悬停浮签点击 × 后即使指针落在原单元格上也不应立即反弹复现"
    );
    assert!(app.wb.sheet(0).threads.contains_key(&CellRef::new(1, 4)));

    // 指针移出 E2 再重新悬停 E2，浮签恢复正常弹出
    let away_pos = egui::pos2(e2_cell_rect.right() + 260.0, e2_cell_rect.bottom() + 180.0);
    let _ = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        &mut fake_time,
        vec![egui::Event::PointerMoved(away_pos)],
    );
    let _ = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        &mut fake_time,
        vec![egui::Event::PointerMoved(e2_cell_rect.center())],
    );
    let rehover = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        &mut fake_time,
        vec![egui::Event::PointerMoved(e2_cell_rect.center())],
    );
    assert!(
        rehover.iter().any(|(t, _)| t.contains("E2线程讨论")),
        "指针移离原格再重新悬停后，批注浮签应恢复悬停显示"
    );
    assert!(!app.wb.dirty);
    assert!(!app.undo.can_undo());
}

#[test]
fn comments_phase1_frozen_pane_callout_no_drift_and_no_bleed() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    {
        let sh = app.wb.sheet_mut(0);
        sh.freeze = Some((1, 1));
        sh.notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, text: "冻结标题批注".into(), author: "头".into() },
        );
        sh.notes.insert(
            CellRef::new(1, 1),
            Note { r: 1, c: 1, text: "正文滚动批注".into(), author: "身".into() },
        );
    }
    let sid = app.wb.sheet(0).identity;
    app.doc.comments.pinned_comments.insert((sid, CellRef::new(0, 0)));
    app.doc.comments.pinned_comments.insert((sid, CellRef::new(1, 1)));
    app.sel = (5, 5);
    app.sel_end = (5, 5);

    let run_once = |app: &mut SheetApp, ctx: &egui::Context, frame: &mut eframe::Frame| {
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1440.0, 900.0))),
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, frame),
        );
        let mut items = Vec::new();
        for cs in &out.shapes {
            collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut items);
        }
        items
    };

    // scroll=(0,0) 跑两帧（首帧建 Area 状态，次帧稳定布局）
    let _ = run_once(&mut app, &ctx, &mut frame);
    let items0 = run_once(&mut app, &ctx, &mut frame);
    let frozen_pos0 = items0
        .iter()
        .find(|(t, _)| t.contains("冻结标题批注"))
        .map(|(_, p)| *p)
        .expect("未滚动时冻结格 A1 批注浮签必须可见");
    assert!(
        items0.iter().any(|(t, _)| t.contains("正文滚动批注")),
        "未滚动时正文格 B2 批注浮签必须可见"
    );

    // 大幅向右下滚动：B2 被卷入冻结区下方不可见，A1 仍固定在冻结区左上角原位
    app.doc.view.scroll = egui::vec2(600.0, 600.0);
    let _ = run_once(&mut app, &ctx, &mut frame);
    let items1 = run_once(&mut app, &ctx, &mut frame);
    let frozen_pos1 = items1
        .iter()
        .find(|(t, _)| t.contains("冻结标题批注"))
        .map(|(_, p)| *p)
        .expect("大幅滚动后冻结格 A1 批注浮签仍必须保持可见");
    assert!(
        (frozen_pos1 - frozen_pos0).length() < 1.5,
        "冻结窗格末尾格 A1 的批注卡片在正文滚动后不得漂移: before={frozen_pos0:?}, after={frozen_pos1:?}"
    );
    assert!(
        !items1.iter().any(|(t, _)| t.contains("正文滚动批注")),
        "已滚入冻结窗格下方的正文格 B2 不得穿模继续显示浮签"
    );
}

#[test]
fn comments_phase2_sidebar_filter_reply_batch_ops_and_render() {
    use sheetcore::model::{Cell, CellRef, Value};
    use sheetcore::notes::Note;

    let _env = crate::test_env::TestEnv::new("comments_p2_sidebar");
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(500.0), formula: None });
        sh.notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, text: "A1往来差异".into(), author: "财务甲".into() },
        );
        sh.threads.insert(CellRef::new(2, 1), mk_test_thread(2, 1, "审计乙", "B3需补发票"));
    }

    // 通过 Ribbon 按钮打开批注管理侧边栏并渲染验证
    assert!(!app.ctl_state("CommentsPanel").checked);
    app.ribbon_action("CommentsPanel", &ctx);
    assert!(app.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::Comments));
    assert!(app.ctl_state("CommentsPanel").checked);

    let out = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1440.0, 900.0))),
            ..Default::default()
        },
        |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
    );
    let mut items = Vec::new();
    for cs in &out.shapes {
        collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut items);
    }
    let joined: String = items.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join("\n");
    assert!(
        joined.contains("批注管理") && joined.contains("2 条"),
        "侧边栏应显示批注标题与总数:\n{joined}"
    );
    assert!(joined.contains("A1往来差异") && joined.contains("B3需补发票"), "侧边栏应列出全部批注与线程:\n{joined}");

    // 行内快速回复（将传统批注平滑升级为线程）+ 单步撤销
    let cnt = app.reply_comment_cell(0, 0, 0, "已联系客户核对", Some("财务甲")).unwrap();
    assert_eq!(cnt, 2);
    assert!(app.wb.sheet(0).threads.contains_key(&CellRef::new(0, 0)));
    assert!(app.apply_undo(false));
    assert!(!app.wb.sheet(0).threads.contains_key(&CellRef::new(0, 0)));

    // 批量标记已解决 + 单步撤销
    let changed = app.batch_set_comments_resolved(&[(0, 0, 0), (0, 2, 1)], true);
    assert_eq!(changed, 2);
    assert!(app.wb.sheet(0).threads.get(&CellRef::new(0, 0)).unwrap().resolved);
    assert!(app.wb.sheet(0).threads.get(&CellRef::new(2, 1)).unwrap().resolved);
    assert!(app.apply_undo(false));
    assert!(!app.wb.sheet(0).threads.get(&CellRef::new(2, 1)).unwrap().resolved);

    // 批量删除 + 单步撤销
    let deleted = app.batch_delete_comments(&[(0, 0, 0), (0, 2, 1)], "批量删除批注");
    assert_eq!(deleted, 2);
    assert!(app.wb.sheet(0).notes.is_empty() && app.wb.sheet(0).threads.is_empty());
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).notes.len(), 1);
    assert_eq!(app.wb.sheet(0).threads.len(), 1);
}

#[test]
fn comments_phase2_find_and_replace_in_comments_with_undo() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, text: "旧口径金额待核对".into(), author: "张会计".into() },
        );
        sh.threads.insert(CellRef::new(1, 2), mk_test_thread(1, 2, "李经理", "按旧口径入账"));
    }

    app.find.in_comments = true;
    app.find.find = "旧口径".into();
    app.find.replace = "新口径".into();
    let hits = app.find_hits();
    assert_eq!(hits.len(), 2, "搜批注必须同时命中传统批注 A1 与线程批注 C2");

    // 单格替换 A1
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.replace_current();
    assert_eq!(
        app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
        Some("新口径金额待核对")
    );

    // 全部替换剩余的线程批注 C2，且可单步撤销
    app.replace_all();
    assert_eq!(
        app.wb.sheet(0).threads.get(&CellRef::new(1, 2)).unwrap().entries[0].text,
        "按新口径入账"
    );
    assert!(app.apply_undo(false));
    assert_eq!(
        app.wb.sheet(0).threads.get(&CellRef::new(1, 2)).unwrap().entries[0].text,
        "按旧口径入账"
    );
}

#[test]
fn comments_phase2_editor_timestamp_and_custom_phrases_persistence() {
    use sheetcore::model::CellRef;

    let _env = crate::test_env::TestEnv::new("comments_p2_phrases");
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    app.app.my_name = "王财务".into();

    // 自定义常用语持久化（完全隔离在 TestEnv 的 LOCALAPPDATA 内）
    assert!(app.comments_panel.add_custom_phrase("已附电子回单"));
    assert!(!app.comments_panel.add_custom_phrase("已附电子回单"), "重复短语应去重");
    let mut fresh = crate::comments_panel::CommentsPanelState::default();
    fresh.ensure_phrases_loaded();
    assert_eq!(fresh.custom_phrases, vec!["已附电子回单".to_string()]);
    assert!(fresh.remove_custom_phrase(0));
    let mut fresh2 = crate::comments_panel::CommentsPanelState::default();
    fresh2.ensure_phrases_loaded();
    assert!(fresh2.custom_phrases.is_empty());

    // 在 B2 打开批注编辑器，按 Ctrl+; 插入时间戳，再按 Ctrl+Enter 保存
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.open_note_editor(Some(&ctx));
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);

    let ctrl_mod = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::Semicolon,
            physical_key: Some(egui::Key::Semicolon),
            pressed: true,
            repeat: false,
            modifiers: ctrl_mod,
        }],
        ctrl_mod,
    );
    wps_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed: true,
            repeat: false,
            modifiers: ctrl_mod,
        }],
        ctrl_mod,
    );
    let saved = app.wb.sheet(0).notes.get(&CellRef::new(1, 1)).expect("应保存含时间戳的批注");
    assert!(
        saved.text.contains("王财务") && saved.text.starts_with('[') && saved.text.contains(':'),
        "Ctrl+; 必须插入含日期时间与用户名的时间戳前缀，实际：{:?}",
        saved.text
    );
}

#[test]
fn comments_phase2_export_comments_summary_sheet_with_hyperlinks_and_undo() {
    use sheetcore::model::{Cell, CellRef, Value};
    use sheetcore::notes::Note;

    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.add_sheet();
    assert_eq!(app.wb.sheets.len(), 2);
    {
        let s0 = app.wb.sheet_mut(0);
        s0.set(1, 1, Cell { value: Value::Number(888.0), formula: None });
        s0.notes.insert(
            CellRef::new(1, 1),
            Note { r: 1, c: 1, text: "表1应收核对".into(), author: "财务甲".into() },
        );
        let s1 = app.wb.sheet_mut(1);
        let mut tc = mk_test_thread(2, 2, "审计乙", "表2已确认结案");
        tc.resolved = true;
        s1.threads.insert(CellRef::new(2, 2), tc);
    }

    app.sheet_idx = 0;
    app.sel = (1, 1);
    app.ribbon_action("ExportCommentsSheet", &ctx);
    assert_eq!(app.wb.sheets.len(), 3, "应新增「批注汇总」工作表");
    assert_eq!(app.sheet_idx, 2);
    {
        let sum = app.wb.sheet(2);
        assert_eq!(sum.name, "批注汇总");
        assert_eq!(sum.freeze, Some((1, 0)));
        assert!(sum.filter.is_some());
        assert_eq!(sum.value(1, 2).display(), "B2");
        assert_eq!(sum.value(1, 3).display(), "888");
        assert_eq!(sum.value(1, 4).display(), "传统批注");
        assert_eq!(sum.value(1, 8).display(), "表1应收核对");
        assert_eq!(sum.hyperlinks.get(&(1, 2)).map(|h| h.location.as_str()), Some("Sheet1!B2"));

        assert_eq!(sum.value(2, 2).display(), "C3");
        assert_eq!(sum.value(2, 4).display(), "线程批注");
        assert_eq!(sum.value(2, 5).display(), "已解决");
        assert_eq!(sum.hyperlinks.get(&(2, 2)).map(|h| h.location.as_str()), Some("Sheet2!C3"));
    }

    // 单步撤销应移除新建的「批注汇总」工作表
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheets.len(), 2);
}

#[test]
fn comments_phase2_ai_agent_inspect_and_manage_comments_with_confirmation_and_undo() {
    use serde_json::json;
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.ai.bound_doc_uid = Some(app.doc_uid);
    app.ai.messages.push(crate::ai_agent::AiMessage {
        role: crate::ai_agent::AiRole::Assistant,
        content: String::new(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: Vec::new(),
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, text: "A1初始批注".into(), author: "张会计".into() },
        );
        sh.threads.insert(CellRef::new(1, 1), mk_test_thread(1, 1, "李经理", "B2待处理"));
    }

    // 1) AI 读取工具 inspect_comments（按状态筛选未解决）
    let inspect = crate::ai_agent::ToolCallSpec {
        name: "inspect_comments".into(),
        arguments: json!({"status": "open"}),
    };
    let crate::ai_agent::AiToolOutput::Ready(_, res) = app.execute_ai_tool(&inspect, &ctx) else {
        panic!("expected immediate inspect_comments result");
    };
    assert_eq!(res["ok"], json!(true));
    assert_eq!(res["total"], json!(2));

    // 2) AI 批量管理工具 manage_comments：同时新建 C3、回复 A1、标记 B2 已解决（原子撤销步）
    let manage = crate::ai_agent::ToolCallSpec {
        name: "manage_comments".into(),
        arguments: json!({
            "sheet": "Sheet1",
            "ops": [
                {"action": "set", "cell": "C3", "text": "AI自动复核标记", "author": "AI助手"},
                {"action": "reply", "cell": "A1", "text": "已核验凭证号 #2026-01", "author": "AI助手"},
                {"action": "resolve", "cell": "B2"}
            ]
        }),
    };
    assert!(
        app.stage_ai_confirmation(&mut manage.clone()).unwrap().is_some(),
        "同批新增、回复和解决批注也应先预览"
    );
    let crate::ai_agent::AiToolOutput::Ready(_, mres) = app.execute_ai_tool(&manage, &ctx) else {
        panic!("expected immediate manage_comments result");
    };
    assert_eq!(mres["ok"], json!(true));
    assert_eq!(mres["applied"], json!(3));
    assert_eq!(
        app.wb.sheet(0).notes.get(&CellRef::new(2, 2)).map(|n| n.text.as_str()),
        Some("AI自动复核标记")
    );
    assert_eq!(
        app.wb.sheet(0).threads.get(&CellRef::new(0, 0)).map(|t| t.entries.len()),
        Some(2)
    );
    assert!(app.wb.sheet(0).threads.get(&CellRef::new(1, 1)).unwrap().resolved);

    // 3) 一键「撤销上次 AI 操作」必须完整回滚整批 3 项批注改动
    app.undo_last_ai_change();
    assert!(app.wb.sheet(0).notes.get(&CellRef::new(2, 2)).is_none());
    assert!(app.wb.sheet(0).threads.get(&CellRef::new(0, 0)).is_none());
    assert!(!app.wb.sheet(0).threads.get(&CellRef::new(1, 1)).unwrap().resolved);

    // 4) 删除已有批注必须触发待确认提示
    let mut del_call = crate::ai_agent::ToolCallSpec {
        name: "manage_comments".into(),
        arguments: json!({
            "sheet": "Sheet1",
            "ops": [{"action": "delete", "cell": "A1"}]
        }),
    };
    let confirm = app.stage_ai_confirmation(&mut del_call).unwrap();
    assert!(
        confirm.as_deref().is_some_and(|s| s.contains("删除") && s.contains("A1")),
        "AI 删除已有批注必须请求用户确认: {confirm:?}"
    );
}

#[test]
fn comments_editor_window_width_stable_and_sidebar_close_no_tofu() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::{Note, ThreadEntry};

    let _env = crate::test_env::TestEnv::new("comments_ui_width_and_close");
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, text: "A1 传统批注".into(), author: "财务甲".into() },
        );
        let mut tc = mk_test_thread(
            20,
            11,
            "Administrator@设计部-AI",
            "34分批退火炉\newfrgwe\nrfegtew\n[2026-11-26 18:55 Administrator@设计部-AI]",
        );
        tc.entries.push(ThreadEntry {
            id: sheetcore::notes::new_ooxml_guid(),
            author: "Administrator@设计部-AI".into(),
            timestamp: "2026-11-26T10:55:54Z".into(),
            text: "2未归口".into(),
        });
        tc.resolved = true;
        sh.threads.insert(CellRef::new(20, 11), tc);
    }

    let run_frame = |app: &mut SheetApp, ctx: &egui::Context, frame: &mut eframe::Frame, events: Vec<egui::Event>| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1440.0, 900.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, frame),
        )
    };

    // 1) 打开 L21 线程批注编辑窗口，连续渲染 20 帧，宽度不得自行递增漂移
    app.sel = (20, 11);
    app.sel_end = (20, 11);
    app.open_note_editor(Some(&ctx));
    let window_salt = crate::note_editor_dialog::note_editor_window_id(0, 20, 11);
    let win_id = egui::Id::new(("dlgwin_id", window_salt)).with("area");
    let mut widths = Vec::new();
    for _ in 0..20 {
        let _ = run_frame(&mut app, &ctx, &mut frame, vec![]);
        let w = ctx
            .memory(|m| m.area_rect(win_id))
            .expect("批注窗口应有有效布局矩形")
            .width();
        widths.push(w);
    }
    let w_settled = widths[3];
    let w_last = *widths.last().unwrap();
    assert!(
        w_last <= 480.0,
        "批注编辑窗口不应无限变宽: widths={widths:?}"
    );
    assert!(
        (w_last - w_settled).abs() < 1.0,
        "批注编辑窗口稳定后多帧不得继续变长: w3={w_settled}, w_last={w_last}, widths={widths:?}"
    );

    // 2) 展开「自定义常用语」管理行，再连续渲染 20 帧，宽度仍不得自行递增
    app.comments_panel.phrases_manage_open = true;
    let mut mgr_widths = Vec::new();
    for _ in 0..20 {
        let _ = run_frame(&mut app, &ctx, &mut frame, vec![]);
        let w = ctx
            .memory(|m| m.area_rect(win_id))
            .expect("批注窗口应保持可见")
            .width();
        mgr_widths.push(w);
    }
    let mw_settled = mgr_widths[3];
    let mw_last = *mgr_widths.last().unwrap();
    assert!(
        mw_last <= 480.0 && (mw_last - mw_settled).abs() < 1.0,
        "展开自定义常用语后批注窗口仍不得自行变宽: mw3={mw_settled}, mw_last={mw_last}, mgr_widths={mgr_widths:?}"
    );

    // 3) 关闭批注窗口并打开右侧批注管理侧边栏：不得渲染缺字方框字符 ✕，且矢量关闭按钮可点击关闭
    app.dialogs.note.note_edit = None;
    app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::Comments);
    let _ = run_frame(&mut app, &ctx, &mut frame, vec![]);
    let out = run_frame(&mut app, &ctx, &mut frame, vec![]);
    let mut items = Vec::new();
    for cs in &out.shapes {
        collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut items);
    }
    assert!(
        !items.iter().any(|(t, _)| t.contains('✕')),
        "批注侧边栏不得使用易缺字呈方框的 ✕ 文本符号"
    );

    // 验证批注窗口导航箭头等字符在当前字体下是否存在缺字（与 U+FFFD 替换符对比）
    let tofu_uv = ctx.fonts(|f| {
        let g = f.layout_no_wrap("\u{FFFD}".into(), egui::FontId::proportional(11.0), Color32::BLACK);
        g.rows.first().and_then(|r| r.glyphs.first()).map(|gl| gl.uv_rect)
    });
    for ch in ['×', '◀', '▶'] {
        let ch_uv = ctx.fonts(|f| {
            let g = f.layout_no_wrap(ch.to_string(), egui::FontId::proportional(11.0), Color32::BLACK);
            g.rows.first().and_then(|r| r.glyphs.first()).map(|gl| gl.uv_rect)
        });
        assert_ne!(
            ch_uv, tofu_uv,
            "字符 {ch:?} (U+{:04X}) 在当前 UI 字体中缺失（会渲染成方框）",
            ch as u32
        );
    }

    // 定位标题「批注管理」同行最右侧的关闭按钮并点击验证可关闭面板
    let hdr_pos = items
        .iter()
        .find(|(t, _)| t == "批注管理")
        .map(|(_, p)| *p)
        .expect("侧边栏标题应可见");
    // 面板贴屏幕右侧（right margin=8，header inner_margin.x=12，24×24 按钮中心在 1440 - 8 - 12 - 12 = 1408）
    let close_pt = egui::pos2(1408.0, hdr_pos.y + 8.0);
    let _ = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        vec![
            egui::Event::PointerMoved(close_pt),
            egui::Event::PointerButton {
                pos: close_pt,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    let _ = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        vec![
            egui::Event::PointerMoved(close_pt),
            egui::Event::PointerButton {
                pos: close_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert!(
        !app.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::Comments),
        "点击批注侧边栏矢量关闭按钮应关闭面板"
    );
}

#[test]
fn long_comment_editor_scrolls_stays_in_viewport_and_supports_find_and_jump() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    let _env = crate::test_env::TestEnv::new("long_comment_editor_scroll");
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();

    let mut lines = Vec::new();
    for i in 1..=65 {
        if i == 5 {
            lines.push("2025.3.14从预收款挪$50000至K5048 (-$50000)".to_string());
        } else if i == 42 {
            lines.push("2025.6.17从预收款挪$75460至k5048 (-$75460)".to_string());
        } else if i == 65 {
            lines.push("2025.8.15晨辉OCBC收$284264 FINAL_TAIL_MARK".to_string());
        } else {
            lines.push(format!(
                "2025.{}.{:02}从预收款挪${}至YK{:03} (-${})",
                3 + (i % 6),
                1 + (i % 28),
                50000 + i * 100,
                900 + i,
                50000 + i * 100
            ));
        }
    }
    let long_text = lines.join("\n");
    assert_eq!(
        crate::comments_panel::find_comment_matches(&long_text, "K5048").len(),
        2,
        "批注内查找应对英文单号大小写无关且准确返回全部命中"
    );

    app.wb.sheet_mut(0).notes.insert(
        CellRef::new(10, 5),
        Note {
            r: 10,
            c: 5,
            text: long_text,
            author: "财务专员".into(),
        },
    );

    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
    let run_frame = |app: &mut SheetApp,
                     ctx: &egui::Context,
                     frame: &mut eframe::Frame,
                     events: Vec<egui::Event>,
                     modifiers: egui::Modifiers| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                modifiers,
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, frame),
        )
    };

    app.sel = (10, 5);
    app.sel_end = (10, 5);
    app.open_note_editor_at(Some(&ctx), Some(egui::pos2(540.0, 620.0)));
    let window_salt = crate::note_editor_dialog::note_editor_window_id(0, 10, 5);
    let win_id = egui::Id::new(("dlgwin_id", window_salt)).with("area");

    let mut widths = Vec::new();
    let mut last_out = None;
    for _ in 0..12 {
        let out = run_frame(&mut app, &ctx, &mut frame, vec![], egui::Modifiers::NONE);
        let rect = ctx
            .memory(|m| m.area_rect(win_id))
            .expect("超长批注编辑窗口必须存在有效布局矩形");
        assert!(
            rect.top() >= screen.top() && rect.bottom() <= screen.bottom(),
            "65 行超长批注编辑窗口不得超出上下视口边界: rect={rect:?}, screen={screen:?}"
        );
        assert!(
            rect.height() <= screen.height() - 16.0,
            "65 行超长批注编辑窗口高度必须受滚动区约束: h={}",
            rect.height()
        );
        widths.push(rect.width());
        last_out = Some(out);
    }
    let w_settled = widths[3];
    let w_last = *widths.last().unwrap();
    assert!(
        w_last <= 480.0 && (w_last - w_settled).abs() < 1.0,
        "超长批注编辑窗口宽度应保持稳定不漂移: w3={w_settled}, w_last={w_last}"
    );

    let mut items = Vec::new();
    for cs in &last_out.unwrap().shapes {
        collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut items);
    }
    assert!(
        items.iter().any(|(t, _)| t.contains("共 65 行")),
        "超长批注编辑窗口应展示行数统计"
    );
    let ok_pos = items
        .iter()
        .find(|(t, _)| t == "确定")
        .map(|(_, p)| *p)
        .expect("底部「确定」按钮必须可见");
    assert!(
        ok_pos.y > 0.0 && ok_pos.y < screen.bottom(),
        "底部「确定」按钮不得被超长批注顶出屏幕底部: ok_pos={ok_pos:?}"
    );

    // 验证「底部」与「顶部」快捷滚动指令确实驱动批注正文 ScrollArea 偏移
    let find_galley_row_y = |shapes: &[egui::epaint::ClippedShape], needle: &str, last_row: bool| -> Option<(f32, f32)> {
        fn walk(sh: &egui::epaint::Shape, needle: &str, last_row: bool) -> Option<(f32, f32)> {
            match sh {
                egui::epaint::Shape::Text(t) if t.galley.text().contains(needle) => {
                    let row = if last_row {
                        t.galley.rows.last()?
                    } else {
                        t.galley.rows.first()?
                    };
                    Some((t.pos.y, t.pos.y + row.min_y()))
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle, last_row)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| walk(&cs.shape, needle, last_row))
    };

    app.dialogs.note.note_editor_ui.scroll_cmd = Some(crate::comments_panel::NoteScrollCmd::Bottom);
    let _ = run_frame(&mut app, &ctx, &mut frame, vec![], egui::Modifiers::NONE);
    let out_bot = run_frame(&mut app, &ctx, &mut frame, vec![], egui::Modifiers::NONE);
    let (bot_galley_top, tail_row_y) = find_galley_row_y(&out_bot.shapes, "FINAL_TAIL_MARK", true)
        .expect("滚到底部后应渲染末尾行文本");
    let win_rect = ctx.memory(|m| m.area_rect(win_id)).unwrap();
    assert!(
        tail_row_y >= win_rect.top() && tail_row_y <= win_rect.bottom(),
        "滚到底部后末尾行应位于编辑窗可视区域内: tail_row_y={tail_row_y}, bot_galley_top={bot_galley_top}, win_rect={win_rect:?}"
    );

    app.dialogs.note.note_editor_ui.scroll_cmd = Some(crate::comments_panel::NoteScrollCmd::Top);
    let _ = run_frame(&mut app, &ctx, &mut frame, vec![], egui::Modifiers::NONE);
    let out_top = run_frame(&mut app, &ctx, &mut frame, vec![], egui::Modifiers::NONE);
    let (top_galley_top, head_row_y) = find_galley_row_y(&out_top.shapes, "YK901", false)
        .expect("回顶后首行文本应可见");
    assert!(
        head_row_y >= win_rect.top() && head_row_y <= win_rect.bottom(),
        "回顶后首行应位于编辑窗可视区域内: head_row_y={head_row_y}, win_rect={win_rect:?}"
    );
    assert!(
        bot_galley_top + 100.0 < top_galley_top,
        "滚动到底部与回顶应真实驱动正文 ScrollArea 纵向偏移: bot_top={bot_galley_top}, top_top={top_galley_top}"
    );

    // 验证大窗切换仍严格约束在视口内
    app.dialogs.note.note_editor_ui.expanded = true;
    let _ = run_frame(&mut app, &ctx, &mut frame, vec![], egui::Modifiers::NONE);
    let _ = run_frame(&mut app, &ctx, &mut frame, vec![], egui::Modifiers::NONE);
    let exp_rect = ctx.memory(|m| m.area_rect(win_id)).unwrap();
    assert!(
        exp_rect.top() >= screen.top()
            && exp_rect.bottom() <= screen.bottom()
            && exp_rect.left() >= screen.left()
            && exp_rect.right() <= screen.right(),
        "切换大窗后仍必须完全留在视口内: exp_rect={exp_rect:?}"
    );

    // 验证 Ctrl+F 打开批注内查找，首按 Esc 仅关闭查找条，再按 Esc 才关闭批注窗口
    let ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let _ = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        vec![egui::Event::Key {
            key: egui::Key::F,
            physical_key: Some(egui::Key::F),
            pressed: true,
            repeat: false,
            modifiers: ctrl,
        }],
        ctrl,
    );
    assert!(app.dialogs.note.note_editor_ui.find_open, "Ctrl+F 应打开批注内查找条");
    app.dialogs.note.note_editor_ui.find_query = "K5048".into();
    let out_find = run_frame(&mut app, &ctx, &mut frame, vec![], egui::Modifiers::NONE);
    let mut find_items = Vec::new();
    for cs in &out_find.shapes {
        collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut find_items);
    }
    assert!(
        find_items.iter().any(|(t, _)| t == "1/2"),
        "批注内查找「K5048」应显示 1/2 匹配计数"
    );

    let esc_ev = vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: Some(egui::Key::Escape),
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    let _ = run_frame(&mut app, &ctx, &mut frame, esc_ev.clone(), egui::Modifiers::NONE);
    assert!(!app.dialogs.note.note_editor_ui.find_open, "首次 Esc 应先收起查找条");
    assert!(app.dialogs.note.note_edit.is_some(), "首次 Esc 关闭查找条时不得关闭整个批注窗口");
    let _ = run_frame(&mut app, &ctx, &mut frame, esc_ev, egui::Modifiers::NONE);
    assert!(app.dialogs.note.note_edit.is_none(), "查找条关闭后再按 Esc 应取消并关闭批注窗口");
}

#[test]
fn long_comment_callout_card_scrolls_isolates_wheel_and_sidebar_collapses() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    let _env = crate::test_env::TestEnv::new("long_comment_callout_and_sidebar");
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();

    let long_text: String = (1..=60)
        .map(|i| format!("2025.07.{:02} 客户预收款台账明细行 #{i:02} 金额 $50,000", 1 + (i % 28)))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(crate::comments_panel::comment_needs_collapse(&long_text));
    let preview = crate::comments_panel::collapsed_comment_preview(&long_text);
    assert!(preview.ends_with('…') && preview.lines().count() <= 6);

    app.wb.sheet_mut(0).notes.insert(
        CellRef::new(3, 2),
        Note {
            r: 3,
            c: 2,
            text: long_text,
            author: "出纳".into(),
        },
    );
    app.sel = (3, 2);
    app.sel_end = (3, 2);
    app.app.auto_show_selected_comment = true;

    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
    let run_frame = |app: &mut SheetApp,
                     ctx: &egui::Context,
                     frame: &mut eframe::Frame,
                     events: Vec<egui::Event>| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, frame),
        )
    };

    // 跑 2 帧完成浮签布局与矩形记录
    let _ = run_frame(&mut app, &ctx, &mut frame, vec![]);
    let out = run_frame(&mut app, &ctx, &mut frame, vec![]);
    assert_eq!(app.interaction.last_comment_callout_rects.len(), 1, "应记录 1 张当前可见批注浮签矩形");
    let card_rect = app.interaction.last_comment_callout_rects[0];
    assert!(
        card_rect.top() >= screen.top()
            && card_rect.bottom() <= screen.bottom()
            && card_rect.height() < 520.0,
        "超长批注浮签卡片高度必须受视口滚动上限约束: card_rect={card_rect:?}"
    );
    let mut items = Vec::new();
    for cs in &out.shapes {
        collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut items);
    }
    assert!(
        items.iter().any(|(t, _)| t.contains("共 60 行 · 滚轮翻阅")),
        "超长批注浮签底栏应显示行数与滚轮提示"
    );

    // 鼠标停在浮签正文中心滚轮向下：必须拦截滚轮不穿透滚表（app.scroll.y 保持 0）
    let card_center = card_rect.center();
    let _ = run_frame(
        &mut app,
        &ctx,
        &mut frame,
        vec![
            egui::Event::PointerMoved(card_center),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -180.0),
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert!(
        app.doc.view.scroll.y.abs() < 0.01,
        "在超长批注浮签上滚动滚轮不得穿透滚动底层工作表: scroll={:?}",
        app.doc.view.scroll
    );

    // 验证侧边栏中 60 行超长批注默认折叠，展开后切换为收起提示
    app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::Comments);
    let _ = run_frame(&mut app, &ctx, &mut frame, vec![]);
    let out_sb1 = run_frame(&mut app, &ctx, &mut frame, vec![]);
    let mut sb1_items = Vec::new();
    for cs in &out_sb1.shapes {
        collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut sb1_items);
    }
    assert!(
        sb1_items.iter().any(|(t, _)| t.contains("展开全文（共 60 行）")),
        "侧边栏超长批注默认应折叠并展示「展开全文（共 60 行）」"
    );
    app.comments_panel.expanded_cards.insert((0, 3, 2));
    let out_sb2 = run_frame(&mut app, &ctx, &mut frame, vec![]);
    let mut sb2_items = Vec::new();
    for cs in &out_sb2.shapes {
        collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut sb2_items);
    }
    assert!(
        sb2_items.iter().any(|(t, _)| t.contains("收起（共 60 行）")),
        "侧边栏展开超长批注后应显示「收起（共 60 行）」"
    );
}

#[test]
fn shell_geometry_and_focus_anchors_align_across_themes_and_sizes() {
    fn collect_rects(shapes: &[egui::epaint::Shape], out: &mut Vec<egui::epaint::RectShape>) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Rect(r) => out.push(r.clone()),
                egui::epaint::Shape::Vec(v) => collect_rects(v, out),
                _ => {}
            }
        }
    }

    let _env = crate::test_env::TestEnv::new("shell-geometry-186");
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut host = eframe::Frame::_new_kittest();

    for theme in theme::AppTheme::ALL {
        app.app.prefs.theme = theme as u8;
        app.app.theme_applied = None;
        for (w, h) in [(760.0, 420.0), (1440.0, 900.0), (1920.0, 1080.0)] {
            let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(w, h));
            let mut render = |app: &mut SheetApp| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| eframe::App::update(app, ctx, &mut host),
                )
            };
            let _ = render(&mut app);
            let out = render(&mut app);
            let pal = theme::palette();
            let mut rects = Vec::new();
            for cs in &out.shapes {
                collect_rects(std::slice::from_ref(&cs.shape), &mut rects);
            }

            // Grid canvas must be edge-to-edge full-width (no 8px left/right gutter).
            assert!(
                app.interaction.last_pane.x.abs() <= 1.0,
                "grid should align flush with left edge at {w}x{h} ({theme:?}), got last_pane={:?}",
                app.interaction.last_pane
            );
            assert!(
                (app.interaction.last_view.x + SB - w).abs() <= 2.0,
                "grid + vertical scrollbar should span full viewport width {w} ({theme:?}), got last_view={:?}",
                app.interaction.last_view
            );
            // Floating Ribbon body card uses 8px side margins and 8px radius.
            let expected_body_h = if h <= 640.0 { 104.0 } else { ui_kit::RIBBON_BODY_H };
            assert!(
                rects.iter().any(|r| {
                    (r.rect.left() - 8.0).abs() <= 1.0
                        && (r.rect.right() - (w - 8.0)).abs() <= 1.0
                        && (r.rect.height() - expected_body_h).abs() <= 2.0
                        && r.fill == pal.ribbon_bg
                }),
                "ribbon body floating card missing at {w}x{h} ({theme:?})"
            );
            // Active Ribbon tab and active Sheet tab use clean neutral selected pills with NO green accent bars.
            let (selected_fill, _) = ui_kit::active_tab_colors(pal);
            let selected_tabs = rects
                .iter()
                .filter(|r| r.fill == selected_fill && r.rect.height() >= 18.0 && r.rect.height() <= 32.0)
                .count();
            assert!(
                selected_tabs >= 2,
                "expected active Ribbon tab + active Sheet tab selected surfaces at {w}x{h} ({theme:?}), got {selected_tabs}"
            );
            let accent_bars = rects
                .iter()
                .filter(|r| {
                    r.fill == pal.accent && r.rect.width() >= 14.0 && r.rect.height() <= 2.5
                })
                .count();
            let expected_bars = if theme == theme::AppTheme::HighContrast { 0 } else { 2 };
            assert_eq!(
                accent_bars, expected_bars,
                "expected {expected_bars} accent indicator bars (active Ribbon tab + active Sheet tab) at {w}x{h} ({theme:?}), got {accent_bars}"
            );
        }
    }
}

#[test]
fn wps_ctrl_e_edit_commit_formatted_dates_numeric_and_refinement() {
    let _env = crate::test_env::TestEnv::new("wps-ctrl-e-full");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    }) as u16;
    let bold_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    }) as u16;
    {
        let sh = app.wb.sheet_mut(0);
        // 第 0 行加粗表头（B1 为空，Ctrl+E 不得污染 B1）
        sh.set(0, 0, Cell { value: Value::Text("日期".into()), formula: None });
        sh.set_style(0, 0, bold_sid);
        // 45731 = 2025-03-15, 45767 = 2025-04-20, 45798 = 2025-05-21
        sh.set(1, 0, Cell { value: Value::Number(45731.0), formula: None });
        sh.set_style(1, 0, date_sid);
        sh.set(2, 0, Cell { value: Value::Number(45767.0), formula: None });
        sh.set_style(2, 0, date_sid);
        sh.set(3, 0, Cell { value: Value::Number(45798.0), formula: None });
        sh.set_style(3, 0, date_sid);
    }

    // 1) 在编辑态未按回车直接按 Ctrl+E：应先提交当前格再自动填充整列，且不覆盖空白表头 B1
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.begin_edit(Some("2025年03月".into()));
    let ctrl_e = egui::Event::Key {
        key: egui::Key::E,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    };
    wps_frame(&mut app, &ctx, vec![ctrl_e.clone()], egui::Modifiers::COMMAND);
    assert!(app.editing.is_none(), "Ctrl+E 应自动提交当前编辑");
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty, "空白表头格 B1 不得被误填");
    let disp = |app: &SheetApp, r: u32, c: u32| {
        let sh = app.wb.sheet(0);
        sheetcore::style::format_cell_value_display(
            &sh.value(r, c),
            sh.style_of(r, c),
            &app.wb.styles,
            app.wb.date_system,
        )
    };
    assert_eq!(disp(&app, 1, 1), "2025年3月");
    assert_eq!(disp(&app, 2, 1), "2025年4月");
    assert_eq!(disp(&app, 3, 1), "2025年5月");
    assert!(matches!(app.wb.sheet(0).value(2, 1), Value::Number(_)), "日期示例填充结果应保留日期数值类型");
    assert!(app.dialogs.data.ff_dlg.is_none(), "快捷键 Ctrl+E 不应弹出手工填列窗口");

    // 2) 数值提取保持 Value::Number，可被 SUM 直接汇总
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 4, Cell { value: Value::Text("商品A金额125.50元".into()), formula: None });
        sh.set(1, 4, Cell { value: Value::Text("商品B金额9.8元".into()), formula: None });
        sh.set(2, 4, Cell { value: Value::Text("商品C金额40元".into()), formula: None });
        sh.set(0, 5, Cell { value: Value::Number(125.5), formula: None });
    }
    app.sel = (1, 5);
    app.sel_end = (1, 5);
    app.flash_fill_from_shortcut();
    assert_eq!(app.wb.sheet(0).value(1, 5), Value::Number(9.8));
    assert_eq!(app.wb.sheet(0).value(2, 5), Value::Number(40.0));

    // 3) 二次修正迭代：先单示例填错，再改其中一格重按 Ctrl+E，应结合多示例刷新其余已填格且一步撤销
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(10, 0, Cell { value: Value::Text("张三-研发".into()), formula: None });
        sh.set(11, 0, Cell { value: Value::Text("李四-华东-销售".into()), formula: None });
        sh.set(12, 0, Cell { value: Value::Text("王五-华北-财务".into()), formula: None });
        sh.set(10, 1, Cell { value: Value::Text("研发".into()), formula: None });
    }
    app.sel = (11, 1);
    app.sel_end = (11, 1);
    app.flash_fill_from_shortcut();
    assert_eq!(app.wb.sheet(0).value(12, 1), Value::text("财务"));
    // 真实的第二个示例要求保留地区，不能手工伪造上次填充记录。
    app.wb.sheet_mut(0).set(11, 1, Cell { value: Value::text("华东-销售"), formula: None });
    app.sel = (11, 1);
    app.sel_end = (11, 1);
    app.flash_fill_from_shortcut();
    assert_eq!(app.wb.sheet(0).value(12, 1), Value::text("华北-财务"), "{}", app.status);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(12, 1), Value::text("财务"));
    assert_eq!(app.wb.sheet(0).value(11, 1), Value::text("华东-销售"));

    // 4) 无示例按快捷键 Ctrl+E：给出明确状态提示，不弹手工对话框打断输入
    app.sel = (30, 8);
    app.sel_end = (30, 8);
    app.flash_fill_from_shortcut();
    assert!(app.dialogs.data.ff_dlg.is_none());
    assert!(!app.status.is_empty());
}

#[test]
fn find_replace_goto_tabs_share_one_window_and_keep_the_search() {
    let _env = crate::test_env::TestEnv::new("find-replace-goto-tabs");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.ribbon_action("ReplaceOpen", &ctx);
    app.find.find = "货款".into();
    app.find.replace = "应收货款".into();
    let frame = |app: &mut SheetApp, events| ctx.run(egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1100.0, 900.0))),
        events, ..Default::default()
    }, |ctx| app.find_dialog(ctx));
    let click_tab = |app: &mut SheetApp, name: &str| {
        let _ = frame(app, vec![]);
        let out = frame(app, vec![]);
        let pos = out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.job.text == name
                && s.clip_rect.contains(t.visual_bounding_rect().center()) =>
                Some(t.visual_bounding_rect().center()),
            _ => None,
        }).expect("visible dialog tab");
        for pressed in [true, false] {
            let _ = frame(app, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            }]);
        }
    };
    click_tab(&mut app, "定位");
    assert!(app.dialogs.cell_sheet.goto_dlg.is_some());
    click_tab(&mut app, "查找");
    assert!(app.dialogs.cell_sheet.goto_dlg.is_none());
    assert!(app.find.open && app.find.tab == 0);
    click_tab(&mut app, "替换");
    assert_eq!(app.find.tab, 1);
    assert_eq!(app.find.find, "货款");
    assert_eq!(app.find.replace, "应收货款");

    app.ribbon_action("GotoSpecialOpen", &ctx);
    assert_eq!(app.dialogs.cell_sheet.goto_dlg.as_ref().unwrap().tab, 1);
    click_tab(&mut app, "替换");
    assert!(app.find.open && app.find.tab == 1);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_none());

    let shortcut = |key| egui::Event::Key {
        key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::COMMAND,
    };
    let _ = frame(&mut app, vec![]);
    let _ = frame(&mut app, vec![shortcut(Key::G)]);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_some());
    let _ = frame(&mut app, vec![]);
    let _ = frame(&mut app, vec![shortcut(Key::F)]);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_none());
    assert!(app.find.open && app.find.tab == 0);
}

fn goto_selected_cells(app: &SheetApp) -> Vec<(u32, u32)> {
    let mut cells: Vec<(u32, u32)> = app
        .sel_rects()
        .into_iter()
        .flat_map(|(r1, c1, r2, c2)| (r1..=r2).flat_map(move |r| (c1..=c2).map(move |c| (r, c))))
        .collect();
    cells.sort_unstable();
    cells
}

fn goto_dialog_frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
    ctx.run(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1100.0, 900.0))),
            events,
            ..Default::default()
        },
        |ctx| app.find_dialog(ctx),
    )
}

/// Click (or double-click) the visible dialog text `name`, as a real pointer would.
fn goto_dialog_click(app: &mut SheetApp, ctx: &egui::Context, name: &str, double: bool) {
    // ~1 s of idle frames (egui counts a triple click within 2 × 0.3 s) so earlier
    // clicks never chain into this one.
    for _ in 0..60 {
        let _ = goto_dialog_frame(app, ctx, vec![]);
    }
    let out = goto_dialog_frame(app, ctx, vec![]);
    let pos = out
        .shapes
        .iter()
        .find_map(|s| match &s.shape {
            egui::Shape::Text(t)
                if t.galley.job.text == name && s.clip_rect.contains(t.visual_bounding_rect().center()) =>
            {
                Some(t.visual_bounding_rect().center())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("visible dialog text {name:?}"));
    for _ in 0..if double { 2 } else { 1 } {
        for pressed in [true, false] {
            let _ = goto_dialog_frame(
                app,
                ctx,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
    }
}

fn goto_run_keys(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
    let mut input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0))),
        ..Default::default()
    };
    input.events = events;
    let _ = ctx.run(input, |ctx| app.handle_keys(ctx));
}

fn goto_key(key: Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

fn goto_data_sheet(app: &mut SheetApp) {
    let sh = app.wb.sheet_mut(0);
    let cell = |value, formula: Option<&str>| sheetcore::model::Cell { value, formula: formula.map(Into::into) };
    sh.set(0, 0, cell(Value::Number(1.0), None));
    sh.set(1, 0, cell(Value::Text("甲".into()), None));
    sh.set(2, 0, cell(Value::Bool(true), None));
    sh.set(3, 0, cell(Value::Number(2.0), Some("=A1*2")));
    sh.set(4, 0, cell(Value::Text("甲乙".into()), Some("=A2&\"乙\"")));
    app.sel = (6, 2);
    app.sel_end = (6, 2);
}

#[test]
fn goto_data_combines_constants_and_formulas_with_type_filters() {
    use crate::wps_menus::{SpecialOptions, SpecialTarget};
    let _env = crate::test_env::TestEnv::new("goto-data-filters");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    goto_data_sheet(&mut app);
    let mut pick = |constants, formulas, numbers, text| {
        app.sel = (6, 2);
        app.sel_end = (6, 2);
        app.doc.view.extra_sel.clear();
        app.select_special_with_options(
            SpecialTarget::Data,
            SpecialOptions { constants, formulas, numbers, text, ..SpecialOptions::default() },
        );
        (goto_selected_cells(&app), app.status.clone())
    };
    let all: Vec<(u32, u32)> = (0..5).map(|r| (r, 0)).collect();
    assert_eq!(pick(true, true, true, true).0, all, "常量与公式同时勾选应一次选中两类");
    assert_eq!(pick(true, true, true, false).0, vec![(0, 0), (2, 0), (3, 0)], "去掉文本后只剩数字与逻辑值");
    assert_eq!(pick(false, true, false, true).0, vec![(4, 0)], "仅公式 + 仅文本");
    assert_eq!(pick(true, false, true, true).0, vec![(0, 0), (1, 0), (2, 0)], "仅常量");

    let (cells, status) = pick(false, false, true, true);
    assert_eq!(cells, vec![(6, 2)], "两类都不勾选时不得改动选区");
    assert!(status.contains("常量") && status.contains("公式"), "{status}");
    app.select_special_with_options(
        SpecialTarget::Data,
        SpecialOptions { numbers: false, text: false, bools: false, errors: false, ..SpecialOptions::default() },
    );
    assert_eq!(goto_selected_cells(&app), vec![(6, 2)], "类型全不勾选时不得改动选区");
    assert!(app.status.contains("子类型"), "{}", app.status);

    // The ribbon's single-category commands keep their old meaning.
    app.select_special(SpecialTarget::Formulas);
    assert_eq!(goto_selected_cells(&app), vec![(3, 0), (4, 0)]);
    app.sel = (6, 2);
    app.sel_end = (6, 2);
    app.doc.view.extra_sel.clear();
    app.select_special(SpecialTarget::Constants);
    assert_eq!(goto_selected_cells(&app), vec![(0, 0), (1, 0), (2, 0)]);
}

#[test]
fn goto_dialog_data_row_picks_constants_and_formulas_together() {
    let _env = crate::test_env::TestEnv::new("goto-dialog-data-row");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    goto_data_sheet(&mut app);

    app.ribbon_action("GotoSpecialOpen", &ctx);
    goto_dialog_click(&mut app, &ctx, "数据（常量 / 公式）", false);
    let st = app.dialogs.cell_sheet.goto_dlg.as_ref().expect("go-to dialog stays open");
    assert_eq!(st.picked, vec![crate::wps_menus::SpecialTarget::Data], "打开时的默认项被第一次勾选替换");
    assert!(st.data_constants && st.data_formulas, "默认常量与公式都勾选");
    // Both category boxes and the type boxes are shown for the Data row.
    goto_dialog_click(&mut app, &ctx, "文本", false);
    assert!(!app.dialogs.cell_sheet.goto_dlg.as_ref().unwrap().sub_text);
    goto_dialog_click(&mut app, &ctx, "数据（常量 / 公式）", true);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_none(), "双击直接定位并关闭");
    assert_eq!(goto_selected_cells(&app), vec![(0, 0), (2, 0), (3, 0)]);

    // From a single cell the search covers the used range again.
    app.sel = (6, 2);
    app.sel_end = (6, 2);
    app.doc.view.extra_sel.clear();
    app.ribbon_action("GotoSpecialOpen", &ctx);
    goto_dialog_click(&mut app, &ctx, "数据（常量 / 公式）", false);
    goto_dialog_click(&mut app, &ctx, "常量", false);
    let st = app.dialogs.cell_sheet.goto_dlg.as_ref().unwrap();
    assert!(!st.data_constants && st.data_formulas);
    let _ = goto_dialog_frame(&mut app, &ctx, vec![goto_key(Key::Enter)]);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_none());
    assert_eq!(goto_selected_cells(&app), vec![(3, 0), (4, 0)], "只勾公式时只选公式");
}

const GOTO_PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60, 0x00, 0x00, 0x00,
    0x02, 0x00, 0x01, 0xE2, 0x21, 0xBC, 0x33, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn goto_reset_sel(app: &mut SheetApp) {
    app.sel = (6, 2);
    app.sel_end = (6, 2);
    app.doc.view.extra_sel.clear();
    app.doc.view.bump_extra_sel_rev();
}

/// `goto_data_sheet` plus error values and comments that overlap other conditions:
/// B1 is an error constant (also a Data hit), C3 is a blank cell with a comment.
fn goto_conditions_sheet(app: &mut SheetApp) {
    use sheetcore::formula::ErrKind;
    goto_data_sheet(app);
    let sh = app.wb.sheet_mut(0);
    let cell = |value, formula: Option<&str>| sheetcore::model::Cell { value, formula: formula.map(Into::into) };
    sh.set(0, 1, cell(Value::Error(ErrKind::Na), None));
    sh.set(1, 1, cell(Value::Error(ErrKind::Div0), Some("=1/0")));
    sh.set(0, 2, cell(Value::Number(9.0), None));
    for (r, c) in [(2u32, 2u32), (0, 0)] {
        sh.notes.insert(
            sheetcore::model::CellRef::new(r, c),
            sheetcore::notes::Note { r, c, text: "备注".into(), author: "测试".into() },
        );
    }
}

fn goto_single_cells(app: &mut SheetApp, t: crate::wps_menus::SpecialTarget) -> Vec<(u32, u32)> {
    goto_reset_sel(app);
    app.select_special_with_options(t, crate::wps_menus::SpecialOptions::default());
    let cells = goto_selected_cells(app);
    goto_reset_sel(app);
    cells
}

#[test]
fn goto_multi_conditions_select_the_union_once_without_double_counting() {
    use crate::wps_menus::{SpecialOptions, SpecialTarget as T};
    let _env = crate::test_env::TestEnv::new("goto-multi-union");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    goto_conditions_sheet(&mut app);

    for combo in [
        vec![T::Blanks, T::Errors, T::Comments],
        vec![T::Data, T::Errors],
        vec![T::Blanks, T::Comments],
        vec![T::Data, T::Blanks, T::Errors, T::Comments],
    ] {
        let mut expected: Vec<(u32, u32)> = combo.iter().flat_map(|&t| goto_single_cells(&mut app, t)).collect();
        expected.sort_unstable();
        expected.dedup();
        app.doc.analysis.goto_history.clear();
        let origin = app.wb.sheet(app.sheet_idx).identity;
        app.select_special_many(&combo, SpecialOptions::default());
        let cells = goto_selected_cells(&app);
        assert_eq!(cells, expected, "{combo:?} 应选中各条件结果的并集");
        let mut unique = cells.clone();
        unique.dedup();
        assert_eq!(unique.len(), cells.len(), "{combo:?} 的选区矩形不得重叠");
        assert_eq!(app.doc.analysis.goto_history, vec![(origin, 6, 2)], "多条件定位只在原表记一次返回位置");
        assert!(app.status.contains(&format!("已选中 {} 个单元格", expected.len())), "{}", app.status);
        for t in &combo {
            assert!(app.status.contains(t.label()), "状态栏列出每个条件的命中数: {}", app.status);
        }
        goto_reset_sel(&mut app);
    }
    // Data and Errors both hit the B1 error constant; it is counted once.
    let errors = goto_single_cells(&mut app, T::Errors);
    let data = goto_single_cells(&mut app, T::Data);
    assert!(errors.contains(&(0, 1)) && data.contains(&(0, 1)));

    // A single condition keeps the single-condition path and message; duplicates collapse.
    app.select_special_many(&[T::Errors, T::Errors], SpecialOptions::default());
    assert_eq!(goto_selected_cells(&app), errors);
    assert!(app.status.contains("个「错误值」单元格"), "{}", app.status);

    // Every rejection leaves the selection and the return stack untouched.
    let rejections: [(Vec<T>, SpecialOptions, &str); 4] = [
        (
            vec![T::Data, T::Errors],
            SpecialOptions { constants: false, formulas: false, ..SpecialOptions::default() },
            "常量",
        ),
        (vec![T::Errors, T::CurrentRegion], SpecialOptions::default(), "只能单独定位"),
        (vec![T::CondFormats, T::DataValidation], SpecialOptions::default(), "未找到任何「条件格式」「数据验证」单元格"),
        (vec![], SpecialOptions::default(), "至少选择一个"),
    ];
    for (combo, opts, msg) in rejections {
        goto_reset_sel(&mut app);
        app.doc.analysis.goto_history.clear();
        app.select_special_many(&combo, opts);
        assert_eq!(goto_selected_cells(&app), vec![(6, 2)], "{combo:?} 失败时不得改动选区");
        assert!(app.doc.analysis.goto_history.is_empty(), "{combo:?} 失败时不得写入返回栈");
        assert!(app.status.contains(msg), "{combo:?}: {}", app.status);
    }
}

#[test]
fn goto_dialog_ticks_several_conditions_and_keeps_data_options_visible() {
    use crate::wps_menus::SpecialTarget as T;
    let _env = crate::test_env::TestEnv::new("goto-dialog-multi");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    goto_conditions_sheet(&mut app);
    let errors = goto_single_cells(&mut app, T::Errors);
    let comments = goto_single_cells(&mut app, T::Comments);
    let mut union: Vec<(u32, u32)> = errors.iter().chain(&comments).copied().collect();
    union.sort_unstable();
    union.dedup();
    let picked = |app: &SheetApp| app.dialogs.cell_sheet.goto_dlg.as_ref().expect("dialog open").picked.clone();

    app.ribbon_action("GotoSpecialOpen", &ctx);
    assert_eq!(picked(&app), vec![T::Blanks]);
    goto_dialog_click(&mut app, &ctx, "错误值", false);
    assert_eq!(picked(&app), vec![T::Errors], "打开时的默认项被第一次勾选替换，不叠加");
    goto_dialog_click(&mut app, &ctx, "批注", false);
    assert_eq!(picked(&app), vec![T::Errors, T::Comments]);
    // The Data options stay on screen while 数据 is unticked; touching one ticks 数据.
    goto_dialog_click(&mut app, &ctx, "文本", false);
    let st = app.dialogs.cell_sheet.goto_dlg.as_ref().unwrap();
    assert!(!st.sub_text);
    assert_eq!(st.picked, vec![T::Data, T::Errors, T::Comments]);
    goto_dialog_click(&mut app, &ctx, "数据（常量 / 公式）", false);
    assert_eq!(picked(&app), vec![T::Errors, T::Comments], "再点一次取消勾选");
    // A stand-alone condition replaces the ticks, and ticking again starts from scratch.
    goto_dialog_click(&mut app, &ctx, "当前区域", false);
    assert_eq!(picked(&app), vec![T::CurrentRegion]);
    goto_dialog_click(&mut app, &ctx, "错误值", false);
    goto_dialog_click(&mut app, &ctx, "批注", false);
    assert_eq!(picked(&app), vec![T::Errors, T::Comments]);
    let _ = goto_dialog_frame(&mut app, &ctx, vec![goto_key(Key::Enter)]);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_none(), "回车定位后关闭");
    assert_eq!(goto_selected_cells(&app), union, "回车选中勾选条件的并集");
    assert!(app.status.contains("错误值") && app.status.contains("批注"), "{}", app.status);

    // Double-click still runs just that one condition, even with several ticked.
    goto_reset_sel(&mut app);
    app.ribbon_action("GotoSpecialOpen", &ctx);
    goto_dialog_click(&mut app, &ctx, "错误值", false);
    goto_dialog_click(&mut app, &ctx, "批注", false);
    goto_dialog_click(&mut app, &ctx, "批注", true);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_none());
    assert_eq!(goto_selected_cells(&app), comments, "双击只定位该条件");
}

#[test]
fn goto_objects_selects_every_kind_and_delete_removes_them_in_one_undo_step() {
    use crate::app_state::CanvasFocus;
    use crate::wps_menus::SpecialTarget;
    let env = crate::test_env::TestEnv::new("goto-objects-mixed-delete");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.sel = (8, 3);
    app.sel_end = (8, 3);

    app.select_special(SpecialTarget::Objects);
    assert_eq!(app.canvas_focus(), &CanvasFocus::Grid);
    assert!(app.status.contains("未找到"), "{}", app.status);

    {
        let sh = app.wb.sheet_mut(0);
        for (r, label, v) in [(0, "月份", 0.0), (1, "一月", 120.0), (2, "二月", 180.0), (3, "三月", 240.0)] {
            sh.set(r, 0, sheetcore::model::Cell { value: Value::Text(label.into()), formula: None });
            if r > 0 {
                sh.set(r, 1, sheetcore::model::Cell { value: Value::Number(v), formula: None });
            }
        }
        sh.textboxes = vec![
            sheetcore::textbox::TextBox { id: 1, name: "形状1".into(), text: "说明".into(), ..Default::default() },
            sheetcore::textbox::TextBox { id: 2, name: "形状2".into(), ..Default::default() },
        ];
        sh.textboxes_dirty = true;
    }
    // Shapes alone reuse the existing multi-shape selection (move / align / delete all work).
    app.select_special(SpecialTarget::Objects);
    assert_eq!(app.canvas_focus(), &CanvasFocus::Shape { primary: 1, selected: vec![0, 1] });

    {
        let sh = app.wb.sheet_mut(0);
        let mut chart = sheetcore::chart_write::chart_from_selection(
            sh, "Sheet1", (0, 0, 3, 1), "营收", sheetcore::charts::ChartKind::Column,
        );
        chart.anchor = (2, 4, 12, 9);
        sh.charts.push(chart);
        sh.charts_dirty = true;
        sh.pictures.push(sheetcore::pic::Picture {
            part: "xl/media/goto1.png".into(),
            name: "图片 1".into(),
            rect: (14, 1, 17, 3),
            off: [0, 0, 120_000, 120_000],
            data: Some(std::sync::Arc::new(GOTO_PNG_1X1.to_vec())),
            ..Default::default()
        });
        sh.pictures_dirty = true;
    }
    let objects = CanvasFocus::Objects { charts: vec![0], pictures: vec![0], shapes: vec![0, 1] };

    // Real entry: Go To → double-click 「对象」.
    app.ribbon_action("GotoSpecialOpen", &ctx);
    goto_dialog_click(&mut app, &ctx, "对象", true);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_none());
    assert_eq!(app.canvas_focus(), &objects, "{}", app.status);
    assert!(app.status.contains("4 个对象"), "{}", app.status);

    // Copy/cut must not silently act on the cells underneath.
    app.clipboard.clip = None;
    goto_run_keys(&mut app, &ctx, vec![egui::Event::Copy]);
    goto_run_keys(&mut app, &ctx, vec![egui::Event::Cut]);
    assert!(app.clipboard.clip.is_none());
    assert_eq!(app.canvas_focus(), &objects);
    assert!(!app.undo.can_undo());

    goto_run_keys(&mut app, &ctx, vec![goto_key(Key::Escape)]);
    assert_eq!(app.canvas_focus(), &CanvasFocus::Grid, "Esc 取消混选");
    app.select_special(SpecialTarget::Objects);
    assert_eq!(app.canvas_focus(), &objects);

    // Protected objects: Delete is refused without history or changes.
    let mut prot = sheetcore::protection::SheetProtection::default();
    prot.sheet = true;
    prot.objects = true;
    prot.perms.edit_objects = false;
    app.wb.sheet_mut(0).protection = Some(prot);
    goto_run_keys(&mut app, &ctx, vec![goto_key(Key::Delete)]);
    let sh = app.wb.sheet(0);
    assert_eq!((sh.charts.len(), sh.pictures.len(), sh.textboxes.len()), (1, 1, 2));
    assert!(!app.undo.can_undo());
    app.wb.sheet_mut(0).protection = None;

    let counts = |app: &SheetApp| {
        let sh = app.wb.sheet(0);
        (sh.charts.len(), sh.pictures.len(), sh.textboxes.len())
    };
    goto_run_keys(&mut app, &ctx, vec![goto_key(Key::Delete)]);
    assert_eq!(counts(&app), (0, 0, 0), "{}", app.status);
    assert_eq!(app.canvas_focus(), &CanvasFocus::Grid);
    assert!(app.wb.sheet(0).value(1, 0) == Value::Text("一月".into()), "Delete 不得清除底下的单元格");

    let path = env.path("goto_objects.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    let sh = reopened.sheet(0);
    assert_eq!((sh.charts.len(), sh.pictures.len(), sh.textboxes.len()), (0, 0, 0));

    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(counts(&app), (1, 1, 2));
    assert!(!app.undo.can_undo(), "混选删除只占一个撤销步骤");
    assert_eq!(app.wb.sheet(0).textboxes[0].text, "说明");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    let sh = reopened.sheet(0);
    assert_eq!((sh.charts.len(), sh.pictures.len(), sh.textboxes.len()), (1, 1, 2));
    assert_eq!(sh.charts[0].title, "营收");

    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(counts(&app), (0, 0, 0));
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(counts(&app), (1, 1, 2));

    // Objects removed underneath the selection (undo, remote edits) shrink it to a valid set.
    app.select_special(SpecialTarget::Objects);
    app.wb.sheet_mut(0).pictures.clear();
    app.sanitize_canvas_focus();
    assert_eq!(app.canvas_focus(), &CanvasFocus::Objects { charts: vec![0], pictures: vec![], shapes: vec![0, 1] });
    app.wb.sheet_mut(0).charts.clear();
    app.sanitize_canvas_focus();
    assert_eq!(app.canvas_focus(), &CanvasFocus::Shape { primary: 1, selected: vec![0, 1] });
}

#[test]
fn wps_ctrl_g_dialog_keyboard_history_multirange_tables_and_validation() {
    let _env = crate::test_env::TestEnv::new("wps-ctrl-g-dialog");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.wb.sheets.push(sheetcore::Sheet::new("汇总表"));
    app.wb.sheet_mut(1).tables.push(sheetcore::table::Table {
        name: "销售明细".into(),
        display: "销售明细".into(),
        range: (1, 0, 5, 3),
        columns: vec!["日期".into(), "品名".into(), "数量".into(), "金额".into()],
        ..Default::default()
    });

    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let ctrl_g = egui::Event::Key {
        key: egui::Key::G,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    };
    let key_enter = egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let key_esc = egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };

    // 1) Ctrl+G 打开一体化定位窗并自动请求聚焦；输入 D5 回车直接跳转并记录返回历史 A1
    let origin = app.wb.sheet(0).identity;
    wps_frame(&mut app, &ctx, vec![ctrl_g.clone()], egui::Modifiers::COMMAND);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_some());
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    if let Some(st) = app.dialogs.cell_sheet.goto_dlg.as_mut() {
        st.target_ref = "D5".into();
        st.tab = 0;
    }
    wps_frame(&mut app, &ctx, vec![key_enter.clone()], egui::Modifiers::NONE);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_none());
    assert_eq!(app.sel, (4, 3), "应定位到 D5");
    assert_eq!(app.doc.analysis.goto_history.last(), Some(&(origin, 0, 0)), "应记录跳转前原表的 A1");

    // 2) 再按 F5 直接回车：应通过预填历史一键返回 A1！
    let key_f5 = egui::Event::Key {
        key: egui::Key::F5,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    wps_frame(&mut app, &ctx, vec![key_f5], egui::Modifiers::NONE);
    assert_eq!(app.dialogs.cell_sheet.goto_dlg.as_ref().map(|d| d.target_ref.as_str()), Some("A1"));
    wps_frame(&mut app, &ctx, vec![key_enter.clone()], egui::Modifiers::NONE);
    assert_eq!(app.sel, (0, 0), "F5 + Enter 应返回原位 A1");

    // 3) 多重区域（含中文逗号）、R1C1 与跨表表格名定位
    app.goto_ref_from_dialog("A1:B2，D4:E5").unwrap();
    assert_eq!(app.sel_rect(), (0, 0, 1, 1));
    assert_eq!(app.doc.view.extra_sel, vec![(3, 3, 4, 4)]);

    app.goto_ref_from_dialog("R3C4").unwrap();
    assert_eq!(app.sel, (2, 3));

    app.goto_ref_from_dialog("销售明细").unwrap();
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel_rect(), (1, 0, 5, 3));

    // 4) 定位框里输入无效名称：保留弹窗提示错误，绝不静默新建定义名称；按 Esc 干净关闭不漏给网格
    let names_before = app.wb.names.len();
    app.open_goto_dlg(0);
    app.dialogs.cell_sheet.goto_dlg.as_mut().unwrap().target_ref = "NotARefName".into();
    wps_frame(&mut app, &ctx, vec![key_enter], egui::Modifiers::NONE);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_some(), "无效引用不应关闭定位窗");
    assert!(!app.dialogs.cell_sheet.goto_dlg.as_ref().unwrap().err.is_empty());
    assert_eq!(app.wb.names.len(), names_before, "Ctrl+G 绝不能误建定义名称");

    let sel_before_esc = app.sel;
    wps_frame(&mut app, &ctx, vec![key_esc], egui::Modifiers::NONE);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_none(), "Esc 应立即关闭定位窗");
    assert_eq!(app.sel, sel_before_esc);
}

#[test]
fn wps_ctrl_g_special_merged_blanks_diffs_levels_same_rules_and_2d_visible_copy() {
    let _env = crate::test_env::TestEnv::new("wps-ctrl-g-special");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    // 1) 合并单元格定位 & 合并区感知空值定位 + 整列选区自动裁剪到已用边界
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("华东".into()), formula: None });
        sh.merges.push((0, 0, 2, 0)); // A1:A3 合并（A2、A3 为内部隐藏格，绝不是空值！）
        // A4 (row 3) 真正为空
        sh.set(4, 0, Cell { value: Value::Text("华南".into()), formula: None });
        sh.merges.push((4, 0, 5, 0)); // A5:A6 合并
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.select_special(crate::wps_menus::SpecialTarget::MergedCells);
    assert_eq!(app.sel_rect(), (0, 0, 2, 0));
    assert_eq!(app.doc.view.extra_sel, vec![(4, 0, 5, 0)]);

    // 点击整列 A:A 定位空值：自动裁剪到已用边界并跳过合并区内部格，仅选中 A4！
    app.sel = (0, 0);
    app.sel_end = (1_048_575, 0);
    app.doc.view.extra_sel.clear();
    app.select_special(crate::wps_menus::SpecialTarget::Blanks);
    assert_eq!(app.sel, (3, 0), "整列定位空值应跳过合并内部格，仅命中 A4");
    assert_eq!(app.sel_end, (3, 0));
    assert!(app.doc.view.extra_sel.is_empty());

    // 2) 行内容差异单元格：识别相对公式等价（=A1*2 与 =B1*2 结构一致不算差异，=C1*3 算差异）
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(8, 0, Cell { value: Value::Number(1.0), formula: None });
        sh.set(8, 1, Cell { value: Value::Number(2.0), formula: Some("=A9*2".into()) });
        sh.set(8, 2, Cell { value: Value::Number(4.0), formula: Some("=B9*2".into()) });
        sh.set(8, 3, Cell { value: Value::Number(12.0), formula: Some("=C9*3".into()) });
    }
    app.sel = (8, 1);
    app.sel_end = (8, 3);
    app.doc.view.extra_sel.clear();
    app.select_special(crate::wps_menus::SpecialTarget::RowDifferences);
    assert_eq!(app.sel, (8, 3), "仅 D9 公式结构不同应被选中");
    assert!(app.doc.view.extra_sel.is_empty());

    // 3) 引用/从属单元格：区分「仅直接」与「所有级别」
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(10, 0, Cell { value: Value::Number(5.0), formula: None });
        sh.set(10, 1, Cell { value: Value::Number(10.0), formula: Some("=A11*2".into()) });
        sh.set(10, 2, Cell { value: Value::Number(20.0), formula: Some("=B11*2".into()) });
    }
    app.sel = (10, 2);
    app.sel_end = (10, 2);
    app.doc.view.extra_sel.clear();
    app.select_special_with_options(
        crate::wps_menus::SpecialTarget::Precedents,
        crate::wps_menus::SpecialOptions {
            all_levels: false,
            ..Default::default()
        },
    );
    assert_eq!(app.sel, (10, 1), "仅直接引用应只选中 B11");
    assert!(app.doc.view.extra_sel.is_empty());

    app.sel = (10, 2);
    app.sel_end = (10, 2);
    app.doc.view.extra_sel.clear();
    app.select_special_with_options(
        crate::wps_menus::SpecialTarget::Precedents,
        crate::wps_menus::SpecialOptions {
            all_levels: true,
            ..Default::default()
        },
    );
    let prec_rects = app.sel_rects();
    assert!(prec_rects.contains(&(10, 1, 10, 1)) && prec_rects.contains(&(10, 0, 10, 0)),
        "所有级别引用应同时选中 B11 与 A11，实际={prec_rects:?}");

    // 4) 条件格式「全部」vs「与当前单元格相同」
    {
        use sheetcore::cf::{CfBlock, CfKind, CfRule};
        let sh = app.wb.sheet_mut(0);
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(12, 0, 12, 1)],
            rules: vec![CfRule {
                kind: CfKind::Expr { formula: "A13>10".into(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(13, 0, 13, 1)],
            rules: vec![CfRule {
                kind: CfKind::Expr { formula: "A14<0".into(), dxf: 0 },
                stop: false,
                priority: 2,
            }],
            pivot: false,
        });
    }
    app.sel = (12, 0);
    app.sel_end = (12, 0);
    app.doc.view.extra_sel.clear();
    app.select_special_with_options(
        crate::wps_menus::SpecialTarget::CondFormats,
        crate::wps_menus::SpecialOptions {
            same_only: true,
            ..Default::default()
        },
    );
    assert_eq!(app.sel_rect(), (12, 0, 12, 1), "相同条件格式只应选中第 13 行对应规则块");
    assert!(app.doc.view.extra_sel.is_empty());

    // 5) 同时隐藏行 + 隐藏列：定位可见单元格 (Alt+;) -> Ctrl+C -> Ctrl+V 必须完整成功！
    {
        let sh = app.wb.sheet_mut(0);
        for r in 20..=22 {
            for c in 0..=2 {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: Value::Text(format!("R{}C{}", r - 20, c).into()),
                        formula: None,
                    },
                );
            }
        }
        sh.hidden_rows_user.insert(21);
        sh.hidden_cols.insert(1);
    }
    app.sel = (20, 0);
    app.sel_end = (22, 2);
    app.doc.view.extra_sel.clear();
    app.select_special(crate::wps_menus::SpecialTarget::VisibleCells);
    assert_eq!(app.sel_rects().len(), 4, "2 个可见行带 × 2 个可见列带 = 4 块可见选区");
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clip.is_some(), "行列同时隐藏时的可见单元格复制不得失败：{}", app.status);
    let stamp = app.clipboard.clip_stamp.clone();
    app.sel = (30, 0);
    app.sel_end = (30, 0);
    app.doc.view.extra_sel.clear();
    app.clip_paste(false, stamp);
    assert_eq!(app.wb.sheet(0).value(30, 0), Value::Text("R0C0".into()));
    assert_eq!(app.wb.sheet(0).value(30, 1), Value::Text("R0C2".into()));
    assert_eq!(app.wb.sheet(0).value(31, 0), Value::Text("R2C0".into()));
    assert_eq!(app.wb.sheet(0).value(31, 1), Value::Text("R2C2".into()));
}

#[test]
fn reject_duplicates_blocks_duplicate_entries_on_column_and_range() {
    let _env = crate::test_env::TestEnv::new("reject-duplicates-column");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 复现真实场景：F/G 列已有数据，空列 I 整列开启「拒绝录入重复项」
    for r in 0..25 {
        app.wb.sheet_mut(0).set(
            r,
            5,
            Cell {
                value: Value::Text(if r == 0 { "业务助理" } else { "小慧" }.into()),
                formula: None,
            },
        );
    }
    app.wb.sheet_mut(0).set(
        22,
        6,
        Cell {
            value: Value::Text("原来的Sow-马里".into()),
            formula: None,
        },
    );

    // 选中整列 I（第 8 列）
    app.sel = (0, 8);
    app.sel_end = (1_048_575, 8);
    app.reject_duplicates();

    let rule = sheetcore::dv::find(&app.wb.sheet(0).dv, 3, 8)
        .expect("整列 I 应写入拒绝录入重复项规则")
        .clone();
    assert_eq!(rule.ranges, vec![(0, 8, 1_048_575, 8)]);
    assert_eq!(rule.f1, "=COUNTIF($I:$I,I1)<=1");
    assert_eq!(rule.error_style, sheetcore::dv::DvStyle::Stop);

    let try_enter = |app: &mut SheetApp, r: u32, c: u32, text: &str| -> bool {
        app.sel = (r, c);
        app.sel_end = (r, c);
        app.begin_edit(Some(text.to_string()));
        app.commit_edit(Some((1, 0)))
    };

    // 首次录入 1、3、4 应放行，重复录入 1、3 必须拦截
    assert!(try_enter(&mut app, 1, 8, "1"), "I2 首次录入 1 应成功: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(1, 8), Value::Number(1.0));

    assert!(!try_enter(&mut app, 3, 8, "1"), "I4 重复录入 1 必须拦截");
    assert_eq!(app.wb.sheet(0).value(3, 8), Value::Empty, "被拦截后 I4 不得写入重复值");
    assert!(app.editor.dv_alert.is_none(), "停止样式不弹可强制放行的警告框");
    assert!(app.status.contains("拒绝录入重复项"), "状态栏应提示拒绝原因: {}", app.status);
    let ed = app.editing.as_ref().expect("停止拦截后应停留在编辑框供修改");
    assert!(ed.dv_error.as_deref().is_some_and(|m| m.contains("拒绝录入重复项")));
    assert!(ed.focus_requested, "拦截后应保持/夺回编辑框焦点");
    app.cancel_edit();

    assert!(try_enter(&mut app, 5, 8, "3"), "I6 首次录入 3 应成功");
    assert!(!try_enter(&mut app, 7, 8, "3"), "I8 重复录入 3 必须拦截");
    assert_eq!(app.wb.sheet(0).value(7, 8), Value::Empty);
    app.cancel_edit();

    assert!(try_enter(&mut app, 8, 8, "4"), "I9 录入唯一值 4 应成功");

    // 公式结果重复也必须拦截，公式结果唯一则放行
    assert!(!try_enter(&mut app, 9, 8, "=I2"), "I10 录入结果重复的公式 =I2 必须拦截");
    assert_eq!(app.wb.sheet(0).value(9, 8), Value::Empty);
    app.cancel_edit();
    assert!(try_enter(&mut app, 9, 8, "=I9+1"), "I10 录入唯一结果公式 =I9+1 应成功");
    assert_eq!(app.wb.sheet(0).value(9, 8), Value::Number(5.0));

    // 文本重复同样拦截
    assert!(try_enter(&mut app, 10, 8, "小慧"), "I11 首次录入文本应成功");
    assert!(!try_enter(&mut app, 11, 8, "小慧"), "I12 重复录入文本必须拦截");
    app.cancel_edit();

    // 重新确认已有唯一格自身的值必须放行；改为列内其他已存在值则拦截
    assert!(try_enter(&mut app, 1, 8, "1"), "重新确认 I2 自身唯一值 1 应放行");
    assert!(!try_enter(&mut app, 1, 8, "3"), "把 I2 改为已存在的 3 必须拦截");
    assert_eq!(app.wb.sheet(0).value(1, 8), Value::Number(1.0));
    app.cancel_edit();

    // 开启规则前若已存在历史重复值，把它改成唯一值必须放行（不能被旧格值反向拦截）
    app.wb.sheet_mut(0).set(14, 8, Cell { value: Value::Number(1.0), formula: None });
    assert!(try_enter(&mut app, 14, 8, "99"), "把历史重复格 I15 修正为唯一值 99 必须放行");
    assert_eq!(app.wb.sheet(0).value(14, 8), Value::Number(99.0));

    // 允许清空（allow_blank = true），清空后原本的值可再次录入
    assert!(try_enter(&mut app, 1, 8, ""), "清空 I2 应允许");
    assert_eq!(app.wb.sheet(0).value(1, 8), Value::Empty);
    assert!(try_enter(&mut app, 3, 8, "1"), "I2 清空后 I4 录入 1 应成功");

    // 整列规则不受 used_bounds + 1000 截断：第 5000 行同样拦截重复
    assert!(!try_enter(&mut app, 4_999, 8, "4"), "整列规则在第 5000 行也必须拦截重复值 4");
    app.cancel_edit();
}

#[test]
fn reject_duplicates_multi_col_replace_single_cell_custom_dv_and_xlsx_roundtrip() {
    let env = crate::test_env::TestEnv::new("reject-duplicates-advanced");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 1) 单格选区不得静默生成永远放行的 1×1 规则
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.reject_duplicates();
    assert!(app.wb.sheet(0).dv.is_empty(), "单格选区不应写入无效的 1×1 重复校验规则");
    assert!(app.status.contains("多个单元格"), "{}", app.status);

    // 2) 多列整列选择 H:J，即使数据只在 A:F，也不得截断丢失 I/J 列
    app.wb.sheet_mut(0).set(0, 5, Cell { value: Value::Text("F1".into()), formula: None });
    app.sel = (0, 7);
    app.sel_end = (1_048_575, 9);
    app.reject_duplicates();
    let multi = sheetcore::dv::find(&app.wb.sheet(0).dv, 10, 9)
        .expect("多列整列选择 H:J 不得丢失 J 列")
        .clone();
    assert_eq!(multi.ranges, vec![(0, 7, 1_048_575, 9)]);
    assert_eq!(multi.f1, "=COUNTIF($H:$J,H1)<=1");

    app.sel = (1, 7);
    app.sel_end = (1, 7);
    app.begin_edit(Some("10".into()));
    assert!(app.commit_edit(None));
    app.sel = (1, 9);
    app.sel_end = (1, 9);
    app.begin_edit(Some("10".into()));
    assert!(!app.commit_edit(None), "H:J 区域内跨列重复录入 10 必须被拦截");
    app.cancel_edit();

    // 3) 覆盖旧数据验证规则：不能被旧规则遮蔽
    app.sel = (0, 3);
    app.sel_end = (4, 3);
    app.replace_validation_rule(
        (0, 3, 4, 3),
        Some(sheetcore::dv::DataValidation {
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "100".into(),
            ..Default::default()
        }),
    );
    app.sel = (0, 3);
    app.sel_end = (19, 3);
    app.reject_duplicates();
    let d_rule = sheetcore::dv::find(&app.wb.sheet(0).dv, 1, 3).unwrap();
    assert_eq!(d_rule.kind, sheetcore::dv::DvKind::Custom, "新设置的拒绝重复规则不得被旧规则遮蔽");
    assert_eq!(d_rule.f1, "=COUNTIF($D$1:$D$20,D1)<=1");

    // 4) Ctrl+Enter 批量填充同一值到开启拒绝重复的区域必须拦截
    app.sel = (1, 3);
    app.sel_end = (3, 3);
    app.begin_edit(Some("88".into()));
    assert!(!app.commit_edit_fill_selection(), "Ctrl+Enter 批量填入重复值 88 必须拦截");
    assert!(app.editing.as_ref().and_then(|e| e.dv_error.as_deref()).is_some());
    app.cancel_edit();

    // 5) 通用自定义数据验证公式（含本格引用、求和上限与非零数值真值）在单格提交时生效
    app.replace_validation_rule(
        (0, 0, 5, 0),
        Some(sheetcore::dv::DataValidation {
            kind: sheetcore::dv::DvKind::Custom,
            f1: "=A1>10".into(),
            ..Default::default()
        }),
    );
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("5".into()));
    assert!(!app.commit_edit(None), "=A1>10 必须拦截 5");
    app.cancel_edit();
    app.begin_edit(Some("15".into()));
    assert!(app.commit_edit(None), "=A1>10 应放行 15");

    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(60.0), formula: None });
    app.wb.sheet_mut(0).set(1, 1, Cell { value: Value::Number(30.0), formula: None });
    app.replace_validation_rule(
        (0, 1, 2, 1),
        Some(sheetcore::dv::DataValidation {
            kind: sheetcore::dv::DvKind::Custom,
            f1: "=SUM($B$1:$B$3)<=100".into(),
            ..Default::default()
        }),
    );
    app.sel = (2, 1);
    app.sel_end = (2, 1);
    app.begin_edit(Some("20".into()));
    assert!(!app.commit_edit(None), "=SUM($B$1:$B$3)<=100 必须拦截令总和=110 的 20");
    app.cancel_edit();
    app.begin_edit(Some("10".into()));
    assert!(app.commit_edit(None), "=SUM($B$1:$B$3)<=100 应放行令总和=100 的 10");

    app.replace_validation_rule(
        (0, 2, 2, 2),
        Some(sheetcore::dv::DataValidation {
            kind: sheetcore::dv::DvKind::Custom,
            f1: r#"=FIND("@",C1)"#.into(),
            ..Default::default()
        }),
    );
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.begin_edit(Some("invalid".into()));
    assert!(!app.commit_edit(None), "FIND 返回 #VALUE! 必须拦截");
    app.cancel_edit();
    app.begin_edit(Some("user@example.com".into()));
    assert!(app.commit_edit(None), "FIND 返回正数（Excel 非零真值）应放行");

    // 6) XLSX 保存并重新加载后，整列拒绝重复规则依然完整生效
    let path = env.path("reject_dup_roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).expect("保存带整列拒绝重复规则的工作簿");
    let loaded = sheetcore::xlsx::load(&path).expect("重新加载工作簿");
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    app2.wb = loaded;
    let reloaded = sheetcore::dv::find(&app2.wb.sheet(0).dv, 5, 7)
        .expect("重载后 H:J 拒绝重复规则不得丢失");
    assert_eq!(reloaded.f1, "COUNTIF($H:$J,H1)<=1");
    app2.sel = (2, 8);
    app2.sel_end = (2, 8);
    app2.begin_edit(Some("10".into()));
    assert!(!app2.commit_edit(None), "重载后 H:J 仍必须拦截与 H2 重复的 10");
}

#[test]
fn cross_workbook_tab_point_pick_xlookup_vlookup_fill_and_wizard() {
    let env = crate::test_env::TestEnv::new("cross-workbook-tab-pick");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    // Tab 0: 未保存的新工作簿「未命名」（复现用户截图场景：F 列为单据参考，J 列写 XLOOKUP）
    app.wb.sheet_mut(0).set(0, 5, Cell { value: Value::Text("单据参考".into()), formula: None });
    app.wb.sheet_mut(0).set(1, 5, Cell { value: Value::Text("H7546".into()), formula: None });
    app.wb.sheet_mut(0).set(2, 5, Cell { value: Value::Text("F7547".into()), formula: None });
    app.wb.sheet_mut(0).set(3, 5, Cell { value: Value::Text("BH749".into()), formula: None });

    // Tab 1: 另一目录中的「货柜跟踪表.xlsx」，且在打开后还有尚未保存的内存修改
    let sub_dir = env.path("other_folder");
    std::fs::create_dir_all(&sub_dir).expect("创建子目录");
    let tracker_path = sub_dir.join("货柜跟踪表.xlsx");
    let mut tracker = Workbook::new_blank();
    tracker.sheets[0].name = "Sheet1".into();
    tracker.sheets.push(sheetcore::model::Sheet::new("明细（1）"));
    tracker.sheets[0].set(0, 0, Cell { value: Value::Text("单据参考".into()), formula: None });
    tracker.sheets[0].set(0, 2, Cell { value: Value::Text("柜号".into()), formula: None });
    tracker.sheets[0].set(0, 3, Cell { value: Value::Text("目的港".into()), formula: None });
    tracker.sheets[0].set(1, 0, Cell { value: Value::Text("H7546".into()), formula: None });
    tracker.sheets[0].set(1, 2, Cell { value: Value::Text("MSCU8888".into()), formula: None });
    tracker.sheets[0].set(1, 3, Cell { value: Value::Text("洛美".into()), formula: None });
    tracker.sheets[0].set(2, 0, Cell { value: Value::Text("F7547".into()), formula: None });
    tracker.sheets[0].set(2, 2, Cell { value: Value::Text("TGBU9999".into()), formula: None });
    tracker.sheets[0].set(2, 3, Cell { value: Value::Text("阿比让".into()), formula: None });
    tracker.sheets[1].set(0, 0, Cell { value: Value::Text("BH749".into()), formula: None });
    tracker.sheets[1].set(0, 1, Cell { value: Value::Text("已放行".into()), formula: None });
    sheetcore::xlsx::save_atomic(&tracker_path, &tracker).expect("保存货柜跟踪表");

    app.open_in_new_tab(tracker_path.clone());
    // 等待异步或同步打开完成
    for _ in 0..50 {
        wps_frame(&mut app, &ctx, Vec::new(), egui::Modifiers::NONE);
        if app.tasks.open_rx.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(app.workspace.tabs.len(), 2);
    assert_eq!(app.workspace.active_tab, 1);
    // 在 Tab 1 新增一行内存未保存数据（验证无需保存源标签页也能实时跨表匹配）
    app.wb.sheet_mut(0).set(3, 0, Cell { value: Value::Text("BH749".into()), formula: None });
    app.wb.sheet_mut(0).set(3, 2, Cell { value: Value::Text("CMAU7777".into()), formula: None });
    app.wb.sheet_mut(0).set(3, 3, Cell { value: Value::Text("杜阿拉".into()), formula: None });
    app.wb.dirty = true;
    app.doc_gen = app.doc_gen.wrapping_add(1);

    // 切回 Tab 0「未命名」，在 J2 (row=1, col=9) 输入 `=XLOOKUP(F2,`
    app.switch_tab(0);
    assert_eq!(app.workspace.active_tab, 0);
    app.sel = (1, 9);
    app.sel_end = (1, 9);
    app.begin_edit(Some("=XLOOKUP(F2,".into()));

    // 1) 点击顶部 Tab 1「货柜跟踪表.xlsx」：绝不能提前把 `=XLOOKUP(F2,` 提交成 `#VALUE!`！
    app.switch_tab_for_ref(1);
    assert_eq!(app.workspace.active_tab, 1);
    assert!(app.editing.is_some(), "公式编辑中切换工作簿标签必须保持编辑态");
    assert_eq!(app.editing.as_ref().unwrap().spot, crate::EditSpot::FormulaBar);
    assert!(!app.is_on_edit_origin_doc());

    // 先验证按 Esc 取消：应切回原标签页 J2 且不写入任何错误值
    app.cancel_edit();
    assert_eq!(app.workspace.active_tab, 0);
    assert_eq!(app.sel, (1, 9));
    assert!(app.wb.sheet(0).value(1, 9).is_empty());

    // 2) 再次从 Tab 0 J2 输入 `=XLOOKUP(F2,` → 切到 Tab 1 点选 A 列、输入逗号、点选 C 列 → 回车提交
    app.begin_edit(Some("=XLOOKUP(F2,".into()));
    app.switch_tab_for_ref(1);
    let col_a = app.qualify_pick_header(true, 0, 0);
    assert_eq!(col_a, "[货柜跟踪表.xlsx]Sheet1!$A:$A");
    {
        let ed = app.editing.as_mut().unwrap();
        let (b, c) = crate::formula_edit::references::insert_reference(&ed.buf, ed.caret, &col_a);
        ed.buf = format!("{b},");
        ed.caret = c + 1;
    }
    let col_c = app.qualify_pick_header(true, 2, 2);
    assert_eq!(col_c, "[货柜跟踪表.xlsx]Sheet1!$C:$C");
    {
        let ed = app.editing.as_mut().unwrap();
        let (b, c) = crate::formula_edit::references::insert_reference(&ed.buf, ed.caret, &col_c);
        ed.buf = b;
        ed.caret = c;
    }
    assert!(app.commit_edit(Some((1, 0))), "回车提交跨工作簿 XLOOKUP 应成功");
    assert_eq!(app.workspace.active_tab, 0, "提交后应自动切回原工作簿标签页");
    assert_eq!(app.wb.sheet(0).value(1, 9).display(), "MSCU8888");
    assert_eq!(
        app.wb.sheet(0).formula_of(1, 9),
        Some("=XLOOKUP(F2,[1]Sheet1!$A:$A,[1]Sheet1!$C:$C)")
    );
    assert_eq!(
        app.format_cell_edit_text(1, 9),
        "=XLOOKUP(F2,[货柜跟踪表.xlsx]Sheet1!$A:$A,[货柜跟踪表.xlsx]Sheet1!$C:$C)"
    );

    // 3) 选中 J2:J4 用 Ctrl+Enter 批量填充（含 Tab 1 未落盘的内存新行 BH749 → CMAU7777）
    app.sel = (1, 9);
    app.sel_end = (3, 9);
    let f_j2 = app.format_cell_edit_text(1, 9);
    app.begin_edit(Some(f_j2));
    assert!(app.commit_edit_fill_selection());
    assert_eq!(app.wb.sheet(0).value(1, 9).display(), "MSCU8888");
    assert_eq!(app.wb.sheet(0).value(2, 9).display(), "TGBU9999");
    assert_eq!(app.wb.sheet(0).value(3, 9).display(), "CMAU7777");

    // 4) 对已建立链接的同一工作簿继续写第二条公式，引用之前未缓存过的 D 列与第二张表「明细（1）」
    app.sel = (1, 10);
    app.sel_end = (1, 10);
    app.begin_edit(Some("=VLOOKUP(F2,[货柜跟踪表.xlsx]Sheet1!$A:$D,4,0)".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).value(1, 10).display(), "洛美");

    app.sel = (3, 11);
    app.sel_end = (3, 11);
    app.begin_edit(Some("=XLOOKUP(F4,".into()));
    app.switch_tab_for_ref(1);
    assert!(app.switch_sheet_for_ref(1), "在目标工作簿内切换工作表也应保持公式点选");
    let sh2_a = app.qualify_pick_header(true, 0, 0);
    let sh2_b = app.qualify_pick_header(true, 1, 1);
    assert_eq!(sh2_a, "'[货柜跟踪表.xlsx]明细（1）'!$A:$A");
    {
        let ed = app.editing.as_mut().unwrap();
        ed.buf = format!("=XLOOKUP(F4,{sh2_a},{sh2_b}");
        ed.caret = ed.buf.chars().count();
    }
    assert!(app.commit_edit(None));
    assert_eq!(app.workspace.active_tab, 0);
    assert_eq!(app.wb.sheet(0).value(3, 11).display(), "已放行");

    // 5) 函数向导 fx (`wiz_pick`) 跨工作簿拾取
    app.sel = (2, 10);
    app.sel_end = (2, 10);
    app.open_fn_wizard();
    if let Some(w) = app.dialogs.formula.fn_wizard.as_mut() {
        w.name = "XLOOKUP".into();
        w.args = vec!["F3".into(), String::new(), String::new()];
    }
    app.editor.wiz_pick = Some(1);
    app.switch_tab_for_ref(1);
    app.switch_sheet_view(0);
    app.sel = (0, 0);
    app.sel_end = (1_048_575, 0);
    assert_eq!(
        app.apply_wiz_pick_selection().as_deref(),
        Some("[货柜跟踪表.xlsx]Sheet1!$A:$A")
    );
    assert_eq!(app.workspace.active_tab, 0, "向导拾取松手后应自动切回原工作簿");
    app.editor.wiz_pick = Some(2);
    app.switch_tab_for_ref(1);
    app.sel = (0, 3);
    app.sel_end = (1_048_575, 3);
    assert_eq!(
        app.apply_wiz_pick_selection().as_deref(),
        Some("[货柜跟踪表.xlsx]Sheet1!$D:$D")
    );
    let wiz_snapshot = app.dialogs.formula.fn_wizard.take().unwrap();
    app.apply_fn_wizard(&wiz_snapshot);
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).value(2, 10).display(), "阿比让");

    // 6) 保存「未命名」并重新打开，验证外部链接与缓存完整持久化
    let saved_main = env.path("预收汇总.xlsx");
    sheetcore::xlsx::save_atomic(&saved_main, &app.wb).expect("保存汇总工作簿");
    let reloaded = sheetcore::xlsx::load(&saved_main).expect("重新加载汇总工作簿");
    assert_eq!(reloaded.links.len(), 1);
    assert_eq!(reloaded.sheets[0].value(1, 9).display(), "MSCU8888");
    assert_eq!(reloaded.sheets[0].value(3, 9).display(), "CMAU7777");
    assert_eq!(reloaded.sheets[0].value(1, 10).display(), "洛美");
    assert_eq!(reloaded.sheets[0].value(2, 10).display(), "阿比让");
    assert_eq!(reloaded.sheets[0].value(3, 11).display(), "已放行");
}

#[test]
fn cross_workbook_full_ui_frame_click_tab_and_unsaved_source_upgrade() {
    use egui::accesskit::Role;
    let env = crate::test_env::TestEnv::new("cross-workbook-ui-frame");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = wps_app(&ctx);

    // Tab 0: 未命名；Tab 1: 另一个未保存的新建标签页（随后另存为真实路径）
    app.wb.sheet_mut(0).set(1, 5, Cell { value: Value::Text("K7624".into()), formula: None }); // F2
    app.wb.dirty = false;

    app.open_in_new_tab(PathBuf::new());
    assert_eq!(app.workspace.tabs.len(), 2);
    assert_eq!(app.workspace.active_tab, 1);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("单据参考".into()), formula: None });
    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Text("客户名".into()), formula: None });
    app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Text("K7624".into()), formula: None });
    app.wb.sheet_mut(0).set(1, 1, Cell { value: Value::Text("Kone女儿-科特迪瓦".into()), formula: None });
    app.wb.dirty = true;
    app.doc_gen = app.doc_gen.wrapping_add(1);
    let tab1_uid = app.doc_uid;

    app.switch_tab(0);
    app.sel = (1, 9);
    app.sel_end = (1, 9);
    app.begin_edit(Some("=XLOOKUP(F2,".into()));

    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 900.0));
    let mut run = |app: &mut SheetApp, events: Vec<egui::Event>, modifiers: egui::Modifiers| {
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            events,
            modifiers,
            ..Default::default()
        };
        raw.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(1.0);
        ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
    };

    let _ = run(&mut app, vec![], egui::Modifiers::NONE);
    let out = run(&mut app, vec![], egui::Modifiers::NONE);
    // 当前标签正在编辑公式，另一标签有未保存的数据，选择未保存的后台文档。
    // AccessKit 节点顺序不固定，必须按选中状态找到要切换到的工作簿。
    let tabs = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
    assert!(tabs.iter().any(|(_, node)| node.role() == Role::Tab
        && node.label() == Some("未命名 · 编辑中") && node.is_selected() == Some(true)),
        "当前工作簿应报告编辑状态");
    let mut targets = tabs.iter().map(|(_, node)| node).filter(|node| {
        node.role() == Role::Tab
            && node.label() == Some("未命名 · 未保存")
            && node.is_selected() == Some(false)
    });
    let bounds = targets.next().expect("应有另一个未选中的工作簿标签").bounds().unwrap();
    assert!(targets.next().is_none(), "目标工作簿标签应唯一");
    let pos = egui::pos2(bounds.x0 as f32 + 24.0, ((bounds.y0 + bounds.y1) * 0.5) as f32);
    let _ = run(
        &mut app,
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        egui::Modifiers::NONE,
    );
    let _ = run(
        &mut app,
        vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );

    assert_eq!(app.workspace.active_tab, 1, "点击顶栏工作簿标签应切到目标标签页");
    assert_eq!(app.doc_uid, tab1_uid);
    assert!(app.editing.is_some(), "点击顶栏工作簿标签绝不能提前提交未写完的公式");
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(F2,");
    assert_eq!(app.editing.as_ref().unwrap().spot, crate::EditSpot::FormulaBar);

    // 点选两列并按 Enter 键提交（验证编辑栏在目标标签页保持焦点并直接响应键盘输入与回车）
    let col_a = app.qualify_pick_header(true, 0, 0);
    let col_b = app.qualify_pick_header(true, 1, 1);
    {
        let ed = app.editing.as_mut().unwrap();
        let (b1, c1) = crate::formula_edit::references::insert_reference(&ed.buf, ed.caret, &col_a);
        let with_comma = format!("{b1},");
        let (b2, c2) = crate::formula_edit::references::insert_reference(&with_comma, c1 + 1, &col_b);
        ed.buf = b2;
        ed.caret = c2;
        ed.caret_override = Some(c2);
        ed.focus_requested = true;
    }
    let _ = run(&mut app, vec![], egui::Modifiers::NONE);
    let _ = run(
        &mut app,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );

    assert!(app.editing.is_none(), "在编辑栏按回车应完成跨工作簿公式提交");
    assert_eq!(app.workspace.active_tab, 0, "提交后应切回原工作簿标签页");
    assert_eq!(app.wb.sheet(0).value(1, 9).display(), "Kone女儿-科特迪瓦");

    // 随后将源未保存标签页保存为真实文件，切回原标签页后外部链接路径应自动升级为真实文件名
    app.switch_tab(1);
    let saved_src = env.path("客户台账.xlsx");
    sheetcore::xlsx::save_atomic(&saved_src, &app.wb).expect("保存源工作簿");
    app.wb.path = Some(saved_src.clone());
    app.wb.dirty = false;
    app.doc_gen = app.doc_gen.wrapping_add(1);

    app.switch_tab(0);
    assert_eq!(app.wb.links[0].file_name(), "客户台账.xlsx");
    assert_eq!(
        app.format_cell_edit_text(1, 9),
        "=XLOOKUP(F2,[客户台账.xlsx]Sheet1!$A:$A,[客户台账.xlsx]Sheet1!$B:$B)"
    );
}

#[test]
fn multi_currency_dialog_ribbon_input_and_roundtrip() {
    let _env = crate::test_env::TestEnv::new("multi_currency_e2e");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();

    // 1) 手动输入多币种金额自动识别为可计算数值 + 标准格式
    for (row, input, expected_num, expected_prefix) in [
        (0u32, "HK$1,234.50", 1234.5, "HK$"),
        (1, "₩50,000", 50000.0, "₩"),
        (2, "CHF 2,500.00", 2500.0, "CHF "),
        (3, "(USD 800.25)", -800.25, "(USD "),
    ] {
        app.sel = (row, 0);
        app.sel_end = (row, 0);
        app.begin_edit(Some(input.into()));
        assert!(app.commit_edit(None), "提交 {input} 失败");
        assert_eq!(app.wb.sheet(0).value(row, 0), Value::Number(expected_num));
        let st = app.wb.styles.get(app.wb.sheet(0).style_of(row, 0));
        let shown = sheetcore::style::format_value(&Value::Number(expected_num), &st.format);
        assert!(
            shown.starts_with(expected_prefix),
            "{input} 显示应以 {expected_prefix} 开头，实际：{shown} (fmt={})",
            st.format
        );
    }

    // 2) Ribbon 快捷币种下拉（会计 / 货币 / 无符号 / 更多格式）+ NumberFormat 标签展示
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(9876.5), formula: None });
    app.ribbon_action("AccountingCur:HKD", &ctx);
    assert!(app.app.unhandled_action.is_none());
    let hkd_fmt = app.wb.styles.get(app.wb.sheet(0).style_of(0, 1)).format.clone();
    assert_eq!(app.ctl_state("NumberFormat").text.as_deref(), Some("会计 (HKD)"));
    let split = sheetcore::style::format_accounting_split(
        app.wb.date_system,
        &Value::Number(9876.5),
        &hkd_fmt,
    )
    .expect("港币会计格式应触发左右贴边拆分");
    assert!(split.0.contains("HK$"), "会计左段应含 HK$: {split:?}");

    // 打开 Ctrl+1 必须准确回显为「会计专用」(cat=3) + HKD，不能误判为「分数」(cat=7)
    app.open_format_dialog();
    assert_eq!(app.dialogs.format.fmt_num_cat, 3);
    assert_eq!(
        sheetcore::currency::get(app.dialogs.format.fmt_num_sym).code,
        "HKD"
    );
    assert_eq!(app.dialogs.format.fmt_num_dec, 2);

    // 无头渲染 Ctrl+1 对话框（货币 / 会计专用）不应 panic
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 800.0))),
        ..Default::default()
    };
    let _ = ctx.run(raw.clone(), |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    app.dialogs.format.fmt_num_cat = 2;
    let _ = ctx.run(raw, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    app.cancel_format_dialog();

    // Ribbon 快捷货币格式（AED / GBP / JPY）+ MoreAccountingFormats / MoreCurrencyFormats
    app.ribbon_action("CurrencyCur:AED", &ctx);
    assert_eq!(app.ctl_state("NumberFormat").text.as_deref(), Some("货币 (AED)"));
    app.open_format_dialog();
    assert_eq!(app.dialogs.format.fmt_num_cat, 2);
    assert_eq!(sheetcore::currency::get(app.dialogs.format.fmt_num_sym).code, "AED");
    app.cancel_format_dialog();

    app.ribbon_action("AccountingCur:NONE", &ctx);
    assert_eq!(app.ctl_state("NumberFormat").text.as_deref(), Some("会计（无符号）"));
    app.open_format_dialog();
    assert_eq!(app.dialogs.format.fmt_num_cat, 3);
    assert_eq!(app.dialogs.format.fmt_num_sym, sheetcore::currency::CURRENCY_NONE_IDX);
    app.cancel_format_dialog();

    app.ribbon_action("MoreCurrencyFormats", &ctx);
    assert!(app.dialogs.format.fmt_dlg && app.dialogs.format.fmt_num_cat == 2);
    app.cancel_format_dialog();

    app.ribbon_action("MoreAccountingFormats", &ctx);
    assert!(app.dialogs.format.fmt_dlg && app.dialogs.format.fmt_num_cat == 3);
    app.cancel_format_dialog();
}

#[test]
fn format_cells_wps_enhanced_all_six_tabs_roundtrip_and_undo() {
    let env = crate::test_env::TestEnv::new("format_cells_wps_enhanced_e2e");
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();

    // 准备 A1 = 1_000_000（对标 WPS 截图 0.01亿元）和 B1 = 250_000
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(1_000_000.0), formula: None });
        sh.set(0, 1, Cell { value: Value::Number(250_000.0), formula: None });
    }
    app.wb.dirty = false;
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    // 1) 无头渲染 Ctrl+1 全部 6 个页签 + 12 个数字分类 + 亮/暗主题 + 中/英文界面均无 panic
    app.open_format_dialog();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 800.0))),
        ..Default::default()
    };
    for tab in 0..=5u8 {
        app.dialogs.format.fmt_tab = tab;
        if tab == 0 {
            for cat in 0..=11u8 {
                app.dialogs.format.fmt_num_cat = cat;
                if cat == 10 {
                    app.dialogs.format.fmt_num_special_group =
                        sheetcore::number_format_catalog::SPECIAL_UNIT_GROUP_IDX;
                }
                let _ = ctx.run(raw.clone(), |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
            }
        } else {
            let _ = ctx.run(raw.clone(), |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
        }
    }
    // 暗色主题 + 英文界面渲染验证
    app.app.prefs.theme = theme::AppTheme::Dark as u8;
    app.app.prefs.lang = i18n::AppLang::EnUs as u8;
    i18n::set_current_lang(i18n::AppLang::EnUs);
    for tab in [0u8, 1, 2, 4, 5] {
        app.dialogs.format.fmt_tab = tab;
        let _ = ctx.run(raw.clone(), |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    }
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    app.app.prefs.lang = i18n::AppLang::ZhCn as u8;
    i18n::set_current_lang(i18n::AppLang::ZhCn);

    // 2) 未做任何修改直接点确定（strict no-op）：不得污染 dirty 或压入撤销栈
    let undo_before = app.undo.undo_label().map(str::to_string);
    app.apply_format_dialog();
    assert!(!app.dialogs.format.fmt_dlg);
    assert!(!app.wb.dirty, "未改动时确认格式对话框不得标记 dirty");
    assert_eq!(app.undo.undo_label().map(str::to_string), undo_before);

    // 3) 应用组合增强格式：特殊->单位:亿元 + 旋转33° + 上标 + 背景色 + lightUp 图案 + 楷体
    let kind_light_up = sheetcore::style_ext::SimpleFillPattern::from_ooxml_name("lightUp");
    app.open_format_dialog();
    {
        let dlg = &mut app.dialogs.format;
        dlg.fmt_state.format = "0!.00,,\"亿元\"".into();
        dlg.fmt_touched.format = true;
        dlg.fmt_state.rotation = 33;
        dlg.fmt_touched.rotation = true;
        dlg.fmt_state.font = "楷体".into();
        dlg.fmt_touched.font = true;
        dlg.fmt_state.vert_align = 1; // 上标
        dlg.fmt_touched.vert_align = true;
        dlg.fmt_state.fill = Some([255, 242, 204]);
        dlg.fmt_touched.fill = true;
        dlg.fmt_state.pattern_style = kind_light_up;
        dlg.fmt_touched.pattern_style = true;
        dlg.fmt_state.pattern_color = [68, 114, 196];
        dlg.fmt_touched.pattern_color = true;
    }
    app.apply_format_dialog();
    assert!(app.wb.dirty);
    assert_eq!(app.wb.display_cell(0, 0, 0), "0.01亿元");
    assert_eq!(app.ctl_state("NumberFormat").text.as_deref(), Some("单位：亿元"));

    // 验证重开 Ctrl+1 能精确回显全部增强字段
    app.open_format_dialog();
    assert_eq!(app.dialogs.format.fmt_num_cat, 10);
    assert_eq!(
        app.dialogs.format.fmt_num_special_group,
        sheetcore::number_format_catalog::SPECIAL_UNIT_GROUP_IDX
    );
    assert_eq!(app.dialogs.format.fmt_state.rotation, 33);
    assert_eq!(app.dialogs.format.fmt_state.font, "楷体");
    assert_eq!(app.dialogs.format.fmt_state.vert_align, 1);
    assert_eq!(app.dialogs.format.fmt_state.fill, Some([255, 242, 204]));
    assert_eq!(app.dialogs.format.fmt_state.pattern_style, kind_light_up);
    assert_eq!(app.dialogs.format.fmt_state.pattern_color, [68, 114, 196]);
    app.cancel_format_dialog();

    // 4) 仅修改背景色时保持现有图案不丢失
    app.open_format_dialog_on_tab(4);
    app.dialogs.format.fmt_state.fill = Some([226, 239, 218]);
    app.dialogs.format.fmt_touched.fill = true;
    app.apply_format_dialog();
    {
        let sid = app.wb.sheet(0).style_of(0, 0);
        let pat = app.wb.styles.effective_pattern_of(sid).expect("仅换背景色应保留图案");
        assert_eq!(pat.kind, "lightUp");
        assert_eq!(pat.fg, Some([68, 114, 196]));
        assert_eq!(pat.bg, Some([226, 239, 218]));
    }

    // 5) 混合选区检测：A1:B1（A1 有上标+图案，B1 为默认样式）必须标出 vert_align / pattern_style 混合
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.open_format_dialog();
    assert!(app.dialogs.format.fmt_mixed.vert_align);
    assert!(app.dialogs.format.fmt_mixed.pattern_style);
    assert!(app.dialogs.format.fmt_mixed.rotation);
    app.cancel_format_dialog();
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    // 6) 撤销与重做：回退仅换背景色 -> 回退整套增强格式 -> 再重做恢复
    assert!(app.apply_undo(false));
    assert_eq!(
        app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).fill,
        Some([255, 242, 204])
    );
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.display_cell(0, 0, 0), "1000000");
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).vert_align, 0);
    assert!(app.wb.styles.effective_pattern_of(app.wb.sheet(0).style_of(0, 0)).is_none());
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.display_cell(0, 0, 0), "0.01亿元");
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).vert_align, 1);
    assert!(app.wb.styles.effective_pattern_of(app.wb.sheet(0).style_of(0, 0)).is_some());

    // 7) .xlsx 保存并重开 -> 再次渲染网格与 Ctrl+1 回显 -> 清除外部加载图案并校验
    let xlsx_path = env.path("format_cells_enhanced.xlsx");
    sheetcore::xlsx::save(&xlsx_path, &app.wb).expect("保存增强格式工作簿");
    let reloaded = sheetcore::xlsx::load(&xlsx_path).expect("重载增强格式工作簿");
    app.wb = reloaded;
    app.undo.clear();
    assert_eq!(app.wb.display_cell(0, 0, 0), "0.01亿元");
    app.open_format_dialog();
    assert_eq!(app.dialogs.format.fmt_num_cat, 10);
    assert_eq!(app.dialogs.format.fmt_state.vert_align, 1);
    assert_eq!(app.dialogs.format.fmt_state.rotation, 33);
    assert_eq!(app.dialogs.format.fmt_state.fill, Some([255, 242, 204]));
    assert_eq!(app.dialogs.format.fmt_state.pattern_style, kind_light_up);
    assert_eq!(app.dialogs.format.fmt_state.pattern_color, [68, 114, 196]);
    // 清除重载后的外部图案，保留背景色
    app.dialogs.format.fmt_state.pattern_style = 0;
    app.dialogs.format.fmt_touched.pattern_style = true;
    app.apply_format_dialog();
    {
        let sid = app.wb.sheet(0).style_of(0, 0);
        assert!(app.wb.styles.effective_pattern_of(sid).is_none(), "选择无图案必须清除外部加载图案");
        assert_eq!(app.wb.styles.get(sid).fill, Some([255, 242, 204]));
    }

    // 8) 受保护工作表未授予 FormatCells 权限时拒写且零状态残留
    let mut prot = sheetcore::protection::SheetProtection::new_with_password("pw");
    prot.perms.format_cells = false;
    app.wb.sheet_mut(0).protection = Some(prot);
    let sid_before = app.wb.sheet(0).style_of(0, 0);
    let undo_id_before = app.undo.top_undo_id();
    app.open_format_dialog();
    app.dialogs.format.fmt_state.format = "0!.0,\"万元\"".into();
    app.dialogs.format.fmt_touched.format = true;
    app.dialogs.format.fmt_state.vert_align = 2;
    app.dialogs.format.fmt_touched.vert_align = true;
    app.apply_format_dialog();
    assert_eq!(app.wb.sheet(0).style_of(0, 0), sid_before, "受保护表拒写不得改样式");
    assert_eq!(app.undo.top_undo_id(), undo_id_before, "受保护表拒写不得压入撤销");
    assert_eq!(app.wb.display_cell(0, 0, 0), "0.01亿元");
}

#[test]
fn format_cells_mixed_pattern_edits_preserve_untouched_dimensions() {
    use sheetcore::style::CellStyle;
    use sheetcore::style_ext::SimpleFillPattern;
    let env = crate::test_env::TestEnv::new("format_cells_mixed_pattern");
    let mut app = wps_app(&egui::Context::default());
    let kinds = ["darkVertical", "lightGrid"];
    let inks = [[192, 0, 0], [0, 0, 192]];
    let bases = [[240, 250, 210], [250, 210, 240]];
    for i in 0..2 {
        let id = app.wb.styles.intern(CellStyle {
            fill: Some(bases[i]),
            fill_pattern: Some(SimpleFillPattern {
                kind: SimpleFillPattern::from_ooxml_name(kinds[i]),
                fg: inks[i],
            }),
            ..Default::default()
        });
        app.wb.sheet_mut(0).set_style(0, i as u32, id);
    }
    for c in 0..3 {
        app.wb.sheet_mut(0).set(0, c, Cell { value: Value::Number(c as f64), formula: None });
    }
    app.sel = (0, 0);
    app.sel_end = (0, 2);
    app.open_format_dialog_on_tab(4);
    assert!(app.dialogs.format.fmt_mixed.pattern_color && app.dialogs.format.fmt_mixed.pattern_style);
    app.dialogs.format.fmt_state.fill = Some([11, 22, 33]);
    app.dialogs.format.fmt_touched.fill = true;
    app.apply_format_dialog();
    for i in 0..2 {
        let p = app.wb.styles.effective_pattern_of(app.wb.sheet(0).style_of(0, i as u32)).unwrap();
        assert_eq!((p.kind.as_str(), p.fg, p.bg), (kinds[i], Some(inks[i]), Some([11, 22, 33])));
    }
    let plain = app.wb.sheet(0).style_of(0, 2);
    assert!(app.wb.styles.effective_pattern_of(plain).is_none());
    assert_eq!(app.wb.styles.get(plain).fill, Some([11, 22, 33]));
    for xml in [
        office_clipboard::selection_xmlss(&app.wb, 0, (0, 0, 0, 2)),
        office_clipboard::selection_xmlss_filtered(&app.wb, 0, (0, 0, 0, 2), &[0]),
        office_clipboard::sparse_column_xmlss(&app.wb, 0, (0, 0, 1_048_575, 2)).unwrap(),
    ] {
        for (pat, ink) in [("VertStripe", "#C00000"), ("ThinHorzCross", "#0000C0")] {
            assert!(xml.contains(&format!(
                r##"ss:Pattern="{pat}" ss:Color="#0B1621" ss:PatternColor="{ink}""##
            )));
        }
    }
    assert!(app.apply_undo(false));
    let path = env.path("mixed-pattern.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.undo.clear();

    // A plain primary selection cannot suppress edits on a disjoint patterned cell.
    app.sel = (0, 2);
    app.sel_end = app.sel;
    app.doc.view.extra_sel.push((0, 0, 0, 0));
    app.open_format_dialog_on_tab(4);
    app.dialogs.format.fmt_state.pattern_color = [7, 8, 9];
    app.dialogs.format.fmt_touched.pattern_color = true;
    app.apply_format_dialog();
    let changed = app.wb.styles.effective_pattern_of(app.wb.sheet(0).style_of(0, 0)).unwrap();
    assert_eq!((changed.kind.as_str(), changed.fg, changed.bg), (kinds[0], Some([7, 8, 9]), Some(bases[0])));
    assert!(app.wb.styles.effective_pattern_of(app.wb.sheet(0).style_of(0, 2)).is_none());
    app.doc.view.extra_sel.clear();
    assert!(app.apply_undo(false));

    // The active cell is now plain. A color-only edit still reaches the patterned
    // cells and the large selection goes through the cached remapping path.
    app.sel = (0, 2);
    app.sel_end = (400, 0);
    app.open_format_dialog_on_tab(4);
    app.dialogs.format.fmt_state.pattern_color = [17, 93, 111];
    app.dialogs.format.fmt_touched.pattern_color = true;
    app.apply_format_dialog();
    for i in 0..2 {
        let p = app.wb.styles.effective_pattern_of(app.wb.sheet(0).style_of(0, i as u32)).unwrap();
        assert_eq!((p.kind.as_str(), p.fg, p.bg), (kinds[i], Some([17, 93, 111]), Some(bases[i])));
    }
    assert!(app.wb.styles.effective_pattern_of(app.wb.sheet(0).style_of(0, 2)).is_none());
    assert!(app.apply_undo(false));

    // Clearing the pattern must recover each imported bgColor, never the
    // compatibility foreground cached in CellStyle.fill by the XLSX loader.
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.open_format_dialog_on_tab(4);
    app.dialogs.format.fmt_state.pattern_style = 0;
    app.dialogs.format.fmt_touched.pattern_style = true;
    app.apply_format_dialog();
    for i in 0..2 {
        let id = app.wb.sheet(0).style_of(0, i as u32);
        assert!(app.wb.styles.effective_pattern_of(id).is_none());
        assert_eq!(app.wb.styles.get(id).fill, Some(bases[i]));
    }
}

#[test]
fn format_cells_imported_pattern_colors_survive_independent_edits() {
    use sheetcore::style_ext::{FillPattern, SimpleFillPattern};
    let env = crate::test_env::TestEnv::new("format_cells_imported_pattern");
    let mut app = wps_app(&egui::Context::default());
    let pat = FillPattern {
        kind: "lightGrid".into(),
        fg_theme: Some((4, 0.25)),
        bg_indexed: Some(13),
        ..Default::default()
    };
    let id = app.wb.styles.intern_with_ext(Default::default(), Default::default(), Some(pat), false);
    for c in 0..3 {
        app.wb.sheet_mut(0).set(0, c, Cell { value: Value::Number(42.0), formula: None });
        app.wb.sheet_mut(0).set_style(0, c, id);
    }
    let path = env.path("theme-indexed.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    // A peer only receives CellStyle. Verify the imported fill survives this
    // transport both after a font-only edit and when undo restores the old XF.
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.apply_style(|s| s.bold = true);
    for is_bold in [true, false] {
        if !is_bold {
            assert!(app.apply_undo(false));
        }
        let sid = app.wb.sheet(0).style_of(0, 0);
        let style = app.wb.styles.get(sid).clone();
        let (palette, items) = sheetcore::sync::encode_style_palette(&[(0, 0, style)]);
        let json = serde_json::to_vec(&palette).unwrap();
        let received: Vec<sheetcore::style::CellStyle> = serde_json::from_slice(&json).unwrap();
        let mut changes = sheetcore::sync::decode_style_palette(&received, &items).unwrap();
        let mut peer = sheetcore::style::StyleTable::new();
        let peer_id = peer.intern(changes.pop().unwrap().2);
        let ink = app.wb.styles.display_pattern_of(sid).unwrap().fg;
        let imported = peer.effective_pattern_of(peer_id).unwrap();
        assert_eq!(peer.get(peer_id).bold, is_bold);
        assert_eq!((imported.kind.as_str(), imported.fg, imported.bg), ("lightGrid", ink, Some([255, 255, 0])));
    }
    for c in 0..3 {
        app.sel = (0, c);
        app.sel_end = app.sel;
        app.open_format_dialog_on_tab(4);
        let dlg = &mut app.dialogs.format;
        assert_eq!(dlg.fmt_state.fill, Some([255, 255, 0]));
        assert_ne!(dlg.fmt_state.pattern_color, [0; 3]);
        match c {
            0 => {
                dlg.fmt_state.fill = Some([20, 40, 60]);
                dlg.fmt_touched.fill = true;
            }
            1 => {
                dlg.fmt_state.pattern_color = [90, 80, 70];
                dlg.fmt_touched.pattern_color = true;
            }
            _ => {
                dlg.fmt_state.pattern_style = SimpleFillPattern::from_ooxml_name("darkDown");
                dlg.fmt_touched.pattern_style = true;
            }
        }
        app.apply_format_dialog();
    }
    // A later non-fill edit must keep the raw references on the derived style.
    app.sel = (0, 0);
    app.sel_end = (0, 2);
    app.apply_style(|s| s.bold = true);
    let output = env.path("theme-indexed-edited.xlsx");
    sheetcore::xlsx::save(&output, &app.wb).unwrap();
    let wb = sheetcore::xlsx::load(&output).unwrap();
    let pattern = |c| wb.styles.pattern_of(wb.sheet(0).style_of(0, c)).unwrap();
    assert_eq!(pattern(0).fg_theme, Some((4, 0.25)));
    assert_eq!(pattern(0).bg, Some([20, 40, 60]));
    assert_eq!(pattern(0).bg_indexed, None);
    assert_eq!(pattern(1).fg, Some([90, 80, 70]));
    assert_eq!(pattern(1).fg_theme, None);
    assert_eq!(pattern(1).bg_indexed, Some(13));
    assert_eq!(pattern(2).kind, "darkDown");
    assert_eq!(pattern(2).fg_theme, Some((4, 0.25)));
    assert_eq!(pattern(2).bg_indexed, Some(13));
}

#[test]
fn general_long_decimal_auto_rounds_without_hashes_and_col_divider_dblclick_autofits() {
    let _env = crate::test_env::TestEnv::new("general_decimal_and_col_dblclick_autofit");
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();

    let s_big_gen = app.wb.styles.intern(sheetcore::style::CellStyle {
        size: 14.0,
        bold: true,
        ..Default::default()
    });
    let s_multi_gen = app.wb.styles.intern(sheetcore::style::CellStyle {
        size: 14.0,
        bold: true,
        format: "General;General;General;@".into(),
        ..Default::default()
    });
    let s_explicit_wide = app.wb.styles.intern(sheetcore::style::CellStyle {
        size: 14.0,
        bold: true,
        indent: 1,
        format: "#,##0.00000000".into(),
        ..Default::default()
    });
    let s_vmerge_num = app.wb.styles.intern(sheetcore::style::CellStyle {
        size: 12.0,
        bold: true,
        format: "#,##0.000000".into(),
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        // 列 A（72px 默认宽，14pt 粗体）：常规长小数绝不应出现 ###，必须自动收起小数
        sh.set(0, 0, Cell { value: Value::Number(10.0 / 3.0), formula: Some("=10/3".into()) });
        sh.set_style(0, 0, s_big_gen);
        sh.set(1, 0, Cell { value: Value::Number(100.0 / 7.0), formula: None });
        sh.set_style(1, 0, s_multi_gen);
        sh.set(2, 0, Cell { value: Value::Number(-123_456_789_012.0), formula: None });
        sh.set_style(2, 0, s_big_gen);

        // 列 B（45px 窄列 + 显式 8 位小数 + 缩进 1 + 14pt 粗体）：窄列时应显示 ###，双击分隔线后完整展开无 ###
        sh.cols.set(1, 45.0);
        sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(1_234_567.89012345), formula: None });
        sh.set_style(1, 1, s_explicit_wide);

        // 列 C（50px 窄列 + 单列纵向合并 C2:C4）：纵向合并格必须参与列宽自适应
        sh.cols.set(2, 50.0);
        sh.set(1, 2, Cell { value: Value::Number(987_654_321.123456), formula: None });
        sh.set_style(1, 2, s_vmerge_num);
        sh.merges.push((1, 2, 3, 2));

        // 列 D（280px 宽列 + 14pt 粗体）：常规长小数最多 15 位有效数字且绝不溢出为超长 ###
        sh.cols.set(3, 280.0);
        sh.set(0, 3, Cell { value: Value::Number(10.0 / 3.0), formula: Some("=10/3".into()) });
        sh.set_style(0, 3, s_big_gen);
    }

    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 800.0));
    let mut t_sec = 0.0f64;
    let mut render = |app: &mut SheetApp, events: Vec<egui::Event>| -> Vec<(String, egui::Pos2)> {
        t_sec += 0.05;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t_sec),
                events,
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, &mut frame),
        );
        let mut items = Vec::new();
        for cs in &out.shapes {
            collect_shape_texts_with_pos(std::slice::from_ref(&cs.shape), &mut items);
        }
        items
    };

    // 首帧渲染：列 A（窄）与列 D（宽）的常规长小数都不得变成 ###；列 B（窄显式格式）应显示 ###
    let _ = render(&mut app, vec![]);
    let texts_before = render(&mut app, vec![]);
    let (grid_x0, body_y0, col_hdr_mid_y) = {
        let snap = app
            .interaction
            .last_grid_hit
            .as_ref()
            .expect("首帧渲染后应写入 GridHitSnapshot");
        (snap.body.x, snap.body.y, (snap.rect.min.y + snap.body.y) * 0.5)
    };
    let col_a_end = grid_x0 + app.wb.sheet(0).cols.size(0);
    let col_b_end = col_a_end + app.wb.sheet(0).cols.size(1);
    let col_c_end = col_b_end + app.wb.sheet(0).cols.size(2);

    // 校验列 A 常规长小数自动收起，无 ###（14pt 粗体在默认 20px 首行中垂直居中顶边可略高于 body_y0 ~1px）
    let col_a_texts: Vec<&str> = texts_before
        .iter()
        .filter(|(_, p)| p.x >= grid_x0 && p.x < col_a_end && p.y >= body_y0 - 4.0)
        .map(|(t, _)| t.as_str())
        .collect();
    assert!(
        col_a_texts.iter().any(|t| t.starts_with("3.33")),
        "列 A 14pt 粗体常规长小数应自动收起小数而非显示 ###: {col_a_texts:?}"
    );
    assert!(
        col_a_texts.iter().any(|t| t.starts_with("14.2")),
        "列 A 多段常规格式应自动收起小数: {col_a_texts:?}"
    );
    assert!(
        !col_a_texts.iter().any(|t| t.contains('#')),
        "列 A 常规格式不得出现 ###: {col_a_texts:?}"
    );

    // 校验列 D 宽列常规长小数精确保留 15 位有效数字且无 ###
    let col_d_texts: Vec<&str> = texts_before
        .iter()
        .filter(|(_, p)| p.x >= col_c_end && p.y >= body_y0 - 4.0)
        .map(|(t, _)| t.as_str())
        .collect();
    assert!(
        col_d_texts.iter().any(|t| *t == "3.33333333333333"),
        "列 D 宽列应精确显示 15 位有效数字且无浮点尾噪/井号: {col_d_texts:?}"
    );
    assert!(
        !col_d_texts.iter().any(|t| t.contains('#')),
        "列 D 宽列不得出现超长井号: {col_d_texts:?}"
    );

    // 校验列 B 窄列在自适应前确实出现 ###
    let col_b_before: Vec<&str> = texts_before
        .iter()
        .filter(|(_, p)| p.x >= col_a_end && p.x < col_b_end && p.y >= body_y0 - 4.0)
        .map(|(t, _)| t.as_str())
        .collect();
    assert!(
        col_b_before.iter().any(|t| t.starts_with('#')),
        "列 B 显式 8 位小数窄列自适应前应显示 ###: {col_b_before:?}"
    );

    // 模拟真实鼠标双击列 B 右侧分隔线偏右 2px（此前该区域是死区，双击无反应）
    let dbl_pos = egui::pos2(col_b_end + 2.0, col_hdr_mid_y);
    for _click in 0..2 {
        let _ = render(
            &mut app,
            vec![
                egui::Event::PointerMoved(dbl_pos),
                egui::Event::PointerButton {
                    pos: dbl_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let _ = render(
            &mut app,
            vec![
                egui::Event::PointerMoved(dbl_pos),
                egui::Event::PointerButton {
                    pos: dbl_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
    let col_b_w_after = app.wb.sheet(0).cols.size(1);
    assert!(
        col_b_w_after > 150.0,
        "双击列 B 分隔线偏右 2px 必须触发自适应扩宽，实际宽度={col_b_w_after}"
    );

    // 扩宽后重新渲染：列 B 必须完整显示 1,234,567.89012345 且不再出现 ###
    let texts_after = render(&mut app, vec![]);
    let col_b_end_after = col_a_end + col_b_w_after;
    let col_b_after: Vec<&str> = texts_after
        .iter()
        .filter(|(_, p)| p.x >= col_a_end && p.x < col_b_end_after && p.y >= body_y0 - 4.0)
        .map(|(t, _)| t.as_str())
        .collect();
    assert!(
        col_b_after.iter().any(|t| *t == "1,234,567.89012345"),
        "列 B 双击自适应后应完整显示显式小数: {col_b_after:?}"
    );
    assert!(
        !col_b_after.iter().any(|t| t.contains('#')),
        "列 B 双击自适应后不得残留 ###: {col_b_after:?}"
    );

    // 校验单列纵向合并 C2:C4 自适应扩宽并消除 ###
    app.autofit_col(&ctx, 2);
    assert!(
        app.wb.sheet(0).cols.size(2) > 130.0,
        "单列纵向合并的显式数值必须参与列宽自适应，实际={}",
        app.wb.sheet(0).cols.size(2)
    );
    let texts_c = render(&mut app, vec![]);
    let col_c_start = col_a_end + app.wb.sheet(0).cols.size(1);
    let col_c_end_after = col_c_start + app.wb.sheet(0).cols.size(2);
    let col_c_after: Vec<&str> = texts_c
        .iter()
        .filter(|(_, p)| p.x >= col_c_start && p.x < col_c_end_after && p.y >= body_y0 - 4.0)
        .map(|(t, _)| t.as_str())
        .collect();
    assert!(
        col_c_after.iter().any(|t| *t == "987,654,321.123456"),
        "列 C 纵向合并数值自适应后应完整显示: {col_c_after:?}"
    );
    assert!(!col_c_after.iter().any(|t| t.contains('#')));

    // 撤销列 C、列 B 自适应：列 B 必须恢复原宽 45px
    assert!(app.apply_undo(false));
    assert!(app.apply_undo(false));
    assert!((app.wb.sheet(0).cols.size(1) - 45.0).abs() < 0.1);
}

#[test]
fn goto_blanks_respects_rejected_cell_edit() {
    let _env = crate::test_env::TestEnv::new("goto-rejected-edit");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    app.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: sheetcore::dv::DvKind::Whole,
        op: sheetcore::dv::DvOp::Between,
        f1: "1".into(),
        f2: "100".into(),
        error_style: sheetcore::dv::DvStyle::Stop,
        ..Default::default()
    });
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.), formula: None });
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    app.begin_edit(Some("999".into()));
    let before = app.sel_rects();
    app.select_special(crate::wps_menus::SpecialTarget::Blanks);
    assert!(app.editing.is_some() || app.editor.dv_alert.is_some());
    assert_eq!(app.sel_rects(), before);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.));
}

#[test]
fn goto_blanks_keeps_finite_ranges_near_sheet_edges() {
    use sheetcore::sync::{MAX_COLS, MAX_ROWS};
    let _env = crate::test_env::TestEnv::new("goto-blanks-near-edges");
    let ctx = egui::Context::default();
    for (r, c, dr, dc) in [
        (MAX_ROWS - 1, 0, 0, 2),
        (0, MAX_COLS - 1, 2, 0),
        (1_048_099, 0, 2, 0),
        (MAX_ROWS - 4, 0, 2, 0),
        (0, 16_000, 0, 2),
        (0, MAX_COLS - 4, 0, 2),
    ] {
        let mut app = wps_app(&ctx);
        app.wb.sheet_mut(0).set(r, c, Cell { value: Value::Number(1.), formula: None });
        app.sel = (r, c);
        app.sel_end = (r + dr, c + dc);
        app.select_special(crate::wps_menus::SpecialTarget::Blanks);
        assert_eq!(
            app.sel_rects(), vec![(r + dr / 2, c + dc / 2, r + dr, c + dc)],
            "有限选区不应按已用范围裁剪，{}", app.status
        );
    }
    // 两个方向均完全落在已用范围外，避免被错误地裁剪为空集。
    for (r, c, dr, dc) in [(MAX_ROWS - 1, 0, 0, 2), (0, MAX_COLS - 1, 2, 0)] {
        let mut app = wps_app(&ctx);
        app.sel = (r, c);
        app.sel_end = (r + dr, c + dc);
        app.select_special(crate::wps_menus::SpecialTarget::Blanks);
        assert!(app.status.contains('3'), "{}", app.status);
        assert_eq!(app.sel_rect(), (r, c, r + dr, c + dc));
    }
    let mut app = wps_app(&ctx);
    app.wb.sheet_mut(0).set(1, 5, Cell { value: Value::Number(1.), formula: None });
    app.sel = (1, 2);
    app.sel_end = (1, MAX_COLS - 1);
    app.select_special(crate::wps_menus::SpecialTarget::Blanks);
    assert_eq!(app.sel_rects(), vec![(1, 2, 1, 4)], "直达最右列时仍按已用范围裁剪");
}

#[test]
fn goto_blanks_11738_col_semantics_edge_cases_and_partial_column_clip() {
    let _env = crate::test_env::TestEnv::new("goto-blanks-11738-semantics");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    // 1) 11,738-row x 1-col alternating blanks (even rows populated, odd rows blank) -> 5,869 disjoint blank rects
    {
        let sh = app.wb.sheet_mut(0);
        for r in (0..11_738u32).step_by(2) {
            sh.set(
                r,
                0,
                Cell {
                    value: Value::Text(format!("G{}", r / 2).into()),
                    formula: None,
                },
            );
        }
    }
    let rev_before = app.doc.view.extra_sel_rev;
    app.sel = (0, 0);
    app.sel_end = (11_737, 0);
    app.doc.view.extra_sel.clear();
    let t0 = std::time::Instant::now();
    app.select_special(crate::wps_menus::SpecialTarget::Blanks);
    let elapsed = t0.elapsed();
    assert_eq!(app.sel, (1, 0), "first blank should be A2");
    assert_eq!(app.sel_end, (1, 0));
    assert_eq!(app.doc.view.extra_sel.len(), 5_868, "remaining 5,868 disjoint blank rects");
    assert_eq!(app.doc.view.extra_sel.last(), Some(&(11_737, 0, 11_737, 0)));
    assert!(app.doc.view.extra_sel_rev > rev_before, "extra_sel_rev must bump");
    assert!(
        app.status.contains("5869"),
        "status should report exact 5869 blanks: {}",
        app.status
    );
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "sparse Go To Blanks on 11,738 rows took too long: {elapsed:?}"
    );

    // 2) Partial-column selection A2:A1048576 (r1 > 0, r2 == MAX_ROWS - 1) must clip to used_mr (11,736) instead of failing 500k cap
    app.sel = (1, 0);
    app.sel_end = (1_048_575, 0);
    app.doc.view.extra_sel.clear();
    app.select_special(crate::wps_menus::SpecialTarget::Blanks);
    assert_eq!(app.sel, (1, 0));
    assert_eq!(app.doc.view.extra_sel.len(), 5_867, "odd rows 1..=11,735 = 5,868 blanks (1 + 5,867 extra)");
    assert_eq!(app.doc.view.extra_sel.last(), Some(&(11_735, 0, 11_735, 0)));
    assert!(app.status.contains("5868"), "partial-column clip failed: {}", app.status);

    // 3) Overlapping multi-selection search_rects must deduplicate without double-counting blanks
    app.sel = (0, 0);
    app.sel_end = (9, 0);
    app.doc.view.extra_sel = vec![(4, 0, 13, 0)];
    app.select_special(crate::wps_menus::SpecialTarget::Blanks);
    assert_eq!(app.sel_rects().len(), 7, "rows 1,3,5,7,9,11,13 = 7 unique blanks");
    assert!(app.status.contains("7"), "overlapping search rects must not double-count: {}", app.status);

    // 4) Formula returning "", formatted empty cell, non-empty merge, and empty merge semantics on column B
    let bold_sid = {
        let mut st = app.wb.styles.get(0).clone();
        st.bold = true;
        app.wb.styles.intern(st)
    };
    {
        let sh = app.wb.sheet_mut(0);
        // B1: formula returning "" -> NOT blank
        sh.set(
            0,
            1,
            Cell {
                value: Value::Text("".into()),
                formula: Some("=\"\"".into()),
            },
        );
        // B2: formatted empty cell -> IS blank
        sh.set_style(1, 1, bold_sid);
        // B3:B4: non-empty merge -> neither anchor nor interior is blank
        sh.set(2, 1, Cell { value: Value::Text("M".into()), formula: None });
        sh.merges.merge_range(2, 1, 3, 1);
        // B5:B6: empty merge -> anchor B5 IS blank, interior B6 is NOT blank
        sh.merges.merge_range(4, 1, 5, 1);
        // B7: plain blank -> IS blank
        // B8: number -> NOT blank
        sh.set(7, 1, Cell { value: Value::Number(42.0), formula: None });
    }
    app.sel = (0, 1);
    app.sel_end = (7, 1);
    app.doc.view.extra_sel.clear();
    app.select_special(crate::wps_menus::SpecialTarget::Blanks);
    let mut got = app.sel_rects();
    got.sort_unstable();
    assert_eq!(
        got,
        vec![(1, 1, 1, 1), (4, 1, 4, 1), (6, 1, 6, 1)],
        "expected formatted empty B2, empty merge anchor B5, and blank B7 only"
    );
    assert!(app.status.contains("3"), "expected 3 blanks: {}", app.status);
}

#[test]
fn goto_blanks_11738_post_locate_ctrl_enter_style_delete_and_predicates() {
    let _env = crate::test_env::TestEnv::new("goto-blanks-11738-post-locate");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    {
        let sh = app.wb.sheet_mut(0);
        for r in (0..11_738u32).step_by(2) {
            sh.set(
                r,
                0,
                Cell {
                    value: Value::Number(f64::from(r + 1)),
                    formula: None,
                },
            );
        }
        // Unrelated DV / hyperlink / merge in column D so selection predicates exercise non-empty collections
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 3, 11_737, 3)],
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "100".into(),
            ..Default::default()
        });
        sh.hyperlinks.insert(
            (10, 3),
            sheetcore::hyperlinks::Hyperlink {
                target: "https://example.com".into(),
                external: true,
                ..Default::default()
            },
        );
        sh.merges.merge_range(10, 3, 11, 3);
    }

    // Select A1:A11738 -> Go To Blanks (5,869 disjoint rects)
    app.sel = (0, 0);
    app.sel_end = (11_737, 0);
    app.doc.view.extra_sel.clear();
    app.select_special(crate::wps_menus::SpecialTarget::Blanks);
    assert_eq!(app.sel_rects().len(), 5_869);

    // Predicates on K=5,869 disjoint rects must return exact answers quickly via SelectionIndex
    let t_pred = std::time::Instant::now();
    assert!(!app.selection_has_dv());
    assert!(!app.selection_has_hyperlink());
    assert!(!app.selection_has_merge());
    assert!(!app.selection_has_pictures_or_textboxes());
    assert!(
        t_pred.elapsed() < std::time::Duration::from_secs(1),
        "selection predicates on 5,869 rects too slow: {:?}",
        t_pred.elapsed()
    );

    // Classic finance flow: type =A1 and Ctrl+Enter to fill all 5,869 blank rects
    let (ar, ac) = app.sel;
    let prev = sheetcore::cell_name(ar.saturating_sub(1), ac);
    app.begin_edit(Some(format!("={prev}")));
    let t_fill = std::time::Instant::now();
    assert!(app.commit_edit_fill_selection(), "Ctrl+Enter formula fill failed: {}", app.status);
    assert!(
        t_fill.elapsed() < std::time::Duration::from_secs(5),
        "Ctrl+Enter fill across 5,869 blanks too slow: {:?}",
        t_fill.elapsed()
    );
    assert_eq!(app.wb.sheet(0).formula_of(1, 0), Some("=A1"));
    assert_eq!(app.wb.sheet(0).formula_of(5_001, 0), Some("=A5001"));
    assert_eq!(app.wb.sheet(0).formula_of(11_737, 0), Some("=A11737"));
    assert_eq!(app.doc.view.extra_sel.len(), 5_868, "Ctrl+Enter must preserve multi-selection");

    // Bold styling across all 5,869 disjoint rects (O(K log K) disjoint fast-path in apply_style_cached)
    let t_style = std::time::Instant::now();
    app.apply_style(|s| s.bold = true);
    assert!(
        t_style.elapsed() < std::time::Duration::from_secs(2),
        "apply_style across 5,869 rects too slow: {:?}",
        t_style.elapsed()
    );
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(1, 0)).bold);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(5_001, 0)).bold);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(11_737, 0)).bold);
    assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);

    // fmt_mixed_for_rect on 11,738-row column detects mixed bold cleanly
    let mixed = crate::cell_edit_ops::fmt_mixed_for_rect(&app.wb, 0, 0, 0, 11_737, 0);
    assert!(mixed.bold, "column A has mixed bold after styling blanks");
    let uniform = crate::cell_edit_ops::fmt_mixed_for_rect(&app.wb, 0, 0, 1, 11_737, 1);
    assert!(!uniform.bold, "column B is uniformly unstyled");

    // Fast literal DV check on 5,869 rects without whole-workbook clone
    app.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(0, 0, 11_737, 0)],
        kind: sheetcore::dv::DvKind::Whole,
        op: sheetcore::dv::DvOp::Between,
        f1: "1".into(),
        f2: "100".into(),
        error_style: sheetcore::dv::DvStyle::Stop,
        ..Default::default()
    });
    assert!(app.selection_has_dv());
    app.begin_edit(Some("999".into()));
    assert!(!app.commit_edit_fill_selection(), "Stop DV must reject 999");
    app.cancel_edit();
    app.begin_edit(Some("50".into()));
    let t_dv = std::time::Instant::now();
    assert!(app.commit_edit_fill_selection(), "valid literal 50 must pass DV: {}", app.status);
    assert!(
        t_dv.elapsed() < std::time::Duration::from_secs(3),
        "literal Ctrl+Enter with DV across 5,869 rects too slow: {:?}",
        t_dv.elapsed()
    );
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(50.0));
    assert_eq!(app.wb.sheet(0).value(11_737, 0), Value::Number(50.0));

    // Delete / ClearContents across all 5,869 disjoint rects
    let t_del = std::time::Instant::now();
    app.clear_rects(ClearPart::Contents);
    assert!(
        t_del.elapsed() < std::time::Duration::from_secs(2),
        "clear_rects across 5,869 rects too slow: {:?}",
        t_del.elapsed()
    );
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(11_737, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0), "non-blank even rows preserved");
}

#[test]
fn polished_dialogs_render_cleanly_across_themes_and_tabs() {
    let env = crate::test_env::TestEnv::new("polished-dialogs-ui");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));
    let csv_path = env.path("sample_accounts.csv");
    std::fs::write(&csv_path, "账号,客户名称,金额\n001234567890123456,华东分部,1280.50\n").unwrap();

    // 预置数据供分列预览、条件格式、透视表选项使用
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("甲,乙,丙".into()), formula: None });
    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
    app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Text("华东".into()), formula: None });
    app.wb.sheet_mut(0).set(1, 1, Cell { value: Value::Number(100.0), formula: None });
    let pivot = sheetcore::pivot_engine::PivotTableModel {
        id: 1,
        name: "数据透视表1".into(),
        source_sheet: "Sheet1".into(),
        source_sheet_id: Some(app.wb.sheet(0).identity),
        target_sheet: 0,
        anchor: (4, 0),
        rect: (4, 0, 5, 1),
        spec: sheetcore::pivot_multi::PivotSpec2 {
            source: (0, 0, 1, 1),
            rows: vec![sheetcore::pivot_multi::AxisField::plain(0)],
            cols: Vec::new(),
            values: Vec::new(),
            filters: Vec::new(),
            layout: sheetcore::pivot_multi::PivotLayout::default(),
        },
        options: sheetcore::pivot_engine::PivotTableOptions::default(),
        last_source_rev: 0,
        imported_part: None,
        imported_cache: None,
        source_name: None,
        modified: false,
        preserved_formats_xml: None,
        preserved_cf_xml: None,
        preserved_chart_formats_xml: None,
        last_meta: sheetcore::pivot_engine::PivotGridMeta::default(),
    };
    app.wb.pivots.push(pivot);

    let run_once = |ctx: &egui::Context, f: &mut dyn FnMut(&egui::Context)| {
        let input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| f(ctx));
        assert!(!out.shapes.is_empty(), "dialog should paint shapes");
    };

    let prev_theme = crate::theme::current_theme();
    for th in [
        crate::theme::AppTheme::Light,
        crate::theme::AppTheme::Dark,
        crate::theme::AppTheme::HighContrast,
    ] {
        crate::theme::set_current_theme(th);

        // 1. 导入 CSV 文本向导
        app.open_csv_dialog(&csv_path);
        app.dialogs.data.csv_dlg.as_mut().unwrap().wait_preview();
        run_once(&ctx, &mut |c| app.csv_dlg_ui(c));
        app.dialogs.data.csv_dlg = None;

        // 2. 导出 CSV / 文本
        app.dialogs.data.csv_export_dlg = Some(CsvExportDlg::default());
        run_once(&ctx, &mut |c| crate::doc_io::dialogs::csv_export_dialog(&mut *app, c));
        app.dialogs.data.csv_export_dlg = None;

        // 3. 页面设置 4 页签（且未拖动页边距时不改变 float 相等性）
        let orig_page = app.wb.sheet(0).page.clone();
        app.open_page_setup();
        for tab in 0u8..4 {
            ctx.data_mut(|d| d.insert_temp(egui::Id::new("page_setup_active_tab"), tab));
            run_once(&ctx, &mut |c| app.page_setup_dialog(c));
        }
        assert_eq!(
            app.dialogs.page_setup.page_setup_draft, orig_page,
            "未改动页边距时不应因毫米/英寸换算产生漂移"
        );
        app.cancel_page_setup();

        // 4. 选择性粘贴
        app.dialogs.cell_sheet.paste_special = true;
        run_once(&ctx, &mut |c| app.draw_paste_special_wps(c));
        app.dialogs.cell_sheet.paste_special = false;

        // 5. 条件格式规则管理器
        app.dialogs.cell_sheet.cf_mgr = true;
        run_once(&ctx, &mut |c| app.cf_manager(c));
        app.dialogs.cell_sheet.cf_mgr = false;

        // 6. 排序提醒 + 多级排序 + 分列
        let mut warn = SortWarnDlg {
            owner: (1, 1),
            current_rect: (0, 0, 1, 0),
            expanded_rect: (0, 0, 1, 1),
            expand: true,
            action: SortWarnAction::Quick { col: 0, asc: true },
        };
        run_once(&ctx, &mut |c| {
            let _ = crate::data_dialogs_ui::show_sort_warn_dialog(c, &mut warn);
        });
        for tab in [0u8, 1u8] {
            let mut data_dlg = DataDlg {
                tab,
                keys: vec![(0, true, true), (1, false, false)],
                header: true,
                case_sensitive: false,
                sort_mode: 0,
                custom: String::new(),
                sort_by_row: false,
                sort_color_rgb: None,
                sort_icon: None,
                delim: ",".into(),
                extra_delims: String::new(),
                quote: true,
                merge_consecutive: false,
                detect_types: true,
                split_fixed: false,
                widths: String::new(),
                destination: String::new(),
                col_modes: String::new(),
            };
            run_once(&ctx, &mut |c| {
                let _ = crate::data_dialogs_ui::show_data_dialog(
                    c,
                    &mut crate::data_dialogs_ui::DataDialogCtx {
                        split_warning: None,
                        dlg: &mut data_dlg,
                        wb: &app.wb,
                        sheet_idx: 0,
                        sel: (0, 0),
                        sel_rect: (0, 0, 1, 1),
                    },
                );
            });
        }

        // 7. 数据验证 + 超链接
        app.open_dv_dialog();
        run_once(&ctx, &mut |c| app.dv_dialog(c));
        app.dialogs.data.dv_edit = None;

        app.open_hyperlink_dialog();
        run_once(&ctx, &mut |c| app.hyperlink_dialog(c));
        app.dialogs.cell_sheet.hyper_dlg = None;

        // 8. 数据透视表选项 6 页签
        app.pivot_ui.options_pivot_id = Some(1);
        for tab in 0usize..6 {
            if let Some(d) = app.pivot_ui.options_draft.as_mut() {
                d.tab = tab;
            }
            run_once(&ctx, &mut |c| app.draw_pivot_options_dialog(c));
            if let Some(d) = app.pivot_ui.options_draft.as_mut() {
                d.tab = (tab + 1).min(5);
            }
        }
        app.pivot_ui.options_pivot_id = None;
        app.pivot_ui.options_draft = None;

        // 9. 插入函数
        app.open_fn_wizard();
        run_once(&ctx, &mut |c| app.fn_wizard_dialog(c));
        app.dialogs.formula.fn_wizard = None;
    }
    crate::theme::set_current_theme(prev_theme);
}

#[test]
fn top_right_action_pills_render_and_toggle_cleanly_across_themes() {
    use egui::accesskit::{Role, Toggled};
    let _env = crate::test_env::TestEnv::new("top-right-action-pills");
    let prev_theme = crate::theme::current_theme();
    let prev_lang = crate::i18n::current_lang();

    // 1. 四套主题 × 中英文：验证所有微胶囊变体高度、内容自适应宽度与 6px 非重叠间距
    let pill_ctx = egui::Context::default();
    let pill_screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(720.0, 80.0));
    for theme in crate::theme::AppTheme::ALL {
        crate::theme::set_current_theme(theme);
        for lang in [crate::i18n::AppLang::ZhCn, crate::i18n::AppLang::EnUs] {
            crate::i18n::set_current_lang(lang);
            let mut rects = [Rect::NOTHING; 3];
            let out = pill_ctx.run(
                egui::RawInput {
                    screen_rect: Some(pill_screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.spacing_mut().item_spacing = Vec2::ZERO;
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let cmt = ui_kit::top_bar_action_pill(
                                ui,
                                "test_cmt",
                                crate::i18n::pick("批注", "Comments"),
                                ui_kit::TopBarPillStyle::CommentGhost {
                                    active: true,
                                    count: 12,
                                },
                                "tip",
                            );
                            ui.add_space(crate::tokens::space::M);
                            let ai = ui_kit::top_bar_action_pill(
                                ui,
                                "test_ai",
                                crate::i18n::pick("AI 助手", "AI Assistant"),
                                ui_kit::TopBarPillStyle::AiBrand { active: false },
                                "tip",
                            );
                            ui.add_space(crate::tokens::space::M);
                            let share = ui_kit::top_bar_action_pill(
                                ui,
                                "test_share",
                                crate::i18n::pick("共享中", "Sharing"),
                                ui_kit::TopBarPillStyle::ShareLive {
                                    open: false,
                                    peers: 2,
                                },
                                "tip",
                            );
                            rects = [share.rect, ai.rect, cmt.rect];

                            // 同时覆盖 ShareIdle / ShareAlert 变体渲染
                            ui.add_space(crate::tokens::space::M);
                            let idle = ui_kit::top_bar_action_pill(
                                ui,
                                "test_share_idle",
                                crate::i18n::pick("共享", "Share"),
                                ui_kit::TopBarPillStyle::ShareIdle { open: true },
                                "tip",
                            );
                            ui.add_space(crate::tokens::space::M);
                            let alert = ui_kit::top_bar_action_pill(
                                ui,
                                "test_share_alert",
                                crate::i18n::pick("协作已断开", "Disconnected"),
                                ui_kit::TopBarPillStyle::ShareAlert { open: false },
                                "tip",
                            );
                            assert_eq!(idle.rect.height(), crate::tokens::size::BTN_H);
                            assert_eq!(alert.rect.height(), crate::tokens::size::BTN_H);
                        });
                    });
                },
            );
            assert!(!out.shapes.is_empty());
            for r in rects {
                assert_eq!(r.height(), crate::tokens::size::BTN_H);
                assert!(r.width() > 48.0, "pill width too small: {r:?}");
            }
            assert!(
                rects[1].left() - rects[0].right() >= crate::tokens::space::M - 0.5,
                "Share -> AI gap too small for {theme:?}/{lang:?}: {:?}",
                rects
            );
            assert!(
                rects[2].left() - rects[1].right() >= crate::tokens::space::M - 0.5,
                "AI -> Comments gap too small for {theme:?}/{lang:?}: {:?}",
                rects
            );
            let want_peer_suffix = if lang == crate::i18n::AppLang::EnUs { "· 2" } else { "· 2人" };
            let mut share_texts = Vec::new();
            for clipped in &out.shapes {
                if let egui::Shape::Text(t) = &clipped.shape {
                    if rects[0].contains(t.pos) {
                        share_texts.push(t.galley.text().to_string());
                    }
                }
            }
            assert!(
                share_texts.iter().any(|s| s == want_peer_suffix),
                "expected inline peer suffix '{want_peer_suffix}' inside ShareLive card, got {share_texts:?}"
            );
            // 验证「共享」切换为「共享中 · 12人」时，右侧 AI 助手与批注卡片横坐标 0px 位移
            let mut idle_anchor = [Rect::NOTHING; 2];
            let mut live_anchor = [Rect::NOTHING; 2];
            for (live_mode, dst) in [(false, &mut idle_anchor), (true, &mut live_anchor)] {
                let _ = pill_ctx.run(
                    egui::RawInput {
                        screen_rect: Some(pill_screen),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            ui.spacing_mut().item_spacing = Vec2::ZERO;
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let cmt = ui_kit::top_bar_action_pill(
                                    ui,
                                    "drift_cmt",
                                    crate::i18n::pick("批注", "Comments"),
                                    ui_kit::TopBarPillStyle::CommentGhost { active: false, count: 0 },
                                    "",
                                );
                                ui.add_space(crate::tokens::space::M);
                                let ai = ui_kit::top_bar_action_pill(
                                    ui,
                                    "drift_ai",
                                    crate::i18n::pick("AI 助手", "AI Assistant"),
                                    ui_kit::TopBarPillStyle::AiBrand { active: false },
                                    "",
                                );
                                ui.add_space(crate::tokens::space::M);
                                if live_mode {
                                    let _ = ui_kit::top_bar_action_pill(
                                        ui,
                                        "drift_share",
                                        crate::i18n::pick("共享中", "Sharing"),
                                        ui_kit::TopBarPillStyle::ShareLive { open: false, peers: 12 },
                                        "",
                                    );
                                } else {
                                    let _ = ui_kit::top_bar_action_pill(
                                        ui,
                                        "drift_share",
                                        crate::i18n::pick("共享", "Share"),
                                        ui_kit::TopBarPillStyle::ShareIdle { open: false },
                                        "",
                                    );
                                }
                                *dst = [ai.rect, cmt.rect];
                            });
                        });
                    },
                );
            }
            assert_eq!(idle_anchor[0], live_anchor[0], "AI card must not shift when Share resizes");
            assert_eq!(idle_anchor[1], live_anchor[1], "Comments card must not shift when Share resizes");
        }
    }

    // 2. 真实顶栏集成：验证去重批注数（A1 同格兼有 Note+ThreadedComment + B2 传统 Note => 2）与真实点击切换
    crate::theme::set_current_theme(crate::theme::AppTheme::Light);
    crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = wps_app(&ctx);
    let a1 = sheetcore::model::CellRef::new(0, 0);
    let b2 = sheetcore::model::CellRef::new(1, 1);
    app.wb.sheet_mut(0).notes.insert(
        a1,
        sheetcore::notes::Note {
            r: 0,
            c: 0,
            author: "甲".into(),
            text: "A1 兼容回落".into(),
        },
    );
    app.wb.sheet_mut(0).threads.insert(
        a1,
        sheetcore::notes::ThreadedComment {
            r: 0,
            c: 0,
            resolved: false,
            entries: vec![sheetcore::notes::ThreadEntry {
                id: sheetcore::notes::new_ooxml_guid(),
                author: "甲".into(),
                timestamp: "2026-12-10T10:00:00Z".into(),
                text: "A1 讨论串".into(),
            }],
        },
    );
    app.wb.sheet_mut(0).notes.insert(
        b2,
        sheetcore::notes::Note {
            r: 1,
            c: 1,
            author: "乙".into(),
            text: "B2 传统批注".into(),
        },
    );

    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));
    let run_top = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |c| {
                let _ = crate::frame_pipeline::update_phase3_top_chrome_and_formula_bar(app, c);
            },
        )
    };
    let find_top_btn = |out: &egui::FullOutput, label: &str| -> (Rect, Option<Toggled>) {
        let update = out.platform_output.accesskit_update.as_ref().unwrap();
        let node = update
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| {
                n.role() == Role::Button
                    && n.label() == Some(label)
                    && n.bounds().is_some_and(|b| b.y0 >= 36.0 && b.y1 <= 74.0)
            })
            .unwrap_or_else(|| panic!("未在顶栏找到按钮 {label}"));
        let b = node.bounds().unwrap();
        (
            Rect::from_min_max(
                egui::pos2(b.x0 as f32, b.y0 as f32),
                egui::pos2(b.x1 as f32, b.y1 as f32),
            ),
            node.toggled(),
        )
    };
    let click_at = |app: &mut SheetApp, rect: Rect| -> egui::FullOutput {
        let pos = rect.center();
        for pressed in [true, false] {
            let _ = run_top(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        run_top(app, vec![])
    };

    let _ = run_top(&mut app, vec![]);
    let out = run_top(&mut app, vec![]);
    let (ai_rect, ai_toggled) = find_top_btn(&out, "AI 助手");
    let (cmt_rect, cmt_toggled) = find_top_btn(&out, "批注");
    let (share_rect, share_toggled) = find_top_btn(&out, "共享");
    assert_eq!(ai_toggled, Some(Toggled::False));
    assert_eq!(cmt_toggled, Some(Toggled::False));
    assert_eq!(share_toggled, Some(Toggled::False));
    assert!(ai_rect.left() - share_rect.right() >= crate::tokens::space::M - 0.5);
    assert!(cmt_rect.left() - ai_rect.right() >= crate::tokens::space::M - 0.5);

    // 验证批注按钮行内去重计数显示 "· 2" 而非 "· 3"
    let mut cmt_texts = Vec::new();
    for clipped in &out.shapes {
        if let egui::Shape::Text(t) = &clipped.shape {
            if cmt_rect.contains(t.pos) {
                cmt_texts.push(t.galley.text().to_string());
            }
        }
    }
    assert!(
        cmt_texts.iter().any(|s| s == "· 2"),
        "expected deduplicated comment suffix '· 2' inside Comments card, got {cmt_texts:?}"
    );
    assert!(
        !cmt_texts.iter().any(|s| s.contains('3')),
        "must not double-count overlapped Note + ThreadedComment: {cmt_texts:?}"
    );

    // 真实点击三枚顶栏微胶囊，验证各状态切换与 AccessKit toggled 同步
    let out_ai = click_at(&mut app, ai_rect);
    assert!(app.ai.open, "clicking AI pill should open AI Assistant");
    assert_eq!(find_top_btn(&out_ai, "AI 助手").1, Some(Toggled::True));

    let out_cmt = click_at(&mut app, cmt_rect);
    assert!(
        app.app
            .is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::Comments),
        "clicking Comments pill should open Comments sidebar"
    );
    assert_eq!(find_top_btn(&out_cmt, "批注").1, Some(Toggled::True));

    let out_share = click_at(&mut app, share_rect);
    assert!(
        app.dialogs.collab_chart_app.members_open,
        "clicking Share pill should open collaboration dialog"
    );
    assert_eq!(find_top_btn(&out_share, "共享").1, Some(Toggled::True));

    crate::theme::set_current_theme(prev_theme);
    crate::i18n::set_current_lang(prev_lang);
}

#[test]
fn comment_editor_next_prev_accesskit_no_reparent_and_state_isolation() {
    use egui::accesskit::Role;
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    struct NoopHandler;
    impl accesskit_consumer::TreeChangeHandler for NoopHandler {
        fn node_added(&mut self, _node: &accesskit_consumer::Node) {}
        fn node_updated(
            &mut self,
            _old_node: &accesskit_consumer::Node,
            _new_node: &accesskit_consumer::Node,
        ) {
        }
        fn focus_moved(
            &mut self,
            _old_node: Option<&accesskit_consumer::Node>,
            _new_node: Option<&accesskit_consumer::Node>,
        ) {
        }
        fn node_removed(&mut self, _node: &accesskit_consumer::Node) {}
    }

    let _env = crate::test_env::TestEnv::new("comment_editor_next_prev_ak");
    let prev_lang = crate::i18n::current_lang();
    crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note {
                r: 0,
                c: 0,
                text: "A1 传统批注".into(),
                author: "甲".into(),
            },
        );
        sh.threads.insert(
            CellRef::new(2, 1),
            mk_test_thread(2, 1, "乙", "B3 线程批注 含关键词 ALPHA 再次 ALPHA"),
        );
        sh.notes.insert(
            CellRef::new(4, 3),
            Note {
                r: 4,
                c: 3,
                text: "D5 重叠批注".into(),
                author: "丙".into(),
            },
        );
        sh.threads.insert(
            CellRef::new(4, 3),
            mk_test_thread(4, 3, "丙", "D5 重叠批注"),
        );
    }

    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1440.0, 900.0));
    let mut ak_tree: Option<accesskit_consumer::Tree> = None;
    let mut ak_handler = NoopHandler;
    let mut ak_updates_checked = 0usize;

    let mut run_ak = |app: &mut SheetApp,
                      events: Vec<egui::Event>,
                      modifiers: egui::Modifiers| -> egui::FullOutput {
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                modifiers,
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, &mut frame),
        );
        if let Some(upd) = out.platform_output.accesskit_update.clone() {
            ak_updates_checked += 1;
            match ak_tree.as_mut() {
                None => ak_tree = Some(accesskit_consumer::Tree::new(upd, true)),
                Some(t) => t.update_and_process_changes(upd, &mut ak_handler),
            }
        }
        out
    };

    let find_button_rect = |out: &egui::FullOutput, label: &str| -> egui::Rect {
        let upd = out
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("AccessKit TreeUpdate expected");
        upd.nodes
            .iter()
            .find_map(|(_, node)| {
                if node.role() == Role::Button && node.label() == Some(label) {
                    let b = node.bounds()?;
                    Some(egui::Rect::from_min_max(
                        egui::pos2(b.x0 as f32, b.y0 as f32),
                        egui::pos2(b.x1 as f32, b.y1 as f32),
                    ))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| panic!("expected AccessKit Button labeled {label:?}"))
    };

    let find_buttons_by_label = |out: &egui::FullOutput, label: &str| -> Vec<egui::Rect> {
        let upd = out
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("AccessKit TreeUpdate expected");
        upd.nodes
            .iter()
            .filter_map(|(_, node)| {
                if node.role() == Role::Button && node.label() == Some(label) {
                    let b = node.bounds()?;
                    Some(egui::Rect::from_min_max(
                        egui::pos2(b.x0 as f32, b.y0 as f32),
                        egui::pos2(b.x1 as f32, b.y1 as f32),
                    ))
                } else {
                    None
                }
            })
            .collect()
    };

    let click_rect = |run_ak: &mut dyn FnMut(
        &mut SheetApp,
        Vec<egui::Event>,
        egui::Modifiers,
    ) -> egui::FullOutput,
                      app: &mut SheetApp,
                      rect: egui::Rect|
     -> egui::FullOutput {
        let pt = rect.center();
        let _ = run_ak(app, vec![egui::Event::PointerMoved(pt)], egui::Modifiers::NONE);
        let _ = run_ak(
            app,
            vec![
                egui::Event::PointerMoved(pt),
                egui::Event::PointerButton {
                    pos: pt,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            egui::Modifiers::NONE,
        );
        let _ = run_ak(
            app,
            vec![
                egui::Event::PointerMoved(pt),
                egui::Event::PointerButton {
                    pos: pt,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            egui::Modifiers::NONE,
        );
        run_ak(app, vec![], egui::Modifiers::NONE)
    };

    let key_ev = |key: egui::Key, modifiers: egui::Modifiers| {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    };

    let alt_mod = egui::Modifiers {
        alt: true,
        ..Default::default()
    };
    let ctrl_mod = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };

    // 1) 打开 A1，通过真实输入修改正文以填充 TextEdit Undoer，再点击真实「下一条」按钮跳至 B3
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_note_editor(Some(&ctx));
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    let _ = run_ak(
        &mut app,
        vec![egui::Event::Text("-已编辑".into())],
        egui::Modifiers::NONE,
    );
    let out_a1 = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(_, _, t)| t.as_str()),
        Some("A1 传统批注-已编辑")
    );
    let next_btn = find_button_rect(&out_a1, "下一条");
    let _ = click_rect(&mut run_ak, &mut app, next_btn);
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);

    assert_eq!(
        app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
        Some("A1 传统批注-已编辑"),
        "点击「下一条」必须保存 A1 修改"
    );
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((2, 1)),
        "点击「下一条」应无缝切换至 B3"
    );
    assert!(
        egui::TextEdit::load_state(&ctx, crate::note_editor_dialog::note_editor_text_id(0, 0, 0))
            .is_none(),
        "离开 A1 后应清理 A1 的 TextEditState，避免翻页泄漏内存与撤销栈"
    );

    // 验证 Ctrl+Z 撤销隔离：在 B3 内按 Ctrl+Z 不得撤回成 A1 的文本
    let _ = run_ak(&mut app, vec![key_ev(egui::Key::Z, ctrl_mod)], ctrl_mod);
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(_, _, t)| t.as_str()),
        Some("B3 线程批注 含关键词 ALPHA 再次 ALPHA"),
        "切到 B3 后按 Ctrl+Z 不得串回 A1 批注正文"
    );

    // 2) 在 B3 打开查找栏并聚焦 find_id，验证静态帧复用查找缓存后按 Alt+↓ 跳至 D5 零崩溃
    let _ = run_ak(&mut app, vec![key_ev(egui::Key::F, ctrl_mod)], ctrl_mod);
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert!(app.dialogs.note.note_editor_ui.find_open);
    let _ = run_ak(
        &mut app,
        vec![egui::Event::Text("ALPHA".into())],
        egui::Modifiers::NONE,
    );
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    let builds_after_query = app.dialogs.note.note_editor_ui.find_cache_builds;
    assert!(builds_after_query >= 1);
    for _ in 0..5 {
        let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    }
    assert_eq!(
        app.dialogs.note.note_editor_ui.find_cache_builds, builds_after_query,
        "查找关键词与正文未变时，连续多帧不得重复计算 find_comment_matches"
    );
    let _ = run_ak(&mut app, vec![key_ev(egui::Key::ArrowDown, alt_mod)], alt_mod);
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((4, 3)),
        "find_open + find_id 聚焦态按 Alt+↓ 应安全跳至 D5"
    );
    assert!(
        egui::TextEdit::load_state(&ctx, crate::note_editor_dialog::note_editor_find_id(0, 2, 1))
            .is_none(),
        "离开 B3 后应清理 B3 的查找框 TextEditState"
    );

    // 3) 在 D5 聚焦 reply_id，并打开正文右键编辑菜单后按 Alt+↑ 跳回 B3，验证菜单关闭且零重挂
    let d5_reply_id = crate::note_editor_dialog::note_editor_reply_id(0, 4, 3);
    ctx.memory_mut(|m| m.request_focus(d5_reply_id));
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    let d5_te_id = crate::note_editor_dialog::note_editor_text_id(0, 4, 3);
    let d5_te_rect = ctx
        .read_response(d5_te_id)
        .expect("D5 正文输入框 response")
        .rect;
    let rclick_pt = d5_te_rect.center();
    let _ = run_ak(
        &mut app,
        vec![
            egui::Event::PointerMoved(rclick_pt),
            egui::Event::PointerButton {
                pos: rclick_pt,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        egui::Modifiers::NONE,
    );
    let _ = run_ak(
        &mut app,
        vec![
            egui::Event::PointerMoved(rclick_pt),
            egui::Event::PointerButton {
                pos: rclick_pt,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        egui::Modifiers::NONE,
    );
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert!(
        crate::ui_kit::text_edit_context_menu_open(&ctx, d5_te_id),
        "D5 正文右键菜单应已打开"
    );
    // 右键菜单打开期间按 Alt+↑ 切至 B3
    let _ = run_ak(&mut app, vec![key_ev(egui::Key::ArrowUp, alt_mod)], alt_mod);
    let out_b3 = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((2, 1))
    );
    assert!(
        !crate::ui_kit::text_edit_context_menu_open(&ctx, d5_te_id),
        "切换批注后旧格文本右键菜单必须关闭"
    );

    // 切到 B3 后立即右键打开 B3 正文菜单（验证 ui_kit_text_edit_ctx_area 作用域独立不重挂）
    let b3_te_id = crate::note_editor_dialog::note_editor_text_id(0, 2, 1);
    let b3_pt = ctx.read_response(b3_te_id).expect("B3 te rect").rect.center();
    let _ = run_ak(
        &mut app,
        vec![
            egui::Event::PointerMoved(b3_pt),
            egui::Event::PointerButton {
                pos: b3_pt,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        egui::Modifiers::NONE,
    );
    let _ = run_ak(
        &mut app,
        vec![
            egui::Event::PointerMoved(b3_pt),
            egui::Event::PointerButton {
                pos: b3_pt,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        egui::Modifiers::NONE,
    );
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    let _ = run_ak(&mut app, vec![key_ev(egui::Key::Escape, egui::Modifiers::NONE)], egui::Modifiers::NONE);
    let out_b3_ready = run_ak(&mut app, vec![], egui::Modifiers::NONE);

    // 点击真实「上一条」按钮回到 A1（验证 A -> B -> D -> B -> A 往返零崩溃）
    let prev_btn = find_button_rect(&out_b3_ready, "上一条");
    let _ = click_rect(&mut run_ak, &mut app, prev_btn);
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((0, 0)),
        "点击「上一条」应安全返回 A1"
    );
    let _ = out_b3;

    // 4) 打开右侧批注管理侧边栏：一边打开侧边栏一边翻页 + 点击侧边栏「编辑」直接切换目标格
    app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::Comments);
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    let _ = run_ak(&mut app, vec![key_ev(egui::Key::ArrowDown, alt_mod)], alt_mod);
    let out_with_sidebar = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((2, 1)),
        "批注侧边栏打开时按 Alt+↓ 应安全切换至 B3"
    );
    let edit_btns = find_buttons_by_label(&out_with_sidebar, "编辑");
    assert!(
        edit_btns.len() >= 3,
        "批注侧边栏应列出全部 3 条批注的「编辑」按钮，got {}",
        edit_btns.len()
    );
    // 按 y 坐标排序后点击第 3 张卡片（D5）的「编辑」按钮
    let mut sorted_edits = edit_btns;
    sorted_edits.sort_by(|a, b| a.top().total_cmp(&b.top()));
    let _ = click_rect(&mut run_ak, &mut app, *sorted_edits.last().unwrap());
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((4, 3)),
        "便签编辑器打开期间点击侧边栏「编辑」应安全切换至 D5"
    );

    // Esc 关闭弹窗，喂给 AccessKit 验证关闭帧焦点回收无悬空节点
    let _ = run_ak(
        &mut app,
        vec![key_ev(egui::Key::Escape, egui::Modifiers::NONE)],
        egui::Modifiers::NONE,
    );
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert!(app.dialogs.note.note_edit.is_none());

    // 5) 单条批注场景 A -> A（仅保留 A1 一条批注；且先从空单元格 B1 点击「下一条」跳至 A1，再触发单条 A -> A）
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.remove(&CellRef::new(2, 1));
        sh.notes.remove(&CellRef::new(4, 3));
        sh.threads.remove(&CellRef::new(2, 1));
        sh.threads.remove(&CellRef::new(4, 3));
    }
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.open_note_editor(Some(&ctx));
    let out_b1_new = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    let next_from_empty = find_button_rect(&out_b1_new, "下一条");
    let _ = click_rect(&mut run_ak, &mut app, next_from_empty);
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((0, 0)),
        "空白格新建批注时点击「下一条」应跳至全表唯一批注 A1"
    );
    // 强制在仅 1 条批注 A1 上触发单条 A -> A 步进与重开
    app.note_step(true);
    app.open_note_editor_at(Some(&ctx), None);
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    let _ = run_ak(&mut app, vec![], egui::Modifiers::NONE);
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((0, 0))
    );
    assert!(ak_updates_checked >= 20);

    crate::i18n::set_current_lang(prev_lang);
}

#[test]
fn comment_editor_singleline_ime_enter_guard_blocks_premature_commit() {
    use sheetcore::model::CellRef;

    let _env = crate::test_env::TestEnv::new("comment_editor_ime_guard");
    let prev_lang = crate::i18n::current_lang();
    crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    install_fonts(&ctx);
    let mut app = wps_app(&ctx);
    app.wb.sheet_mut(0).threads.insert(
        CellRef::new(2, 1),
        mk_test_thread(2, 1, "乙", "第一处目标 第二处目标"),
    );

    app.sel = (2, 1);
    app.sel_end = (2, 1);
    app.open_note_editor(Some(&ctx));
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);

    // 1) 回复框 reply_id：IME 组字 + 同帧 Commit + Enter 不得提前发送回复
    let reply_id = crate::note_editor_dialog::note_editor_reply_id(0, 2, 1);
    ctx.memory_mut(|m| m.request_focus(reply_id));
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    wps_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("fuhe".into())),
        ],
        egui::Modifiers::NONE,
    );
    let enter_ev = egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: Some(egui::Key::Enter),
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    wps_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Commit("复核".into())),
            enter_ev.clone(),
        ],
        egui::Modifiers::NONE,
    );
    assert_eq!(
        app.wb.sheet(0).threads.get(&CellRef::new(2, 1)).map(|t| t.entries.len()),
        Some(1),
        "中文 IME 上屏同帧 Enter 不得误提交线程回复"
    );
    assert_eq!(app.dialogs.note.note_reply_buf, "复核");

    // 组字结束后再按普通 Enter 应正常发送回复
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    wps_frame(&mut app, &ctx, vec![enter_ev.clone()], egui::Modifiers::NONE);
    let tc = app.wb.sheet(0).threads.get(&CellRef::new(2, 1)).expect("thread");
    assert_eq!(tc.entries.len(), 2, "非 IME 态按 Enter 应正常提交线程回复");
    assert_eq!(tc.entries[1].text, "复核");

    // 2) 批注内查找框 find_id：IME 上屏同帧 Enter 不得误跳转匹配项，普通 Enter 应步进到下一处
    app.dialogs.note.note_editor_ui.find_open = true;
    app.dialogs.note.note_editor_ui.find_focus_requested = true;
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    let find_id = crate::note_editor_dialog::note_editor_find_id(0, 2, 1);
    assert!(ctx.memory(|m| m.has_focus(find_id)));
    wps_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("mubiao".into())),
        ],
        egui::Modifiers::NONE,
    );
    wps_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Commit("目标".into())),
            enter_ev.clone(),
        ],
        egui::Modifiers::NONE,
    );
    assert_eq!(app.dialogs.note.note_editor_ui.find_query, "目标");
    assert_eq!(
        app.dialogs.note.note_editor_ui.find_idx, 0,
        "查找框 IME 上屏同帧 Enter 不得误跳至下一处匹配"
    );
    wps_frame(&mut app, &ctx, vec![], egui::Modifiers::NONE);
    wps_frame(&mut app, &ctx, vec![enter_ev], egui::Modifiers::NONE);
    assert_eq!(
        app.dialogs.note.note_editor_ui.find_idx, 1,
        "查找框非 IME 态 Enter 应步进至第 2 处匹配"
    );

    crate::i18n::set_current_lang(prev_lang);
}

#[test]
fn comment_navigation_o1_has_other_and_om_step_match_sorted_keys_and_merges() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    let _env = crate::test_env::TestEnv::new("comment_nav_parity");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);

    let ref_has_other = |keys: &[(u32, u32)], cur: (u32, u32)| {
        !keys.is_empty() && (keys.len() > 1 || !keys.contains(&cur))
    };
    let ref_step = |keys: &[(u32, u32)], cur: (u32, u32), forward: bool| -> Option<(u32, u32)> {
        if keys.is_empty() {
            return None;
        }
        if forward {
            Some(keys.iter().find(|k| **k > cur).copied().unwrap_or(keys[0]))
        } else {
            Some(
                keys.iter()
                    .rev()
                    .find(|k| **k < cur)
                    .copied()
                    .unwrap_or(*keys.last().unwrap()),
            )
        }
    };

    // 1) 空表
    assert!(!app.sheet_has_multiple_comments(0));
    assert!(!app.sheet_has_other_comment(0, 0, 0));
    assert_eq!(app.sheet_next_comment_key(0, (0, 0), true), None);
    assert_eq!(app.sheet_next_comment_key(0, (0, 0), false), None);

    // 2) 单条 Note + 同格重叠 Thread（仍为 1 个唯一批注格）
    app.wb.sheet_mut(0).notes.insert(
        CellRef::new(2, 3),
        Note { r: 2, c: 3, text: "n".into(), author: "a".into() },
    );
    assert!(!app.sheet_has_multiple_comments(0));
    assert!(!app.sheet_has_other_comment(0, 2, 3));
    assert!(app.sheet_has_other_comment(0, 0, 0));
    app.wb
        .sheet_mut(0)
        .threads
        .insert(CellRef::new(2, 3), mk_test_thread(2, 3, "a", "t"));
    assert!(!app.sheet_has_multiple_comments(0));
    assert!(!app.sheet_has_other_comment(0, 2, 3));
    assert!(app.sheet_has_other_comment(0, 5, 5));
    assert_eq!(app.sheet_next_comment_key(0, (2, 3), true), Some((2, 3)));
    assert_eq!(app.sheet_next_comment_key(0, (2, 3), false), Some((2, 3)));

    // 3) 多格混合（纯 Thread、重叠 Note+Thread、合并区锚点）+ 合并区内部光标归一
    {
        let sh = app.wb.sheet_mut(0);
        sh.threads
            .insert(CellRef::new(0, 1), mk_test_thread(0, 1, "b", "top"));
        sh.merges.push((10, 2, 12, 4));
        sh.notes.insert(
            CellRef::new(10, 2),
            Note { r: 10, c: 2, text: "merge".into(), author: "m".into() },
        );
    }
    let keys = app.sheet_comment_keys(0);
    assert_eq!(keys, vec![(0, 1), (2, 3), (10, 2)]);
    assert!(app.sheet_has_multiple_comments(0));
    for probe in [(0, 0), (0, 1), (1, 0), (2, 3), (10, 2), (11, 3), (20, 0)] {
        let cur = app.note_anchor(probe.0, probe.1);
        assert_eq!(
            app.sheet_has_other_comment(0, cur.0, cur.1),
            ref_has_other(&keys, cur)
        );
        assert_eq!(
            app.sheet_next_comment_key(0, cur, true),
            ref_step(&keys, cur, true)
        );
        assert_eq!(
            app.sheet_next_comment_key(0, cur, false),
            ref_step(&keys, cur, false)
        );
    }
    // 从合并区非左上格 (11, 3) 调 note_step(true) 应先归一到锚点 (10, 2)，再环绕到 (0, 1)
    app.sel = (11, 3);
    app.sel_end = (11, 3);
    app.note_step(true);
    assert_eq!(app.sel, (0, 1));
    app.note_step(false);
    assert_eq!(app.sel, (10, 2));

    // 4) 5,000 条批注/线程大规模顺序一致性校验
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.clear();
        sh.threads.clear();
        for i in 0..5_000u32 {
            let r = (i.wrapping_mul(37)) % 10_000;
            let c = (i.wrapping_mul(13)) % 200;
            let cr = CellRef::new(r, c);
            if i % 3 != 1 {
                sh.notes.insert(
                    cr,
                    Note { r, c, text: format!("note-{i}"), author: "u".into() },
                );
            }
            if i % 3 != 0 {
                sh.threads.insert(cr, mk_test_thread(r, c, "u", &format!("thr-{i}")));
            }
        }
    }
    let big_keys = app.sheet_comment_keys(0);
    assert!(big_keys.len() > 4_000);
    assert!(app.sheet_has_multiple_comments(0));
    for idx in [0, 1, big_keys.len() / 2, big_keys.len() - 2, big_keys.len() - 1] {
        let cur = big_keys[idx];
        assert_eq!(
            app.sheet_has_other_comment(0, cur.0, cur.1),
            ref_has_other(&big_keys, cur)
        );
        assert_eq!(
            app.sheet_next_comment_key(0, cur, true),
            ref_step(&big_keys, cur, true)
        );
        assert_eq!(
            app.sheet_next_comment_key(0, cur, false),
            ref_step(&big_keys, cur, false)
        );
    }

    // 5) NoteEditorUiState 查找缓存命中与失效
    let mut ui_st = crate::comments_panel::NoteEditorUiState::default();
    ui_st.find_query = "k5048".into();
    assert_eq!(ui_st.cached_find_matches("单号 K5048 与 k5048").len(), 2);
    assert_eq!(ui_st.find_cache_builds, 1);
    assert_eq!(ui_st.cached_find_matches("单号 K5048 与 k5048").len(), 2);
    assert_eq!(ui_st.find_cache_builds, 1, "相同文本与关键词应直接命中缓存");
    ui_st.find_query = "单号".into();
    assert_eq!(ui_st.cached_find_matches("单号 K5048 与 k5048").len(), 1);
    assert_eq!(ui_st.find_cache_builds, 2, "关键词变更应重建缓存");
    assert_eq!(ui_st.cached_find_matches("单号 单号").len(), 2);
    assert_eq!(ui_st.find_cache_builds, 3, "正文变更应重建缓存");
    ui_st.reset();
    assert_eq!(ui_st.cached_find_matches("单号").len(), 0);
    assert_eq!(
        ui_st.find_cache_builds, 3,
        "空关键词必须直接短路，不得复制文本或重建查找缓存"
    );
    ui_st.find_query = "单号".into();
    assert_eq!(ui_st.cached_find_matches("单号").len(), 1);
    assert_eq!(
        ui_st.find_cache_builds, 4,
        "reset 后重新输入非空关键词应重建缓存"
    );
}

#[test]
fn cf_manager_ui_scope_preview_reorder_duplicate_range_apply_and_undo() {
    use egui::accesskit::Role;
    use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Cfvo, CfvoKind, Dxf, DxfBorder};
    use sheetcore::model::{Cell, Value};

    let env = crate::test_env::TestEnv::new("cf-manager-full-workflow");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    ctx.enable_accesskit();

    // 准备双工作表 + 4 条异构条件格式（含自定义边框/字体/数字格式 DXF、色阶、数据条、图标集），刻意乱序 priority 验证求值序排列
    let mut custom_border = DxfBorder::default();
    custom_border.sides[0] = Some(("medium".into(), [180, 30, 30]));
    custom_border.sides[3] = Some(("thin".into(), [180, 30, 30]));
    let custom_dxf = Dxf {
        bold: true,
        italic: true,
        color: Some([120, 15, 25]),
        fill: Some([254, 226, 226]),
        font: Some("Calibri".into()),
        num_fmt: Some("#,##0.00".into()),
        border: Some(custom_border),
    };
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(150.0), formula: None });
        sh.set(1, 0, Cell { value: Value::Number(50.0), formula: None });
        sh.cf.dxfs = vec![custom_dxf.clone()];
        sh.cf.blocks = vec![
            // Block 0: priority 3（CellIs + 自定义 DXF），位于选区 A1:B2 内
            CfBlock {
                ranges: vec![(0, 0, 9, 1)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "100".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: true,
                    priority: 3,
                }],
                pivot: false,
            },
            // Block 1: priority 1（3色阶），最高优先级，位于选区内
            CfBlock {
                ranges: vec![(0, 0, 9, 1)],
                rules: vec![CfRule {
                    kind: CfKind::Scale {
                        points: vec![
                            (Cfvo::min(), [248, 105, 107]),
                            (Cfvo::new(CfvoKind::Percentile, 50.0), [255, 235, 132]),
                            (Cfvo::max(), [99, 190, 123]),
                        ],
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            },
            // Block 2: priority 2（数据条），位于 D1:D10 F1:F5（不在当前选区 A1:B2）
            CfBlock {
                ranges: vec![(0, 3, 9, 3), (0, 5, 4, 5)],
                rules: vec![CfRule {
                    kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
                    stop: false,
                    priority: 2,
                }],
                pivot: false,
            },
            // Block 3: priority 4（图标集），位于选区内
            CfBlock {
                ranges: vec![(0, 0, 9, 1)],
                rules: vec![CfRule {
                    kind: CfKind::IconSet {
                        set: "3TrafficLights1".into(),
                        reverse: false,
                        thresholds: vec![
                            Cfvo::min(),
                            Cfvo::new(CfvoKind::Percent, 33.0),
                            Cfvo::new(CfvoKind::Percent, 67.0),
                        ],
                        show_value: true,
                    },
                    stop: false,
                    priority: 4,
                }],
                pivot: false,
            },
        ];
    }
    app.wb.sheets.push(sheetcore::model::Sheet::new("明细表"));
    app.wb.sheet_mut(1).cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 5, 0)],
        rules: vec![CfRule {
            kind: CfKind::Dup { unique: false, dxf: 0 },
            stop: false,
            priority: 1,
        }],
        pivot: false,
    });
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.dialogs.cell_sheet.cf_mgr = true;

    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(920.0, 620.0));
    let render = |app: &mut SheetApp, events: Vec<egui::Event>| {
        compact_dialog_frame(app, &ctx, SheetApp::cf_manager, screen, events)
    };
    let click_rect = |app: &mut SheetApp, rect: Rect| {
        let pos = rect.center();
        let _ = render(app, vec![egui::Event::PointerMoved(pos)]);
        let _ = render(
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let _ = render(
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        render(app, vec![])
    };

    // 1. 四套主题均正常渲染，且按真实 priority 序展示（3色阶在大于 100 之上）并显示本地化图标集名称
    for theme in crate::theme::AppTheme::ALL {
        crate::theme::apply_app_theme(&ctx, theme);
        let _ = render(&mut app, vec![]);
    }
    crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
    let out = render(&mut app, vec![]);
    let text_y = |needle: &str| {
        out.shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text().contains(needle) => {
                    Some(t.visual_bounding_rect().center().y)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("未绘制包含 {needle} 的文本"))
    };
    let y_scale = text_y("3色阶");
    let y_bar = text_y("数据条");
    let y_gt = text_y("大于 100");
    let y_icon = text_y("三色交通灯（无边框）");
    assert!(y_scale < y_bar && y_bar < y_gt && y_gt < y_icon, "规则列表必须按求值优先级从上到下排列");
    assert!(
        out.shapes.iter().any(|s| match &s.shape {
            egui::Shape::Text(t) => t.galley.text() == "AaBbCc",
            _ => false,
        }),
        "DXF 规则应渲染实时 AaBbCc 格式预览"
    );

    // 2. 点击「下移」将最高优先级规则（3色阶）下移到第 2 位，并验证撤销/重做闭环
    let down_btn = dialog_control(&out, Role::Button, "下移");
    let out = click_rect(&mut app, down_btn);
    let ordered_after_down = crate::data_dialogs_ui::cf_sorted_rule_entries(&app.wb.sheet(0).cf.blocks);
    assert!(
        matches!(
            app.wb.sheet(0).cf.blocks[ordered_after_down[0].0].rules[ordered_after_down[0].1].kind,
            CfKind::Bar { .. }
        ),
        "下移后原第 2 条数据条应成为最高优先级"
    );
    assert!(
        matches!(
            app.wb.sheet(0).cf.blocks[ordered_after_down[1].0].rules[ordered_after_down[1].1].kind,
            CfKind::Scale { .. }
        ),
        "原第 1 条色阶应位于第 2 位"
    );

    // 3. 点击「复制」克隆当前选中规则（色阶），支持单步撤销与重做
    let dup_btn = dialog_control(&out, Role::Button, "复制");
    let _ = click_rect(&mut app, dup_btn);
    assert_eq!(
        crate::data_dialogs_ui::cf_sorted_rule_entries(&app.wb.sheet(0).cf.blocks).len(),
        5,
        "复制应新增 1 条规则"
    );
    app.do_undo(false);
    assert_eq!(
        crate::data_dialogs_ui::cf_sorted_rule_entries(&app.wb.sheet(0).cf.blocks).len(),
        4,
        "撤销应还原复制操作"
    );
    app.do_undo(true);
    assert_eq!(
        crate::data_dialogs_ui::cf_sorted_rule_entries(&app.wb.sheet(0).cf.blocks).len(),
        5,
        "重做应恢复复制的规则"
    );

    // 4. 选中多区域数据条规则并点击「定位」，应同时选中主选区与 extra_sel
    let bar_pos = crate::data_dialogs_ui::cf_sorted_rule_entries(&app.wb.sheet(0).cf.blocks)[0];
    crate::data_dialogs_ui::set_cf_manager_selected(&ctx, app.wb.sheet(0).identity, Some(bar_pos));
    let out = render(&mut app, vec![]);
    let goto_btn = dialog_control(&out, Role::Button, "定位");
    let _ = click_rect(&mut app, goto_btn);
    assert_eq!(app.sel_rect(), (0, 3, 9, 3));
    assert_eq!(app.doc.view.extra_sel, vec![(0, 5, 4, 5)]);

    // 5. 编辑自定义 DXF 规则：打开后必须无损保留自定义颜色、边框、字体和数字格式，确定并保存重开仍完整保真
    let gt_pos = crate::data_dialogs_ui::cf_sorted_rule_entries(&app.wb.sheet(0).cf.blocks)
        .into_iter()
        .find(|&(bi, ri)| {
            matches!(
                app.wb.sheet(0).cf.blocks[bi].rules[ri].kind,
                CfKind::CellIs { op: CfOp::Greater, .. }
            )
        })
        .expect("find CellIs Greater rule");
    app.open_cf_edit_rule_dlg(gt_pos.0, gt_pos.1);
    {
        let st = app.dialogs.cell_sheet.cf_rule_dlg.as_ref().expect("edit dlg open");
        assert!(st.use_custom_style, "自定义 DXF 应自动进入自定义模式而非降级为预设 0");
        assert_eq!(st.custom_fill, [254, 226, 226]);
        assert_eq!(st.custom_color, [120, 15, 25]);
        assert!(st.custom_border_on);
        assert_eq!(st.preserved_font.as_deref(), Some("Calibri"));
        assert_eq!(st.preserved_num_fmt.as_deref(), Some("#,##0.00"));
    }
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![]);
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![]);
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![]);
    let dlg_out = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![]);
    let ok_btn = dialog_control(&dlg_out, Role::Button, "确定");
    let pos = ok_btn.center();
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![egui::Event::PointerMoved(pos)]);
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
        pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE,
    }]);
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
        pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE,
    }]);
    let after_out = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![]);
    assert!(
        app.dialogs.cell_sheet.cf_rule_dlg.is_none(),
        "点击确定后编辑弹窗应关闭 (ok_btn={ok_btn:?}, screen={screen:?}, shapes={})",
        after_out.shapes.len()
    );
    let gt_after = app
        .wb
        .sheet(0)
        .cf
        .blocks
        .iter()
        .flat_map(|b| b.rules.iter())
        .find(|r| matches!(r.kind, CfKind::CellIs { op: CfOp::Greater, .. }))
        .expect("rule still present");
    let after_dxf = &app.wb.sheet(0).cf.dxfs[gt_after.kind.dxf_id().unwrap()];
    assert_eq!(after_dxf, &custom_dxf, "编辑自定义规则确定后不得丢失自定义颜色/边框/字体/数字格式");

    // 6. XLSX 保存重开往返校验
    let xlsx_path = env.path("cf_manager_roundtrip.xlsx");
    sheetcore::xlsx::save(&xlsx_path, &app.wb).expect("save xlsx");
    let reopened = sheetcore::xlsx::load(&xlsx_path).expect("reload xlsx");
    let reopened_rules = crate::data_dialogs_ui::cf_sorted_rule_entries(&reopened.sheet(0).cf.blocks);
    assert_eq!(reopened_rules.len(), 5, "保存重开后 5 条规则应完整保留");

    // 7. 工作表保护拒写边界：拒绝复制与删除且不污染工作簿、不清空重做栈
    app.do_undo(false); // 构造非空重做栈
    let redo_before = app.undo.top_redo_id();
    assert!(redo_before.is_some());
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        perms: sheetcore::protection::ProtPerms {
            format_cells: false,
            ..Default::default()
        },
        ..Default::default()
    });
    let cf_before_prot = app.wb.sheet(0).cf.clone();
    let doc_gen_before = app.doc_gen;
    let out_prot = render(&mut app, vec![]);
    let del_btn = dialog_control(&out_prot, Role::Button, "删除");
    let _ = click_rect(&mut app, del_btn);
    assert_eq!(app.wb.sheet(0).cf, cf_before_prot, "保护拒写时条件格式不得变化");
    assert_eq!(app.doc_gen, doc_gen_before, "保护拒写时 doc_gen 不得递增");
    assert_eq!(app.undo.top_redo_id(), redo_before, "保护拒写不得破坏重做分支");
}

#[test]
fn cf_manager_union_display_merges_split_top_bottom_into_two_rows_with_edit_goto_and_undo() {
    use egui::accesskit::Role;
    use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};

    let env = crate::test_env::TestEnv::new("cf-manager-union-display");
    let ctx = egui::Context::default();
    let mut app = wps_app(&ctx);
    ctx.enable_accesskit();
    let green = Dxf {
        fill: Some([198, 239, 206]),
        color: Some([0, 97, 0]),
        bold: true,
        ..Default::default()
    };
    let red = Dxf {
        fill: Some([255, 199, 206]),
        color: Some([156, 0, 6]),
        ..Default::default()
    };
    {
        let sh = app.wb.sheet_mut(0);
        sh.cf.dxfs = vec![green.clone(), red.clone(), green.clone()];
        // 模拟原 A1:A20 条件格式在中间 A8:A12 插入不同条件格式后被拆成的三块：
        // 上 A1:A7（原公式 =A1>100）、中 A8:A12（插入规则 < 0）、下 A13:A20（原公式平移为 =A13>100）
        sh.cf.blocks = vec![
            CfBlock {
                ranges: vec![(0, 0, 6, 0)],
                rules: vec![CfRule {
                    kind: CfKind::Expr {
                        formula: "=A1>100".into(),
                        dxf: 0,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            },
            CfBlock {
                ranges: vec![(7, 0, 11, 0)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Less,
                        a: "0".into(),
                        b: String::new(),
                        dxf: 1,
                    },
                    stop: false,
                    priority: 2,
                }],
                pivot: false,
            },
            CfBlock {
                ranges: vec![(12, 0, 19, 0)],
                rules: vec![CfRule {
                    kind: CfKind::Expr {
                        formula: "=A13>100".into(),
                        dxf: 2,
                    },
                    stop: false,
                    priority: 3,
                }],
                pivot: false,
            },
        ];
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.dialogs.cell_sheet.cf_mgr = true;

    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(920.0, 620.0));
    let render = |app: &mut SheetApp, events: Vec<egui::Event>| {
        compact_dialog_frame(app, &ctx, SheetApp::cf_manager, screen, events)
    };
    let click_rect = |app: &mut SheetApp, rect: Rect| {
        let pos = rect.center();
        let _ = render(app, vec![egui::Event::PointerMoved(pos)]);
        let _ = render(
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let _ = render(
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        render(app, vec![])
    };

    // 1. 四套主题均正常渲染；三块拆分区合并显示为 2 条并集规则，含数学并集符号 ∪
    for theme in crate::theme::AppTheme::ALL {
        crate::theme::apply_app_theme(&ctx, theme);
        let _ = render(&mut app, vec![]);
    }
    crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
    let out = render(&mut app, vec![]);
    let collect_texts = |shapes: &[egui::epaint::ClippedShape]| -> Vec<String> {
        fn visit(s: &egui::Shape, out: &mut Vec<String>) {
            match s {
                egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
                egui::Shape::Vec(v) => {
                    for c in v {
                        visit(c, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for cs in shapes {
            visit(&cs.shape, &mut texts);
        }
        texts
    };
    let rendered_texts = collect_texts(&out.shapes);
    let has_text = |needle: &str| rendered_texts.iter().any(|t| t.contains(needle));
    assert!(
        has_text("共 2 条规则"),
        "三块拆分规则在管理器中应汇总为 2 条而非 3 条，实际文本: {rendered_texts:?}"
    );
    assert!(has_text("∪"), "多区域并集应展示数学并集符号 ∪");
    assert!(has_text("A1:A7"), "应展示上半部分区域胶囊 A1:A7");
    assert!(has_text("A13:A20"), "应展示下半部分区域胶囊 A13:A20");
    assert!(has_text("=A1>100"), "应展示主规则公式 =A1>100");
    assert!(has_text("小于 0"), "应展示中间插入规则");
    let union_chip_rect = dialog_control(&out, Role::Button, "A1:A7 ∪ A13:A20");
    assert!(union_chip_rect.width() > 60.0);

    // 1.5 点击并集胶囊条进入就地编辑模式，按 Esc 退出回到胶囊态
    let out_edit_mode = click_rect(&mut app, union_chip_rect);
    assert!(
        out_edit_mode.shapes.iter().any(|s| match &s.shape {
            egui::Shape::Text(t) => t.galley.text().contains("A1:A7 ∪ A13:A20"),
            _ => false,
        }),
        "点击并集胶囊后应进入就地输入框并预填 A1:A7 ∪ A13:A20"
    );
    let _ = render(
        &mut app,
        vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    let out = render(&mut app, vec![]);
    let _ = dialog_control(&out, Role::Button, "A1:A7 ∪ A13:A20");

    // 2. 点击「定位」同时选中上下两段并集区域（A1:A7 与 extra_sel=[A13:A20]）
    let goto_btn = dialog_control(&out, Role::Button, "定位");
    let out = click_rect(&mut app, goto_btn);
    assert_eq!(app.sel_rect(), (0, 0, 6, 0));
    assert_eq!(app.doc.view.extra_sel, vec![(12, 0, 19, 0)]);

    // 3. 点击「下移」将并集组整体移至中间插入规则之后，单步撤销恢复原优先级
    let down_btn = dialog_control(&out, Role::Button, "下移");
    let _ = click_rect(&mut app, down_btn);
    {
        let sh = app.wb.sheet(0);
        let groups = crate::data_dialogs_ui::cf_united_rule_groups(&sh.cf.blocks, &sh.cf.dxfs, &sh.name);
        assert_eq!(groups.len(), 2);
        assert_eq!(crate::data_dialogs_ui::format_cf_union_ranges(&groups[0].ranges), "A8:A12");
        assert_eq!(crate::data_dialogs_ui::format_cf_union_ranges(&groups[1].ranges), "A1:A7 ∪ A13:A20");
    }
    app.do_undo(false);
    {
        let sh = app.wb.sheet(0);
        let groups = crate::data_dialogs_ui::cf_united_rule_groups(&sh.cf.blocks, &sh.cf.dxfs, &sh.name);
        assert_eq!(crate::data_dialogs_ui::format_cf_union_ranges(&groups[0].ranges), "A1:A7 ∪ A13:A20");
    }

    // 4. 点击「编辑」打开规则编辑器：自动带出并集表达式 "A1:A7 ∪ A13:A20"，确定后归并为单个多区域块且 XLSX 往返保真
    crate::data_dialogs_ui::set_cf_manager_selected(&ctx, app.wb.sheet(0).identity, Some((0, 0)));
    let out = render(&mut app, vec![]);
    let edit_btn = dialog_control(&out, Role::Button, "编辑");
    let _ = click_rect(&mut app, edit_btn);
    {
        let st = app.dialogs.cell_sheet.cf_rule_dlg.as_mut().expect("edit dlg open");
        assert_eq!(st.sqref, "A1:A7 ∪ A13:A20");
        assert_eq!(st.v1, "=A1>100");
        assert_eq!(st.edit_extra_members.len(), 1);
        st.sqref = "A1:A7 ∪ A13:A25".into();
    }
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![]);
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![]);
    let dlg_out = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![]);
    let ok_btn = dialog_control(&dlg_out, Role::Button, "确定");
    let pos = ok_btn.center();
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![egui::Event::PointerMoved(pos)]);
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
        pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE,
    }]);
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
        pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE,
    }]);
    let _ = compact_dialog_frame(&mut app, &ctx, SheetApp::draw_cf_rule_dlg, screen, vec![]);
    assert!(
        app.dialogs.cell_sheet.cf_rule_dlg.is_none(),
        "点击确定后编辑弹窗应关闭 (ok_btn={ok_btn:?}, screen={screen:?})"
    );
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 2, "编辑并集确定后应归并为 2 个真实规则块");
    assert_eq!(app.wb.sheet(0).cf.blocks[0].ranges, vec![(0, 0, 6, 0), (12, 0, 24, 0)]);

    let xlsx_path = env.path("cf_union_roundtrip.xlsx");
    sheetcore::xlsx::save(&xlsx_path, &app.wb).expect("save xlsx");
    let reopened = sheetcore::xlsx::load(&xlsx_path).expect("reload xlsx");
    let re_sh = reopened.sheet(0);
    let re_groups = crate::data_dialogs_ui::cf_united_rule_groups(&re_sh.cf.blocks, &re_sh.cf.dxfs, &re_sh.name);
    assert_eq!(re_groups.len(), 2);
    assert_eq!(crate::data_dialogs_ui::format_cf_union_ranges(&re_groups[0].ranges), "A1:A7 ∪ A13:A25");

    // 5. 撤销回 3 块初始状态后点击「删除」，单步删除上下全部碎片，仅保留中间规则；再撤销全部还原
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 3);
    crate::data_dialogs_ui::set_cf_manager_selected(&ctx, app.wb.sheet(0).identity, Some((0, 0)));
    let out = render(&mut app, vec![]);
    let del_btn = dialog_control(&out, Role::Button, "删除");
    let _ = click_rect(&mut app, del_btn);
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 1, "删除并集项应同步移除上下两段碎片");
    assert_eq!(app.wb.sheet(0).cf.blocks[0].ranges, vec![(7, 0, 11, 0)]);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 3, "撤销删除应完整还原原三段块");

    // 6. 验证 CELLAN 内部粘贴在中间切分原规则后，管理器同样以 2 条并集形式呈现
    let mut paste_app = wps_app(&ctx);
    {
        let sh = paste_app.wb.sheet_mut(0);
        sh.cf.dxfs = vec![green, red];
        sh.cf.blocks = vec![
            CfBlock {
                ranges: vec![(0, 0, 19, 0)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "100".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            },
            CfBlock {
                ranges: vec![(0, 2, 4, 2)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Less,
                        a: "0".into(),
                        b: String::new(),
                        dxf: 1,
                    },
                    stop: false,
                    priority: 2,
                }],
                pivot: false,
            },
        ];
    }
    paste_app.sel = (0, 2);
    paste_app.sel_end = (4, 2);
    paste_app.clip_copy(true, &ctx);
    paste_app.sel = (7, 0);
    paste_app.sel_end = (11, 0);
    paste_app.clip_paste(false, None);
    let psh = paste_app.wb.sheet(0);
    let pgroups = crate::data_dialogs_ui::cf_united_rule_groups(&psh.cf.blocks, &psh.cf.dxfs, &psh.name);
    assert_eq!(pgroups.len(), 2, "粘贴插入中间后原规则与插入规则在管理器中展示为 2 块并集");
    assert_eq!(
        crate::data_dialogs_ui::format_cf_union_ranges(&pgroups[0].ranges),
        "A1:A7 ∪ A13:A20"
    );
    assert_eq!(
        crate::data_dialogs_ui::format_cf_union_ranges(&pgroups[1].ranges),
        "A8:A12"
    );
}

#[test]
fn highlight_duplicates_whole_column_empty_multi_sel_case_insensitive_and_roundtrip() {
    use sheetcore::cf::CfKind;

    let env = crate::test_env::TestEnv::new("highlight-duplicates-whole-col");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let max_row = sheetcore::sync::MAX_ROWS - 1;

    let try_enter = |app: &mut SheetApp, r: u32, c: u32, text: &str| -> bool {
        app.sel = (r, c);
        app.sel_end = (r, c);
        app.doc.view.extra_sel.clear();
        app.begin_edit(Some(text.to_string()));
        app.commit_edit(Some((1, 0)))
    };

    // 1) Empty sheet + whole column A via ribbon "HighlightDuplicates": must NOT refuse or clamp!
    app.sel = (0, 0);
    app.sel_end = (max_row, 0);
    app.ribbon_action("HighlightDuplicates", &ctx);
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 1);
    assert_eq!(app.wb.sheet(0).cf.blocks[0].ranges, vec![(0, 0, max_row, 0)]);
    assert_eq!(app.status, "已高亮 A:A 中的重复值");
    assert!(app.apply_undo(false), "undo should remove whole-column duplicate rule");
    assert!(app.wb.sheet(0).cf.blocks.is_empty());

    // 2) Exact user repro: column A has 1 row, column B has 10 rows (old used_bounds = row 10);
    // select whole column A and click "CfDuplicate", then type far below at row 501 with different case.
    assert!(try_enter(&mut app, 0, 0, "Order-ABC"));
    for r in 0..10u32 {
        assert!(try_enter(&mut app, r, 1, &(r + 1).to_string()));
    }
    app.sel = (0, 0);
    app.sel_end = (max_row, 0);
    app.ribbon_action("CfDuplicate", &ctx);
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 1);
    assert_eq!(
        app.wb.sheet(0).cf.blocks[0].ranges,
        vec![(0, 0, max_row, 0)],
        "whole-column highlight_duplicates must NOT clamp to current used_bounds"
    );
    assert_eq!(app.status, "已高亮 A:A 中的重复值");

    // Drive headless frames: first render BEFORE typing row 501 (so viewport metrics & initial
    // non-duplicate cf_stats settle just like a real interactive session).
    let run_frame = |app: &mut SheetApp| {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 500.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.grid_scrollbars(ui);
                app.draw_grid_pane(ui, ctx, false);
            });
        });
    };
    let init_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        run_frame(&mut app);
        if app.caches.cf_stats.dup_text_count(0, "order-abc") == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < init_deadline,
            "initial whole-column dup stats did not settle"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        app.caches.cf_cache.as_ref().and_then(|c| c.1.get(&(0, 0))).and_then(|o| o.fill),
        None,
        "A1 should not highlight while unique"
    );

    // Enter a duplicate far below old used_bounds (row 500 = A501) in lowercase.
    assert!(try_enter(&mut app, 500, 0, "order-abc"));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        run_frame(&mut app);
        if app.caches.cf_stats.dup_text_count(0, "order-abc") == 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "whole-column dup stats did not settle after entering row 501"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let sh0 = app.wb.sheet(0);
    let ov_top = sheetcore::cf::overlay_at(&sh0.cf, &app.caches.cf_stats, sh0, 0, 0, |_, _, _| false);
    let ov_bot = sheetcore::cf::overlay_at(&sh0.cf, &app.caches.cf_stats, sh0, 500, 0, |_, _, _| false);
    assert_eq!(ov_top.fill, Some([255, 199, 206]), "A1 must highlight once A501 enters case-insensitive duplicate");
    assert_eq!(ov_bot.fill, Some([255, 199, 206]), "A501 far below initial used_bounds must highlight");
    assert_eq!(
        app.caches.cf_cache.as_ref().and_then(|c| c.1.get(&(500, 0))).and_then(|o| o.fill),
        Some([255, 199, 206]),
        "live viewport cf_cache at row 501 must reflect A501 highlight (scroll={:?}, keys={:?})",
        app.doc.view.scroll,
        app.caches.cf_cache.as_ref().map(|c| c.1.keys().copied().collect::<Vec<_>>())
    );
    // Scroll back to top (row 0) and confirm A1 is highlighted in the live viewport cf_cache too.
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.scroll = egui::Vec2::ZERO;
    run_frame(&mut app);
    assert_eq!(
        app.caches.cf_cache.as_ref().and_then(|c| c.1.get(&(0, 0))).and_then(|o| o.fill),
        Some([255, 199, 206]),
        "live viewport cf_cache after scrolling to top must reflect A1 highlight"
    );

    // 3) Ctrl multi-selection of non-adjacent whole columns C:C and E:E.
    app.sel = (0, 2);
    app.sel_end = (max_row, 2);
    app.doc.view.extra_sel = vec![(0, 4, max_row, 4)];
    app.highlight_duplicates();
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 2);
    assert_eq!(
        app.wb.sheet(0).cf.blocks[1].ranges,
        vec![(0, 2, max_row, 2), (0, 4, max_row, 4)]
    );
    assert_eq!(app.status, "已高亮 C:C ∪ E:E 中的重复值");
    assert!(try_enter(&mut app, 3, 2, "SKU-01"));
    assert!(try_enter(&mut app, 400, 4, "sku-01"));
    let mut multi_stats = sheetcore::cf::CfStats::default();
    sheetcore::cf::refresh_stats(app.wb.sheet(0), &mut multi_stats);
    assert_eq!(
        sheetcore::cf::overlay_at(&app.wb.sheet(0).cf, &multi_stats, app.wb.sheet(0), 3, 2, |_, _, _| false).fill,
        Some([255, 199, 206])
    );
    assert_eq!(
        sheetcore::cf::overlay_at(&app.wb.sheet(0).cf, &multi_stats, app.wb.sheet(0), 400, 4, |_, _, _| false).fill,
        Some([255, 199, 206])
    );

    // 4) AI data_operation(highlight_duplicates, range="G:G") preserves whole column too.
    let ai_call = crate::ai_agent::ToolCallSpec {
        name: "data_operation".into(),
        arguments: serde_json::json!({
            "op": "highlight_duplicates",
            "range": "G:G"
        }),
    };
    let crate::ai_agent::AiToolOutput::Ready(_, ai_res) = app.execute_ai_tool(&ai_call, &ctx) else {
        panic!("highlight_duplicates AI tool must finish synchronously");
    };
    assert_eq!(ai_res["ok"], true, "AI highlight_duplicates failed: {ai_res}");
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 3);
    assert_eq!(app.wb.sheet(0).cf.blocks[2].ranges, vec![(0, 6, max_row, 6)]);

    // 5) Undo / Redo roundtrip on the whole-column rule.
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 2);
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 3);
    assert_eq!(app.wb.sheet(0).cf.blocks[2].ranges, vec![(0, 6, max_row, 6)]);

    // 6) XLSX save & reopen roundtrip keeps whole-column ranges and highlights new lower rows.
    let xlsx_path = env.path("highlight-dup-whole-col.xlsx");
    sheetcore::xlsx::save(&xlsx_path, &app.wb).expect("save xlsx");
    let mut reopened = sheetcore::xlsx::load(&xlsx_path).expect("reopen xlsx");
    assert_eq!(reopened.sheet(0).cf.blocks.len(), 3);
    assert_eq!(reopened.sheet(0).cf.blocks[0].ranges, vec![(0, 0, max_row, 0)]);
    assert_eq!(
        reopened.sheet(0).cf.blocks[1].ranges,
        vec![(0, 2, max_row, 2), (0, 4, max_row, 4)]
    );
    assert_eq!(reopened.sheet(0).cf.blocks[2].ranges, vec![(0, 6, max_row, 6)]);
    assert!(matches!(
        reopened.sheet(0).cf.blocks[0].rules[0].kind,
        CfKind::Dup { unique: false, .. }
    ));
    reopened.sheet_mut(0).set(1200, 6, Cell { value: Value::Text("TagX".into()), formula: None });
    reopened.sheet_mut(0).set(2400, 6, Cell { value: Value::Text("tagx".into()), formula: None });
    let mut reopen_stats = sheetcore::cf::CfStats::default();
    sheetcore::cf::refresh_stats(reopened.sheet(0), &mut reopen_stats);
    assert_eq!(
        sheetcore::cf::overlay_at(&reopened.sheet(0).cf, &reopen_stats, reopened.sheet(0), 2400, 6, |_, _, _| false).fill,
        Some([255, 199, 206])
    );

    // 7) Sheet protection (without FormatCells) rejects highlight_duplicates with zero side effects.
    let blocks_before = app.wb.sheet(0).cf.blocks.len();
    let undo_before = app.undo.depth();
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    app.sel = (0, 8);
    app.sel_end = (max_row, 8);
    app.doc.view.extra_sel.clear();
    app.highlight_duplicates();
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), blocks_before, "protected sheet must not add CF rule");
    assert_eq!(app.undo.depth(), undo_before, "rejected highlight_duplicates must not record undo");
}

#[test]
fn autosum_filtered_generates_subtotal_across_ribbon_shortcuts_and_variants() {
    use std::collections::HashSet;

    let _env = crate::test_env::TestEnv::new("autosum-filtered-subtotal-variants");
    let ctx = egui::Context::default();

    // 0) Verify customUI.xml wires BOTH Home tab and Formulas tab AutoSum controls to AutoSum/Auto*.
    let ribbon_xml = include_str!("../assets/ribbon/customUI.xml");
    assert!(ribbon_xml.contains(r#"id="AutoSumSplit""#));
    assert!(ribbon_xml.contains(r#"id="AutoSumSplit2""#));
    assert!(ribbon_xml.contains(r#"id="AutoSum2""#) && ribbon_xml.contains(r#"id="SumFn" label="求和" imageMso="Sum" onAction="AutoSum""#));
    assert!(ribbon_xml.contains(r#"id="AvgFn" label="平均值" onAction="AutoAverage""#));

    let setup_filtered = |ctx: &egui::Context| -> Box<SheetApp> {
        let mut app = wps_app(ctx);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("部门".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("数量".into()), formula: None });
            let rows = [
                (1u32, "销售", 100.0, 2.0),
                (2, "研发", 200.0, 4.0),
                (3, "销售", 300.0, 6.0),
                (4, "研发", 400.0, 8.0),
            ];
            for (r, dept, amt, qty) in rows {
                sh.set(r, 0, Cell { value: Value::Text(dept.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(amt), formula: None });
                sh.set(r, 2, Cell { value: Value::Number(qty), formula: None });
            }
            let mut f = sheetcore::sort_filter::Filter::new(0, 0, 4, 2);
            f.allows.insert(0, HashSet::from(["销售".to_string()]));
            sh.hidden_rows = f.hidden_rows(sh).into();
            sh.filter = Some(f);
        }
        app.recalc_all_and_deps_adaptive();
        app
    };

    // 1) Home Ribbon AutoSum below active AutoFilter -> =SUBTOTAL(9,B2:B5) preview, drag-pick preserves SUBTOTAL,
    //    and pressing AutoSum a second time confirms & evaluates visible rows only (100 + 300 = 400).
    let mut app = setup_filtered(&ctx);
    app.sel = (5, 1);
    app.sel_end = (5, 1);
    app.ribbon_action("AutoSum", &ctx);
    {
        let ed = app.editing.as_ref().expect("单格筛选自动求和应进入公式预览编辑态");
        assert_eq!(ed.buf, "=SUBTOTAL(9,B2:B5)");
        assert_eq!(ed.text_selection, Some((12, 17)), "应高亮选区引用方便拖拽替换");
        assert_eq!(app.editor.pick_rect, Some((1, 1, 4, 1)));
        assert_eq!(app.editor.pick_span, Some((12, 17)));
    }
    // Picking another cell replaces only B2:B5, keeping =SUBTOTAL(9,...)
    app.insert_pick_reference(1, 2);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,C2)");
    app.cancel_edit();

    // Trigger AutoSum once (preview) then a second time (confirm & commit)
    app.sel = (5, 1);
    app.sel_end = (5, 1);
    app.ribbon_action("AutoSum", &ctx);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,B2:B5)");
    app.ribbon_action("AutoSum", &ctx);
    assert!(app.editing.is_none(), "再次点击 AutoSum 应直接确认提交");
    assert_eq!(app.wb.sheet(0).formula_of(5, 1), Some("=SUBTOTAL(9,B2:B5)"));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::Number(400.0));

    // Changing filter to 研发 updates SUBTOTAL dynamically to 200 + 400 = 600; clearing -> 1000
    app.wb.sheet_mut(0).filter.as_mut().unwrap().allows.insert(0, HashSet::from(["研发".to_string()]));
    app.ribbon_action("FilterReapply", &ctx);
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::Number(600.0));
    app.ribbon_action("FilterClear", &ctx);
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::Number(1000.0));

    // 2) Alt+= keyboard shortcut triggers the same filtered SUBTOTAL(9, ...) path.
    let mut app_kbd = setup_filtered(&ctx);
    app_kbd.sel = (5, 1);
    app_kbd.sel_end = (5, 1);
    wps_frame(&mut app_kbd, &ctx, vec![], egui::Modifiers::NONE);
    let alt_eq = egui::Event::Key {
        key: egui::Key::Equals,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::ALT,
    };
    wps_frame(&mut app_kbd, &ctx, vec![alt_eq], egui::Modifiers::ALT);
    assert_eq!(
        app_kbd.editing.as_ref().map(|e| e.buf.as_str()),
        Some("=SUBTOTAL(9,B2:B5)")
    );
    assert!(app_kbd.commit_edit(None));
    assert_eq!(app_kbd.wb.sheet(0).value(5, 1), Value::Number(400.0));

    // 3) All 5 AutoSum dropdown variants under active filter: SUM(9), AVERAGE(1), COUNT(2), MAX(4), MIN(5).
    for (act, expected_formula, expected_val) in [
        ("AutoSum", "=SUBTOTAL(9,B2:B5)", 400.0),
        ("AutoAverage", "=SUBTOTAL(1,B2:B5)", 200.0),
        ("AutoCount", "=SUBTOTAL(2,B2:B5)", 2.0),
        ("AutoMax", "=SUBTOTAL(4,B2:B5)", 300.0),
        ("AutoMin", "=SUBTOTAL(5,B2:B5)", 100.0),
    ] {
        let mut a = setup_filtered(&ctx);
        a.sel = (5, 1);
        a.sel_end = (5, 1);
        a.ribbon_action(act, &ctx);
        assert_eq!(
            a.editing.as_ref().map(|e| e.buf.as_str()),
            Some(expected_formula),
            "action={act}"
        );
        assert!(a.commit_edit(None));
        assert_eq!(a.wb.sheet(0).value(5, 1), Value::Number(expected_val), "action={act}");
    }

    // 4) Edge cases: trailing blank hidden row, blank row gap + text label on left ("合计"),
    //    numeric header in filter (excluded!), and 100%-filtered-out table.
    {
        let mut a = setup_filtered(&ctx);
        // Make hidden row 5 blank in col B + put numeric header 2025 in B1 + leave B6 blank with A7="合计"
        a.wb.sheet_mut(0).remove(4, 1);
        a.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(2025.0), formula: None });
        a.wb.sheet_mut(0).set(6, 0, Cell { value: Value::Text("合计".into()), formula: None });
        // Click B6 (immediately below filtered table despite hidden blank B5)
        a.sel = (5, 1);
        a.sel_end = (5, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,B2:B5)");
        a.cancel_edit();
        // Click B7 (blank row B6 above, text "合计" on left)
        a.sel = (6, 1);
        a.sel_end = (6, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,B2:B5)");
        assert!(a.commit_edit(None));
        assert_eq!(a.wb.sheet(0).value(6, 1), Value::Number(400.0));
    }
    {
        // Whole-column AutoFilter (A1:C1048576) with blank row B6 and total on B7 must never self-reference!
        let mut a = setup_filtered(&ctx);
        a.wb.sheet_mut(0).filter.as_mut().unwrap().range = (0, 0, sheetcore::sync::MAX_ROWS - 1, 2);
        a.wb.sheet_mut(0).remove(4, 1); // hidden row 5 blank in col B
        a.wb.sheet_mut(0).set(6, 0, Cell { value: Value::Text("合计".into()), formula: None });
        a.sel = (6, 1);
        a.sel_end = (6, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,B2:B5)");
        assert!(a.commit_edit(None));
        assert_eq!(a.wb.sheet(0).value(6, 1), Value::Number(400.0));
    }
    {
        // 100% filtered out: all data rows hidden -> still detects B2:B5 and evaluates 0
        let mut a = setup_filtered(&ctx);
        a.wb.sheet_mut(0).filter.as_mut().unwrap().allows.insert(0, HashSet::from(["不存在".to_string()]));
        a.ribbon_action("FilterReapply", &ctx);
        assert_eq!(a.wb.sheet(0).hidden_rows.len(), 4);
        a.sel = (5, 1);
        a.sel_end = (5, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,B2:B5)");
        assert!(a.commit_edit(None));
        assert_eq!(a.wb.sheet(0).value(5, 1), Value::Number(0.0));
        a.ribbon_action("FilterClear", &ctx);
        assert_eq!(a.wb.sheet(0).value(5, 1), Value::Number(1000.0));
    }

    // 5) Non-filtered & horizontal invariants:
    //    - Filter arrows ON with NO active criteria -> regular =SUM(B2:B5)
    //    - Manual hidden rows WITHOUT filter -> regular =SUM(B2:B5)
    //    - Horizontal AutoSum right of numbers while rows are filtered -> regular =SUM(B2:C2)
    {
        let mut a = setup_filtered(&ctx);
        a.ribbon_action("FilterClear", &ctx);
        assert!(a.wb.sheet(0).filter.is_some());
        a.sel = (5, 1);
        a.sel_end = (5, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUM(B2:B5)");
        a.cancel_edit();

        // Manual hide row 3 without filter -> still =SUM(B2:B5)
        a.wb.sheet_mut(0).filter = None;
        a.wb.sheet_mut(0).hidden_rows_user.insert(2);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUM(B2:B5)");
        a.cancel_edit();
    }
    {
        // Horizontal AutoSum on row 2 while rows 3 & 5 are filtered -> =SUM(B2:C2), never SUBTOTAL
        let mut a = setup_filtered(&ctx);
        a.wb.sheet_mut(0).set(0, 3, Cell { value: Value::Text("行合计".into()), formula: None });
        a.sel = (1, 3);
        a.sel_end = (1, 3);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUM(B2:C2)");
        assert!(a.commit_edit(None));
        assert_eq!(a.wb.sheet(0).value(1, 3), Value::Number(102.0));
    }

    // 6) In-place Advanced Filter (no Filter struct, only hidden_rows) -> =SUBTOTAL(9,B2:B5).
    {
        let mut a = setup_filtered(&ctx);
        a.wb.sheet_mut(0).filter = None;
        assert!(!a.wb.sheet(0).hidden_rows.is_empty());
        a.sel = (5, 1);
        a.sel_end = (5, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,B2:B5)");
        assert!(a.commit_edit(None));
        assert_eq!(a.wb.sheet(0).value(5, 1), Value::Number(400.0));
    }

    // 7) Excel Table (ListObject) with active table filter -> SUBTOTAL(9,...) below table,
    //    and inside Table Totals Row -> SUBTOTAL(109,...).
    {
        let mut a = wps_app(&ctx);
        {
            let sh = a.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("部门".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("销售".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(100.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("研发".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(200.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Text("销售".into()), formula: None });
            sh.set(3, 1, Cell { value: Value::Number(300.0), formula: None });
            let mut tf = sheetcore::sort_filter::Filter::new(0, 0, 3, 1);
            tf.allows.insert(0, HashSet::from(["销售".to_string()]));
            sh.hidden_rows = tf.hidden_rows(sh).into();
            sh.tables.push(sheetcore::table::Table {
                name: "Table1".into(),
                display: "Table1".into(),
                range: (0, 0, 3, 1),
                columns: vec!["部门".into(), "金额".into()],
                column_ids: vec![1, 2],
                header_row: true,
                totals_row: false,
                filter: Some(Box::new(tf)),
                ..Default::default()
            });
        }
        a.sel = (4, 1);
        a.sel_end = (4, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,B2:B4)");
        a.cancel_edit();

        // Now turn on Table totals_row at row 4 -> inside totals row uses SUBTOTAL(109,...)
        a.wb.sheet_mut(0).tables[0].range = (0, 0, 4, 1);
        a.wb.sheet_mut(0).tables[0].totals_row = true;
        a.sel = (4, 1);
        a.sel_end = (4, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(109,B2:B4)");
        assert!(a.commit_edit(None));
        assert_eq!(a.wb.sheet(0).value(4, 1), Value::Number(400.0));
    }

    // 8) WPS-style smart filtered probing across blank rows & non-numeric/text-formatted columns:
    //    Filtered table A5:D11 (rows 8-9 hidden by active filter on C5), B6:B11 holds text "240×160",
    //    unrelated number in B2 above table, blank rows B12:B13 -> clicking B12 or B14 must still
    //    select B6:B11 with =SUBTOTAL(9,B6:B11) (never =SUM() and never skipping past A5:D11 to B2).
    {
        let mut a = wps_app(&ctx);
        {
            let sh = a.wb.sheet_mut(0);
            sh.set(1, 1, Cell { value: Value::Number(999.0), formula: None }); // unrelated number above table
            sh.set(4, 0, Cell { value: Value::Text("对象".into()), formula: None });
            sh.set(4, 1, Cell { value: Value::Text("原始像素".into()), formula: None });
            sh.set(4, 2, Cell { value: Value::Text("显示尺寸".into()), formula: None });
            sh.set(4, 3, Cell { value: Value::Text("检查项".into()), formula: None });
            for (r, obj, orig, disp, chk) in [
                (5u32, "IMG01", "240×160", "240×160", "原始大小"),
                (6, "IMG02", "240×160", "360×240", "放大比例"),
                (7, "IMG03", "240×160", "120×80", "隐藏1"),
                (8, "IMG04", "240×160", "120×80", "隐藏2"),
                (9, "透明PNG", "240×160", "240×160", "Alpha叠加"),
                (10, "锚点偏移", "240×160", "240×160", "非零像素偏移"),
            ] {
                sh.set(r, 0, Cell { value: Value::Text(obj.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Text(orig.into()), formula: None });
                sh.set(r, 2, Cell { value: Value::Text(disp.into()), formula: None });
                sh.set(r, 3, Cell { value: Value::Text(chk.into()), formula: None });
            }
            let mut f = sheetcore::sort_filter::Filter::new(4, 0, 10, 3);
            f.allows.insert(2, HashSet::from(["240×160".to_string(), "360×240".to_string()]));
            sh.hidden_rows = f.hidden_rows(sh).into();
            sh.filter = Some(f);
            assert!(sh.hidden_rows.contains(&7) && sh.hidden_rows.contains(&8));
        }
        // Directly below filtered column (B12) and two blank rows below (B14)
        a.sel = (11, 1);
        a.sel_end = (11, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,B6:B11)");
        a.cancel_edit();

        a.sel = (13, 1);
        a.sel_end = (13, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,B6:B11)");
        assert_eq!(a.editor.pick_rect, Some((5, 1, 10, 1)));
        a.ribbon_action("AutoSum", &ctx);
        assert!(a.editing.is_none());
        assert_eq!(a.wb.sheet(0).formula_of(13, 1), Some("=SUBTOTAL(9,B6:B11)"));
        assert_eq!(a.wb.sheet(0).value(13, 1), Value::Number(0.0));

        // Single-row imported header AutoFilter (<autoFilter ref="A5:D5"/>) also probes B6:B11 at B14.
        a.wb.sheet_mut(0).remove(13, 1);
        a.wb.sheet_mut(0).filter.as_mut().unwrap().range = (4, 0, 4, 3);
        a.sel = (13, 1);
        a.sel_end = (13, 1);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,B6:B11)");
        a.cancel_edit();

        // Completely empty column outside filter (E14) on an actively filtered sheet falls back
        // to =SUBTOTAL(9,) with caret ready for range picking (never =SUM()).
        a.sel = (13, 4);
        a.sel_end = (13, 4);
        a.ribbon_action("AutoSum", &ctx);
        {
            let ed = a.editing.as_ref().expect("筛选态空列自动求和应进入 SUBTOTAL 参数输入态");
            assert_eq!(ed.buf, "=SUBTOTAL(9,)");
            assert_eq!(ed.caret, 12);
        }
        a.insert_pick_reference(5, 2);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUBTOTAL(9,C6)");
        a.cancel_edit();

        // Once filter is cleared, empty column E14 reverts to standard =SUM().
        a.ribbon_action("FilterClear", &ctx);
        a.sel = (13, 4);
        a.sel_end = (13, 4);
        a.ribbon_action("AutoSum", &ctx);
        assert_eq!(a.editing.as_ref().unwrap().buf, "=SUM()");
        a.cancel_edit();
    }
}

#[test]
fn autosum_filtered_multicell_protection_undo_roundtrip_and_collab() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use std::collections::HashSet;

    let env = crate::test_env::TestEnv::new("autosum-filtered-multicell-collab");
    let ctx = egui::Context::default();

    let populate_filtered = |wb: &mut sheetcore::Workbook| {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("部门".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("数量".into()), formula: None });
        for (r, dept, amt, qty) in [
            (1u32, "销售", 100.0, 2.0),
            (2, "研发", 200.0, 4.0),
            (3, "销售", 300.0, 6.0),
            (4, "研发", 400.0, 8.0),
        ] {
            sh.set(r, 0, Cell { value: Value::Text(dept.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(amt), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(qty), formula: None });
        }
        let mut f = sheetcore::sort_filter::Filter::new(0, 0, 4, 2);
        f.allows.insert(0, HashSet::from(["销售".to_string()]));
        sh.hidden_rows = f.hidden_rows(sh).into();
        sh.filter = Some(f);
    };

    let make_app = || -> Box<SheetApp> {
        let mut app = wps_app(&ctx);
        populate_filtered(&mut app.wb);
        app.recalc_all_and_deps_adaptive();
        app
    };

    // 1) Multi-cell data selection B2:C5 under active filter -> B6/C6 = SUBTOTAL(9,...) + Undo/Redo.
    let mut app = make_app();
    app.sel = (1, 1);
    app.sel_end = (4, 2);
    app.ribbon_action("AutoSum", &ctx);
    assert_eq!(app.sel, (5, 1));
    assert_eq!(app.sel_end, (5, 2));
    assert_eq!(app.wb.sheet(0).formula_of(5, 1), Some("=SUBTOTAL(9,B2:B5)"));
    assert_eq!(app.wb.sheet(0).formula_of(5, 2), Some("=SUBTOTAL(9,C2:C5)"));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::Number(400.0));
    assert_eq!(app.wb.sheet(0).value(5, 2), Value::Number(8.0));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(5, 2), Value::Empty);
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::Number(400.0));
    assert_eq!(app.wb.sheet(0).value(5, 2), Value::Number(8.0));

    // 2) XLSX save + reload + recalc roundtrip preserves SUBTOTAL(9,...) and filtered values.
    let xlsx_path = env.path("autosum-filtered-roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &app.wb).expect("save filtered autosum xlsx");
    let mut reloaded = sheetcore::xlsx::load(&xlsx_path).expect("reload filtered autosum xlsx");
    sheetcore::formula::recalc_all_force(&mut reloaded);
    assert_eq!(reloaded.sheet(0).formula_of(5, 1), Some("=SUBTOTAL(9,B2:B5)"));
    assert_eq!(reloaded.sheet(0).value(5, 1), Value::Number(400.0));
    assert_eq!(reloaded.sheet(0).formula_of(5, 2), Some("=SUBTOTAL(9,C2:C5)"));
    assert_eq!(reloaded.sheet(0).value(5, 2), Value::Number(8.0));

    // 3) Selection ending at visible B2:B4 when trailing row B5 is hidden by filter:
    //    must NOT overwrite hidden B5 (400.0), and must write =SUBTOTAL(9,B2:B5) to visible B6!
    let mut app_vis = make_app();
    app_vis.sel = (1, 1);
    app_vis.sel_end = (3, 1);
    app_vis.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_vis.sel, (5, 1));
    assert_eq!(
        app_vis.wb.sheet(0).value(4, 1),
        Value::Number(400.0),
        "隐藏行 B5 原始数据绝不能被汇总公式覆盖"
    );
    assert_eq!(app_vis.wb.sheet(0).formula_of(5, 1), Some("=SUBTOTAL(9,B2:B5)"));
    assert_eq!(app_vis.wb.sheet(0).value(5, 1), Value::Number(400.0));

    // 4) Selection including a trailing blank visible row B2:C6 -> writes into B6:C6 directly.
    let mut app_blank = make_app();
    app_blank.sel = (1, 1);
    app_blank.sel_end = (5, 2);
    app_blank.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_blank.sel, (5, 1));
    assert_eq!(app_blank.sel_end, (5, 2));
    assert_eq!(app_blank.wb.sheet(0).formula_of(5, 1), Some("=SUBTOTAL(9,B2:B5)"));
    assert_eq!(app_blank.wb.sheet(0).formula_of(5, 2), Some("=SUBTOTAL(9,C2:C5)"));
    assert_eq!(app_blank.wb.sheet(0).value(6, 1), Value::Empty);

    // 5) Whole-column selection B:B under active filter -> skips filter header B1, writes B6 without OOM.
    let mut app_col = make_app();
    app_col.sel = (0, 1);
    app_col.sel_end = (sheetcore::sync::MAX_ROWS - 1, 1);
    app_col.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_col.sel, (5, 1));
    assert_eq!(app_col.wb.sheet(0).formula_of(5, 1), Some("=SUBTOTAL(9,B2:B5)"));
    assert_eq!(app_col.wb.sheet(0).value(5, 1), Value::Number(400.0));

    // 6) Multi-empty-cell horizontal selection B6:C6 below filtered table -> batch fills SUBTOTAL(9,...)
    let mut app_empty = make_app();
    app_empty.sel = (5, 1);
    app_empty.sel_end = (5, 2);
    app_empty.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_empty.wb.sheet(0).formula_of(5, 1), Some("=SUBTOTAL(9,B2:B5)"));
    assert_eq!(app_empty.wb.sheet(0).formula_of(5, 2), Some("=SUBTOTAL(9,C2:C5)"));
    assert_eq!(app_empty.wb.sheet(0).value(5, 1), Value::Number(400.0));
    assert_eq!(app_empty.wb.sheet(0).value(5, 2), Value::Number(8.0));

    // 7) Horizontal multi-cell selection B2:C2 while rows are filtered -> D2 = SUM(B2:C2), not SUBTOTAL.
    let mut app_horiz = make_app();
    app_horiz.sel = (1, 1);
    app_horiz.sel_end = (1, 2);
    app_horiz.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_horiz.sel, (1, 3));
    assert_eq!(app_horiz.wb.sheet(0).formula_of(1, 3), Some("=SUM(B2:C2)"));
    assert_eq!(app_horiz.wb.sheet(0).value(1, 3), Value::Number(102.0));

    // 8) Protected sheet rejection (both single-cell and multi-cell): zero mutation, redo preserved.
    let mut app_prot = make_app();
    app_prot.sel = (1, 1);
    app_prot.sel_end = (4, 1);
    app_prot.ribbon_action("AutoSum", &ctx);
    assert!(app_prot.apply_undo(false), "seed redo branch before protection check");
    let mut prot = sheetcore::protection::SheetProtection::default();
    prot.sheet = true;
    app_prot.wb.sheet_mut(0).protection = Some(prot);
    app_prot.wb.dirty = false;
    let depth_before = app_prot.undo.depth();
    let gen_before = app_prot.doc_gen;
    // Multi-cell rejected
    app_prot.sel = (1, 1);
    app_prot.sel_end = (4, 1);
    app_prot.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_prot.wb.sheet(0).value(5, 1), Value::Empty);
    assert_eq!(app_prot.undo.depth(), depth_before, "拒写不得破坏撤销/重做分支");
    assert_eq!(app_prot.doc_gen, gen_before);
    assert!(!app_prot.wb.dirty);
    // Single-cell rejected without clobbering status or opening editor
    app_prot.sel = (5, 1);
    app_prot.sel_end = (5, 1);
    app_prot.ribbon_action("AutoSum", &ctx);
    assert!(app_prot.editing.is_none());
    assert!(app_prot.editor.pick_rect.is_none());
    assert!(app_prot.status.contains("受保护"), "status={}", app_prot.status);
    assert_eq!(app_prot.undo.depth(), depth_before);
    assert_eq!(app_prot.doc_gen, gen_before);
    assert!(!app_prot.wb.dirty);

    // 9) Real TCP collaboration: guest executes filtered AutoSum, host & guest converge + Undo/Redo.
    let (mut host, mut guest) = sort_apps_with_baseline(&env, populate_filtered);
    guest.sel = (1, 1);
    guest.sel_end = (4, 2);
    guest.ribbon_action("AutoSum", &ctx);
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            a.wb.sheet(0).formula_of(5, 1) == Some("=SUBTOTAL(9,B2:B5)")
                && a.wb.sheet(0).value(5, 1) == Value::Number(400.0)
                && a.wb.sheet(0).formula_of(5, 2) == Some("=SUBTOTAL(9,C2:C5)")
                && a.wb.sheet(0).value(5, 2) == Value::Number(8.0)
        })
    });
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            a.wb.sheet(0).value(5, 1) == Value::Empty && a.wb.sheet(0).value(5, 2) == Value::Empty
        })
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            a.wb.sheet(0).formula_of(5, 1) == Some("=SUBTOTAL(9,B2:B5)")
                && a.wb.sheet(0).value(5, 1) == Value::Number(400.0)
        })
    });
}

#[test]
fn autosum_protected_sheet_allows_locked_source_into_unlocked_dest_and_blocks_locked_dest() {
    let _env = crate::test_env::TestEnv::new("autosum-protected-locked-source-unlocked-dest");
    let ctx = egui::Context::default();

    let unlocked_style = |app: &mut SheetApp| {
        app.wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        })
    };

    let make_protected_app = |unlock_a6: bool| {
        let mut app = SheetApp::new_with_context(&ctx, None);
        let unlocked_sid = unlocked_style(&mut app);
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..5u32 {
                sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64 * 10.0), formula: None });
            }
            if unlock_a6 {
                sh.set_style(5, 0, unlocked_sid);
            }
            let mut prot = sheetcore::protection::SheetProtection::default();
            prot.sheet = true;
            sh.protection = Some(prot);
        }
        app.wb.dirty = false;
        app
    };

    // (a1) Locked A1:A5 on protected sheet, unlocked A6 -> Ribbon AutoSum succeeds and writes =SUM(A1:A5).
    let mut app = make_protected_app(true);
    app.sel = (0, 0);
    app.sel_end = (4, 0);
    app.ribbon_action("AutoSum", &ctx);
    assert_eq!(app.wb.sheet(0).formula_of(5, 0), Some("=SUM(A1:A5)"));
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(150.0));
    assert_eq!(app.sel, (5, 0));
    assert_eq!(app.sel_end, (5, 0));
    assert!(app.apply_undo(false), "undo protected-sheet AutoSum: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty);
    assert!(app.apply_undo(true), "redo protected-sheet AutoSum: {}", app.status);
    assert_eq!(app.wb.sheet(0).formula_of(5, 0), Some("=SUM(A1:A5)"));

    // (a2) Real Alt+= keyboard shortcut path on locked A1:A5 into unlocked A6 also succeeds.
    assert!(app.apply_undo(false));
    app.sel = (0, 0);
    app.sel_end = (4, 0);
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 500.0))),
        modifiers: egui::Modifiers::ALT,
        events: vec![egui::Event::Key {
            key: egui::Key::Equals,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::ALT,
        }],
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| {
        app.handle_keys(ctx);
    });
    assert_eq!(app.wb.sheet(0).formula_of(5, 0), Some("=SUM(A1:A5)"));
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(150.0));
    assert_eq!(app.sel, (5, 0));

    // (a3) Protected sheet with active AutoFilter: locked A1:A5 (header + filtered rows), unlocked A6 -> SUBTOTAL(9,A2:A5).
    let mut app_flt = SheetApp::new_with_context(&ctx, None);
    let unlocked_flt = unlocked_style(&mut app_flt);
    {
        let sh = app_flt.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("Amt".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Number(100.0), formula: None });
        sh.set(2, 0, Cell { value: Value::Number(200.0), formula: None });
        sh.set(3, 0, Cell { value: Value::Number(300.0), formula: None });
        sh.set(4, 0, Cell { value: Value::Number(400.0), formula: None });
        sh.set_style(5, 0, unlocked_flt);
        let mut flt = sheetcore::sort_filter::Filter::new(0, 0, 4, 0);
        flt.allows.insert(0, ["100".to_string(), "300".to_string()].into_iter().collect());
        sh.hidden_rows = flt.hidden_rows(sh).into();
        sh.filter = Some(flt);
    }
    {
        let mut prot = sheetcore::protection::SheetProtection::default();
        prot.sheet = true;
        app_flt.wb.sheet_mut(0).protection = Some(prot);
    }
    app_flt.sel = (0, 0);
    app_flt.sel_end = (4, 0);
    app_flt.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_flt.wb.sheet(0).formula_of(5, 0), Some("=SUBTOTAL(9,A2:A5)"));
    assert_eq!(app_flt.wb.sheet(0).value(5, 0), Value::Number(400.0));

    // (a4) Horizontal locked C1:E1 into unlocked F1 + locked A1:A5 with blank unlocked A6 selected together.
    let mut app_more = make_protected_app(true);
    let unlocked_more = unlocked_style(&mut app_more);
    {
        let sh = app_more.wb.sheet_mut(0);
        sh.set(0, 2, Cell { value: Value::Number(5.0), formula: None });
        sh.set(0, 3, Cell { value: Value::Number(7.0), formula: None });
        sh.set(0, 4, Cell { value: Value::Number(8.0), formula: None });
        sh.set_style(0, 5, unlocked_more);
    }
    app_more.sel = (0, 2);
    app_more.sel_end = (0, 4);
    app_more.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_more.wb.sheet(0).formula_of(0, 5), Some("=SUM(C1:E1)"));
    assert_eq!(app_more.wb.sheet(0).value(0, 5), Value::Number(20.0));

    app_more.sel = (0, 0);
    app_more.sel_end = (5, 0);
    app_more.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_more.wb.sheet(0).formula_of(5, 0), Some("=SUM(A1:A5)"));
    assert_eq!(app_more.wb.sheet(0).value(5, 0), Value::Number(150.0));

    // (a5) Destination unlocked via ProtectedRange (Allow Edit Range) even when style.locked == true.
    let mut app_pr = make_protected_app(false);
    app_pr
        .wb
        .sheet_mut(0)
        .protected_ranges
        .push(sheetcore::protection::ProtectedRange::new(
            "Summary",
            vec![(5, 0, 5, 0)],
            "",
        ));
    app_pr.sel = (0, 0);
    app_pr.sel_end = (4, 0);
    app_pr.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_pr.wb.sheet(0).formula_of(5, 0), Some("=SUM(A1:A5)"));
    assert_eq!(app_pr.wb.sheet(0).value(5, 0), Value::Number(150.0));

    // (b1) Destination A6 IS locked on protected sheet -> cleanly rejected with zero mutation.
    let mut app_locked = make_protected_app(false);
    let depth_before = app_locked.undo.depth();
    let gen_before = app_locked.doc_gen;
    app_locked.sel = (0, 0);
    app_locked.sel_end = (4, 0);
    app_locked.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_locked.wb.sheet(0).formula_of(5, 0), None);
    assert_eq!(app_locked.wb.sheet(0).value(5, 0), Value::Empty);
    assert_eq!(app_locked.sel, (0, 0));
    assert_eq!(app_locked.sel_end, (4, 0));
    assert_eq!(app_locked.undo.depth(), depth_before);
    assert_eq!(app_locked.doc_gen, gen_before);
    assert!(!app_locked.wb.dirty);
    assert!(
        app_locked.status.contains("受保护"),
        "expected protection rejection status, got: {}",
        app_locked.status
    );

    // (b2) Multi-column destination where A6 is unlocked and B6 is locked -> atomic rejection (no partial write).
    let mut app_partial = make_protected_app(true);
    {
        let sh = app_partial.wb.sheet_mut(0);
        for r in 0..5u32 {
            sh.set(r, 1, Cell { value: Value::Number(1.0), formula: None });
        }
    }
    app_partial.wb.dirty = false;
    let partial_gen = app_partial.doc_gen;
    let partial_depth = app_partial.undo.depth();
    app_partial.sel = (0, 0);
    app_partial.sel_end = (4, 1);
    app_partial.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_partial.wb.sheet(0).formula_of(5, 0), None, "A6 must not be partially written");
    assert_eq!(app_partial.wb.sheet(0).formula_of(5, 1), None, "locked B6 must not be written");
    assert_eq!(app_partial.doc_gen, partial_gen);
    assert_eq!(app_partial.undo.depth(), partial_depth);
    assert!(!app_partial.wb.dirty);

    // (b3) Single-cell AutoSum on unlocked A6 opens preview & commits; on locked B6 is rejected without editor.
    let mut app_single = make_protected_app(true);
    app_single.sel = (5, 0);
    app_single.sel_end = (5, 0);
    app_single.ribbon_action("AutoSum", &ctx);
    assert_eq!(
        app_single.editing.as_ref().map(|e| e.buf.as_str()),
        Some("=SUM(A1:A5)")
    );
    assert!(app_single.commit_edit(None));
    assert_eq!(app_single.wb.sheet(0).value(5, 0), Value::Number(150.0));

    app_single.status.clear();
    app_single.sel = (5, 1);
    app_single.sel_end = (5, 1);
    app_single.ribbon_action("AutoSum", &ctx);
    assert!(app_single.editing.is_none());
    assert!(app_single.status.contains("受保护"), "status={}", app_single.status);

    // (b4) Non-lock blocker (deps_pending) still blocks AutoSum upfront even when destination A6 is unlocked.
    let mut app_deps = make_protected_app(true);
    app_deps.doc.calc.deps_pending = true;
    app_deps.sel = (0, 0);
    app_deps.sel_end = (4, 0);
    app_deps.ribbon_action("AutoSum", &ctx);
    assert_eq!(app_deps.wb.sheet(0).formula_of(5, 0), None);
    assert!(app_deps.status.contains("依赖图"), "status={}", app_deps.status);
}

#[test]
fn scenario_1286_adding_then_undoing_only_the_new_item_preserves_unmodified_records() {
    use crate::audit_history_tests as h;
    use sheetcore::{
        fixups::{read_part_file, write_parts},
        xlsx,
    };
    let env = crate::test_env::TestEnv::new("scenario-1286");
    env.sc("SC_AUTO_SHARE", "0");
    let _guard = env.chinese_controls();
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let part = "xl/worksheets/sheet1.xml";
    for n in [1, 32, 33] {
        let path = env.path(&format!("scenario-{n}.xlsx"));
        xlsx::save_atomic(&path, &sheetcore::Workbook::new_blank()).unwrap();
        let inputs = (1..=n)
            .map(|i| format!("<inputCells r='B{i}' val='44'/>"))
            .collect::<String>();
        let orig = format!("<scenario name='Old'>{inputs}</scenario>");
        let meta = "<scenario name='Meta' v:desc='Saved'><inputCells r='C2' val='21' numFmtId='2' v:link='P54'/><v:note/></scenario>";
        let body = format!(
            concat!(
                "<worksheet xmlns='http://schemas.openxmlformats.org/spreadsheetml/2006/main' ",
                "xmlns:mc='http://schemas.openxmlformats.org/markup-compatibility/2006' xmlns:v='urn:vendor' mc:Ignorable='v'>",
                "<sheetData><row r='1'><c r='A1'><v>11</v></c></row></sheetData><scenarios>{}{}</scenarios></worksheet>"
            ),
            orig, meta
        );
        write_parts(&path, &[(part.into(), body.into_bytes())]).unwrap();
        let check = |len| {
            let data = String::from_utf8(read_part_file(&path, part).unwrap()).unwrap();
            assert!(
                data.contains(&orig) && data.contains(meta),
                "old records at count={n} len={len}"
            );
            let b = xlsx::load(&path).unwrap();
            assert_eq!(b.sheet(0).scenarios.len(), len);
            assert_eq!(data.contains("Projection"), len == 3);
        };
        check(2);
        let mut a = h::open(&path, "Synthetic");
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        a.doc.collab.auto_share = false;
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.sel = (0, 0);
        a.sel_end = a.sel;
        let history = a.undo.depth();
        a.ribbon_action("ScenarioManager", &ctx);
        a.dialogs.what_if.scen_name = "Projection".into();
        fn label(s: &egui::Shape) -> Option<egui::Pos2> {
            match s {
                egui::Shape::Text(t)
                    if ["添加", "Add"]
                        .iter()
                        .any(|l| t.galley.text().trim().starts_with(l)) =>
                {
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(label),
                _ => None,
            }
        }
        let draw = |a: &mut SheetApp, events| {
            compact_dialog_frame(
                a,
                &ctx,
                SheetApp::scenario_window,
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1520., 1100.)),
                events,
            )
        };
        for _ in 0..6 {
            let _ = draw(&mut a, vec![]);
        }
        let pos = draw(&mut a, vec![])
            .shapes
            .iter()
            .find_map(|s| label(&s.shape))
            .unwrap();
        let _ = draw(&mut a, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = draw(
                &mut a,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert_eq!(a.undo.depth().0, history.0 + 1);
        assert_eq!(a.wb.sheet(0).scenarios.len(), 3);
        h::save(&mut a);
        assert!(!a.wb.dirty, "{}", a.status);
        check(3);
        assert!(a.apply_undo(false));
        assert_eq!(a.wb.sheet(0).scenarios.len(), 2);
        h::save(&mut a);
        assert!(!a.wb.dirty, "{}", a.status);
        check(2);
    }
}

#[test]
fn saved_1295_shape_order_follows_explicit_front_then_undo_and_redo() {
    use crate::test_env::FixtureSheets;
    use crate::{audit_history_tests as h, shape_ui::ShapeQuickAction};
    use sheetcore::{
        Workbook,
        textbox::{ShapeKind, TextBox},
        xlsx,
    };
    let env = crate::test_env::TestEnv::new("shape-1295");
    env.sc("SC_AUTO_SHARE", "0");
    for saved in [false, true] {
        let path = env.path(&format!("z-{saved}.xlsx"));
        let mut w = Workbook::new_blank();
        let shapes = || {
            [2u32, 3]
                .map(|id| TextBox {
                    id,
                    name: format!("T{id}"),
                    kind: ShapeKind::Rect,
                    from: (1, 0, 1, 0),
                    to: (4, 0, 4, 0),
                    fill: Some(if id == 2 {
                        [140, 50, 30]
                    } else {
                        [30, 70, 200]
                    }),
                    text: format!("item{id}"),
                    ..Default::default()
                })
                .to_vec()
        };
        if saved {
            w.fixture_sheet_mut(0).textboxes = shapes();
            w.fixture_sheet_mut(0).textboxes_dirty = true;
        }
        xlsx::save_atomic(&path, &w).unwrap();
        let mut a = h::open(&path, "Synthetic");
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        a.doc.collab.auto_share = false;
        if !saved {
            // This half only prepares new in-memory shapes. Test the actual order command both ways.
            a.wb.fixture_sheet_mut(0).textboxes = shapes();
            a.wb.fixture_sheet_mut(0).textboxes_dirty = true;
        }
        let order = |b: &Workbook| {
            b.sheet(0)
                .textboxes
                .iter()
                .map(|t| t.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&a.wb), ["T2", "T3"]);
        let history = a.undo.depth();
        a.tb_select_single(Some(0));
        a.tb_apply_quick_action(ShapeQuickAction::BringToFront);
        assert_eq!(a.undo.depth().0, history.0 + 1);
        for (i, want) in [["T3", "T2"], ["T2", "T3"], ["T3", "T2"]]
            .into_iter()
            .enumerate()
        {
            if i != 0 {
                assert!(a.apply_undo(i == 2));
            }
            assert_eq!(order(&a.wb), want);
            h::save(&mut a);
            assert!(!a.wb.dirty, "{}", a.status);
            assert_eq!(order(&xlsx::load(&path).unwrap()), want);
        }
    }
}

#[test] // #1206
fn split_checked_delimiters_and_execution_use_the_same_set() {
    use egui::{
        Event as E, Modifiers as M,
        accesskit::{Role, Toggled},
    };
    let env = crate::test_env::TestEnv::new("m2x04-split");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    for (n, (primary, extra, comma)) in [
        ("", ";", false),
        (";", "", false),
        (",;", "", true),
        (",", ";", true),
    ]
    .into_iter()
    .enumerate()
    {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut a = wps_app(&ctx);
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.workspace.has_open_workbook = true;
        a.app.prefs.backup_enabled = false;
        crate::cell_shift_band_tests::select(&mut a, (0, 0, 0, 0));
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(
            0,
            0,
            sheetcore::wps_data::text_cell("x,y;z"),
        );
        a.dialogs.data.data_dlg = Some(DataDlg {
            tab: 1,
            header: false,
            delim: primary.into(),
            extra_delims: extra.into(),
            destination: "D1".into(),
            ..Default::default()
        });
        let mut frame = eframe::Frame::_new_kittest();
        let mut render = |a: &mut SheetApp, events: Vec<E>| {
            ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1400., 900.),
                    )),
                    ..Default::default()
                },
                |ctx| eframe::App::update(a, ctx, &mut frame),
            )
        };
        for _ in 0..8 {
            let _ = render(&mut a, vec![]);
        }
        let out = render(&mut a, vec![]);
        for (delim, on) in [("分号", true), ("逗号", comma)] {
            let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
            let item = nodes
                .iter()
                .find(|(_, v)| {
                    v.role() == Role::CheckBox && v.label().is_some_and(|s| s.contains(delim))
                })
                .unwrap();
            assert_eq!(
                item.1.toggled(),
                Some(if on { Toggled::True } else { Toggled::False })
            );
        }
        let pos = dialog_control(&out, Role::Button, "执行").center();
        let _ = render(&mut a, vec![E::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = render(
                &mut a,
                vec![
                    E::PointerMoved(pos),
                    E::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: M::NONE,
                    },
                ],
            );
        }
        for _ in 0..12 {
            let _ = render(&mut a, vec![]);
        }
        let read = |w: &sheetcore::Workbook| [3, 4, 5].map(|c| w.display_cell(0, 0, c).to_string());
        let want = if comma {
            ["x", "y", "z"]
        } else {
            ["x,y", "z", ""]
        };
        assert_eq!(read(&a.wb), want);
        let file = env.path(&format!("split-{n}.xlsx"));
        sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
        env.retain_xlsx(
            &format!("04-{}", file.file_stem().unwrap().to_str().unwrap()),
            &file,
        );
        assert_eq!(read(&sheetcore::xlsx::load(&file).unwrap()), want);
        assert!(a.apply_undo(false));
        assert_eq!(read(&a.wb), ["", "", ""]);
    }
}

#[cfg(test)]
mod m5p2a_l;
