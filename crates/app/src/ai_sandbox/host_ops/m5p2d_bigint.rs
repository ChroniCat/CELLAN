#![cfg(test)]
use super::*;

#[test]
fn m5p2d_850_monty_set_cells_keeps_adjacent_integer_ids() {
    use crate::ai_sandbox::{SandboxCancel, SandboxConfig, run_sandbox_subprocess};
    let env = crate::test_env::TestEnv::new("monty-integer");
    let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    let mut bridge = WorkbookBridge::from_workbook(&app.wb, 0, &[], None).unwrap();
    let cfg = SandboxConfig::new(
        r#"
wb_set_cells([{"row":1,"col":1,"value":9007199254740992},{"row":2,"col":1,"value":9007199254740993},{"row":3,"col":1,"value":18446744073709551616}])
wb_set_cell(4,1,-9007199254740993)
"done"
"#,
    );
    let result = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
    assert_eq!(result.value, "done");
    assert!(bridge.into_patch().commit_to_app(&mut app).is_ok());
    let p = env.path("full-id.xlsx");
    sheetcore::xlsx::save_atomic(&p, &app.wb).unwrap();
    let disk = sheetcore::xlsx::load(&p).unwrap();
    for book in [&app.wb, &disk] {
        let s = book.sheet(0);
        assert_eq!(s.value(0, 0), Value::Number(9007199254740992.));
        for (r, id) in [
            (1, "9007199254740993"),
            (2, "18446744073709551616"),
            (3, "-9007199254740993"),
        ] {
            assert_eq!(s.value(r, 0), Value::text(id));
        }
    }
}
