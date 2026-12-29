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
