use crate::test_env::FixtureSheets as _;
use super::*;
use crate::{
    audit_history_tests::{open, save},
    test_env::TestEnv,
};
use sheetcore::{Workbook, richtext::RichRun, xlsx};

#[cfg(test)]
fn seed(w: &mut Workbook, first_bold: bool) {
    let (first, last) = if first_bold {
        ("甲", "乙")
    } else {
        ("month-", "USD")
    };
    let sh = w.fixture_sheet_mut(0);
    sh.set(1, 1, text(&format!("{first}{last}")));
    sh.rich.insert(
        (1, 1),
        vec![
            RichRun {
                bold: first_bold,
                ..RichRun::plain(first)
            },
            RichRun {
                bold: !first_bold,
                ..RichRun::plain(last)
            },
        ],
    );
    sh.rich_dirty = true;
    sh.set(2, 1, formula("=LEN(B2)"));
    sh.set(2, 2, number(123.));
}

#[cfg(test)]
fn verify_rich(w: &Workbook, first_bold: bool) {
    let sh = w.sheet(0);
    assert_eq!(
        sh.value(1, 1),
        Value::Text(if first_bold { "甲乙" } else { "month-USD" }.into())
    );
    let runs = sh
        .rich
        .get(&(1, 1))
        .expect("restored text must retain runs");
    let actual = runs
        .iter()
        .map(|r| (r.text.as_str(), r.bold))
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        if first_bold {
            [("甲", true), ("乙", false)]
        } else {
            [("month-", false), ("USD", true)]
        }
    );
    assert!(
        sh.get(2, 1)
            .unwrap()
            .formula
            .as_ref()
            .is_some_and(|f| f.contains("LEN(B2)"))
    );
    assert_eq!(sh.value(2, 2), Value::Number(123.));
}

#[cfg(test)]
fn exercise_values(gesture: &str) {
    let env = TestEnv::new(&format!("restore-runs-{gesture}"));
    env.sc("SC_AUTO_SHARE", "0");
    for fresh in [true, false] {
        let list = if fresh {
            "\"甲乙,丙\""
        } else {
            "\"month-USD,USD\""
        };
        let replacement = if fresh { "丙" } else { "USD" };
        let (ctx, mut a) = app_with_list(list);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.doc.collab.auto_share = false;
        a.sel_end = a.sel;
        seed(&mut a.wb, fresh);
        sheetcore::formula::recalc_all_force(&mut a.wb);
        let original = env.path("original.xlsx");
        if !fresh {
            xlsx::save_atomic(&original, &a.wb).unwrap();
            a.wb = xlsx::load(&original).unwrap();
        }
        a.wb.dirty = false;
        ui_frame(&mut a, &ctx, vec![]);
        verify_rich(&a.wb, fresh);
        let depth = a.undo.depth().0;
        match gesture {
            "clear" => a.ctx_menu_run(CtxAct::ClearDataKeepFormulas, 0, &ctx),
            "type" => {
                a.begin_edit(Some(replacement.into()));
                assert!(a.commit_edit(None), "{}", a.status);
            }
            "list" => {
                ui_frame(&mut a, &ctx, vec![key_event_alt(egui::Key::ArrowDown)]);
                assert!(a.interaction.dv_open.is_some());
                ui_frame(&mut a, &ctx, vec![key_event(egui::Key::ArrowDown, false)]);
                ui_frame(&mut a, &ctx, vec![key_event(egui::Key::Enter, false)]);
                assert!(a.interaction.dv_open.is_none());
            }
            _ => unreachable!(),
        }
        let changed = |w: &Workbook| {
            let sh = w.sheet(0);
            assert_eq!(
                sh.value(1, 1),
                if gesture == "clear" {
                    Value::Empty
                } else {
                    Value::Text(replacement.into())
                }
            );
            assert!(!sh.rich.contains_key(&(1, 1)));
            assert_eq!(sh.value(2, 2), Value::Number(123.));
        };
        changed(&a.wb);
        assert_eq!(a.undo.depth().0, depth + 1);
        if !fresh {
            save(&mut a);
            assert!(!a.wb.dirty, "{}", a.status);
            changed(&xlsx::load(&original).unwrap());
        }
        for redo in [false, true, false] {
            assert!(a.apply_undo(redo), "{}", a.status);
            let check = |wb: &Workbook| {
                if redo {
                    changed(wb)
                } else {
                    verify_rich(wb, fresh)
                }
            };
            check(&a.wb);
            assert_eq!(a.undo.depth().0, depth + usize::from(redo));
            let p = env.path(&format!("snapshot-{fresh}-{redo}.xlsx"));
            xlsx::save_atomic(&p, &a.wb).unwrap();
            check(&xlsx::load(&p).unwrap());
        }
        let restored = env.path(&format!("snapshot-{fresh}-false.xlsx"));
        env.retain_xlsx(&format!("974-{gesture}-{fresh}"), &restored);
    }
}

#[test]
fn clear_except_formulas_undo_restores_rich_text_in_new_and_existing_books() {
    exercise_values("clear");
}

#[test]
fn keyboard_list_selection_undo_restores_rich_text_in_new_and_existing_books() {
    exercise_values("list");
}

#[test]
fn typing_over_rich_text_is_still_reversible_across_save_and_redo() {
    exercise_values("type");
}

#[test]
fn floating_picture_embed_undo_restores_both_picture_and_rich_target_after_save() {
    let env = TestEnv::new("restore-runs-embed");
    env.sc("SC_AUTO_SHARE", "0");
    let image = env.path("swatch.png");
    image::RgbaImage::from_pixel(80, 20, image::Rgba([0_u8, 150, 80, 255]))
        .save(&image)
        .unwrap();
    for middle in [false, true] {
        let mut w = Workbook::new_blank();
        seed(&mut w, false);
        sheetcore::formula::recalc_all_force(&mut w);
        let p = env.path(&format!("embed-{middle}.xlsx"));
        xlsx::save_atomic(&p, &w).unwrap();
        let mut a = open(&p, "test");
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        a.sel = (1, 1);
        a.sel_end = a.sel;
        verify_rich(&a.wb, false);
        a.insert_picture_file(&image);
        assert_eq!(a.wb.sheet(0).pictures.len(), 1);
        let depth = a.undo.depth().0;
        a.pic_embed_in_cell(0);
        let check = |wb: &Workbook, embedded: bool| {
            let sh = wb.sheet(0);
            if embedded {
                assert!(sh.rich.get(&(1, 1)).is_none());
                assert!(
                    sh.get(1, 1)
                        .unwrap()
                        .formula
                        .as_deref()
                        .unwrap()
                        .contains("DISPIMG")
                );
                assert!(sh.pictures.is_empty());
            } else {
                verify_rich(wb, false);
                assert_eq!(sh.pictures.len(), 1);
            }
        };
        check(&a.wb, true);
        assert_eq!(a.undo.depth().0, depth + 1);
        if middle {
            save(&mut a);
            assert!(!a.wb.dirty, "{}", a.status);
            check(&xlsx::load(&p).unwrap(), true);
        }
        for redo in [false, true, false] {
            assert!(a.apply_undo(redo), "{}", a.status);
            check(&a.wb, redo);
            assert_eq!(a.undo.depth().0, depth + usize::from(redo));
            save(&mut a);
            assert!(!a.wb.dirty, "{}", a.status);
            check(&xlsx::load(&p).unwrap(), redo);
        }
        env.retain_xlsx(&format!("974-embed-{middle}"), &p);
    }
}

#[cfg(test)]
fn confirm_rich_dialog(a: &mut SheetApp, ctx: &egui::Context) {
    fn ok_button(shape: &egui::Shape) -> Option<egui::Pos2> {
        match shape {
            egui::Shape::Text(t) if t.galley.text() == "确定" => {
                Some(t.galley.rect.translate(t.pos.to_vec2()).center())
            }
            egui::Shape::Vec(v) => v.iter().find_map(ok_button),
            _ => None,
        }
    }
    for _ in 0..3 {
        ui_frame(a, ctx, vec![]);
    }
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1024.0, 768.0),
        )),
        ..Default::default()
    };
    let mut f = eframe::Frame::_new_kittest();
    let out = ctx.run(raw, |ctx| eframe::App::update(a, ctx, &mut f));
    let pos = out
        .shapes
        .iter()
        .find_map(|s| ok_button(&s.shape))
        .expect("Rich Text OK");
    click(a, ctx, pos);
    ui_frame(a, ctx, vec![]);
    assert!(a.dialogs.cell_sheet.rich_dlg.is_none(), "{}", a.status);
}

#[test]
fn rich_dialog_requires_authored_text_and_untouched_ok_does_not_replace_input() {
    let env = TestEnv::new("m2-rich-source-input");
    env.sc("SC_AUTO_SHARE", "0");
    let _lang = env.chinese_controls();
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    seed(&mut a.wb, true);
    let sid = a.wb.styles.intern(sheetcore::style::CellStyle {
        format: "0.00".into(),
        ..Default::default()
    });
    let sh = a.wb.fixture_sheet_mut(0);
    sh.set(0, 0, number(1.234567891));
    sh.set_style(0, 0, sid);
    sh.set(0, 1, formula("=A1*2"));
    sh.set(0, 2, formula("=\"raw\""));
    sh.set(
        0,
        3,
        Cell {
            value: Value::Bool(true),
            formula: None,
        },
    );
    sh.set_with_dynamic_declaration(0, 4, formula("=VSTACK(\"aa\",\"bb\")"), true);
    sh.set(0, 5, text("0012300"));
    sheetcore::formula::recalc_all_force(&mut a.wb);
    for _ in 0..3 {
        ui_frame(&mut a, &ctx, vec![]);
    }
    assert!(a.wb.sheet(0).input_state(1, 4).is_spill_tail());
    let stable = (a.doc_gen, a.wb.dirty, a.undo.depth());
    for (row, col) in [(0, 0), (0, 1), (0, 2), (0, 3), (0, 4), (1, 4)] {
        a.sel = (row, col);
        a.sel_end = a.sel;
        a.ribbon_action("RichText", &ctx);
        assert!(a.dialogs.cell_sheet.rich_dlg.is_none(), "{row}/{col}");
        assert!(!a.status.is_empty());
    }
    for pos in [(0, 5), (1, 1), (10, 0)] {
        a.sel = pos;
        a.sel_end = a.sel;
        a.ribbon_action("RichText", &ctx);
        let d = a
            .dialogs
            .cell_sheet
            .rich_dlg
            .as_ref()
            .expect("open on text or blank");
        if pos == (0, 5) {
            assert_eq!(sheetcore::richtext::runs_text(&d.runs), "0012300");
        }
        confirm_rich_dialog(&mut a, &ctx);
        assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), stable);
    }
    verify_rich(&a.wb, true);
    assert!(a.wb.sheet(0).input_state(10, 0).is_empty());
    a.sel = (0, 5);
    a.sel_end = a.sel;
    a.ribbon_action("RichText", &ctx);
    a.dialogs.cell_sheet.rich_dlg.as_mut().unwrap().runs = vec![
        RichRun {
            bold: true,
            ..RichRun::plain("00")
        },
        RichRun::plain("12300"),
    ];
    confirm_rich_dialog(&mut a, &ctx);
    assert_eq!(a.undo.depth().0, stable.2.0 + 1);
    for (i, styled) in [true, false, true].into_iter().enumerate() {
        if i > 0 {
            assert!(a.apply_undo(styled), "{}", a.status);
        }
        let path = env.path(&format!("source-{i}.xlsx"));
        xlsx::save_atomic(&path, &a.wb).unwrap();
        env.retain_xlsx(&format!("rich1068-{i}"), &path);
        let mut copy = xlsx::load(&path).unwrap();
        sheetcore::formula::recalc_all_force(&mut copy);
        for w in [&a.wb, &copy] {
            let sh = w.sheet(0);
            assert_eq!(sh.value(0, 0), Value::Number(1.234567891));
            assert_eq!(sh.formula_of(0, 1), Some("=A1*2"));
            assert_eq!(sh.formula_of(0, 2), Some("=\"raw\""));
            assert_eq!(sh.value(0, 3), Value::Bool(true));
            assert_eq!(sh.value(0, 5), Value::text("0012300"));
            assert_eq!(sh.rich.contains_key(&(0, 5)), styled);
            assert!(sh.input_state(1, 4).is_spill_tail());
            verify_rich(w, true);
        }
    }
}

#[test]
fn scenario_show_and_summary_keep_typed_changes_across_replacement_and_reopen() {
    use sheetcore::scenarios::{build_summary_sheet, capture, evaluate_summary_rows};
    let env = TestEnv::new("m2-scenario-typed");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = app();
    a.doc.collab.auto_share = false;
    let typed = [
        text("0012300"),
        text("9876543210987654321"),
        text("TRUE"),
        text(" false "),
        number(2.5),
        Cell {
            value: Value::Bool(true),
            formula: None,
        },
    ];
    let columns = (0..6).map(|c| (0, c)).collect::<Vec<_>>();
    let results = [(1, 0), (1, 1), (1, 2), (1, 3)];
    let sh = a.wb.fixture_sheet_mut(0);
    for (i, x) in typed.iter().enumerate() {
        sh.set(0, i as u32, x.clone());
    }
    for (i, fx) in ["=LEN(A1)", "=COUNT(A1:F1)", "=ISTEXT(C1)", "=ISLOGICAL(F1)"]
        .iter()
        .enumerate()
    {
        sh.set(1, i as u32, formula(fx));
    }
    let sc = capture(sh, "typed", "", (0, 0, 0, 5)).unwrap();
    for c in 0..6 {
        sh.set(0, c, number(99.));
    }
    let original = capture(sh, "numeric", "", (0, 0, 0, 5)).unwrap();
    sh.scenarios = vec![sc, original];
    sh.scenarios_dirty = true;
    sheetcore::formula::recalc_all_force(&mut a.wb);
    let expected = vec![
        Value::Number(7.),
        Value::Number(1.),
        Value::Bool(true),
        Value::Bool(true),
    ];
    let check = |w: &Workbook| {
        let sh = w.sheet(0);
        let rows = evaluate_summary_rows(w, 0, &sh.scenarios, &results, None);
        assert_eq!(rows[0], expected);
        assert_eq!(rows[1][1], Value::Number(6.));
        let output =
            build_summary_sheet("summary", "test", &columns, &results, &sh.scenarios, &rows);
        for (i, cell) in typed.iter().enumerate() {
            assert_eq!(output.value(2, i as u32 + 1), cell.value);
        }
        for (i, value) in expected.iter().enumerate() {
            assert_eq!(&output.value(2, 7 + i as u32), value);
        }
    };
    check(&a.wb);
    let path = env.path("typed.xlsx");
    xlsx::save_atomic(&path, &a.wb).unwrap();
    env.retain_xlsx("scenario1285-first", &path);
    a.wb = xlsx::load(&path).unwrap();
    check(&a.wb);
    let depth = a.undo.depth().0;
    a.show_scenario(0);
    for (i, applied) in [true, false, true].into_iter().enumerate() {
        if i > 0 {
            assert!(a.apply_undo(applied), "{}", a.status);
        }
        assert_eq!(a.undo.depth().0, depth + usize::from(applied));
        for (i, cell) in typed.iter().enumerate() {
            let expected = if applied {
                cell.value.clone()
            } else {
                Value::Number(99.)
            };
            assert_eq!(a.wb.sheet(0).value(0, i as u32), expected);
        }
        check(&a.wb);
    }
    // The same address can change from text to number or vice versa.
    let sh = a.wb.fixture_sheet_mut(0);
    let swap = sh.scenarios[0].clone();
    let other = sh.scenarios[1].clone();
    sh.scenarios[0].replace_inputs(other);
    sh.scenarios[1].replace_inputs(swap);
    sh.scenarios_dirty = true;
    let second = env.path("swapped.xlsx");
    xlsx::save_atomic(&second, &a.wb).unwrap();
    env.retain_xlsx("scenario1285-next", &second);
    let mut disk = xlsx::load(&second).unwrap();
    assert_eq!(disk.sheet(0).scenarios[0].cells[0].1, "99");
    disk.fixture_sheet_mut(0).scenarios.swap(0, 1);
    check(&disk);
}
