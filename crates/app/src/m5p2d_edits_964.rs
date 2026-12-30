#![cfg(test)]
use super::*;

#[test]
fn m5p2d_964_derived_styles_preserve_theme_and_quote_after_reopen() {
    use sheetcore::{
        Cell, Value, Workbook,
        style::CellStyle,
        style_theme::{ThemeRef, XfTheme},
    };
    let env = crate::test_env::TestEnv::new("m5p2d-964");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let style = CellStyle {
        color: [79, 129, 189],
        ..Default::default()
    };
    let theme = XfTheme {
        font: Some(ThemeRef { idx: 4, tint: 0.0 }),
        fill: None,
    };
    let sid = a.wb.styles.intern_with_ext(style, theme, None, true);
    a.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::text("007"),
            formula: None,
        },
    );
    a.wb.sheets[0].set_style(0, 0, sid);
    let state = |w: &Workbook| {
        let id = w.sheet(0).style_of(0, 0);
        (
            w.styles.theme_of(id).font.map(|f| f.idx),
            w.styles.quote_of(id),
            w.styles.get(id).bold,
            w.styles.get(id).format.clone(),
            w.display_cell(0, 0, 0),
        )
    };
    let src = env.path("test.xlsx");
    sheetcore::xlsx::save_atomic(&src, &a.wb).unwrap();
    a.wb = sheetcore::xlsx::load(&src).unwrap();

    assert_eq!((state(&a.wb).0, state(&a.wb).1), (Some(4), true));
    let h = tests::RuntimeToolHarness::attach(&mut a, &ctx);
    for (i, (tool, args, bold)) in [
        (
            "set_cells",
            json!({"edits":[{"cell":"A1","bold":false}]}),
            false,
        ),
        (
            "set_cells",
            json!({"edits":[{"cell":"A1","bold":true}]}),
            true,
        ),
        (
            "apply_workbook_patch",
            json!({"ops":[{"op":"set_cells","edits":[{"cell":"A1","bold":false}]}]}),
            false,
        ),
        (
            "fill_formula_range",
            json!({"range":"A1","top_left_formula":"=12","format":"0.00"}),
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let r = h.run_tool(&mut a, &ctx, &format!("fmt-{i}"), tool, args);
        if i != 0 {
            assert!(r.ok);
        }
        let dst = env.path(&format!("edited-{i}.xlsx"));
        sheetcore::xlsx::save_atomic(&dst, &a.wb).unwrap();
        if i == 1 {
            env.retain_xlsx("edits-964-theme", &dst);
        }
        let disk = sheetcore::xlsx::load(&dst).unwrap();
        for w in [&a.wb, &disk] {
            let (theme, quote, b, fmt, display) = state(w);
            assert_eq!((theme, quote, b), (Some(4), true, bold), "{tool}");
            if i < 3 {
                assert_eq!(display, "007");
            } else {
                assert_eq!(fmt, "0.00");
            }
        }
    }
}
