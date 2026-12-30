#![cfg(test)]
use super::*;

#[test]
fn m5p2d_850_integer_ids_keep_all_digits_across_json_tools_and_disk() {
    let env = crate::test_env::TestEnv::new("m5p2d-850");
    let ctx = egui::Context::default();
    for tool in ["set_cells", "apply_workbook_patch"] {
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.ai.cfg.execution_mode = AiExecutionMode::Turbo;
        let h = tests::RuntimeToolHarness::attach(&mut a, &ctx);
        let mut edits = json!({"edits":[
           {"cell":"A1","value":9007199254740992_i64},
           {"cell":"A2","value":9007199254740993_i64},
           {"cell":"A3","value":"9007199254740993"},
           {"cell":"A4","value":-9007199254740993_i64},
           {"cell":"A5","value":u64::MAX},
           {"cell":"A6","value":i64::MAX}
        ]});
        let args = if tool == "set_cells" {
            edits
        } else {
            edits["op"] = json!("set_cells");
            json!({"ops":[edits]})
        };
        assert!(h.run_tool(&mut a, &ctx, "large", tool, args).ok);
        let p = env.path(&format!("{tool}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        if tool == "set_cells" {
            env.retain_xlsx("edits-850-id", &p);
        }
        let disk = sheetcore::xlsx::load(&p).unwrap();
        for wb in [&a.wb, &disk] {
            let s = &wb.sheets[0];
            assert_eq!(s.value(0, 0), Value::Number(9007199254740992.0));
            for (i, id) in [
                "9007199254740993",
                "9007199254740993",
                "-9007199254740993",
                "18446744073709551615",
                "9223372036854775807",
            ]
            .iter()
            .enumerate()
            {
                assert_eq!(
                    s.value(i as u32 + 1, 0),
                    Value::text(*id),
                    "{tool} row {}",
                    i + 2
                );
            }
        }
    }
    for id in [
        json!(9007199254740993_i64),
        json!(-9007199254740993_i64),
        json!(u64::MAX),
        json!(i64::MAX),
    ] {
        assert_eq!(
            crate::ai_sandbox::io_helpers::json_to_cell_value(&id),
            Value::Text(id.to_string().into())
        );
    }
}
