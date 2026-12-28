mod eval_batch;
mod formula_meta;
#[path = "../support/output_paths.rs"]
mod output_paths;
mod recalc;
mod scan;
mod schema;
mod stateful;

use anyhow::{Context, Result, bail};
use std::path::PathBuf;

fn print_usage() {
    eprintln!(
        r#"CELLAN formula_diff — Rust differential testing runner (sheetcore v{ver})

USAGE:
  formula_diff recalc-workbook --input <in.xlsx|.xls> --output <out.xlsx> [--verify-incremental] [--report <report.json>]
  formula_diff scan-corpus     --input <dir_or_file>  --output <out_dir>  [--abs-tol 1e-12] [--rel-tol 1e-9] [--no-recursive]
  formula_diff eval-batch      --cases <cases.jsonl>  [--fixture <fixture.xlsx>] --output <actual.jsonl>
  formula_diff stateful-diff   --plan  <plan.json>    --output <snapshots.jsonl>
"#,
        ver = schema::ENGINE_VERSION
    );
}

fn next_arg(args: &[String], i: &mut usize, flag: &str) -> Result<String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .with_context(|| format!("missing value for {flag}"))
}

fn run_cli(args: Vec<String>) -> Result<()> {
    let Some(subcmd) = args.get(1).map(String::as_str) else {
        print_usage();
        bail!("missing subcommand");
    };
    if matches!(subcmd, "-h" | "--help" | "help") {
        print_usage();
        return Ok(());
    }
    if matches!(subcmd, "-V" | "--version") {
        println!("formula_diff {} ({})", schema::ENGINE_VERSION, schema::ENGINE_NAME);
        return Ok(());
    }

    let rest = &args[2..];
    match subcmd {
        "recalc-workbook" => {
            let mut input: Option<PathBuf> = None;
            let mut output: Option<PathBuf> = None;
            let mut report: Option<PathBuf> = None;
            let mut verify_incremental = false;
            let mut i = 0usize;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--input" | "-i" => input = Some(PathBuf::from(next_arg(rest, &mut i, "--input")?)),
                    "--output" | "-o" => output = Some(PathBuf::from(next_arg(rest, &mut i, "--output")?)),
                    "--report" => report = Some(PathBuf::from(next_arg(rest, &mut i, "--report")?)),
                    "--verify-incremental" => verify_incremental = true,
                    "-h" | "--help" => {
                        print_usage();
                        return Ok(());
                    }
                    other => bail!("unknown argument for recalc-workbook: {other}"),
                }
                i += 1;
            }
            let input = input.context("recalc-workbook requires --input <file>")?;
            let output = output.context("recalc-workbook requires --output <file.xlsx>")?;
            let rep = recalc::run_recalc_workbook(recalc::RecalcOpts {
                input,
                output,
                verify_incremental,
                report,
            })?;
            println!("{}", serde_json::to_string_pretty(&rep)?);
            if let Some(inc) = &rep.incremental_verify
                && !inc.passed
            {
                bail!(
                    "incremental verification failed: poison={}, perturb={}, restore={}",
                    inc.poison_mismatches,
                    inc.perturb_mismatches,
                    inc.restore_mismatches
                );
            }
            Ok(())
        }
        "scan-corpus" => {
            let mut input: Option<PathBuf> = None;
            let mut output_dir: Option<PathBuf> = None;
            let mut abs_tol = 1e-12f64;
            let mut rel_tol = 1e-9f64;
            let mut recursive = true;
            let mut i = 0usize;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--input" | "-i" => input = Some(PathBuf::from(next_arg(rest, &mut i, "--input")?)),
                    "--output" | "-o" => output_dir = Some(PathBuf::from(next_arg(rest, &mut i, "--output")?)),
                    "--abs-tol" => {
                        abs_tol = next_arg(rest, &mut i, "--abs-tol")?
                            .parse()
                            .context("invalid --abs-tol float")?;
                    }
                    "--rel-tol" => {
                        rel_tol = next_arg(rest, &mut i, "--rel-tol")?
                            .parse()
                            .context("invalid --rel-tol float")?;
                    }
                    "--recursive" => recursive = true,
                    "--no-recursive" => recursive = false,
                    "-h" | "--help" => {
                        print_usage();
                        return Ok(());
                    }
                    other => bail!("unknown argument for scan-corpus: {other}"),
                }
                i += 1;
            }
            let input = input.context("scan-corpus requires --input <dir_or_file>")?;
            let output_dir = output_dir.context("scan-corpus requires --output <out_dir>")?;
            let summary = scan::run_scan_corpus(scan::ScanOpts {
                input,
                output_dir,
                abs_tol,
                rel_tol,
                recursive,
            })?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
            Ok(())
        }
        "eval-batch" => {
            let mut cases: Option<PathBuf> = None;
            let mut fixture: Option<PathBuf> = None;
            let mut output: Option<PathBuf> = None;
            let mut i = 0usize;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--cases" | "-c" => cases = Some(PathBuf::from(next_arg(rest, &mut i, "--cases")?)),
                    "--fixture" | "-f" => fixture = Some(PathBuf::from(next_arg(rest, &mut i, "--fixture")?)),
                    "--output" | "-o" => output = Some(PathBuf::from(next_arg(rest, &mut i, "--output")?)),
                    "-h" | "--help" => {
                        print_usage();
                        return Ok(());
                    }
                    other => bail!("unknown argument for eval-batch: {other}"),
                }
                i += 1;
            }
            let cases = cases.context("eval-batch requires --cases <cases.jsonl>")?;
            let output = output.context("eval-batch requires --output <actual.jsonl>")?;
            let meta = eval_batch::run_eval_batch(eval_batch::EvalBatchOpts {
                cases,
                fixture,
                output,
            })?;
            println!("{}", serde_json::to_string_pretty(&meta)?);
            Ok(())
        }
        "stateful-diff" => {
            let mut plan: Option<PathBuf> = None;
            let mut output: Option<PathBuf> = None;
            let mut i = 0usize;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--plan" | "-p" => plan = Some(PathBuf::from(next_arg(rest, &mut i, "--plan")?)),
                    "--output" | "-o" => output = Some(PathBuf::from(next_arg(rest, &mut i, "--output")?)),
                    "-h" | "--help" => {
                        print_usage();
                        return Ok(());
                    }
                    other => bail!("unknown argument for stateful-diff: {other}"),
                }
                i += 1;
            }
            let plan = plan.context("stateful-diff requires --plan <plan.json>")?;
            let output = output.context("stateful-diff requires --output <snapshots.jsonl>")?;
            let summary = stateful::run_stateful_diff(stateful::StatefulOpts { plan, output })?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
            Ok(())
        }
        other => {
            print_usage();
            bail!("unknown subcommand: {other}");
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Err(err) = run_cli(args) {
        eprintln!("[formula_diff] ERROR: {err:#}");
        std::process::exit(1);
    }
}
