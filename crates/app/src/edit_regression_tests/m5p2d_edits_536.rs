#![cfg(test)]
use super::*;

#[test]
fn m5p2d_536_inline_underline_only_accepts_lossless_styles() {
    let env = crate::test_env::TestEnv::new("m5p2d-536");
    for (double, accounting) in [(false, false), (true, false), (true, true), (false, true)] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheet_mut(0).set(0, 0, text("正文abc"));
        app.sel = (0, 0);
        app.sel_end = app.sel;
        ui_frame(&mut app, &ctx, vec![]);
        app.begin_edit(None);
        ui_frame(&mut app, &ctx, vec![]);
        app.editing.as_mut().unwrap().selection_override = Some((2, 5));
        ui_frame(&mut app, &ctx, vec![]);
        app.open_inline_format_font_dialog();
        assert!(app.dialogs.format.rich_edit_mode);
        let fmt = &mut app.dialogs.format;
        fmt.fmt_state.underline = true;
        fmt.fmt_state.double_underline = double;
        fmt.fmt_state.accounting_underline = accounting;
        fmt.fmt_touched.underline = true;
        fmt.fmt_touched.double_underline = true;
        fmt.fmt_touched.accounting_underline = true;
        app.apply_inline_format_font_dialog();
        app.open_inline_format_font_dialog();
        let st = &app.dialogs.format.fmt_state;

        assert_eq!(st.underline, !double && !accounting);
        app.apply_inline_format_font_dialog();
        assert!(app.commit_edit(None));
        let path = env.path(&format!("rich-{double}-{accounting}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let disk = sheetcore::xlsx::load(&path).unwrap();

        let runs = disk.sheet(0).rich.get(&(0, 0));
        if double || accounting {
            assert!(!runs.is_some_and(|runs| runs.iter().any(|r| r.underline)));
        } else {
            let runs = runs.unwrap();
            assert!(runs.iter().any(|r| r.text == "abc" && r.underline));
            assert!(runs.iter().any(|r| r.text == "正文" && !r.underline));
        }
    }
}
