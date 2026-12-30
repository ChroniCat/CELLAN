#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
use sheetcore::{Cell, Value};

fn ready(ctx: &egui::Context) -> Box<SheetApp> {
    crate::clear_test_clipboard();
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a
}

#[test]
fn m5p2d_983_row_and_column_differences_keep_formula_string_literals_exact() {
    use crate::wps_menus::SpecialTarget as T;
    let _e = TestEnv::new("m5p2d-983");
    let ctx = egui::Context::default();
    for vertical in [true, false] {
        let (r, c, target) = if vertical {
            (1, 0, T::ColDifferences)
        } else {
            (0, 1, T::RowDifferences)
        };
        for (left, right, different) in [
            (r#"="成本 A""#, r#"="成本A""#, true),
            (r#"="X""#, r#"="x""#, true),
            (r#"="a"" B""#, r#"="a""B""#, true),
            (r#"="x""#, r#"="x""#, false),
            ("=A3 * 2", if vertical { "=A4*2" } else { "=B3*2" }, false),
        ] {
            let mut a = ready(&ctx);
            for (r, c, f) in [(0, 0, left), (r, c, right)] {
                a.wb.sheet_mut(0).set(
                    r,
                    c,
                    Cell {
                        value: Value::Empty,
                        formula: Some(f.into()),
                    },
                );
            }
            sheetcore::formula::recalc_all_force(&mut a.wb);
            a.sel = (0, 0);
            a.sel_end = (r, c);
            let before = a.sel_rects();
            a.select_special(target);
            if different {
                assert_eq!(a.sel_rects(), vec![(r, c, r, c)], "{left} vs {right}");
            } else {
                assert_eq!(a.sel_rects(), before, "{left} vs {right}");
            }
        }
    }
}

#[test]
fn m5p2d_988_paste_link_quotes_digit_and_reference_like_sheets_and_roundtrips() {
    let e = TestEnv::new("m5p2d-988");
    let ctx = egui::Context::default();
    for (i, name) in ["2026", "2026Q1", "R1C1", "A1", "O'Brien", "Src"]
        .into_iter()
        .enumerate()
    {
        let mut a = ready(&ctx);
        a.wb.sheets.push(sheetcore::Sheet::new("Tar"));
        a.wb.sheet_mut(0).name = name.into();
        a.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::text("Budget"),
                formula: None,
            },
        );
        a.sel = (0, 0);
        a.sel_end = a.sel;
        a.clip_copy(false, &ctx);
        a.switch_sheet_view(1);
        a.sel = (0, 3);
        a.sel_end = a.sel;
        let depth = a.undo.depth().0;
        a.paste_link();
        assert_eq!(a.undo.depth().0, depth + 1);
        let verify = |w: &mut sheetcore::Workbook| {
            sheetcore::formula::recalc_all_force(w);
            assert_eq!(w.sheet(1).value(0, 3), Value::text("Budget"), "{name}");
            let f = w.sheet(1).formula_of(0, 3).unwrap();
            if name != "Src" {
                assert!(
                    f.contains(&format!("'{}'!", name.replace('\'', "''"))),
                    "{f}"
                );
            }
        };
        verify(&mut a.wb);
        let file = e.path(&format!("linked-{i}.xlsx"));
        sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
        verify(&mut sheetcore::xlsx::load(&file).unwrap());
        if name == "2026" {
            e.retain_xlsx("calc-988-numeric", &file);
        }
        a.do_undo(false);
        assert_eq!(a.wb.sheet(1).value(0, 3), Value::Empty);
    }
}

#[test]
fn m5p2d_555_clicking_highlighted_variadic_pill_selects_the_actual_argument() {
    use crate::formula_edit::{
        FormulaHelpAction, active_signature_part_index, draw_formula_help, formula_help_at,
    };
    let _env = crate::test_env::TestEnv::new("m5p2d-555");
    for (src, loc) in [
        ("=SUMIFS(A:A,B:B,1,C:C,2)", "C:C"),
        ("=SUMIFS(A:A,B:B,1,C:C,2)", "B:B"),
        ("=SUM(A1,B1,C1,D1)", "D1"),
    ] {
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        let caret = src.find(loc).unwrap() + 1;
        a.begin_edit(Some(src.into()));
        a.editing.as_mut().unwrap().caret = caret;
        let h = formula_help_at(src, caret).unwrap();
        let arg = h.active_arg.unwrap();
        let sig = h.signature.as_ref().unwrap();
        let idx = active_signature_part_index(sig, arg).unwrap();
        let label = sig
            .split_once('(')
            .unwrap()
            .1
            .trim_end_matches(')')
            .split(',')
            .nth(idx)
            .unwrap()
            .trim();
        let render = |events| {
            let mut act = FormulaHelpAction::default();
            let out = ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280., 800.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    act = draw_formula_help(
                        ctx,
                        egui::Rect::from_min_size(egui::pos2(180., 96.), egui::vec2(400., 24.)),
                        &h,
                        0,
                        true,
                        None,
                    );
                },
            );
            let labels = out
                .shapes
                .iter()
                .filter_map(|e| {
                    if let egui::Shape::Text(t) = &e.shape {
                        Some((t.galley.text().to_owned(), t.pos + t.galley.size() * 0.5))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            (act, labels)
        };
        let _ = render(vec![]);
        let _ = render(vec![]);
        let (_, labels) = render(vec![]);
        let Some((_, pos)) = labels.iter().find(|(s, _)| s == label) else {
            panic!("no pill {label} {labels:?}");
        };
        let pos = *pos;
        let btn = |pressed| egui::Event::PointerButton {
            pos,
            pressed,
            modifiers: egui::Modifiers::NONE,
            button: egui::PointerButton::Primary,
        };
        let _ = render(vec![egui::Event::PointerMoved(pos), btn(true)]);
        let (act, _) = render(vec![egui::Event::PointerMoved(pos), btn(false)]);
        if let Some(click) = act.clicked_arg {
            a.select_formula_help_arg(&ctx, egui::Id::new("fx_edit"), click);
        }
        let sel = a
            .editing
            .as_ref()
            .and_then(|ed| ed.text_selection)
            .map(|(s, e)| &src[s..e]);
        assert_eq!(act.clicked_arg, Some(arg));
        assert_eq!(sel, Some(loc));
    }
}
