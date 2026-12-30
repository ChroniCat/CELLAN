#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1181_fit_rich_runs_and_visible_formula() {
    use sheetcore::Cell;
    use sheetcore::richtext::RichRun;
    let env = crate::test_env::TestEnv::new("ocr-fit08");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let _ = ctx.run(Default::default(), |_| {});
    let make = || {
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.caches.ui_ctx = Some(ctx.clone());
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a
    };
    let txt = |s: &str| Cell {
        value: Value::Text(s.into()),
        formula: None,
    };

    {
        let mut a = make();
        let s = "MONEY";
        let sh = a.wb.sheet_mut(0);
        sh.set(0, 0, txt(s));
        sh.set(0, 1, txt(s));
        sh.set(
            0,
            2,
            Cell {
                value: Value::Number(1.),
                formula: Some("=SUM(1,0,0,0,0,0,0,0,0,0,0,0)".into()),
            },
        );
        sh.set(0, 3, txt("adjacent"));
        sh.rich.insert(
            (0, 1),
            vec![
                RichRun {
                    size: Some(36.),
                    ..RichRun::plain("MONE")
                },
                RichRun::plain("Y"),
            ],
        );
        let visible = a.compute_autofit_cols(&ctx, 0, 2);
        a.doc.view.show_formulas = true;
        let shown = a.compute_autofit_cols(&ctx, 0, 2);
        let gw = |text: &str, pt: f32| {
            ctx.fonts(|f| {
                f.layout_no_wrap(
                    text.to_owned(),
                    egui::FontId::new(pt * 4. / 3., cell_family("")),
                    egui::Color32::BLACK,
                )
                .size()
                .x
            })
        };
        assert!(visible[1].1 >= gw("MONE", 36.) + gw("Y", 11.), "rich={visible:?}");
        assert!(
            shown[2].1 > visible[2].1 * 2.,
            "formula={shown:?} values={visible:?}"
        );
        assert_eq!(shown[0], visible[0]);
    }
}

#[test]
fn m5p2c_q_1217_wide_letters_never_clip_the_second_line() {
    use sheetcore::Cell;
    use sheetcore::style::CellStyle;
    let env = crate::test_env::TestEnv::new("ocr-fit08");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let _ = ctx.run(Default::default(), |_| {});
    let make = || {
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.caches.ui_ctx = Some(ctx.clone());
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a
    };
    let txt = |s: &str| Cell {
        value: Value::Text(s.into()),
        formula: None,
    };
    let style = CellStyle {
        wrap: true,
        size: 11.0,
        ..Default::default()
    };
    for s in ["WWWWWW", "iiiiii", "MMMMM", "ABCDEFG"] {
        let mut a = make();
        let sid = a.wb.styles.intern(style.clone());
        let sh = a.wb.sheet_mut(0);
        sh.set(0, 0, txt(s));
        sh.set_style(0, 0, sid);
        let w = (s.len() as f32 * 11. * 4. / 3. * 0.72 + 14.).ceil();
        sh.cols.set(0, w);
        let predicted = a.compute_autofit_rows(&ctx, 0, 0)[0].1;
        let actual = a.ideal_auto_row_height_with_ctx(0, Some(&ctx));
        let g = ctx.fonts(|f| {
            f.layout(
                s.to_string(),
                egui::FontId::new(11. * 4. / 3., cell_family("")),
                egui::Color32::BLACK,
                w - 12.,
            )
        });
        a.autofit_row(&ctx, 0);
        if s == "WWWWWW" {
            assert!(g.rows.len() >= 2, "wide fixture");
        }
        assert!(
            predicted + 1. >= g.size().y,
            "{s} measured={predicted} layout={} editing={actual}",
            g.size().y
        );
        assert!(a.wb.sheet(0).rows.size(0) + 1. >= g.size().y);
    }
}

#[test]
fn m5p2c_q_1218_last_wrapped_row_and_column_after_batch() {
    use sheetcore::Cell;
    use sheetcore::style::CellStyle;
    let env = crate::test_env::TestEnv::new("ocr-fit08");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let _ = ctx.run(Default::default(), |_| {});
    let make = || {
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.caches.ui_ctx = Some(ctx.clone());
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a
    };
    let txt = |s: &str| Cell {
        value: Value::Text(s.into()),
        formula: None,
    };
    let style = CellStyle {
        wrap: true,
        size: 11.0,
        ..Default::default()
    };
    for (rows, cols) in [
        (1u32, 127u32),
        (1, 128),
        (1, 129),
        (4095, 1),
        (4096, 1),
        (4097, 1),
    ] {
        let mut a = make();
        let sid = a.wb.styles.intern(style.clone());
        let sh = a.wb.sheet_mut(0);
        for r in 0..rows {
            for c in 0..cols {
                sh.set_style(r, c, sid);
            }
        }
        let mut t = vec!["a"; rows.max(cols) as usize];
        *t.last_mut().unwrap() = "a very long value that requires several lines to be fully displayed";
        if rows > 1 {
            a.wb.sheet_mut(0).rows.set(1, 29.);
        }
        let history = a.undo.depth().0;
        a.clip_paste(true, Some(t.join(if rows == 1 { "\t" } else { "\n" })));
        a.drain_long_edit();
        let sh = a.wb.sheet(0);
        assert!(a.wb.display_cell(0, rows - 1, cols - 1).len() > 30);
        let ideal = a.ideal_auto_row_height_with_ctx(rows - 1, Some(&ctx));
        assert!(
            sh.rows.size(rows - 1) + 1. >= ideal,
            "{rows}x{cols} actual={} need={ideal}",
            sh.rows.size(rows - 1)
        );
        if rows > 1 {
            assert_eq!(sh.rows.size(1), 29.);
        }
        assert_eq!(a.undo.depth().0, history + 1);
        a.do_undo(false);
        assert!(a.wb.display_cell(0, rows - 1, cols - 1).is_empty());
        let sh = a.wb.sheet(0);
        assert_eq!(sh.rows.size(rows - 1), sh.rows.default_size());
        if rows > 1 {
            assert_eq!(sh.rows.size(1), 29.);
        }
    }
    {
        let mut a = make();
        let sid = a.wb.styles.intern(style.clone());
        let sh = a.wb.sheet_mut(0);
        sh.set(0, 0, txt("a\nb\nc"));
        sh.set_style(0, 0, sid);
        sh.protection = Some(sheetcore::protection::SheetProtection::default());
        let h = a.wb.sheet(0).rows.size(0);
        let history = a.undo.depth();
        assert!(!a.sync_rect_for_wrap((0, 0, 0, 0), None));
        assert_eq!(a.undo.depth(), history);
        assert_eq!(a.wb.sheet(0).rows.size(0), h);
    }
    {
        let mut a = make();
        let sh = a.wb.sheet_mut(0);
        for r in 0..16385 {
            sh.set(r, 0, txt("a\nb\nc"));
        }
        a.sel = (0, 0);
        a.sel_end = (16384, 0);
        a.ribbon_action("WrapText", &ctx);
        a.drain_long_edit();
        let sh = a.wb.sheet(0);
        let expected = a.ideal_auto_row_height_with_ctx(16384, Some(&ctx));
        assert!(sh.rows.size(16384) + 1. >= expected);
        let path = env.path("rows.xlsx");
        sheetcore::xlsx::save(&path, &a.wb).unwrap();
        let d = sheetcore::xlsx::load(&path).unwrap();
        assert!(d.sheet(0).rows.size(16384) + 1. >= expected);
    }
}
