use crate::formula_meta::{
    analyze_formula, apply_cell_setup, apply_date_system, apply_defined_names, apply_hidden_rows,
    clear_all_formula_caches, ensure_sheet, read_grid_result,
};
use crate::schema::{
    ActualMeta, ActualRecord, CaseRecord, ENGINE_NAME, ENGINE_VERSION, normalize_formula, parse_a1,
    parse_range,
};
use anyhow::{Context, Result};
use sheetcore::formula::deps::Deps;
use sheetcore::formula::{recalc_all_force, recalc_dirty, take_cycle_cells};
use sheetcore::model::{Cell, CellRef, DateSystem, Value, Workbook};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub struct EvalBatchOpts {
    pub cases: PathBuf,
    pub fixture: Option<PathBuf>,
    pub output: PathBuf,
}

fn meta_path_for(output: &Path) -> PathBuf {
    let file_name = output
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("actual.jsonl");
    let stem = file_name
        .strip_suffix(".jsonl")
        .or_else(|| file_name.strip_suffix(".json"))
        .unwrap_or(file_name);
    output.with_file_name(format!("{stem}.meta.json"))
}

fn resolve_default_sheet_name(wb: &Workbook, requested: Option<&str>) -> String {
    if let Some(name) = requested
        && !name.trim().is_empty()
    {
        return name.trim().to_string();
    }
    if let Some(sh) = wb
        .sheets
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case("Eval"))
    {
        return sh.name.clone();
    }
    wb.sheets
        .first()
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "Sheet1".to_string())
}

fn evaluate_single_case(
    case: &CaseRecord,
    base_wb: &Workbook,
    base_deps: Option<&Deps>,
) -> ActualRecord {
    let t0 = Instant::now();
    let formula_norm = normalize_formula(&case.formula);
    let analysis = analyze_formula(&formula_norm);
    let function = case
        .function
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| analysis.outer_function.clone());
    let volatile = case.volatile || analysis.is_nondet_volatile();

    let eval_res = catch_unwind(AssertUnwindSafe(|| -> Result<ActualRecord> {
        let mut wb = base_wb.clone();
        apply_date_system(&mut wb, case.date_system.as_deref())?;

        let target_sheet_name = resolve_default_sheet_name(&wb, case.sheet.as_deref());
        let sheet_existed = wb
            .sheets
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(&target_sheet_name));
        let target_si = ensure_sheet(&mut wb, &target_sheet_name);

        let cell_str = case.cell.as_deref().unwrap_or("A1");
        let (row, col) = parse_a1(cell_str)?;

        let can_use_fast_dirty = base_deps.is_some()
            && case.setup.is_empty()
            && case.hidden_rows.is_empty()
            && case.names.is_empty()
            && case.cse_range.is_none()
            && case.date_system.is_none()
            && !wb.calc_iterate
            && sheet_existed
            && base_wb.sheets[target_si].get(row, col).is_none()
            && !base_wb.sheets[target_si]
                .spilled
                .contains(&CellRef::new(row, col))
            && base_deps.is_some_and(|d| {
                !d.requires_full_recalc()
                    && d.edit_closure_limited(&[(target_si, row, col)], 1)
                        .is_some_and(|c| c.is_empty())
            });

        if !case.names.is_empty() {
            apply_defined_names(&mut wb, &case.names)?;
        }
        for hr in &case.hidden_rows {
            apply_hidden_rows(&mut wb, &target_sheet_name, hr)?;
        }
        for setup in &case.setup {
            apply_cell_setup(&mut wb, &target_sheet_name, setup)?;
        }

        if let Some(cse_str) = case.cse_range.as_deref() {
            let rect = parse_range(cse_str)?;
            wb.sheets[target_si]
                .arrays
                .push((CellRef::new(row, col), rect));
        }

        wb.sheets[target_si].set_with_dynamic_declaration(
            row,
            col,
            Cell {
                value: Value::Empty,
                formula: Some(formula_norm.clone().into()),
            },
            case.is_array,
        );

        // Clear any leftover thread-local cycle markers before evaluation.
        let _ = take_cycle_cells();

        if can_use_fast_dirty {
            let deps = base_deps.expect("checked above");
            let _ = recalc_dirty(&mut wb, deps, &[(target_si, row, col)]);
        } else {
            recalc_all_force(&mut wb);
        }

        let cycles = take_cycle_cells();
        let is_circular = cycles.contains(&(target_si, row, col));
        let sh = &wb.sheets[target_si];
        // Never truncate real dynamic arrays just because `max_rows`/`max_cols` defaulted to 1;
        // `read_grid_result` already enforces the safe `DEFAULT_MAX_SPILL_CELLS` cap.
        let (result, spill_shape, guard_clean, spill_truncated) =
            read_grid_result(sh, row, col, None, None, is_circular);
        let display = Some(wb.display_cell(target_si, row, col));
        let formula_written = sh.formula_of(row, col).map(str::to_string);

        Ok(ActualRecord {
            id: case.id.clone(),
            engine: ENGINE_NAME.to_string(),
            engine_version: ENGINE_VERSION.to_string(),
            formula: formula_norm.clone(),
            function: function.clone(),
            volatile,
            status: "ok".to_string(),
            result: Some(result),
            display,
            formula_written,
            spill_shape,
            guard_clean,
            spill_truncated,
            circular: is_circular,
            elapsed_us: t0.elapsed().as_micros() as u64,
            error_msg: None,
        })
    }));

    match eval_res {
        Ok(Ok(rec)) => rec,
        Ok(Err(err)) => ActualRecord {
            id: case.id.clone(),
            engine: ENGINE_NAME.to_string(),
            engine_version: ENGINE_VERSION.to_string(),
            formula: formula_norm,
            function,
            volatile,
            status: "eval_error".to_string(),
            result: None,
            display: None,
            formula_written: None,
            spill_shape: [0, 0],
            guard_clean: false,
            spill_truncated: false,
            circular: false,
            elapsed_us: t0.elapsed().as_micros() as u64,
            error_msg: Some(format!("{err:#}")),
        },
        Err(panic_payload) => {
            let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown panic".to_string()
            };
            ActualRecord {
                id: case.id.clone(),
                engine: ENGINE_NAME.to_string(),
                engine_version: ENGINE_VERSION.to_string(),
                formula: formula_norm,
                function,
                volatile,
                status: "eval_error".to_string(),
                result: None,
                display: None,
                formula_written: None,
                spill_shape: [0, 0],
                guard_clean: false,
                spill_truncated: false,
                circular: false,
                elapsed_us: t0.elapsed().as_micros() as u64,
                error_msg: Some(format!("PANIC: {msg}")),
            }
        }
    }
}

pub fn run_eval_batch(opts: EvalBatchOpts) -> Result<ActualMeta> {
    let meta = meta_path_for(&opts.output);
    let inputs = std::iter::once(opts.cases.as_path()).chain(opts.fixture.as_deref());
    crate::output_paths::write_outputs_with_jsonl(
        inputs,
        &[&opts.output, &meta],
        |staged| eval_batch(&opts, &staged[0], &staged[1]),
        |meta| [meta.total_cases],
    )
}

fn eval_batch(opts: &EvalBatchOpts, output: &Path, metadata: &Path) -> Result<ActualMeta> {
    let t_all = Instant::now();

    let (base_wb, base_deps) = if let Some(fixture_path) = &opts.fixture {
        let mut wb = sheetcore::xlsx::load(fixture_path)
            .with_context(|| format!("failed to load fixture {}", fixture_path.display()))?;
        clear_all_formula_caches(&mut wb);
        recalc_all_force(&mut wb);
        let _ = take_cycle_cells();
        let deps = Deps::build_after_recalc(&wb);
        (wb, Some(deps))
    } else {
        let wb = Workbook::new_blank();
        let deps = Deps::build_after_recalc(&wb);
        (wb, Some(deps))
    };

    let in_file = File::open(&opts.cases)
        .with_context(|| format!("failed to open cases file {}", opts.cases.display()))?;
    let reader = BufReader::new(in_file);

    let out_file = File::create(output)
        .with_context(|| format!("failed to create output file {}", opts.output.display()))?;
    let mut writer = BufWriter::new(out_file);

    let mut total_cases = 0usize;
    let mut ok_cases = 0usize;
    let mut error_cases = 0usize;

    for (line_idx, line_res) in reader.lines().enumerate() {
        let line = line_res.with_context(|| format!("failed reading line {}", line_idx + 1))?;
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() {
            continue;
        }
        let case: CaseRecord = serde_json::from_str(trimmed).with_context(|| {
            format!(
                "failed to parse case JSON on line {} of {}",
                line_idx + 1,
                opts.cases.display()
            )
        })?;
        total_cases += 1;
        let rec = evaluate_single_case(&case, &base_wb, base_deps.as_ref());
        if rec.status == "ok" {
            ok_cases += 1;
        } else {
            error_cases += 1;
        }
        serde_json::to_writer(&mut writer, &rec)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;

    let meta = ActualMeta {
        engine: ENGINE_NAME.to_string(),
        engine_version: ENGINE_VERSION.to_string(),
        available: true,
        formula2_supported: true,
        has_spill_supported: true,
        date1904: base_wb.date_system == DateSystem::D1904,
        fixture: opts.fixture.as_ref().map(|p| p.display().to_string()),
        cases_path: opts.cases.display().to_string(),
        output_path: opts.output.display().to_string(),
        total_cases,
        ok_cases,
        error_cases,
        elapsed_ms: t_all.elapsed().as_millis() as u64,
    };

    std::fs::write(metadata, serde_json::to_string_pretty(&meta)?)
        .with_context(|| format!("failed to write metadata {}", metadata.display()))?;

    Ok(meta)
}
