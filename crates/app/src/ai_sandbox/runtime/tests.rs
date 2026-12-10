use super::*;
use crate::ai_sandbox::protocol::HostResponse;
use crate::test_env::TestEnv;
use monty_types::{ExtFunctionResult, PrintWriter};
use serde_json::json;

#[test]
fn monty_capability_report() {
    let _env = TestEnv::new("monty-capabilities");
    let report: &Capabilities = capabilities();
    assert!(std::ptr::eq(report, capabilities()));
    assert_eq!(report.version, VERSION);
    assert!(!VERSION.is_empty());
    assert_eq!(module_supported("math"), Some(true));
    assert_eq!(module_supported("math.untested_submodule"), None);
    assert_eq!(module_supported("unprobed_module"), None);
    assert!(report.modules.contains_key("pandas"));
    assert!(report.syntax["list_comprehension"]);
    assert!(report.builtins["len"]);
    let prompt = prompt_hint();
    assert!(prompt.contains(VERSION));
    for key in ["yield", "del", "Path.relative_to", "os.path.relpath"] {
        assert!(report.syntax.contains_key(key) && prompt.contains(key));
    }
    println!(
        "CELLAN_MONTY_JSON {}",
        serde_json::to_string(report).unwrap()
    );
}

#[test]
fn monty_checkpoint_and_values_roundtrip() {
    let _env = TestEnv::new("monty-checkpoint");
    // A compile-only probe must never evaluate expressions, resolve host
    // functions, read REPL variables, or attempt to import external modules.
    compile_check("1 / 0").unwrap();
    compile_check("wb_set_cell(1, 1, previous_value + 1)").unwrap();
    compile_check("import missing_package").unwrap();
    let invalid = format!("{} = (", "表".repeat(3000));
    let err = compile_check(&invalid).unwrap_err();
    assert!(!err.is_empty() && err.len() <= 2048);
    let mut repl = new_repl();
    repl.feed_run(
        "import math\nx = [1, 2]\ndef f(v):\n    return math.floor(v)",
        Vec::new(),
        PrintWriter::Disabled,
    )
    .unwrap();
    let mut cp = Checkpoint::default();
    cp.capture(&repl).unwrap();
    for _ in 0..2 {
        repl.feed_run("x.append(3)", Vec::new(), PrintWriter::Disabled)
            .unwrap();
        repl = cp.restore(repl).unwrap();
        let value = repl
            .feed_run(
                "{'行': x, 'n': f(2.5), 'more': [True, None, '中文']}",
                Vec::new(),
                PrintWriter::Disabled,
            )
            .unwrap();
        let expected = json!({"行":[1,2],"n":2,"more":[true,null,"中文"]});
        assert_eq!(values::result_value(&value), expected);
        let reply = HostResponse::Ok {
            value: expected.clone(),
        };
        let ExtFunctionResult::Return(raw) = values::host_response_to_ext_result(reply) else {
            panic!("expected a value from the simulated host");
        };
        assert_eq!(values::result_value(&raw), expected);
    }
    assert!(Checkpoint::default().restore(repl).is_err());
}
