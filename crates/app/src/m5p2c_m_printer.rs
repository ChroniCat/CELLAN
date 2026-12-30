#![cfg(test)]
use super::*;
use crate::test_env::FixtureSheets;

#[test]
fn m5p2c_1479_prepared_settings_stay_bound_to_the_preview_and_its_contents() {
    let _env = crate::test_env::TestEnv::new("m5p2c_print_origin");
    let ctx = egui::Context::default();
    for step in ["exit", "selection", "value", "range", "scope", "unchanged"] {
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.dialogs.page_setup.print_preview = true;
        app.dialogs.page_setup.page_setup_printer = "mock".into();
        app.print_studio.scope = 2;
        let cell = |n| sheetcore::Cell {
            value: sheetcore::Value::Number(n),
            formula: None,
        };
        app.wb.fixture_sheet_mut(0).set(0, 0, cell(11.));
        app.wb.fixture_sheet_mut(0).set(1, 0, cell(22.));
        app.prepare_system_print(|_, _| Some(vec![1]));
        assert!(app.print_studio.dialog_prep.is_some());
        match step {
            "exit" => app.finish_print_studio_frame(&ctx, false),
            "selection" => app.sel = (1, 0),
            "value" => {
                app.wb.fixture_sheet_mut(0).set(0, 0, cell(33.));
            }
            "range" => app.print_studio.page_range_text = "2".into(),
            "scope" => app.print_studio.scope = 1,
            _ => {}
        }
        if let Some(pending) = app.print_studio.dialog_prep.as_mut() {
            pending.started -= PRINTER_WAIT;
        }
        assert_eq!(
            app.take_prepared_system_print().is_some(),
            step == "unchanged",
            "{step}"
        );
        assert!(app.print_studio.dialog_prep.is_none());
    }
}
