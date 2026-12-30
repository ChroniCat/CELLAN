#![cfg(test)]

use super::*;
use crate::ai_sandbox::{SandboxCancel, SandboxConfig, run_sandbox_subprocess};
use crate::test_env::TestEnv;
use sheetcore::{formula, xlinks, xlsx};

fn write_source(env: &TestEnv) {
    let mut src = Workbook::new_blank();
    src.sheets[0].name = "Data".into();
    src.sheets[0].set(0, 0, Cell { value: Value::Number(555.), formula: None });
    xlsx::save_atomic(&env.path("src.xlsx"), &src).unwrap();
}

fn check_link(wb: &Workbook, si: usize) {
    assert_eq!(wb.links.len(), 1);
    assert!(wb.links[0].target.ends_with("src.xlsx"));
    let f = wb.sheet(si).formula_of(0, 0).unwrap();
    assert_eq!(f.trim_start_matches('='), "[1]Data!A1");
}

fn check_round_trip(app: &mut SheetApp) {
    check_link(&app.wb, 0);
    let path = app.wb.path.clone().unwrap();
    xlsx::save_atomic(&path, &app.wb).unwrap();
    let mut reopened = xlsx::load(&path).unwrap();
    check_link(&reopened, 0);
    xlinks::refresh(&mut reopened);
    formula::recalc_all_force(&mut reopened);
    assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(555.));
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).formula_of(0, 0).is_none());
    assert!(app.apply_undo(true));
    check_link(&app.wb, 0);
}

#[test]
fn python_single_and_bulk_resolve_only_final_formulas_across_sheets() {
    let env = TestEnv::new("sbx-external-cells");
    write_source(&env);
    let mut app = crate::document_tests::app();
    app.wb.path = Some(env.path("dst.xlsx"));
    app.wb.sheets.push(Sheet::new("Other"));
    let mut bridge = WorkbookBridge::from_app(&app, &[], None).unwrap();
    let cfg = SandboxConfig::new(r#"
wb_set_cell(1, 1, formula="=[src.xlsx]Data!A1")
wb_set_cell(1, 2, formula="=[discarded.xlsx]Data!A1")
wb_set_cells([
    {"sheet":"Other", "cell":"A1", "formula":"[src.xlsx]Data!A1", "bold":True},
    {"cell":"B1", "value":42},
    {"cell":"C1", "value":"=[literal.xlsx]Data!A1"},
    {"cell":"D1", "formula":"=A1+1"}
])
"#);
    run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
    assert!(app.wb.links.is_empty());
    let receipt = bridge.into_patch().commit_to_app(&mut app).unwrap();
    assert_eq!(receipt.undo_ids.len(), 1);
    check_link(&app.wb, 1);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(42.));
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::text("=[literal.xlsx]Data!A1"));
    assert!(app.wb.sheet(0).formula_of(0, 2).is_none());
    check_round_trip(&mut app);
    check_link(&app.wb, 1);
    let mut reopened = xlsx::load(app.wb.path.as_ref().unwrap()).unwrap();
    xlinks::refresh(&mut reopened);
    formula::recalc_all_force(&mut reopened);
    assert_eq!(reopened.sheet(1).value(0, 0), Value::Number(555.));
    assert_eq!(reopened.sheet(0).value(0, 3), Value::Number(556.));
}

fn stage(app: &SheetApp, env: &TestEnv, image: bool) -> StagedWorkbookPatch {
    let input = env.path("input");
    std::fs::create_dir_all(&input).unwrap();
    std::fs::write(input.join("test.png"), make_png(24, 24)).unwrap();
    let mounts = mount_specs_from_paths(&[input]);
    let mut bridge = WorkbookBridge::from_app(app, &mounts, None).unwrap();
    unwrap_ok(bridge.handle_call(req(
        "wb_set_cell", vec![json!(1), json!(1)],
        vec![("formula", json!("=[src.xlsx]Data!A1")), ("bold", json!(true))],
    )));
    if image {
        unwrap_ok(bridge.handle_call(req(
            "wb_insert_image", vec![json!(1), json!(2), json!("/input/test.png")],
            vec![("fit", json!("embed"))],
        )));
    }
    bridge.into_patch()
}

#[test]
fn embedded_image_and_external_formula_commit_as_one_edit() {
    let env = TestEnv::new("sbx-external-image");
    write_source(&env);
    let mut app = crate::document_tests::app();
    app.wb.path = Some(env.path("mixed.xlsx"));
    let receipt = stage(&app, &env, true).commit_to_app(&mut app).unwrap();
    assert_eq!(receipt.undo_ids.len(), 1);
    check_round_trip(&mut app);
    assert_eq!(app.wb.cell_images.len(), 1);
    assert!(app.wb.sheet(0).formula_of(0, 1).unwrap().contains("DISPIMG"));
}

#[test]
fn protected_target_leaves_no_link_history_or_staged_style() {
    let env = TestEnv::new("sbx-external-protected");
    for image in [false, true] {
        let mut app = crate::document_tests::app();
        app.wb.path = Some(env.path("blocked.xlsx"));
        app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
            sheet: true, ..Default::default()
        });
        let before = (app.undo.depth(), app.doc_gen, app.wb.dirty, app.wb.styles.len());
        assert!(stage(&app, &env, image).commit_to_app(&mut app).is_err());
        assert_eq!(before, (app.undo.depth(), app.doc_gen, app.wb.dirty, app.wb.styles.len()));
        assert!(app.wb.links.is_empty() && app.wb.cell_images.is_empty());
        assert!(app.wb.sheet(0).formula_of(0, 0).is_none());
    }
}

#[test]
fn shared_python_rejects_new_sources_and_reuses_an_existing_link() {
    use crate::document_tests::{
        review_183_poll_until, sharing_fixes_tests::connect_shared_drive_delegated_pair,
    };
    let env = TestEnv::new("sbx-external-room");
    write_source(&env);
    let (_, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "room.xlsx", Workbook::new_blank());
    for image in [false, true] {
        let before = (guest.undo.depth(), guest.wb.dirty, guest.wb.styles.len());
        assert!(stage(&guest, &env, image).commit_to_app(&mut guest).is_err());
        assert_eq!(before, (guest.undo.depth(), guest.wb.dirty, guest.wb.styles.len()));
        assert!(guest.doc.collab.shift_intro.conditional_queue.is_empty());
        assert!(guest.wb.links.is_empty() && guest.wb.cell_images.is_empty());
        assert!(guest.wb.sheet(0).formula_of(0, 0).is_none());
    }
    guest.sel = (2, 0);
    guest.sel_end = guest.sel;
    guest.clip_paste(false, Some("=[src.xlsx]Data!A1".into()));
    guest.drain_collab_outbox_all();
    review_183_poll_until(&mut [&mut host, &mut guest], 8000, "source", |p| {
        p.iter().all(|a| a.wb.links.len() == 1 && a.wb.sheet(0).formula_of(2, 0).is_some())
    });
    let receipt = stage(&guest, &env, false).commit_to_app(&mut guest).unwrap();
    assert!(receipt.mutated_workbook);
    guest.drain_collab_outbox_all();
    review_183_poll_until(&mut [&mut host, &mut guest], 8000, "formula", |p| {
        p.iter().all(|a| a.wb.sheet(0).formula_of(0, 0).is_some())
    });
    check_link(&host.wb, 0);
    check_link(&guest.wb, 0);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn export_uses_the_new_files_own_link_table_without_reading_sources() {
    let env = TestEnv::new("sbx-external-export");
    let output = env.path("output");
    std::fs::create_dir_all(&output).unwrap();
    let app = crate::document_tests::app();
    let mut bridge = WorkbookBridge::from_app(
        &app, &[], Some(OutputDirSpec::new(output.clone())),
    ).unwrap();
    let export = || req(
        "export_new_xlsx",
        vec![json!("sub/dst.xlsx"), json!({"Out": [[
            {"formula":"=[src.xlsx]Data!A1"},
            {"value":"=[unused.xlsx]Data!A1"}
        ]]})],
        vec![],
    );
    unwrap_ok(bridge.handle_call(export()));
    assert!(app.wb.links.is_empty());
    assert_eq!(unwrap_err(bridge.handle_call(export())).0, HostExcType::FileExistsError);
    let mut reopened = xlsx::load(&output.join("sub/dst.xlsx")).unwrap();
    check_link(&reopened, 0);
    assert_eq!(reopened.links[0].target, "src.xlsx");
    assert!(reopened.links[0].abs.is_none());
    assert!(reopened.sheet(0).formula_of(0, 1).is_none());
    // The source does not exist until after the create-only export and reopen.
    write_source(&env);
    std::fs::copy(env.path("src.xlsx"), output.join("sub/src.xlsx")).unwrap();
    xlinks::refresh(&mut reopened);
    formula::recalc_all_force(&mut reopened);
    assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(555.));
}
