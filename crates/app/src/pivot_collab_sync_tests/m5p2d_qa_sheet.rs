#![cfg(test)]

use super::*;

#[test]
fn probe_keeps_existing_sheet_names_and_removes_only_its_new_sheet() {
    for mode in ["locked", "duplicate", "normal"] {
        let env = crate::test_env::TestEnv::new("probe-sheet-id");
        env.sc("SC_A_TEST", "1");
        let mut wb = make_sales_workbook();
        wb.sheets.push(sheetcore::Sheet::new("Second"));
        if mode == "duplicate" {
            wb.sheets[0].name = "新表".into();
        }
        if mode == "locked" {
            wb.protection = Some(Default::default());
        }
        let mut a = make_app_with_wb(wb);
        let list = |a: &SheetApp| {
            a.wb.sheets
                .iter()
                .map(|s| (s.identity, s.name.clone()))
                .collect::<Vec<_>>()
        };
        let expected = list(&a);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let _ = ctx.run(Default::default(), |ctx| {
            a.a_group_probe(ctx);
        });
        assert_eq!(expected, list(&a), "{mode}");
        assert!(a.dialogs.collab_chart_app.delete_sheet_confirm.is_none());
    }
}
