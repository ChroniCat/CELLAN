#![cfg(test)]

use super::*;
#[test]
fn m5p2a_860_conditional_create_checks_target_at_execution_time() {
    use crate::ai_sandbox::{
        SandboxCancel, SandboxConfig, host_ops::WorkbookBridge, run_sandbox_in_process,
    };
    let _env = crate::test_env::TestEnv::new("conditional-create");
    let ctx = eframe::egui::Context::default();
    for flag in ["True", "False"] {
        let code = format!(
            "flag = {flag}\nresult = wb_manage_sheet('create','Out') if flag else None\nwb_set_cell(1,1,42,sheet='Out')"
        );
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        let mut b = WorkbookBridge::from_workbook(&a.wb, 0, &[], None).unwrap();
        let check = scan(&code, Default::default()).unwrap();
        assert!(!check.sheets.iter().any(|s| s == "Out"));
        let result =
            run_sandbox_in_process(&SandboxConfig::new(&code), &mut b, &SandboxCancel::new());
        assert_eq!(result.is_ok(), flag == "True");
        if result.is_ok() {
            b.into_patch().commit_to_app(&mut a).unwrap();
            assert_eq!(a.wb.sheets[1].value(0, 0), sheetcore::Value::Number(42.));
        } else {
            assert_eq!(a.wb.sheets.len(), 1);
        }
    }
}
