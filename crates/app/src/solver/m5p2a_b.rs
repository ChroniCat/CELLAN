#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;

#[test]
fn m5p2a_1496_integer_solutions_obey_both_endpoints_before_preview_or_apply() {
    let _env = TestEnv::new("m5p2a-solver-domain");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(71.),
            formula: None,
        },
    );
    for method in [Method::Evolutionary, Method::Linear] {
        for (domain, n, valid) in [
            ("int", 2147483648_i64, false),
            ("int", -2147483649, false),
            ("int", 3000000000, false),
            ("int", 2147483647, true),
            ("int", -2147483648, true),
            ("bin", 2, false),
            ("bin", 1, true),
        ] {
            let model = Model {
                target: "A1".into(),
                variables: "A1".into(),
                constraints: format!("A1 = {domain}\nA1 = {n}"),
                method,
                ..Default::default()
            };
            let answer = solve(app.wb.clone(), 0, model);
            assert_eq!(
                answer.is_ok(),
                valid,
                "{method:?}, {domain} = {n}, {:?}",
                answer.as_ref().map(|a| &a.values)
            );
            if let Ok(mut result) = answer {
                assert_eq!(result.values, [((0, 0), n as f64)]);
                result.values[0].1 = if domain == "int" { 2147483648. } else { 2. };
                let rev = (app.doc_uid, app.doc_gen, app.wb.sheet(0).identity);
                let src = sheet_revisions(&app.wb);
                let before = (app.undo.depth(), app.doc_gen, app.wb.dirty);
                assert!(app.apply_solver_answer(&result, rev, &src).is_err());
                assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(71.));
                assert_eq!(before, (app.undo.depth(), app.doc_gen, app.wb.dirty));
            }
        }
    }
}
