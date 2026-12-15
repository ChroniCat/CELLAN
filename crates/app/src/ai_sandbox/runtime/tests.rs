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

#[test]
fn checkpoint_pristine_avoids_dump_and_restores_fresh_repl() {
    let _env = TestEnv::new("monty-checkpoint-pristine");
    let mut repl = new_repl();
    let mut cp = Checkpoint::default();
    assert!(cp.is_empty());
    assert_eq!(cp.dump_count(), 0);
    assert_eq!(cp.dumped_bytes_len(), 0);

    // Mark pristine without calling monty::dump.
    cp.mark_pristine();
    assert!(cp.is_pristine());
    assert_eq!(cp.dump_count(), 0);
    assert_eq!(cp.dumped_bytes_len(), 0);

    // Mutate REPL then roll back to Pristine twice — still 0 dumps.
    for _ in 0..2 {
        repl.feed_run("ephemeral = [1, 2, 3]", Vec::new(), PrintWriter::Disabled)
            .unwrap();
        repl = cp.restore(repl).unwrap();
        assert_eq!(cp.dump_count(), 0);
        assert!(cp.is_pristine());
        let err = repl
            .feed_run("ephemeral", Vec::new(), PrintWriter::Disabled)
            .unwrap_err();
        assert!(err.to_string().contains("NameError"));
    }

    // Commit state, then capture non-pristine checkpoint -> 1 dump.
    repl = cp.restore(repl).unwrap();
    repl.feed_run("kept = [10, 20]", Vec::new(), PrintWriter::Disabled)
        .unwrap();
    cp.capture(&repl).unwrap();
    assert_eq!(cp.dump_count(), 1);
    assert!(!cp.is_pristine());
    assert!(cp.dumped_bytes_len() > 0);

    // Mutate and restore from Dumped bytes -> reverts to [10, 20], still 1 dump.
    repl.feed_run("kept.append(99)", Vec::new(), PrintWriter::Disabled)
        .unwrap();
    repl = cp.restore(repl).unwrap();
    let val = repl
        .feed_run("kept", Vec::new(), PrintWriter::Disabled)
        .unwrap();
    assert_eq!(values::result_value(&val), json!([10, 20]));
    assert_eq!(cp.dump_count(), 1);

    // Clearing releases dumped bytes and forbids stale restores.
    cp.clear();
    assert!(cp.is_empty());
    assert_eq!(cp.dumped_bytes_len(), 0);
    assert!(cp.restore(repl).is_err());
}

#[test]
fn range_data_direct_monty_graph_shares_none_and_respects_include_formulas() {
    use crate::ai_sandbox::protocol::{RangeCellValue, RangeData};
    use monty_types::unstable;

    let _env = TestEnv::new("monty-range-graph");
    let rows = 5_000usize;
    let cols = 10usize;
    let make_values = || {
        (0..rows)
            .map(|r| {
                (0..cols)
                    .map(|c| match c % 4 {
                        0 => RangeCellValue::Int((r * cols + c) as i64),
                        1 => RangeCellValue::Float((r as f64) + 0.25),
                        2 => RangeCellValue::Bool(r % 2 == 0),
                        _ => RangeCellValue::Str(format!("r{r}c{c}")),
                    })
                    .collect()
            })
            .collect()
    };

    // 1. Default include_formulas = true on 50,000 pure-data cells shares ONE MontyNode::None.
    let full = RangeData {
        sheet: "Data".into(),
        range: "A1:J5000".into(),
        start_row: 1,
        start_col: 1,
        rows,
        cols,
        values: make_values(),
        sparse_formulas: Vec::new(),
        include_formulas: true,
    };
    let ExtFunctionResult::Return(full_obj) =
        values::host_response_to_ext_result(HostResponse::range_data(full))
    else {
        panic!("expected Return for RangeData");
    };
    let (full_graph, _) = unstable::graph_parts(&full_obj);
    let full_nodes = full_graph.nodes().len();
    // Without None sharing, 50k values + 50k formula Nones + 10k row lists would exceed 110,000 nodes.
    assert!(
        full_nodes < 65_000,
        "expected shared None node in MontyGraph (<65k nodes), got {full_nodes}"
    );

    // 2. values_only (include_formulas = false) omits the entire formulas 2D list.
    let values_only = RangeData {
        sheet: "Data".into(),
        range: "A1:J5000".into(),
        start_row: 1,
        start_col: 1,
        rows,
        cols,
        values: make_values(),
        sparse_formulas: Vec::new(),
        include_formulas: false,
    };
    let ExtFunctionResult::Return(vo_obj) =
        values::host_response_to_ext_result(HostResponse::range_data(values_only))
    else {
        panic!("expected Return for values_only RangeData");
    };
    let (vo_graph, _) = unstable::graph_parts(&vo_obj);
    let vo_nodes = vo_graph.nodes().len();
    assert!(
        full_nodes - vo_nodes >= rows + 1,
        "values_only must avoid allocating {rows} formula row lists (full={full_nodes}, vo={vo_nodes})"
    );

    // 3. Mixed sparse formulas reconstruct exact [r][c] positions and values.
    let mixed = RangeData {
        sheet: "Mix".into(),
        range: "A1:C3".into(),
        start_row: 1,
        start_col: 1,
        rows: 3,
        cols: 3,
        values: vec![
            vec![
                RangeCellValue::Int(10),
                RangeCellValue::Int(20),
                RangeCellValue::Null,
            ],
            vec![
                RangeCellValue::Float(1.5),
                RangeCellValue::Bool(true),
                RangeCellValue::Str("ok".into()),
            ],
            vec![
                RangeCellValue::Int(30),
                RangeCellValue::Null,
                RangeCellValue::Str("#NUM!".into()),
            ],
        ],
        sparse_formulas: vec![(0, 1, "=A1*2".into()), (2, 0, "=SUM(A1:A2)".into())],
        include_formulas: true,
    };
    let ExtFunctionResult::Return(mixed_obj) =
        values::host_response_to_ext_result(HostResponse::range_data(mixed))
    else {
        panic!("expected Return for mixed RangeData");
    };
    assert_eq!(
        values::result_value(&mixed_obj),
        json!({
            "sheet": "Mix",
            "range": "A1:C3",
            "start_row": 1,
            "start_col": 1,
            "rows": 3,
            "cols": 3,
            "values": [
                [10, 20, null],
                [1.5, true, "ok"],
                [30, null, "#NUM!"],
            ],
            "formulas": [
                [null, "=A1*2", null],
                [null, null, null],
                ["=SUM(A1:A2)", null, null],
            ],
        })
    );
}
