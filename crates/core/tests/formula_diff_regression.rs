//! Offline self-tests and minimized regression harness for `formula_diff`.
//!
//! Covers all 4 execution modes (`recalc-workbook`, `scan-corpus`, `eval-batch`, `stateful-diff`),
//! strict Schema v1 typed value/error/array semantics, incremental-vs-cold-full invariants,
//! and an extensible loader for minimized JSONL regression cases exported by `shrink.py`.

#![allow(dead_code)]

#[path = "../examples/formula_diff/eval_batch.rs"]
mod eval_batch;
#[path = "../examples/formula_diff/formula_meta.rs"]
mod formula_meta;
#[path = "../examples/support/output_paths.rs"]
mod output_paths;
#[path = "../examples/formula_diff/recalc.rs"]
mod recalc;
#[path = "../examples/formula_diff/scan.rs"]
mod scan;
#[path = "../examples/formula_diff/schema.rs"]
mod schema;
#[path = "../examples/formula_diff/stateful.rs"]
mod stateful;

use schema::{
    ActualRecord, CaseRecord, SnapshotRecord, ValueObj, compare_values,
};
use sheetcore::formula::ErrKind;
use sheetcore::model::{Cell, DateSystem, Sheet, Value, Workbook};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use tempfile::TempDir;

fn verification_scratch() -> TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::Builder::new().prefix("verify-").tempdir_in(root).unwrap()
}

#[test]
fn verification_outputs_reject_aliases_and_ancestors_before_open() {
    let dir = verification_scratch();
    let input = dir.path().join("original.xlsx");
    let alias = dir.path().join("alias.json");
    let output = dir.path().join("new").join("result.xlsx");
    std::fs::write(&input, b"original").unwrap();
    std::fs::hard_link(&input, &alias).unwrap();
    for secondary in [input.clone(), alias, output.clone(), output.join("report.json")] {
        let rejected: anyhow::Result<()> = output_paths::write_outputs(
            [input.as_path()],
            &[&output, &secondary],
            |_| panic!("path conflict must be rejected before starting the writer"),
        );
        assert!(rejected.is_err(), "accepted {secondary:?}");
        assert!(!dir.path().join("new").exists());
        assert_eq!(std::fs::read(&input).unwrap(), b"original");
    }
}

#[test]
fn verification_outputs_keep_previous_files_on_failure_and_recheck_at_publication() {
    let dir = verification_scratch();
    let input = dir.path().join("input.jsonl");
    let output = dir.path().join("actual.jsonl");
    let report = dir.path().join("actual.meta.json");
    std::fs::write(&input, b"input").unwrap();
    std::fs::write(&output, b"old").unwrap();
    let write = |late_alias: bool| -> anyhow::Result<()> {
        output_paths::write_outputs([input.as_path()], &[&output, &report], |staged| {
            std::fs::write(&staged[0], b"replacement")?;
            std::fs::write(&staged[1], b"report")?;
            if late_alias {
                std::fs::hard_link(&input, &report)?;
                return Ok(());
            }
            anyhow::bail!("synthetic failure after writing results")
        })
    };
    assert!(write(false).unwrap_err().to_string().contains("synthetic failure"));
    assert_eq!(std::fs::read(&output).unwrap(), b"old");
    assert!(!report.exists());
    assert!(write(true).unwrap_err().to_string().contains("路径冲突"));
    assert_eq!(std::fs::read(&output).unwrap(), b"old");
    assert_eq!(std::fs::read(&input).unwrap(), b"input");
    assert_eq!(std::fs::read(&report).unwrap(), b"input");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[cfg(windows)]
#[test]
fn verification_outputs_recheck_held_reports_before_any_publication() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = verification_scratch();
    let input = dir.path().join("original.jsonl");
    let output = dir.path().join("result.jsonl");
    let report = dir.path().join("result.meta.json");
    std::fs::write(&input, b"input").unwrap();
    std::fs::write(&output, b"old result").unwrap();
    std::fs::write(&report, b"old report").unwrap();
    let inputs = [input.as_path()];
    let outputs = [output.as_path(), report.as_path()];
    let hold = || File::options().read(true).share_mode(1 | 2).open(&report).unwrap();
    let assert_unchanged = || {
        assert_eq!(std::fs::read(&input).unwrap(), b"input");
        assert_eq!(std::fs::read(&output).unwrap(), b"old result");
        assert_eq!(std::fs::read(&report).unwrap(), b"old report");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    };

    let held = hold();
    let early: anyhow::Result<()> = output_paths::write_outputs(inputs, &outputs, |_| {
        panic!("occupied report must stop the run before staging");
    });
    assert!(early.is_err());
    drop(held);
    assert_unchanged();

    let generate = |paths: &[std::path::PathBuf]| -> anyhow::Result<()> {
        std::fs::write(&paths[0], b"new result")?;
        std::fs::write(&paths[1], b"new report")?;
        Ok(())
    };
    let mut late_lock = None;
    let late = output_paths::write_outputs(inputs, &outputs, |paths| {
        generate(paths)?;
        late_lock = Some(hold());
        Ok(())
    });
    assert!(late_lock.is_some() && late.is_err());
    drop(late_lock);
    assert_unchanged();

    output_paths::write_outputs(inputs, &outputs, generate).unwrap();
    assert_eq!(std::fs::read(&input).unwrap(), b"input");
    assert_eq!(std::fs::read(&output).unwrap(), b"new result");
    assert_eq!(std::fs::read(&report).unwrap(), b"new report");
}

#[test]
fn verification_outputs_check_all_target_versions_before_first_publish() {
    use std::fs;

    // Same-length edit, removal and competing creation of the last member.
    for (before, after) in [
        (Some("2025"), Some("2026")),
        #[cfg(windows)]
        (Some("2025"), Some("2025")),
        (Some("2025"), None),
        (None, Some("2026")),
    ] {
        let dir = verification_scratch();
        let input = dir.path().join("source.jsonl");
        let primary = dir.path().join("result.jsonl");
        let report = dir.path().join("report.json");
        fs::write(&input, b"source").unwrap();
        fs::write(&primary, b"old").unwrap();
        if let Some(value) = before {
            fs::write(&report, value).unwrap();
        }
        let failure = output_paths::write_outputs([input.as_path()], &[&primary, &report], |paths| {
            fs::write(&paths[0], b"new")?;
            fs::write(&paths[1], b"report")?;
            match after {
                Some(value) if before == after => {
                    let other = dir.path().join("other.json");
                    fs::write(&other, value)?;
                    fs::rename(other, &report)?;
                }
                Some(value) => fs::write(&report, value)?,
                None => fs::remove_file(&report)?,
            }
            Ok(())
        });
        assert!(failure.unwrap_err().to_string().contains("输出目标"));
        assert_eq!(fs::read(&input).unwrap(), b"source");
        assert_eq!(fs::read(&primary).unwrap(), b"old");
        assert_eq!(report.try_exists().unwrap(), after.is_some());
        if let Some(value) = after {
            assert_eq!(fs::read_to_string(&report).unwrap(), value);
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2 + usize::from(after.is_some()));
    }
}

#[test]
fn verification_outputs_reject_changed_inputs_and_stale_receipts() {
    use std::fs;

    let dir = verification_scratch();
    let input = dir.path().join("input.jsonl");
    let result = dir.path().join("result.jsonl");
    fs::write(&input, b"123").unwrap();
    fs::write(&result, b"old").unwrap();
    let failure = output_paths::write_outputs([input.as_path(); 2], &[&result], |paths| {
        fs::write(&paths[0], fs::read(&input)?)?;
        fs::write(&input, b"321")?;
        Ok(())
    });
    assert!(failure.unwrap_err().to_string().contains("输入文件"));
    assert_eq!(fs::read(&result).unwrap(), b"old");
    assert_eq!(fs::read(&input).unwrap(), b"321");

    // Exercise the final receipt comparison separately from the preflight.
    let expected = output_paths::write_outputs([input.as_path()], &[&result], |paths| {
        fs::write(&paths[0], b"321")?;
        Ok(sheetcore::xlsx::SaveTarget::capture(&paths[0])?.expected_digest())
    }).unwrap();
    assert!(expected.is_some());
    let check = || output_paths::verify_version(&result, expected, "已发布文件");
    check().unwrap();
    fs::write(&result, b"old").unwrap();
    assert!(check().is_err());
    fs::remove_file(&result).unwrap();
    assert!(check().is_err());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn verification_outputs_refuse_unwritten_missing_or_empty_members() {
    use std::fs;

    let dir = verification_scratch();
    let input = dir.path().join("source");
    let result = dir.path().join("actual");
    let report = dir.path().join("report.json");
    fs::write(&input, b"input").unwrap();
    fs::write(&result, b"previous result").unwrap();
    fs::write(&report, b"previous report").unwrap();
    for (mode, log, rows) in [
        ("skip report", "", 0),
        ("remove report", "", 0),
        ("empty report", "", 0),
        ("skip empty log", "", 0),
        ("lost row", "", 1),
        ("two reduced to one", "{}\n", 2),
        ("one duplicated", "{}\n{}\n", 1),
        ("blank row", "{}\n \t\r\n", 2),
        ("missing final LF", "{}\n{}", 2),
        ("trailing spaces", "{}\n ", 1),
    ] {
        let failure = output_paths::write_outputs_with_jsonl(
            [input.as_path()],
            &[&result, &report],
            |paths| {
                if mode != "skip empty log" {
                    fs::write(&paths[0], log)?;
                }
                match mode {
                    "skip report" => {}
                    "remove report" => fs::remove_file(&paths[1])?,
                    "empty report" => fs::write(&paths[1], "")?,
                    _ => fs::write(&paths[1], "{}")?,
                }
                Ok(())
            },
            |_| [rows],
        );
        assert!(failure.is_err(), "{mode}");
        assert_eq!(fs::read(&input).unwrap(), b"input");
        assert_eq!(fs::read(&result).unwrap(), b"previous result");
        assert_eq!(fs::read(&report).unwrap(), b"previous report");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    // A real zero-row file must replace stale data. A line break may also
    // land in the next block, after the non-blank part of a record.
    let split = format!("{{}}{}\n{{}}\n", " ".repeat(256 * 1024));
    for (log, rows) in [("", 0), (split.as_str(), 2)] {
        output_paths::write_outputs_with_jsonl(
            [input.as_path()],
            &[&result, &report],
            |paths| {
                fs::write(&paths[0], log)?;
                fs::write(&paths[1], "{}")?;
                Ok(())
            },
            |_| [rows],
        ).unwrap();
        assert_eq!(fs::read_to_string(&result).unwrap(), log);
        assert_eq!(fs::read(&report).unwrap(), b"{}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }
}

#[test]
fn verification_scan_publishes_zero_diffs_and_replaces_stale_output() {
    use std::fs;

    let dir = verification_scratch();
    let corpus = dir.path().join("corpus");
    let output_dir = dir.path().join("output");
    fs::create_dir(&corpus).unwrap();
    fs::create_dir(&output_dir).unwrap();
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell {
        value: Value::Number(3.0),
        formula: Some("=1+2".into()),
    });
    let source = corpus.join("one.xlsx");
    sheetcore::xlsx::save(&source, &wb).unwrap();
    let original = fs::read(&source).unwrap();
    fs::write(output_dir.join("diffs.jsonl"), b"stale diff\n").unwrap();
    let summary = scan::run_scan_corpus(scan::ScanOpts {
        input: corpus,
        output_dir: output_dir.clone(),
        abs_tol: 1e-12,
        rel_tol: 1e-9,
        recursive: true,
    }).unwrap();
    assert_eq!(summary.workbooks_loaded, 1);
    assert_eq!(summary.exact_match, 1);
    assert_eq!(summary.total_diffs, 0);
    assert_eq!(fs::read(&source).unwrap(), original);
    assert_eq!(fs::read_to_string(output_dir.join("cells.jsonl")).unwrap().lines().count(), 1);
    assert!(fs::read(output_dir.join("diffs.jsonl")).unwrap().is_empty());
    let json: serde_json::Value =
        serde_json::from_slice(&fs::read(output_dir.join("summary.json")).unwrap()).unwrap();
    assert_eq!(json["total_diffs"], 0);
    assert!(fs::read_to_string(output_dir.join("summary.md")).unwrap().contains("No differences"));
    assert_eq!(fs::read_dir(output_dir).unwrap().count(), 4);
}

#[test]
fn verification_formula_diff_checks_implicit_metadata_and_every_plan_workbook() {
    let dir = verification_scratch();
    let cases = dir.path().join("actual.meta.json");
    let output = dir.path().join("actual.jsonl");
    let record = r#"{"id":"add","formula":"=1+2"}"#;
    std::fs::write(&cases, record).unwrap();
    let err = eval_batch::run_eval_batch(eval_batch::EvalBatchOpts {
        cases: cases.clone(),
        fixture: None,
        output: output.clone(),
    }).err().expect("sidecar would replace cases");
    assert!(err.to_string().contains("路径冲突"));
    assert_eq!(std::fs::read_to_string(&cases).unwrap(), record);
    assert!(!output.exists());

    let plan = dir.path().join("plans.json");
    let source = dir.path().join("second-plan-source.xlsx");
    let plans = r#"[{"id":"first"},{"id":"second","workbook":"second-plan-source.xlsx"}]"#;
    std::fs::write(&plan, plans).unwrap();
    make_sample_workbook_without_caches(&source);
    let before = std::fs::read(&source).unwrap();
    for target in [&source, &plan] {
        let error = stateful::run_stateful_diff(stateful::StatefulOpts {
            plan: plan.clone(),
            output: target.clone(),
        }).unwrap_err();
        assert!(error.to_string().contains("路径冲突"));
    }
    assert_eq!(std::fs::read_to_string(plan).unwrap(), plans);
    assert_eq!(std::fs::read(source).unwrap(), before);
}

fn read_jsonl<T: serde::de::DeserializeOwned>(path: &Path) -> Vec<T> {
    let f = File::open(path).expect("open jsonl");
    BufReader::new(f)
        .lines()
        .map(|l| l.expect("read line"))
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<T>(&l).expect("parse jsonl record"))
        .collect()
}

fn make_sample_workbook_without_caches(path: &Path) {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".to_string();
    let sh = &mut wb.sheets[0];
    sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    sh.set(1, 0, Cell { value: Value::Number(20.0), formula: None });
    sh.set(2, 0, Cell { value: Value::Number(30.0), formula: None });
    // Formula cells intentionally saved WITHOUT cached values (Value::Empty).
    sh.set(3, 0, Cell { value: Value::Empty, formula: Some("=SUM(A1:A3)".into()) });
    sh.set(4, 0, Cell { value: Value::Empty, formula: Some("=\"\"".into()) });
    sh.set(5, 0, Cell { value: Value::Empty, formula: Some("=1/0".into()) });
    sh.set(6, 0, Cell { value: Value::Empty, formula: Some("=A99".into()) });
    sh.set_with_dynamic_declaration(
        0,
        2,
        Cell {
            value: Value::Empty,
            formula: Some("=SEQUENCE(2,3)".into()),
        },
        true,
    );
    // Downstream consumer of dynamic spill tail E2 (row 1, col 4 -> value 6).
    sh.set(3, 2, Cell { value: Value::Empty, formula: Some("=SUM(C1#)".into()) });
    sheetcore::xlsx::save(path, &wb).expect("save sample xlsx");
}

#[test]
fn mode1_recalc_workbook_populates_caches_spills_and_verifies_incremental() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("no_cache.xlsx");
    let output = dir.path().join("recalced.xlsx");
    let report_path = dir.path().join("recalc_report.json");
    make_sample_workbook_without_caches(&input);

    let report = recalc::run_recalc_workbook(recalc::RecalcOpts {
        input: input.clone(),
        output: output.clone(),
        verify_incremental: true,
        report: Some(report_path.clone()),
    })
    .expect("recalc-workbook succeeded");

    assert_eq!(report.formula_cells, 6);
    assert_eq!(report.post_uncalculated_formulas, 0);
    assert_eq!(report.post_cached_formulas, 6);
    // Both `=SEQUENCE(2,3)` and `=SUM(C1#)` (`_xlfn.ANCHORARRAY`) carry OOXML dynamic metadata.
    assert_eq!(report.dynamic_anchors_before, 2);
    assert_eq!(report.dynamic_anchors_after, 2);
    assert!(report_path.is_file());
    let inc = report
        .incremental_verify
        .as_ref()
        .expect("incremental verify report present");
    assert!(inc.passed, "incremental verify failed: {:?}", inc.sample_diffs);
    assert!(inc.seeds_tested >= 1);

    // Reload saved workbook WITHOUT recalculating and verify all caches survived roundtrip!
    let reloaded = sheetcore::xlsx::load(&output).expect("reload saved xlsx");
    let sh = &reloaded.sheets[0];
    assert_eq!(sh.value(3, 0), Value::Number(60.0));
    // Formula returning "" MUST reload as Value::Text(""), NOT Value::Empty!
    assert_eq!(sh.value(4, 0), Value::Text("".into()));
    assert_eq!(sh.value(5, 0), Value::Error(ErrKind::Div0));
    // Blank reference formula =A99 MUST materialize to 0.0.
    assert_eq!(sh.value(6, 0), Value::Number(0.0));
    // Dynamic spill 2x3 at C1:E2 -> [[1,2,3],[4,5,6]] and SUM(C1#) = 21.
    assert_eq!(sh.value(0, 2), Value::Number(1.0));
    assert_eq!(sh.value(0, 4), Value::Number(3.0));
    assert_eq!(sh.value(1, 2), Value::Number(4.0));
    assert_eq!(sh.value(1, 4), Value::Number(6.0));
    assert_eq!(sh.value(3, 2), Value::Number(21.0));
}

#[test]
fn mode2_scan_corpus_distinguishes_exact_tol_diff_nocache_volatile_and_extlink() {
    let dir = TempDir::new().expect("tempdir");
    let corpus = dir.path().join("corpus");
    let out_dir = dir.path().join("scan_out");
    std::fs::create_dir_all(&corpus).expect("mkdir corpus");

    let wb_path = corpus.join("synthetic.xlsx");
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.name = "Main".to_string();
    sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    sh.set(1, 0, Cell { value: Value::Number(20.0), formula: None });
    // Exact match
    sh.set(0, 1, Cell { value: Value::Number(30.0), formula: Some("=SUM(A1:A2)".into()) });
    // Tolerance match (tiny 1e-13 diff)
    sh.set(1, 1, Cell { value: Value::Number(30.0 + 1e-13), formula: Some("=A1+A2".into()) });
    // Value diff (stale wrong cache)
    sh.set(2, 1, Cell { value: Value::Number(999.0), formula: Some("=SUM(A1:A2)".into()) });
    // Type diff: cached empty string vs recalculated number 0
    sh.set(3, 1, Cell { value: Value::Text("".into()), formula: Some("=A10".into()) });
    // Error diff: cached #N/A vs recalculated #DIV/0!
    sh.set(4, 1, Cell { value: Value::Error(ErrKind::Na), formula: Some("=1/0".into()) });
    // No cache (Value::Empty)
    sh.set(5, 1, Cell { value: Value::Empty, formula: Some("=A1*2".into()) });
    // Direct volatile TODAY() and transitive dependent B8=B7+1
    sh.set(6, 1, Cell { value: Value::Number(40000.0), formula: Some("=TODAY()".into()) });
    sh.set(7, 1, Cell { value: Value::Number(40001.0), formula: Some("=B7+1".into()) });
    // Deterministic OFFSET (must NOT be skipped as volatile!)
    sh.set(8, 1, Cell { value: Value::Number(20.0), formula: Some("=OFFSET(A1,1,0)".into()) });
    // External link reference (cached 5, offline recalculates differently)
    sh.set(9, 1, Cell { value: Value::Number(5.0), formula: Some("=[1]Sheet1!A1".into()) });
    // Circular reference
    sh.set(10, 1, Cell { value: Value::Number(1.0), formula: Some("=B11+1".into()) });
    sheetcore::xlsx::save(&wb_path, &wb).expect("save synthetic corpus wb");

    let summary = scan::run_scan_corpus(scan::ScanOpts {
        input: corpus.clone(),
        output_dir: out_dir.clone(),
        abs_tol: 1e-12,
        rel_tol: 1e-9,
        recursive: true,
    })
    .expect("scan-corpus succeeded");

    assert_eq!(summary.workbooks_total, 1);
    assert_eq!(summary.workbooks_loaded, 1);
    assert_eq!(summary.formula_cells, 11);
    assert_eq!(summary.no_cache, 1);
    assert_eq!(summary.volatile_skip, 2, "both TODAY() and transitive B7+1 must be skipped");
    assert_eq!(summary.circular_skip, 1);
    assert_eq!(summary.exact_match, 2, "SUM and deterministic OFFSET should exact-match");
    assert_eq!(summary.tol_match, 1);
    assert_eq!(summary.value_diff, 1);
    assert_eq!(summary.error_diff, 1);
    // B4 (blank ref =A10 -> 0 vs cached "") and B10 (external link) produce type/error diffs
    assert!(summary.total_diffs >= 3);
    assert!(summary.external_link_diffs >= 1, "external link diff must be tagged separately");
    assert!(summary.local_diffs >= 3);
    assert!(out_dir.join("cells.jsonl").is_file());
    assert!(out_dir.join("diffs.jsonl").is_file());
    assert!(out_dir.join("summary.json").is_file());
    assert!(out_dir.join("summary.md").is_file());
    assert!(!summary.clusters.is_empty());
}

#[test]
fn mode3_eval_batch_covers_scalars_spills_hidden_rows_dates_and_schema_aliases() {
    let dir = TempDir::new().expect("tempdir");
    let fixture_path = dir.path().join("fixture.xlsx");
    let cases_path = dir.path().join("cases.jsonl");
    let out_path = dir.path().join("actual.jsonl");

    // Build shared fixture workbook with Data + Eval sheets.
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".to_string();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Number(20.0), formula: None });
    wb.sheets[0].set(2, 0, Cell { value: Value::Number(30.0), formula: None });
    wb.sheets[0].set(3, 0, Cell { value: Value::Text("".into()), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Text("apple".into()), formula: None });
    wb.sheets[0].set(1, 1, Cell { value: Value::Text("banana".into()), formula: None });
    wb.sheets[0].set(2, 1, Cell { value: Value::Text("cherry".into()), formula: None });
    wb.sheets.push(Sheet::new("Eval"));
    sheetcore::xlsx::save(&fixture_path, &wb).expect("save fixture");

    // Exercise both #7 (`setup` nested) and #8 (`inputs` flat) schema forms, arrays, #SPILL!,
    // empty string vs blank ref, 1900 leap-year serial 60, 1904 date system, hidden rows, LET/LAMBDA.
    let cases_jsonl = [
        r#"{"id":"C01","formula":"=SUM(Data!$A$1:$A$3)","function":"SUM"}"#,
        r#"{"id":"C02","formula":"=\"\"","function":"EXPR"}"#,
        r#"{"id":"C03","formula":"=Data!$Z$99","function":"EXPR"}"#,
        r#"{"id":"C04","formula":"=-0","function":"EXPR"}"#,
        r#"{"id":"C05","formula":"=DATE(1900,2,29)","function":"DATE"}"#,
        r#"{"id":"C06","formula":"=DATE(1904,1,1)","function":"DATE","date_system":"1904"}"#,
        r#"{"id":"C07","formula":"=SEQUENCE(2,3)","function":"SEQUENCE","is_array":true,"max_rows":1,"max_cols":1}"#,
        r#"{"id":"C08","formula":"=SEQUENCE(3,1)","function":"SEQUENCE","is_array":true,"setup":[{"sheet":"Eval","cell":"A2","value":{"type":"number","value":99}}]}"#,
        r#"{"id":"C09","formula":"=SUBTOTAL(9,A1:A3)","function":"SUBTOTAL","isolated":true,"inputs":[{"sheet":"Eval","cell":"A1","type":"number","value":10},{"sheet":"Eval","cell":"A2","type":"number","value":20},{"sheet":"Eval","cell":"A3","type":"number","value":30}],"hidden_rows":[{"sheet":"Eval","rows":[2],"kind":"user"}],"cell":"B1"}"#,
        r#"{"id":"C10","formula":"=SUBTOTAL(109,A1:A3)","function":"SUBTOTAL","isolated":true,"inputs":[{"sheet":"Eval","cell":"A1","type":"number","value":10},{"sheet":"Eval","cell":"A2","type":"number","value":20},{"sheet":"Eval","cell":"A3","type":"number","value":30}],"hidden_rows":[{"sheet":"Eval","rows":[2],"kind":"user"}],"cell":"B1"}"#,
        r#"{"id":"C11","formula":"=SUBTOTAL(9,A1:A3)","function":"SUBTOTAL","isolated":true,"inputs":[{"sheet":"Eval","cell":"A1","type":"number","value":10},{"sheet":"Eval","cell":"A2","type":"number","value":20},{"sheet":"Eval","cell":"A3","type":"number","value":30}],"hidden_rows":[{"sheet":"Eval","rows":[2],"kind":"filter"}],"cell":"B1"}"#,
        r#"{"id":"C12","formula":"=LET(x,5,f,LAMBDA(a,a*2+1),f(x))","function":"LET"}"#,
        r#"{"id":"C13","formula":"=LAMBDA(x,x+1)","function":"LAMBDA"}"#,
        r#"{"id":"C14","formula":"=XLOOKUP(\"banana\",Data!$B$1:$B$3,Data!$A$1:$A$3)","function":"XLOOKUP"}"#,
    ]
    .join("\n");
    std::fs::write(&cases_path, cases_jsonl).expect("write cases.jsonl");

    let meta = eval_batch::run_eval_batch(eval_batch::EvalBatchOpts {
        cases: cases_path,
        fixture: Some(fixture_path),
        output: out_path.clone(),
    })
    .expect("eval-batch succeeded");

    assert_eq!(meta.total_cases, 14);
    assert_eq!(meta.ok_cases, 14);
    assert_eq!(meta.error_cases, 0);
    assert!(dir.path().join("actual.meta.json").is_file());

    let records: HashMap<String, ActualRecord> = read_jsonl::<ActualRecord>(&out_path)
        .into_iter()
        .map(|r| (r.id.clone(), r))
        .collect();

    assert_eq!(records["C01"].result, Some(ValueObj::Number(60.0)));
    assert_eq!(records["C02"].result, Some(ValueObj::String(String::new())));
    // Blank ref =Data!$Z$99 evaluates through grid semantics to 0.0.
    assert_eq!(records["C03"].result, Some(ValueObj::Number(0.0)));
    // -0.0 normalized to +0.0.
    match records["C04"].result {
        Some(ValueObj::Number(n)) => assert!(n == 0.0 && n.is_sign_positive()),
        ref other => panic!("expected +0.0, got {other:?}"),
    }
    // 1900 Excel leap-year compatibility serial 60.
    assert_eq!(records["C05"].result, Some(ValueObj::Number(60.0)));
    assert_eq!(records["C06"].result, Some(ValueObj::Number(0.0)));

    // C07: SEQUENCE(2,3) MUST NOT be truncated even when case had max_rows=1, max_cols=1.
    assert_eq!(records["C07"].spill_shape, [2, 3]);
    assert!(records["C07"].guard_clean);
    assert!(!records["C07"].spill_truncated);
    assert_eq!(
        records["C07"].result,
        Some(ValueObj::Array {
            rows: 2,
            cols: 3,
            value: vec![
                vec![ValueObj::Number(1.0), ValueObj::Number(2.0), ValueObj::Number(3.0)],
                vec![ValueObj::Number(4.0), ValueObj::Number(5.0), ValueObj::Number(6.0)],
            ],
        })
    );

    // C08: Blocked spill produces #SPILL!.
    assert_eq!(
        records["C08"].result,
        Some(ValueObj::Error {
            value: "#SPILL!".to_string(),
            detail: None,
        })
    );
    assert_eq!(records["C08"].spill_shape, [0, 0]);

    // C09/C10/C11: SUBTOTAL(9) vs SUBTOTAL(109) with user vs filter hidden rows.
    assert_eq!(records["C09"].result, Some(ValueObj::Number(60.0)));
    assert_eq!(records["C10"].result, Some(ValueObj::Number(40.0)));
    assert_eq!(records["C11"].result, Some(ValueObj::Number(40.0)));

    // C12/C13/C14: Modern LET/LAMBDA/XLOOKUP.
    assert_eq!(records["C12"].result, Some(ValueObj::Number(11.0)));
    assert_eq!(
        records["C13"].result,
        Some(ValueObj::Error {
            value: "#CALC!".to_string(),
            detail: None,
        })
    );
    assert_eq!(records["C14"].result, Some(ValueObj::Number(20.0)));
}

#[test]
fn mode4_stateful_diff_all_ops_match_cold_full_recalc() {
    let dir = TempDir::new().expect("tempdir");
    let plan_path = dir.path().join("plan.json");
    let snap_path = dir.path().join("snapshots.jsonl");

    let plan_json = r#"{
      "plan_id": "SF-REGR-001",
      "description": "End-to-end stateful edit sequence covering value/formula edits, structural insert/delete, sort, copy-paste, and row hiding",
      "sheets": [
        {
          "name": "Sheet1",
          "cells": [
            {"cell": "A1", "type": "string", "value": "Name"},
            {"cell": "B1", "type": "string", "value": "Amount"},
            {"cell": "C1", "type": "string", "value": "Tax"},
            {"cell": "A2", "type": "string", "value": "Charlie"},
            {"cell": "B2", "type": "number", "value": 300},
            {"cell": "C2", "formula": "=B2*0.1"},
            {"cell": "A3", "type": "string", "value": "Alpha"},
            {"cell": "B3", "type": "number", "value": 100},
            {"cell": "C3", "formula": "=B3*0.1"},
            {"cell": "A4", "type": "string", "value": "Bravo"},
            {"cell": "B4", "type": "number", "value": 200},
            {"cell": "C4", "formula": "=B4*0.1"},
            {"cell": "B6", "formula": "=SUM(B2:B4)"},
            {"cell": "B7", "formula": "=SUBTOTAL(109,B2:B4)"},
            {"cell": "E1", "formula": "=SEQUENCE(2,1)", "is_array": true},
            {"cell": "F1", "formula": "=SUM(E1#)"}
          ]
        }
      ],
      "watch": [
        {"sheet": "Sheet1", "cell": "B6"},
        {"sheet": "Sheet1", "cell": "B7"},
        {"sheet": "Sheet1", "cell": "E1", "is_array": true},
        {"sheet": "Sheet1", "cell": "F1"}
      ],
      "watch_ranges": [
        {"sheet": "Sheet1", "range": "A1:C8"}
      ],
      "steps": [
        {"step": 1, "name": "edit_upstream_value", "ops": [
          {"op": "set_value", "sheet": "Sheet1", "cell": "B3", "value": {"type": "number", "value": 150}}
        ]},
        {"step": 2, "name": "copy_paste_formula_and_values", "ops": [
          {"op": "copy_paste", "src_sheet": "Sheet1", "src_range": "C2:C2", "dst_sheet": "Sheet1", "dst_cell": "D2", "mode": "formulas"},
          {"op": "copy_paste", "src_sheet": "Sheet1", "src_range": "C2:C2", "dst_sheet": "Sheet1", "dst_cell": "D3", "mode": "values"}
        ]},
        {"step": 3, "name": "sort_descending_by_amount", "ops": [
          {"op": "sort_range", "sheet": "Sheet1", "range": "A1:C4", "key_col": "B", "ascending": false, "has_header": true}
        ]},
        {"step": 4, "name": "hide_row_3_user", "ops": [
          {"op": "set_row_hidden", "sheet": "Sheet1", "rows": [3], "hidden": true, "kind": "user"}
        ]},
        {"step": 5, "name": "insert_row_and_fill", "ops": [
          {"op": "insert_rows", "sheet": "Sheet1", "at": 3, "count": 1},
          {"op": "set_value", "sheet": "Sheet1", "cell": "B3", "value": {"type": "number", "value": 50}}
        ]},
        {"step": 6, "name": "delete_inserted_row", "ops": [
          {"op": "delete_rows", "sheet": "Sheet1", "at": 3, "count": 1}
        ]},
        {"step": 7, "name": "insert_and_delete_col", "ops": [
          {"op": "insert_cols", "sheet": "Sheet1", "at": 1, "count": 1},
          {"op": "delete_cols", "sheet": "Sheet1", "at": 1, "count": 1}
        ]},
        {"step": 8, "name": "block_and_unblock_spill", "ops": [
          {"op": "set_value", "sheet": "Sheet1", "cell": "E2", "value": {"type": "string", "value": "blocker"}}
        ]},
        {"step": 9, "name": "clear_spill_blocker", "ops": [
          {"op": "clear_range", "sheet": "Sheet1", "range": "E2"}
        ]}
      ]
    }"#;
    std::fs::write(&plan_path, plan_json).expect("write plan.json");

    let summary = stateful::run_stateful_diff(stateful::StatefulOpts {
        plan: plan_path,
        output: snap_path.clone(),
    })
    .expect("stateful-diff succeeded");

    assert_eq!(summary.plans_executed, 1);
    assert_eq!(summary.snapshots_emitted, 10, "step 0 + 9 steps");
    assert_eq!(
        summary.incremental_mismatch_steps, 0,
        "every stateful step must match cold full recalculation"
    );

    let snaps: Vec<SnapshotRecord> = read_jsonl(&snap_path);
    assert_eq!(snaps.len(), 10);
    for s in &snaps {
        assert!(
            s.incremental_matches_full,
            "step {} ('{}') had incremental diffs: {:?}",
            s.step, s.name, s.incremental_diffs
        );
    }

    // Step 0 initial: SUM=600, SUBTOTAL(109)=600, E1=SEQUENCE(2,1), F1=3.
    assert_eq!(snaps[0].cells["Sheet1!B6"].result, ValueObj::Number(600.0));
    assert_eq!(snaps[0].cells["Sheet1!F1"].result, ValueObj::Number(3.0));

    // Step 1: B3=150 -> SUM=650.
    assert_eq!(snaps[1].cells["Sheet1!B6"].result, ValueObj::Number(650.0));

    // Step 3: Sorted desc by B -> row 2=300, row 3=200, row 4=150.
    assert_eq!(snaps[3].cells["Sheet1!B2"].result, ValueObj::Number(300.0));
    assert_eq!(snaps[3].cells["Sheet1!B3"].result, ValueObj::Number(200.0));
    assert_eq!(snaps[3].cells["Sheet1!B4"].result, ValueObj::Number(150.0));

    // Step 4: Hide row 3 (200) -> SUM stays 650, SUBTOTAL(109) drops to 450!
    assert_eq!(snaps[4].cells["Sheet1!B6"].result, ValueObj::Number(650.0));
    assert_eq!(snaps[4].cells["Sheet1!B7"].result, ValueObj::Number(450.0));

    // Step 5: Inserted row 3 (=50) shifted B6->B7 (SUM(B2:B5)=700).
    assert_eq!(snaps[5].cells["Sheet1!B7"].result, ValueObj::Number(700.0));

    // Step 8: Spill blocked -> E1=#SPILL!, F1=#SPILL!.
    assert_eq!(
        snaps[8].cells["Sheet1!E1"].result,
        ValueObj::Error {
            value: "#SPILL!".to_string(),
            detail: None,
        }
    );
    // Step 9: Blocker cleared -> E1 spills [1;2], F1=3 again!
    assert_eq!(snaps[9].cells["Sheet1!F1"].result, ValueObj::Number(3.0));
}

#[test]
fn minimized_regression_loader_runs_builtin_and_checked_in_jsonl_suites() {
    let dir = TempDir::new().expect("tempdir");

    // 1. Built-in minimized regression cases (verifies expected values end-to-end).
    let builtin_jsonl = [
        r#"{"id":"MIN-001","formula":"=IF(TRUE, \"\", 1)","expected":{"type":"string","value":""}}"#,
        r#"{"id":"MIN-002","formula":"=SUM({1,2;3,4})","expected":{"type":"number","value":10.0}}"#,
        r#"{"id":"MIN-003","formula":"=TEXTJOIN(\"-\",TRUE,\"a\",\"\",\"b\")","expected":{"type":"string","value":"a-b"}}"#,
        r#"{"id":"MIN-004","formula":"=IFERROR(1/0, 42)","expected":{"type":"number","value":42.0}}"#,
        r#"{"id":"MIN-005","formula":"=IFNA(NA(), \"ok\")","expected":{"type":"string","value":"ok"}}"#,
        r#"{"id":"MIN-006","formula":"=TRANSPOSE({1,2;3,4})","is_array":true,"expected":{"type":"array","rows":2,"cols":2,"value":[[{"type":"number","value":1.0},{"type":"number","value":3.0}],[{"type":"number","value":2.0},{"type":"number","value":4.0}]]}}"#,
        r#"{"id":"MIN-007","formula":"=FILTER({10;20;30},{1;0;1})","is_array":true,"expected":{"type":"array","rows":2,"cols":1,"value":[[{"type":"number","value":10.0}],[{"type":"number","value":30.0}]]}}"#,
        r##"{"id":"MIN-008","formula":"=FILTER({10;20},{0;0})","is_array":true,"expected":{"type":"error","value":"#CALC!"}}"##,
    ]
    .join("\n");

    let builtin_cases_path = dir.path().join("builtin_min.jsonl");
    std::fs::write(&builtin_cases_path, builtin_jsonl).expect("write builtin cases");
    verify_regression_jsonl(&builtin_cases_path, dir.path());

    // 2. Automatically run any minimized regression suites exported to
    //    `crates/core/tests/fixtures/formula_diff_regressions/*.jsonl`.
    let suite_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("formula_diff_regressions");
    assert!(
        suite_dir.is_dir(),
        "expected regression fixture directory {}",
        suite_dir.display()
    );
    let mut files: Vec<_> = std::fs::read_dir(&suite_dir)
        .expect("read regression fixture dir")
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
        })
        .collect();
    files.sort();
    assert!(
        files.iter().any(|p| p.file_name().and_then(|n| n.to_str()) == Some("phase2_top_bugs.jsonl")),
        "expected phase2_top_bugs.jsonl in {}",
        suite_dir.display()
    );
    let mut total_checked_in = 0usize;
    for file in files {
        total_checked_in += verify_regression_jsonl(&file, dir.path());
    }
    assert!(
        total_checked_in >= 80,
        "expected >= 80 checked-in phase2 regression cases, got {total_checked_in}"
    );
}

fn verify_regression_jsonl(cases_path: &Path, work_dir: &Path) -> usize {
    let cases: Vec<CaseRecord> = read_jsonl(cases_path);
    let case_count = cases.len();
    let out_path = work_dir.join(format!(
        "{}.actual.jsonl",
        cases_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("suite")
    ));
    let meta = eval_batch::run_eval_batch(eval_batch::EvalBatchOpts {
        cases: cases_path.to_path_buf(),
        fixture: None,
        output: out_path.clone(),
    })
    .expect("run_eval_batch for regression suite");
    assert_eq!(meta.error_cases, 0, "regression suite had eval errors");

    let actuals: HashMap<String, ActualRecord> = read_jsonl::<ActualRecord>(&out_path)
        .into_iter()
        .map(|r| (r.id.clone(), r))
        .collect();

    for c in cases {
        let Some(expected) = c.expected.as_ref() else {
            continue;
        };
        let actual_rec = actuals
            .get(&c.id)
            .unwrap_or_else(|| panic!("missing actual output for {}", c.id));
        let actual = actual_rec
            .result
            .as_ref()
            .unwrap_or_else(|| panic!("missing result for {}", c.id));
        let abs_tol = c.abs_tol.unwrap_or(1e-12);
        let rel_tol = c.rel_tol.unwrap_or(1e-9);
        let outcome = compare_values(expected, actual, abs_tol, rel_tol);
        assert!(
            outcome.is_match(),
            "regression case {} ({}) mismatch: expected={:?}, actual={:?}, outcome={:?}",
            c.id,
            c.formula,
            expected,
            actual,
            outcome
        );
    }
    case_count
}

#[test]
fn date1904_roundtrip_sanity() {
    let mut wb = Workbook::new_blank();
    wb.date_system = DateSystem::D1904;
    wb.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=DATE(1904,1,2)".into()) });
    sheetcore::formula::recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 0), Value::Number(1.0));
}

#[test]
fn mode1_recalc_workbook_supports_xls_to_xlsx() {
    let xls_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("real_excel.xls");
    assert!(xls_fixture.is_file(), "expected checked-in real_excel.xls");
    let dir = TempDir::new().expect("tempdir");
    let out_xlsx = dir.path().join("from_xls.xlsx");

    let report = recalc::run_recalc_workbook(recalc::RecalcOpts {
        input: xls_fixture,
        output: out_xlsx.clone(),
        verify_incremental: false,
        report: None,
    })
    .expect("recalc-workbook .xls -> .xlsx succeeded");

    assert!(out_xlsx.is_file());
    assert!(report.sheets >= 1);
    assert_eq!(report.post_uncalculated_formulas, 0);
    let reloaded = sheetcore::xlsx::load(&out_xlsx).expect("reload converted xlsx");
    assert_eq!(reloaded.sheets.len(), report.sheets);
}

#[test]
fn mode3_eval_batch_resilience_cse_multisheet_names_and_circular() {
    let dir = TempDir::new().expect("tempdir");
    let cases_path = dir.path().join("edge_cases.jsonl");
    let out_path = dir.path().join("edge_actual.jsonl");

    let lines = [
        // Invalid target cell must produce eval_error without aborting the batch.
        r#"{"id":"E01","formula":"=1+1","cell":"INVALID_REF"}"#,
        // Multi-sheet reference + defined name.
        r#"{"id":"E02","formula":"=Other!A1*TaxRate","sheet":"Eval","cell":"A1","setup":[{"sheet":"Other","cell":"A1","value":{"type":"number","value":200}}],"names":[{"name":"TaxRate","formula":"=0.13"}]}"#,
        // Legacy CSE fixed 2x1 array range.
        r#"{"id":"E03","formula":"={10;20}*2","cse_range":"A1:A2","is_array":true}"#,
        // Direct circular reference must set circular=true and detail="circular".
        r#"{"id":"E04","formula":"=A1+1","cell":"A1"}"#,
    ]
    .join("\n");
    std::fs::write(&cases_path, lines).expect("write edge cases");

    let meta = eval_batch::run_eval_batch(eval_batch::EvalBatchOpts {
        cases: cases_path,
        fixture: None,
        output: out_path.clone(),
    })
    .expect("eval-batch completed despite single bad case");

    assert_eq!(meta.total_cases, 4);
    assert_eq!(meta.ok_cases, 3);
    assert_eq!(meta.error_cases, 1);

    let recs: HashMap<String, ActualRecord> = read_jsonl::<ActualRecord>(&out_path)
        .into_iter()
        .map(|r| (r.id.clone(), r))
        .collect();

    assert_eq!(recs["E01"].status, "eval_error");
    assert!(recs["E01"].error_msg.is_some());

    assert_eq!(recs["E02"].status, "ok");
    assert_eq!(recs["E02"].result, Some(ValueObj::Number(26.0)));

    assert_eq!(recs["E03"].status, "ok");
    assert_eq!(recs["E03"].spill_shape, [2, 1]);
    assert_eq!(
        recs["E03"].result,
        Some(ValueObj::Array {
            rows: 2,
            cols: 1,
            value: vec![vec![ValueObj::Number(20.0)], vec![ValueObj::Number(40.0)]],
        })
    );

    assert_eq!(recs["E04"].status, "ok");
    assert!(recs["E04"].circular);
    assert_eq!(
        recs["E04"].result,
        Some(ValueObj::Error {
            value: "#REF!".to_string(),
            detail: Some("circular".to_string()),
        })
    );
}

#[test]
fn mode4_stateful_accepts_flat_step_format_and_multi_plan_array() {
    let dir = TempDir::new().expect("tempdir");
    let plan_path = dir.path().join("flat_plans.json");
    let snap_path = dir.path().join("flat_snaps.jsonl");

    // Uses #8/#12 flat step aliases (`id`, `watches`, `label`, `op` directly on step, `clear_cell`).
    let plan_json = r#"[
      {
        "id": "SF-FLAT-1",
        "sheets": [
          {
            "name": "S1",
            "cells": [
              {"cell": "A1", "type": "number", "value": 5},
              {"cell": "B1", "formula": "=A1*3"}
            ]
          }
        ],
        "watches": [{"sheet": "S1", "range": "A1:B1"}],
        "steps": [
          {"step": 1, "label": "update_a1", "op": "set_value", "sheet": "S1", "cell": "A1", "type": "number", "value": 7},
          {"step": 2, "label": "clear_a1", "op": "clear_cell", "sheet": "S1", "cell": "A1"}
        ]
      }
    ]"#;
    std::fs::write(&plan_path, plan_json).expect("write flat_plans.json");

    let summary = stateful::run_stateful_diff(stateful::StatefulOpts {
        plan: plan_path,
        output: snap_path.clone(),
    })
    .expect("flat stateful plan succeeded");

    assert_eq!(summary.plans_executed, 1);
    assert_eq!(summary.snapshots_emitted, 3);
    assert_eq!(summary.incremental_mismatch_steps, 0);

    let snaps: Vec<SnapshotRecord> = read_jsonl(&snap_path);
    assert_eq!(snaps[0].cells["S1!B1"].result, ValueObj::Number(15.0));
    assert_eq!(snaps[1].cells["S1!B1"].result, ValueObj::Number(21.0));
    assert_eq!(snaps[2].cells["S1!B1"].result, ValueObj::Number(0.0));
}

#[test]
fn schema_value_obj_handles_nonfinite_and_negative_zero_strictly() {
    let neg_zero = ValueObj::number(-0.0);
    assert_eq!(neg_zero, ValueObj::Number(0.0));
    assert_eq!(serde_json::to_string(&neg_zero).unwrap(), r#"{"type":"number","value":0.0}"#);

    let nan_v = ValueObj::number(f64::NAN);
    assert_eq!(nan_v, ValueObj::NonFinite("NaN".to_string()));
    assert_eq!(serde_json::to_string(&nan_v).unwrap(), r#"{"type":"nonfinite","value":"NaN"}"#);
    assert!(!compare_values(&nan_v, &nan_v, 1e-12, 1e-9).is_match());
    assert!(!compare_values(&ValueObj::Blank, &ValueObj::String(String::new()), 1e-12, 1e-9).is_match());
}

#[test]
fn corpus_long_binary_chain_4096_terms_and_subtotal_ref() {
    let dir = TempDir::new().expect("tempdir");
    let cases_path = dir.path().join("long_chain.jsonl");
    let out_path = dir.path().join("long_chain_actual.jsonl");

    // 4,096-term chained addition (reproducing `01_formula_engine.xlsx` `嵌套与长公式!C12`)
    let mut sum_4096 = String::with_capacity(8192);
    sum_4096.push('=');
    for i in 0..4096 {
        if i > 0 {
            sum_4096.push('+');
        }
        sum_4096.push('1');
    }

    // 1,000-term left-associative alternating subtraction/addition (`1000 - 1 + 1 - ... - 1`)
    let mut alt_chain = String::with_capacity(2200);
    alt_chain.push_str("=1000");
    for i in 0..1000 {
        if i % 2 == 0 {
            alt_chain.push_str("-1");
        } else {
            alt_chain.push_str("+1");
        }
    }

    // Reproducing `货柜跟踪表.xls` `D15` `=SUBTOTAL(9,#REF!,#REF!,...)`
    let mut subtotal_refs = String::from("=SUBTOTAL(9");
    for _ in 0..16 {
        subtotal_refs.push_str(",#REF!");
    }
    subtotal_refs.push(')');

    let payload = [
        serde_json::json!({
            "id": "CORPUS-CHAIN-4096",
            "formula": sum_4096,
            "function": "(EXPR)"
        })
        .to_string(),
        serde_json::json!({
            "id": "CORPUS-CHAIN-ALT-1000",
            "formula": alt_chain,
            "function": "(EXPR)"
        })
        .to_string(),
        serde_json::json!({
            "id": "CORPUS-SUBTOTAL-REF16",
            "formula": subtotal_refs,
            "function": "SUBTOTAL"
        })
        .to_string(),
    ]
    .join("\n");
    std::fs::write(&cases_path, payload).expect("write long_chain.jsonl");

    let meta = eval_batch::run_eval_batch(eval_batch::EvalBatchOpts {
        cases: cases_path,
        fixture: None,
        output: out_path.clone(),
    })
    .expect("eval-batch long_chain succeeded");

    assert_eq!(meta.total_cases, 3);
    assert_eq!(meta.ok_cases, 3);
    assert_eq!(meta.error_cases, 0);

    let recs: HashMap<String, ActualRecord> = read_jsonl::<ActualRecord>(&out_path)
        .into_iter()
        .map(|r| (r.id.clone(), r))
        .collect();

    assert_eq!(recs["CORPUS-CHAIN-4096"].result, Some(ValueObj::Number(4096.0)));
    assert_eq!(recs["CORPUS-CHAIN-ALT-1000"].result, Some(ValueObj::Number(1000.0)));
    assert_eq!(
        recs["CORPUS-SUBTOTAL-REF16"].result,
        Some(ValueObj::Error {
            value: "#REF!".to_string(),
            detail: None,
        })
    );
}
