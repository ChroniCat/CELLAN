#![cfg(test)]

use super::*;
use sheetcore::model::{Cell, Value, Workbook};

fn write_source(env: &crate::test_env::TestEnv) {
    let mut src = Workbook::new_blank();
    src.sheets[0].name = "Data".into();
    for (r, n) in [555., 777.].into_iter().enumerate() {
        src.sheets[0].set(
            r as u32,
            0,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        );
    }
    sheetcore::xlsx::save_atomic(&env.path("src.xlsx"), &src).unwrap();
}

fn check_saved(app: &mut SheetApp, rows: u32) {
    let path = app.wb.path.clone().unwrap();
    assert_eq!(app.wb.links.len(), 1);
    for r in 0..rows {
        assert_eq!(
            app.wb
                .sheet(0)
                .formula_of(r, 0)
                .unwrap()
                .trim_start_matches('='),
            format!("[1]Data!A{}", r + 1)
        );
    }
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let mut reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.links.len(), 1);
    assert!(reopened.links[0].target.ends_with("src.xlsx"));
    sheetcore::xlinks::refresh(&mut reopened);
    sheetcore::formula::recalc_all_force(&mut reopened);
    assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(555.));
    if rows > 1 {
        assert_eq!(reopened.sheet(0).value(1, 0), Value::Number(777.));
    }
    app.ai.busy = false;
    assert!(app.apply_undo(false));
    for r in 0..rows {
        assert!(app.wb.sheet(0).formula_of(r, 0).is_none());
    }
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.links.len(), 1);
    assert!(app.wb.links[0].target.ends_with("src.xlsx"));
    assert_eq!(
        app.wb
            .sheet(0)
            .formula_of(0, 0)
            .unwrap()
            .trim_start_matches('='),
        "[1]Data!A1"
    );
}

#[test]
fn external_text_paste_registers_one_source_and_preserves_literals() {
    let env = crate::test_env::TestEnv::new("external-text");
    write_source(&env);
    for rows in [1, 2] {
        let mut app = crate::document_tests::app();
        app.wb.path = Some(env.path(&format!("dst-{rows}.xlsx")));
        let text = if rows == 1 {
            "=[src.xlsx]Data!A1"
        } else {
            "=[src.xlsx]Data!A1\n=[src.xlsx]Data!A2"
        };
        app.clip_paste(false, Some(text.into()));
        check_saved(&mut app, rows);
    }
    let mut app = crate::document_tests::app();
    app.wb.path = Some(env.path("literal.xlsx"));
    app.clip_paste(true, Some("=[src.xlsx]Data!A1".into()));
    assert!(app.wb.links.is_empty());
    assert!(app.wb.sheet(0).formula_of(0, 0).is_none());
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        Value::Text("=[src.xlsx]Data!A1".into())
    );
    let id = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "@".into(),
        ..Default::default()
    });
    app.wb.sheets[0].set_style(0, 0, id);
    app.clip_paste(
        false,
        Some("=[src.xlsx]Data!A1\t\"=[src.xlsx]Data!A2\"".into()),
    );
    assert!(app.wb.links.is_empty());
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        Value::Text("=[src.xlsx]Data!A1".into())
    );
    assert!(app.wb.sheet(0).formula_of(0, 1).is_none());
}

#[test]
fn ai_set_cells_and_fill_register_only_committed_external_formulas() {
    let env = crate::test_env::TestEnv::new("external-ai");
    write_source(&env);
    let ctx = egui::Context::default();
    for (tool, args, rows) in [
        (
            "set_cells",
            json!({"edits":[{"cell":"A1","formula":"=[src.xlsx]Data!A1"}]}),
            1,
        ),
        (
            "fill_formula_range",
            json!({"range":"A1:A2","top_left_formula":"=[src.xlsx]Data!A1"}),
            2,
        ),
    ] {
        for denied in [false, true] {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.wb.path = Some(env.path(&format!("{tool}.xlsx")));
            app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
            if denied {
                app.wb.sheet_mut(0).protection = Some(Default::default());
            }
            let harness = tests::RuntimeToolHarness::attach(&mut app, &ctx);
            let reply = harness.run_tool(&mut app, &ctx, "external", tool, args.clone());
            if denied {
                assert!(!reply.ok);
                assert!(app.wb.links.is_empty() && !app.undo.can_undo());
            } else {
                assert!(reply.ok, "{:?}", reply.output);
                check_saved(&mut app, rows);
            }
        }
    }
}

#[test]
fn overwritten_or_rejected_input_does_not_register_a_book() {
    let _env = crate::test_env::TestEnv::new("external-overwritten");
    let mut app = crate::document_tests::app();
    app.ai.bound_doc_uid = Some(app.doc_uid);
    let edits = json!({"edits":[
        {"cell":"A1","formula":"=[unused.xlsx]Data!A1"},
        {"cell":"A1","value":42},
        {"cell":"A1","bold":true}
    ]});
    assert!(app.tool_set_cells(&edits, false).is_ok());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.));
    assert!(app.wb.links.is_empty());
    app.wb.sheet_mut(0).protection = Some(Default::default());
    let depth = app.undo.depth();
    app.clip_paste(false, Some("=[src.xlsx]Data!A1".into()));
    assert_eq!(app.undo.depth(), depth);
    assert!(app.wb.links.is_empty());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.));
}

#[test]
fn shared_external_paste_carries_source_and_formula_together() {
    use crate::document_tests::{
        review_183_poll_until, sharing_fixes_tests::connect_shared_drive_delegated_pair,
    };
    let env = crate::test_env::TestEnv::new("shared-formula");
    write_source(&env);
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "shared.xlsx", Workbook::new_blank());
    guest.ai.bound_doc_uid = Some(guest.doc_uid);
    let styles = guest.wb.styles.len();
    let args = json!({"edits":[{"cell":"A1","formula":"=[src.xlsx]Data!A1","bold":true}]});
    assert!(guest.tool_set_cells(&args, false).is_err());
    assert_eq!(guest.wb.styles.len(), styles);
    assert!(guest.wb.links.is_empty() && !guest.undo.can_undo());
    assert!(guest.wb.sheet(0).formula_of(0, 0).is_none());
    guest.clip_paste(false, Some("=[src.xlsx]Data!A1".into()));
    guest.drain_collab_outbox_all();
    review_183_poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "linked room paste",
        |p| {
            p.iter().all(|a| {
                a.wb.links.len() == 1
                    && a.wb
                        .sheet(0)
                        .formula_of(0, 0)
                        .is_some_and(|f| f.trim_start_matches('=') == "[1]Data!A1")
            })
        },
    );
    host.save(false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while host.tasks.saving.is_some() || host.wb.dirty || guest.wb.dirty {
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        guest.poll_save();
        assert!(
            std::time::Instant::now() < deadline,
            "{} / {}",
            host.status,
            guest.status
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(wb.links.len(), 1);
    assert_eq!(
        wb.sheet(0)
            .formula_of(0, 0)
            .unwrap()
            .trim_start_matches('='),
        "[1]Data!A1"
    );
    guest.leave_session();
    host.leave_session();
}

#[test]
fn an_open_namesake_does_not_rebind_a_registered_book() {
    let env = crate::test_env::TestEnv::new("namesake");
    let mut app = crate::document_tests::app();
    app.wb.path = Some(env.path("other").join("src.xlsx"));
    app.wb.sheets[0].name = "Data".into();
    app.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(999.),
            formula: None,
        },
    );
    app.open_in_new_tab(std::path::PathBuf::new());
    let dst = env.path("report.xlsx");
    let src = env.path("original").join("src.xlsx");
    let (target, abs) = crate::doc_io::xlinks::xlink_file_targets(Some(&dst), &src).unwrap();
    app.wb.path = Some(dst);
    let mut original = sheetcore::xlinks::ExternalBook {
        index: 1,
        target,
        abs: Some(abs),
        sheets: vec!["Data".into()],
        ..Default::default()
    };
    original.cache.insert((0, 0, 0), Value::Number(555.));
    app.wb.links.push(original.clone());
    app.clip_paste(false, Some("=[src.xlsx]Data!A1".into()));
    assert_eq!(app.wb.links, vec![original]);
    assert!(!app.app.xlink_tab_uids.contains_key(&(app.doc_uid, 1)));
    assert_eq!(
        app.wb
            .sheet(0)
            .formula_of(0, 0)
            .unwrap()
            .trim_start_matches('='),
        "[1]Data!A1"
    );
}

#[test]
fn scattered_text_paste_resolves_only_the_formula_destinations() {
    let env = crate::test_env::TestEnv::new("external-scattered");
    write_source(&env);
    let mut app = crate::document_tests::app();
    app.wb.path = Some(env.path("scatter.xlsx"));
    let id = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "@".into(),
        ..Default::default()
    });
    app.wb.sheets[0].set_style(0, 4, id);
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.doc.view.extra_sel = vec![(0, 2, 0, 2), (0, 4, 0, 4)];
    app.doc.view.bump_extra_sel_rev();
    app.clip_paste(false, Some("=[src.xlsx]Data!A1".into()));
    assert_eq!(app.wb.links.len(), 1, "{}", app.status);
    for c in [0, 2] {
        assert_eq!(
            app.wb
                .sheet(0)
                .formula_of(0, c)
                .unwrap()
                .trim_start_matches('='),
            "[1]Data!A1"
        );
    }
    assert!(app.wb.sheet(0).formula_of(0, 4).is_none());
    assert_eq!(
        app.wb.sheet(0).value(0, 4),
        Value::Text("=[src.xlsx]Data!A1".into())
    );
}
