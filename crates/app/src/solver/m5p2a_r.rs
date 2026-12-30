#![cfg(test)]

use super::*;
#[test]
fn m5p2a_1497_large_bounds_keep_actual_slack() {
    let _env = crate::test_env::TestEnv::new("qhsolver");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut p = crate::ui_prefs::UiPrefs::default();
        p.user_name = "synthetic".into();
        let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
        app.workspace.detached_canvas = false;
        app
    };

    let num = |n| Cell {
        value: Value::Number(n),
        formula: None,
    };
    for diff in [500, 2000] {
        let mut a = mk();
        a.wb.sheet_mut(0).set(0, 0, num(0.));
        let m = Model {
            target: "A1".into(),
            variables: "A1".into(),
            constraints: format!("A1 <= 1000000000\nA1 <= {}", 1000000000 - diff),
            method: Method::Linear,
            nonnegative: true,
            ..Default::default()
        };
        let rev = (a.doc_uid, a.doc_gen, a.wb.sheet(0).identity);
        let revs = sheet_revisions(&a.wb);
        let ans = solve(a.wb.clone(), 0, m).unwrap();
        a.apply_solver_answer(&ans, rev, &revs).unwrap();
        a.create_solver_answer_report(&ans).unwrap();
        assert_eq!(ans.target, 1e9 - f64::from(diff));
        let sh = a.wb.sheet(1);
        let remaining = (0..20)
            .filter_map(|r| match sh.value(r, 4) {
                Value::Number(v) => Some(v),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(remaining.ends_with(&[f64::from(diff), 0.]), "{remaining:?}");
    }
}
