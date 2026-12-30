#![cfg(test)]
use super::*;
use sheetcore::Value;

#[test]
fn m5p2a_320_wizard_shares_quote_and_manual_delimiter_in_preview_and_import() {
    let env = crate::test_env::TestEnv::new("csv_delim");
    let path = env.path("large.csv");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    std::fs::write(&path, "Name;'A,B,C'\r".repeat(6000)).unwrap();
    let mut dlg = CsvDlg::new(&path, Target::current(&app, (0, 0)), &app.wb);
    dlg.wait_preview();
    dlg.quote = '\'';
    for choice in [None, Some('|'), Some(';')] {
        dlg.selected_delim = choice;
        dlg.reload();
        let delim = choice.unwrap_or(';');
        let expected = if delim == '|' { 1 } else { 2 };
        if !dlg.preview().is_empty() {
            assert_eq!((dlg.cols, dlg.delim), (expected, delim));
        }
        dlg.wait_preview();
        assert_eq!((dlg.cols, dlg.delim), (expected, delim));
    }
    app.confirm_csv(dlg);
    app.finish_csv_probe();
    assert_eq!(app.wb.sheet(0).value(5999, 1), Value::text("A,B,C"));
    assert_eq!(app.wb.sheet(0).value(5999, 2), Value::Empty);
}
