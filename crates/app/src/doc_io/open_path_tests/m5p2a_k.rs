#![cfg(test)]
use super::*;

#[test]
fn m5p2a_840_pk_text_headers_open_as_text_and_renamed_workbooks_stay_binary() {
    let env = TestEnv::new("k840");
    for (name, sep) in [("codes.csv", ','), ("codes.tsv", '\t')] {
        let path = env.path(name);
        for header in ["PK", "PKGCode", "pkgCode", "\u{feff}PK"] {
            std::fs::write(&path, format!("{header}{sep}Amount\nabc{sep}123\n")).unwrap();
            let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            open_any(&mut *a, path.clone());
            drain(&mut a);
            let mut dlg = a
                .dialogs
                .data
                .csv_dlg
                .take()
                .unwrap_or_else(|| panic!("{header} {name} {}", a.status));
            dlg.wait_preview();
            a.confirm_csv(dlg);
            a.finish_csv_probe();
            assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(123.));
        }
        let actual = env.path("real.xlsx");
        write_book(&actual, 57.);
        std::fs::copy(&actual, &path).unwrap();
        assert!(super::super::open::has_workbook_signature(&path));
    }
}
