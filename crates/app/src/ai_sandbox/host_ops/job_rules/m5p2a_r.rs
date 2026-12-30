#![cfg(test)]

use super::*;
use crate::ai_runtime::CancelToken;
use crate::ai_sandbox::fs_guard::mount_specs_from_paths;

#[test]
fn m5p2a_888_delivered_report_survives_new_bridges_and_retries_only_in_its_turn() {
    let env = crate::test_env::TestEnv::new("report-history");
    let root = env.path("input");
    let out = env.path("output");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    let source = |file: &str, id: &str, amount: u32| {
        let csv = format!("\u{feff}订单号,金额\n{id},{amount}\n");
        std::fs::write(root.join(file), csv).unwrap();
    };
    source("a.csv", "A", 10);
    source("b.csv", "B", 20);
    let run = |token: &CancelToken, name: &str| {
        let mut bridge = WorkbookBridge::from_workbook(
            &Workbook::new_blank(),
            0,
            &mount_specs_from_paths(std::slice::from_ref(&root)),
            Some(OutputDirSpec::new(out.clone())),
        )
        .unwrap()
        .with_report_history(token.report_history());
        bridge.handle_call(HostRequest {
            name: "combine_tables".into(),
            args: vec![json!({"folder":"/input"}), json!(name)],
            kwargs: [("verify_all".to_owned(), json!(true))]
                .into_iter()
                .collect(),
        })
    };
    let turn = CancelToken::new();
    // A failed create-only export must not reserve the report indefinitely.
    std::fs::write(out.join("taken.xlsx"), b"original").unwrap();
    assert!(matches!(
        run(&turn.for_tool(), "taken.xlsx"),
        HostResponse::Err { .. }
    ));
    assert_eq!(std::fs::read(out.join("taken.xlsx")).unwrap(), b"original");
    assert!(matches!(
        run(&turn.for_tool(), "first.xlsx"),
        HostResponse::Ok { .. }
    ));
    let first = std::fs::read(out.join("first.xlsx")).unwrap();
    for token in [turn.for_tool(), turn.next_attempt().for_tool()] {
        let result = run(&token, "duplicate.xlsx");
        assert!(
            matches!(result, HostResponse::Err { message, .. } if message.contains("相同业务任务"))
        );
        assert!(!out.join("duplicate.xlsx").exists());
    }
    assert!(matches!(
        run(&CancelToken::new().for_tool(), "copy.xlsx"),
        HostResponse::Ok { .. }
    ));
    assert!(out.join("copy.xlsx").is_file());
    source("a.csv", "A", 30);
    assert!(matches!(
        run(&turn.next_attempt().for_tool(), "changed.xlsx"),
        HostResponse::Ok { .. }
    ));
    let changed = sheetcore::xlsx::load(&out.join("changed.xlsx")).unwrap();
    assert_eq!(changed.sheet(0).value(1, 3).display(), "30");
    assert_eq!(std::fs::read(out.join("first.xlsx")).unwrap(), first);
}
