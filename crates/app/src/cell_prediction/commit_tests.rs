use crate::{
    SheetApp,
    data_reorder::{sort_apps_with_baseline, until},
    test_env::TestEnv,
};
use sheetcore::{Cell, Value, Workbook};

fn pick(app: &mut SheetApp, row: u32, prefix: &str, expected: &str) {
    app.sel = (row, 2);
    app.sel_end = app.sel;
    app.begin_edit(Some(prefix.into()));
    let editor = app.editing.as_mut().unwrap();
    editor.refresh_prediction(app.wb.sheet(0), (row, 2));
    let index = editor
        .prediction
        .items
        .iter()
        .position(|s| s == expected)
        .unwrap();
    editor.accept_prediction(index);
}

fn literal(wb: &Workbook, row: u32, expected: &str) -> bool {
    wb.sheet(0)
        .authored_input(row, 2)
        .is_some_and(|cell| cell.formula.is_none() && cell.value.as_str() == Some(expected))
}

#[test]
fn predicted_text_ids_roundtrip_and_no_change_preserves_history() {
    let env = TestEnv::new("prediction-literal-roundtrip");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    for (index, (text, prefix)) in [
        ("001234567890123456789", "0012"),
        ("2026/12/18", "2026/"),
        ("+SUM(A1:A5)", "+S"),
        ("TRUE", "TR"),
    ]
    .into_iter()
    .enumerate()
    {
        let row = index as u32;
        let dest = row + 9;
        app.wb.sheet_mut(0).set(
            row,
            2,
            Cell {
                value: Value::text(text),
                formula: None,
            },
        );
        pick(&mut app, dest, prefix, text);
        assert!(app.commit_edit(None), "{}", app.status);
        assert!(literal(&app.wb, dest, text));
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).input_state(dest, 2).is_empty());
        assert!(app.apply_undo(true));
        assert!(literal(&app.wb, dest, text));

        let before = (
            app.undo.depth(),
            app.doc_gen,
            app.wb.sheet(0).cell_version().clone(),
        );
        app.wb.dirty = false;
        pick(&mut app, dest, prefix, text);
        assert!(app.commit_edit(None));
        assert_eq!(
            before,
            (
                app.undo.depth(),
                app.doc_gen,
                app.wb.sheet(0).cell_version().clone()
            )
        );
        assert!(!app.wb.dirty);
    }
    let path = env.path("predicted-values.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    for row in 0..4 {
        assert!(literal(
            &reopened,
            row + 9,
            app.wb.sheet(0).value(row, 2).as_str().unwrap()
        ));
    }
}

#[test]
fn predicted_value_rechecks_protection_and_syncs_undo_over_tcp() {
    let env = TestEnv::new("prediction-tcp");
    let expected = "001234567890123456789";
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheet_mut(0).set(
            0,
            2,
            Cell {
                value: Value::text(expected),
                formula: None,
            },
        );
    });
    let depth = host.undo.depth();
    pick(&mut host, 9, "001", expected);
    // Protection can arrive while a user is choosing from an already visible list.
    host.wb.sheet_mut(0).protection = Some(Default::default());
    assert!(!host.commit_edit(None));
    assert!(host.editing.is_some());
    assert!(host.wb.sheet(0).input_state(9, 2).is_empty());
    assert_eq!(host.undo.depth(), depth);
    host.wb.sheet_mut(0).protection = None;
    assert!(host.commit_edit(None), "{}", host.status);
    assert!(literal(&host.wb, 9, expected));
    host.drain_collab_outbox_all();
    until(&mut host, &mut guest, |_, g| literal(&g.wb, 9, expected));
    assert!(host.apply_undo(false));
    host.drain_collab_outbox_all();
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).input_state(9, 2).is_empty()
    });
    assert!(host.apply_undo(true));
    host.drain_collab_outbox_all();
    until(&mut host, &mut guest, |_, g| literal(&g.wb, 9, expected));
}
