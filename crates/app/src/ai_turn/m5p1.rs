//! AI 工具按用户给出的原表名读写，不把末尾空格当成多余字符。
#![cfg(test)]
use super::*;
use sheetcore::{Cell, Sheet};

fn number(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

fn twins(env: &crate::test_env::TestEnv, ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    app.wb.sheets[0].name = "销售".into();
    app.wb.sheets.push(Sheet::new("销售 "));
    app.wb.sheet_mut(0).set(0, 0, number(11.0));
    app.wb.sheet_mut(1).set(0, 0, number(22.0));
    let path = env.path("names.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app
}

#[test]
fn m5p1_906_tools_read_and_write_the_sheet_whose_name_ends_with_a_space() {
    let env = crate::test_env::TestEnv::new("m5p1-906-native");
    let ctx = egui::Context::default();
    let at = |app: &SheetApp, s: usize| app.wb.sheets[s].value(0, 0);
    for (call, args) in [
        ("set_cells", json!({"sheet":"销售 ","edits":[{"cell":"A1","value":44}]})),
        (
            "apply_workbook_patch",
            json!({"ops":[{"op":"set_cells","sheet":"销售 ","edits":[{"cell":"A1","value":44}]}]}),
        ),
    ] {
        let mut app = twins(&env, &ctx);
        let h = tests::RuntimeToolHarness::attach(&mut app, &ctx);
        for (name, amount) in [("销售", "11"), ("销售 ", "22")] {
            let r = h.run_tool(
                &mut app, &ctx, "read", "inspect_sheet", json!({"sheet":name,"range":"A1"}),
            );
            assert!(r.ok, "{:?}", r.output);
            assert_eq!(r.output["sheet"], name);
            assert!(r.output["cells"].to_string().contains(amount), "{}", r.output);
        }
        let history = app.undo.depth().0;
        let r = h.run_tool(&mut app, &ctx, "write", call, args);
        assert!(r.ok, "{call}: {:?}", r.output);
        assert_eq!((at(&app, 0), at(&app, 1)), (Value::Number(11.0), Value::Number(44.0)), "{call}");
        assert_eq!(app.undo.depth().0, history + 1);
        assert!(app.apply_undo(false));
        assert_eq!((at(&app, 0), at(&app, 1)), (Value::Number(11.0), Value::Number(22.0)), "{call}");
    }
}

#[test]
fn m5p1_906_renaming_and_ambiguous_names_never_pick_the_other_sheet() {
    let env = crate::test_env::TestEnv::new("m5p1-906-rename");
    let ctx = egui::Context::default();
    let mut app = twins(&env, &ctx);
    let h = tests::RuntimeToolHarness::attach(&mut app, &ctx);
    // 两张表都只差空格，不能替用户挑一张。
    let r = h.run_tool(
        &mut app, &ctx, "guess", "set_cells",
        json!({"sheet":" 销售","edits":[{"cell":"A1","value":99}]}),
    );
    assert!(!r.ok);
    assert_eq!(app.undo.depth().0, 0);
    let r = h.run_tool(
        &mut app, &ctx, "rename", "manage_sheet",
        json!({"op":"rename","name":"销售 ","new_name":"二月"}),
    );
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(
        app.wb.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["销售", "二月"]
    );
    // 只剩一张候选时，多打的空格和大小写照常容忍。
    let r = h.run_tool(
        &mut app, &ctx, "loose", "inspect_sheet", json!({"sheet":" 二月 ","range":"A1"}),
    );
    assert!(r.ok, "{:?}", r.output);
    assert_eq!(r.output["sheet"], "二月");
}
