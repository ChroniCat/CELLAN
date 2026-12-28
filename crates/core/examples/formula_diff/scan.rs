use crate::formula_meta::{
    analyze_formula, clear_all_formula_caches, collect_external_link_cells, collect_volatile_map,
};
use crate::schema::{
    CompareOutcome, ENGINE_NAME, ENGINE_VERSION, ScanCellRecord, ScanCluster, ScanClusterSample,
    ScanSummary, ScanWorkbookStats, ValueObj, compare_values,
};
use anyhow::{Context, Result, bail};
use sheetcore::formula::deps::Deps;
use sheetcore::formula::{recalc_all_force, take_cycle_cells};
use sheetcore::model::CellRef;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub struct ScanOpts {
    pub input: PathBuf,
    pub output_dir: PathBuf,
    pub abs_tol: f64,
    pub rel_tol: f64,
    pub recursive: bool,
}

fn is_spreadsheet_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.starts_with("~$") || name.starts_with('.') {
        return false;
    }
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    ext.eq_ignore_ascii_case("xlsx")
        || ext.eq_ignore_ascii_case("xlsm")
        || ext.eq_ignore_ascii_case("xls")
}

fn collect_workbooks(root: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<()> {
    if root.is_file() {
        if is_spreadsheet_file(root) {
            out.push(root.to_path_buf());
        } else {
            bail!("input file is not a supported workbook (.xlsx/.xlsm/.xls): {}", root.display());
        }
        return Ok(());
    }
    if !root.is_dir() {
        bail!("input path does not exist: {}", root.display());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(root)
        .with_context(|| format!("failed to read directory {}", root.display()))?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if recursive {
                collect_workbooks(&path, recursive, out)?;
            }
        } else if path.is_file() && is_spreadsheet_file(&path) {
            out.push(path);
        }
    }
    Ok(())
}

struct ClusterAcc {
    function: String,
    status: String,
    diff_pattern: String,
    count: usize,
    local_count: usize,
    external_link_count: usize,
    workbooks: BTreeSet<String>,
    samples: Vec<ScanClusterSample>,
}

const MAX_CLUSTER_SAMPLES: usize = 10;

fn render_summary_md(summary: &ScanSummary) -> String {
    let mut md = String::new();
    md.push_str("# CELLAN Corpus Cache-vs-Recalc Scan Summary\n\n");
    md.push_str(&format!(
        "- **Engine**: `{}` v`{}`\n",
        summary.engine, summary.engine_version
    ));
    md.push_str(&format!("- **Input**: `{}`\n", summary.input_path));
    md.push_str(&format!(
        "- **Tolerance**: `abs_tol={:e}`, `rel_tol={:e}`\n",
        summary.abs_tol, summary.rel_tol
    ));
    md.push_str(&format!(
        "- **Workbooks**: {} total ({} loaded, {} failed)\n",
        summary.workbooks_total, summary.workbooks_loaded, summary.workbooks_failed
    ));
    md.push_str(&format!(
        "- **Formula cells**: {} total | {} compared | {} no_cache | {} volatile_skip | {} circular_skip\n",
        summary.formula_cells,
        summary.compared_cells,
        summary.no_cache,
        summary.volatile_skip,
        summary.circular_skip
    ));
    let rate_str = summary
        .match_rate_pct
        .map(|r| format!("{r:.4}%"))
        .unwrap_or_else(|| "N/A".to_string());
    let local_rate_str = summary
        .local_match_rate_pct
        .map(|r| format!("{r:.4}%"))
        .unwrap_or_else(|| "N/A".to_string());
    md.push_str(&format!(
        "- **Match summary**: {} exact + {} tol = **{}** (local-only: {}/{} **{}**) | **{} total diffs** (**{} local diffs**, {} external-link diffs)\n",
        summary.exact_match,
        summary.tol_match,
        rate_str,
        summary.local_matched_cells,
        summary.local_compared_cells,
        local_rate_str,
        summary.total_diffs,
        summary.local_diffs,
        summary.external_link_diffs
    ));
    md.push_str(&format!(
        "- **Diff breakdown**: `type_diff={}`, `value_diff={}`, `error_diff={}`, `nonfinite={}`\n\n",
        summary.type_diff, summary.value_diff, summary.error_diff, summary.nonfinite
    ));

    md.push_str("## Per-Workbook Breakdown\n\n");
    md.push_str("| Workbook | Sheets | Formulas | Compared | Exact | Tol | Local Diffs | ExtLink Diffs | NoCache | Volatile | Circular | Load/Recalc ms |\n");
    md.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");
    for wb in &summary.workbooks {
        if let Some(err) = &wb.load_error {
            md.push_str(&format!(
                "| `{}` | - | - | - | - | - | - | - | - | - | - | LOAD ERROR: {} |\n",
                wb.rel_path,
                err.replace('|', "\\|")
            ));
        } else {
            md.push_str(&format!(
                "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}/{} |\n",
                wb.rel_path,
                wb.sheets,
                wb.formula_cells,
                wb.compared_cells,
                wb.exact_match,
                wb.tol_match,
                wb.local_diffs,
                wb.external_link_diffs,
                wb.no_cache,
                wb.volatile_skip,
                wb.circular_skip,
                wb.load_ms,
                wb.recalc_ms
            ));
        }
    }

    md.push_str("\n## Top Root-Cause Diff Clusters (Local Diffs Prioritized)\n\n");
    if summary.clusters.is_empty() {
        md.push_str("_No differences detected._\n");
    } else {
        md.push_str("| Rank | Cluster Key | Total | Local | ExtLink | Workbooks | Sample |\n");
        md.push_str("|---:|---|---:|---:|---:|---|---|\n");
        for (idx, cl) in summary.clusters.iter().take(40).enumerate() {
            let sample = cl
                .samples
                .first()
                .map(|s| {
                    let formula_short: String = s.formula.chars().take(60).collect();
                    format!(
                        "`{}!{}` `{}` (cached={} vs recalc={})",
                        s.sheet,
                        s.cell,
                        formula_short.replace('|', "\\|").replace('`', "'"),
                        s.cached.short_tag(),
                        s.recalculated.short_tag()
                    )
                })
                .unwrap_or_default();
            md.push_str(&format!(
                "| {} | `{}` | {} | {} | {} | {} | {} |\n",
                idx + 1,
                cl.cluster_key.replace('|', " / "),
                cl.count,
                cl.local_count,
                cl.external_link_count,
                cl.workbooks.join(", "),
                sample
            ));
        }
    }
    md
}

pub fn run_scan_corpus(opts: ScanOpts) -> Result<ScanSummary> {
    let mut files = Vec::new();
    collect_workbooks(&opts.input, opts.recursive, &mut files)?;

    let outputs = ["cells.jsonl", "diffs.jsonl", "summary.json", "summary.md"]
        .map(|name| opts.output_dir.join(name));
    let paths = outputs.each_ref().map(PathBuf::as_path);
    let inputs = std::iter::once(opts.input.as_path()).chain(files.iter().map(PathBuf::as_path));
    crate::output_paths::write_outputs_with_jsonl(
        inputs,
        &paths,
        |staged| {
            let summary = scan_workbooks(&opts, &files, staged)?;
            if opts.input.is_dir() {
                let mut current = Vec::new();
                collect_workbooks(&opts.input, opts.recursive, &mut current)?;
                anyhow::ensure!(files == current, "扫描期间输入工作簿清单发生变化");
            }
            Ok(summary)
        },
        |summary| [summary.formula_cells, summary.total_diffs],
    )
}

fn scan_workbooks(opts: &ScanOpts, files: &[PathBuf], staged: &[PathBuf]) -> Result<ScanSummary> {
    let cells_path = &staged[0];
    let diffs_path = &staged[1];
    let mut cells_writer = BufWriter::new(
        File::create(cells_path)
            .with_context(|| format!("failed to create {}", cells_path.display()))?,
    );
    let mut diffs_writer = BufWriter::new(
        File::create(diffs_path)
            .with_context(|| format!("failed to create {}", diffs_path.display()))?,
    );

    let mut summary = ScanSummary {
        engine: ENGINE_NAME.to_string(),
        engine_version: ENGINE_VERSION.to_string(),
        input_path: opts.input.display().to_string(),
        abs_tol: opts.abs_tol,
        rel_tol: opts.rel_tol,
        workbooks_total: files.len(),
        workbooks_loaded: 0,
        workbooks_failed: 0,
        formula_cells: 0,
        compared_cells: 0,
        exact_match: 0,
        tol_match: 0,
        total_diffs: 0,
        local_diffs: 0,
        external_link_diffs: 0,
        no_cache: 0,
        volatile_skip: 0,
        circular_skip: 0,
        type_diff: 0,
        value_diff: 0,
        error_diff: 0,
        nonfinite: 0,
        match_rate_pct: None,
        local_compared_cells: 0,
        local_matched_cells: 0,
        local_match_rate_pct: None,
        workbooks: Vec::with_capacity(files.len()),
        clusters: Vec::new(),
    };

    let mut cluster_map: BTreeMap<String, ClusterAcc> = BTreeMap::new();

    for path in files {
        let workbook_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        let rel_path = if opts.input.is_dir() {
            path.strip_prefix(&opts.input)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        } else {
            workbook_name.clone()
        };

        let t_load = Instant::now();
        let loaded = sheetcore::xlsx::load_diag(path);
        let load_ms = t_load.elapsed().as_millis() as u64;

        let (mut wb, diag) = match loaded {
            Ok(pair) => pair,
            Err(err) => {
                summary.workbooks_failed += 1;
                summary.workbooks.push(ScanWorkbookStats {
                    workbook: workbook_name,
                    rel_path,
                    sheets: 0,
                    formula_cells: 0,
                    compared_cells: 0,
                    exact_match: 0,
                    tol_match: 0,
                    no_cache: 0,
                    volatile_skip: 0,
                    circular_skip: 0,
                    type_diff: 0,
                    value_diff: 0,
                    error_diff: 0,
                    nonfinite: 0,
                    external_link_diffs: 0,
                    local_diffs: 0,
                    load_ms,
                    recalc_ms: 0,
                    load_problems: 0,
                    load_error: Some(format!("{err:#}")),
                });
                continue;
            }
        };
        summary.workbooks_loaded += 1;

        // 1. Snapshot original cached formula values & array anchors before recalculation.
        struct PreFormula {
            si: usize,
            row: u32,
            col: u32,
            formula: String,
            cached: ValueObj,
            is_array: bool,
        }
        let mut pre_formulas: Vec<PreFormula> = Vec::new();
        for (si, sh) in wb.sheets.iter().enumerate() {
            let cse_anchors: BTreeSet<CellRef> = sh.arrays.iter().map(|&(a, _)| a).collect();
            let mut sheet_cells: Vec<(CellRef, String, ValueObj, bool)> = sh
                .formula_cells()
                .filter_map(|(cref, view)| {
                    let f = view.formula_ref()?.as_cow().into_owned();
                    let cached = ValueObj::from_cached_formula_value(view.value_cow().as_ref());
                    let is_array = sh.is_declared_dynamic_formula(cref.row, cref.col)
                        || cse_anchors.contains(&cref);
                    Some((cref, f, cached, is_array))
                })
                .collect();
            sheet_cells.sort_by_key(|(k, _, _, _)| (k.row, k.col));
            for (cref, formula, cached, is_array) in sheet_cells {
                pre_formulas.push(PreFormula {
                    si,
                    row: cref.row,
                    col: cref.col,
                    formula,
                    cached,
                    is_array,
                });
            }
        }

        // 2. Build dependency graph to identify direct + transitive volatile & external-link cells.
        let deps = Deps::build(&wb);
        let volatile_map = collect_volatile_map(&wb, &deps);
        let external_cells = collect_external_link_cells(&wb, &deps);

        // 3. Clear caches & force full recalculation.
        clear_all_formula_caches(&mut wb);
        let t_recalc = Instant::now();
        recalc_all_force(&mut wb);
        let recalc_ms = t_recalc.elapsed().as_millis() as u64;
        let cycles = take_cycle_cells();

        let mut wb_stats = ScanWorkbookStats {
            workbook: workbook_name.clone(),
            rel_path: rel_path.clone(),
            sheets: wb.sheets.len(),
            formula_cells: pre_formulas.len(),
            compared_cells: 0,
            exact_match: 0,
            tol_match: 0,
            no_cache: 0,
            volatile_skip: 0,
            circular_skip: 0,
            type_diff: 0,
            value_diff: 0,
            error_diff: 0,
            nonfinite: 0,
            external_link_diffs: 0,
            local_diffs: 0,
            load_ms,
            recalc_ms,
            load_problems: diag.problems.len(),
            load_error: None,
        };

        for item in pre_formulas {
            let key = (item.si, item.row, item.col);
            let sh = &wb.sheets[item.si];
            let cell_addr = sheetcore::model::cell_name(item.row, item.col);
            let is_circular = cycles.contains(&key);
            let recalc_val = ValueObj::from_model_value(&sh.value(item.row, item.col), is_circular);
            let is_array = item.is_array
                || sh
                    .spill_shapes
                    .get(&CellRef::new(item.row, item.col))
                    .is_some_and(|&(r, c)| r > 1 || c > 1);
            let analysis = analyze_formula(&item.formula);
            let volatile_reason = volatile_map.get(&key).cloned().or_else(|| {
                analysis
                    .is_nondet_volatile()
                    .then(|| format!("direct:{}", analysis.nondet_volatile_funcs.join("+")))
            });
            let is_volatile = volatile_reason.is_some();
            let has_external_link = analysis.has_external_link || external_cells.contains(&key);

            let (status, diff_pattern, is_diff) = if matches!(item.cached, ValueObj::Uncalculated) {
                wb_stats.no_cache += 1;
                ("no_cache".to_string(), None, false)
            } else if is_circular {
                wb_stats.circular_skip += 1;
                ("circular_skip".to_string(), None, false)
            } else if is_volatile {
                wb_stats.volatile_skip += 1;
                ("volatile_skip".to_string(), None, false)
            } else {
                wb_stats.compared_cells += 1;
                let outcome = compare_values(&item.cached, &recalc_val, opts.abs_tol, opts.rel_tol);
                if !has_external_link {
                    summary.local_compared_cells += 1;
                    if matches!(&outcome, CompareOutcome::ExactMatch | CompareOutcome::TolMatch) {
                        summary.local_matched_cells += 1;
                    }
                }
                match &outcome {
                    CompareOutcome::ExactMatch => {
                        wb_stats.exact_match += 1;
                        ("exact_match".to_string(), None, false)
                    }
                    CompareOutcome::TolMatch => {
                        wb_stats.tol_match += 1;
                        ("tol_match".to_string(), None, false)
                    }
                    CompareOutcome::TypeDiff(p) => {
                        wb_stats.type_diff += 1;
                        ("type_diff".to_string(), Some(p.clone()), true)
                    }
                    CompareOutcome::ValueDiff(p) => {
                        wb_stats.value_diff += 1;
                        ("value_diff".to_string(), Some(p.clone()), true)
                    }
                    CompareOutcome::ErrorDiff(p) => {
                        wb_stats.error_diff += 1;
                        ("error_diff".to_string(), Some(p.clone()), true)
                    }
                    CompareOutcome::NonFinite(p) => {
                        wb_stats.nonfinite += 1;
                        ("nonfinite".to_string(), Some(p.clone()), true)
                    }
                }
            };

            let cluster_key = if is_diff {
                if has_external_link {
                    wb_stats.external_link_diffs += 1;
                } else {
                    wb_stats.local_diffs += 1;
                }
                let pat = diff_pattern.as_deref().unwrap_or(&status);
                let ck = format!("{}|{}|{}", analysis.outer_function, status, pat);
                let acc = cluster_map.entry(ck.clone()).or_insert_with(|| ClusterAcc {
                    function: analysis.outer_function.clone(),
                    status: status.clone(),
                    diff_pattern: pat.to_string(),
                    count: 0,
                    local_count: 0,
                    external_link_count: 0,
                    workbooks: BTreeSet::new(),
                    samples: Vec::new(),
                });
                acc.count += 1;
                if has_external_link {
                    acc.external_link_count += 1;
                } else {
                    acc.local_count += 1;
                }
                acc.workbooks.insert(workbook_name.clone());
                let sample = ScanClusterSample {
                    workbook: workbook_name.clone(),
                    sheet: sh.name.clone(),
                    cell: cell_addr.clone(),
                    formula: item.formula.clone(),
                    has_external_link,
                    cached: item.cached.clone(),
                    recalculated: recalc_val.clone(),
                };
                if acc.samples.len() < MAX_CLUSTER_SAMPLES {
                    acc.samples.push(sample);
                } else if !has_external_link
                    && let Some(pos) = acc.samples.iter().position(|s| s.has_external_link)
                {
                    acc.samples[pos] = sample;
                }
                Some(ck)
            } else {
                None
            };

            let rec = ScanCellRecord {
                workbook: workbook_name.clone(),
                rel_path: rel_path.clone(),
                sheet: sh.name.clone(),
                cell: cell_addr,
                formula: item.formula,
                function: analysis.outer_function,
                functions: analysis.all_functions,
                volatile: is_volatile,
                volatile_reason,
                has_external_link,
                circular: is_circular,
                is_array,
                cached: item.cached,
                recalculated: recalc_val,
                status,
                diff_pattern,
                cluster_key,
            };
            serde_json::to_writer(&mut cells_writer, &rec)?;
            cells_writer.write_all(b"\n")?;
            if is_diff {
                serde_json::to_writer(&mut diffs_writer, &rec)?;
                diffs_writer.write_all(b"\n")?;
            }
        }

        summary.formula_cells += wb_stats.formula_cells;
        summary.compared_cells += wb_stats.compared_cells;
        summary.exact_match += wb_stats.exact_match;
        summary.tol_match += wb_stats.tol_match;
        summary.no_cache += wb_stats.no_cache;
        summary.volatile_skip += wb_stats.volatile_skip;
        summary.circular_skip += wb_stats.circular_skip;
        summary.type_diff += wb_stats.type_diff;
        summary.value_diff += wb_stats.value_diff;
        summary.error_diff += wb_stats.error_diff;
        summary.nonfinite += wb_stats.nonfinite;
        summary.local_diffs += wb_stats.local_diffs;
        summary.external_link_diffs += wb_stats.external_link_diffs;
        summary.workbooks.push(wb_stats);
    }

    cells_writer.flush()?;
    diffs_writer.flush()?;

    summary.total_diffs =
        summary.type_diff + summary.value_diff + summary.error_diff + summary.nonfinite;
    if summary.compared_cells > 0 {
        summary.match_rate_pct = Some(
            (summary.exact_match + summary.tol_match) as f64 / summary.compared_cells as f64 * 100.0,
        );
    }
    if summary.local_compared_cells > 0 {
        summary.local_match_rate_pct = Some(
            summary.local_matched_cells as f64 / summary.local_compared_cells as f64 * 100.0,
        );
    }

    let mut clusters: Vec<ScanCluster> = cluster_map
        .into_iter()
        .map(|(cluster_key, acc)| ScanCluster {
            cluster_key,
            function: acc.function,
            status: acc.status,
            diff_pattern: acc.diff_pattern,
            count: acc.count,
            local_count: acc.local_count,
            external_link_count: acc.external_link_count,
            workbooks: acc.workbooks.into_iter().collect(),
            samples: acc.samples,
        })
        .collect();
    clusters.sort_by(|a, b| {
        b.local_count
            .cmp(&a.local_count)
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.cluster_key.cmp(&b.cluster_key))
    });
    summary.clusters = clusters;

    let summary_json_path = &staged[2];
    std::fs::write(summary_json_path, serde_json::to_string_pretty(&summary)?)
        .with_context(|| format!("failed to write {}", summary_json_path.display()))?;

    let summary_md_path = &staged[3];
    std::fs::write(summary_md_path, render_summary_md(&summary))
        .with_context(|| format!("failed to write {}", summary_md_path.display()))?;

    Ok(summary)
}
