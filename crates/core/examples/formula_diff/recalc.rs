use crate::formula_meta::{
    clear_all_formula_caches, collect_volatile_map, diff_workbooks_exact,
};
use crate::schema::{
    ENGINE_NAME, ENGINE_VERSION, IncrementalDiff, IncrementalVerifyReport, RecalcReport,
};
use anyhow::{Context, Result};
use sheetcore::formula::deps::{CellKey, Deps};
use sheetcore::formula::{ErrKind, recalc_all_force, recalc_dirty, take_cycle_cells};
use sheetcore::model::{Cell, Value, Workbook};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

pub struct RecalcOpts {
    pub input: PathBuf,
    pub output: PathBuf,
    pub verify_incremental: bool,
    pub report: Option<PathBuf>,
}

fn verify_incremental_consistency(
    recalculated: &Workbook,
    cycles: &HashSet<CellKey>,
) -> IncrementalVerifyReport {
    let deps = Deps::build_after_recalc(recalculated);
    let volatile_map = collect_volatile_map(recalculated, &deps);
    let mut skip_cells: HashSet<CellKey> = volatile_map.keys().copied().collect();
    skip_cells.extend(cycles.iter().copied());

    // Find diverse literal input cells that feed non-volatile formulas.
    let mut candidate_seeds: Vec<(CellKey, Value)> = Vec::new();
    let max_candidates = 64usize;
    let sheets_len = recalculated.sheets.len().max(1);
    let per_sheet_cap = (max_candidates / sheets_len).clamp(2, 16);

    for (si, sh) in recalculated.sheets.iter().enumerate() {
        let mut found_in_sheet = 0usize;
        for (cref, cell) in sh.iter() {
            if found_in_sheet >= per_sheet_cap || candidate_seeds.len() >= max_candidates {
                break;
            }
            if cell.formula.is_some() || sh.spilled.contains(&cref) {
                continue;
            }
            if !matches!(cell.value, Value::Number(_) | Value::Text(_) | Value::Bool(_)) {
                continue;
            }
            let key = (si, cref.row, cref.col);
            if skip_cells.contains(&key) {
                continue;
            }
            if let Some(closure) = deps.edit_closure_limited(&[key], 512)
                && !closure.is_empty()
                && closure.iter().any(|k| !skip_cells.contains(k))
            {
                candidate_seeds.push((key, cell.value.clone()));
                found_in_sheet += 1;
            }
        }
    }

    let mut sample_diffs: Vec<IncrementalDiff> = Vec::new();
    let mut poison_mismatches = 0usize;

    // Phase 1: Poison downstream formula caches for all selected seeds, then run `recalc_dirty`.
    if !candidate_seeds.is_empty() {
        let seed_keys: Vec<CellKey> = candidate_seeds.iter().map(|(k, _)| *k).collect();
        let closure = deps.edit_closure(&seed_keys);
        let mut inc_wb = recalculated.clone();
        for &(si, r, c) in &closure {
            if skip_cells.contains(&(si, r, c)) {
                continue;
            }
            let sh = &mut inc_wb.sheets[si];
            if sh.formula_of(r, c).is_some()
                && !matches!(sh.value(r, c), Value::Error(ErrKind::Value))
            {
                sh.set_formula_cache(r, c, Value::Error(ErrKind::Value));
            }
        }
        let _ = recalc_dirty(&mut inc_wb, &deps, &seed_keys);
        let diffs = diff_workbooks_exact(&inc_wb, recalculated, &skip_cells, 20);
        poison_mismatches = diffs.len();
        for d in diffs {
            if sample_diffs.len() < 20 {
                sample_diffs.push(d);
            }
        }
    }

    // Phase 2: Perturb-and-restore up to 6 individual upstream literal seeds,
    // comparing incremental `recalc_dirty` vs cold `recalc_all_force`.
    let perturb_limit = 6usize.min(candidate_seeds.len());
    let mut perturb_mismatches = 0usize;
    let mut restore_mismatches = 0usize;

    for &(seed, ref orig_val) in candidate_seeds.iter().take(perturb_limit) {
        let perturbed = match orig_val {
            Value::Number(n) => {
                let next = if n.abs() < 1e9 { n + 1.0 } else { n * 0.5 };
                Value::Number(next)
            }
            Value::Text(s) => Value::Text(format!("{s}_diff_probe").into()),
            Value::Bool(b) => Value::Bool(!b),
            _ => continue,
        };

        let mut inc_wb = recalculated.clone();
        let mut full_wb = recalculated.clone();

        inc_wb.sheets[seed.0].set(
            seed.1,
            seed.2,
            Cell {
                value: perturbed.clone(),
                formula: None,
            },
        );
        full_wb.sheets[seed.0].set(
            seed.1,
            seed.2,
            Cell {
                value: perturbed,
                formula: None,
            },
        );

        let _ = recalc_dirty(&mut inc_wb, &deps, &[seed]);
        clear_all_formula_caches(&mut full_wb);
        recalc_all_force(&mut full_wb);
        let full_cycles = take_cycle_cells();
        let mut step_skip = skip_cells.clone();
        step_skip.extend(full_cycles);

        let p_diffs = diff_workbooks_exact(&inc_wb, &full_wb, &step_skip, 10);
        perturb_mismatches += p_diffs.len();
        for mut d in p_diffs {
            d.detail = format!("perturb({}): {}", sheetcore::model::cell_name(seed.1, seed.2), d.detail);
            if sample_diffs.len() < 20 {
                sample_diffs.push(d);
            }
        }

        // Restore original value and verify incremental matches original full recalculation.
        inc_wb.sheets[seed.0].set(
            seed.1,
            seed.2,
            Cell {
                value: orig_val.clone(),
                formula: None,
            },
        );
        let _ = recalc_dirty(&mut inc_wb, &deps, &[seed]);
        let r_diffs = diff_workbooks_exact(&inc_wb, recalculated, &step_skip, 10);
        restore_mismatches += r_diffs.len();
        for mut d in r_diffs {
            d.detail = format!("restore({}): {}", sheetcore::model::cell_name(seed.1, seed.2), d.detail);
            if sample_diffs.len() < 20 {
                sample_diffs.push(d);
            }
        }
    }

    let passed = poison_mismatches == 0 && perturb_mismatches == 0 && restore_mismatches == 0;
    IncrementalVerifyReport {
        seeds_tested: candidate_seeds.len(),
        poison_mismatches,
        perturb_seeds_tested: perturb_limit,
        perturb_mismatches,
        restore_mismatches,
        passed,
        sample_diffs,
    }
}

pub fn run_recalc_workbook(opts: RecalcOpts) -> Result<RecalcReport> {
    let t_load = Instant::now();
    let (mut wb, diag) = sheetcore::xlsx::load_diag(&opts.input)
        .with_context(|| format!("failed to load workbook {}", opts.input.display()))?;
    let load_ms = t_load.elapsed().as_millis() as u64;

    let mut formula_cells = 0usize;
    let mut pre_cached_formulas = 0usize;
    let mut dynamic_anchors_before = 0usize;
    for sh in &wb.sheets {
        dynamic_anchors_before += sh.dynamic_formula_declarations().len();
        for (_, cell) in sh.formula_cells() {
            formula_cells += 1;
            if !cell.value.is_empty() {
                pre_cached_formulas += 1;
            }
        }
    }

    // Clear stale formula caches (preserving `sheet.edited == false` and dynamic declarations)
    // before forcing full recalculation, so every formula cell receives a fresh cache write.
    clear_all_formula_caches(&mut wb);

    let t_recalc = Instant::now();
    recalc_all_force(&mut wb);
    let recalc_ms = t_recalc.elapsed().as_millis() as u64;
    let cycles = take_cycle_cells();

    let mut post_cached_formulas = 0usize;
    let mut post_uncalculated_formulas = 0usize;
    let mut dynamic_anchors_after = 0usize;
    let mut spill_shapes_after = 0usize;
    for sh in &wb.sheets {
        dynamic_anchors_after += sh.dynamic_formula_declarations().len();
        spill_shapes_after += sh.spill_shapes.len();
        for (_, cell) in sh.formula_cells() {
            if cell.value.is_empty() {
                post_uncalculated_formulas += 1;
            } else {
                post_cached_formulas += 1;
            }
        }
    }

    let t_verify = Instant::now();
    let incremental_verify = if opts.verify_incremental {
        Some(verify_incremental_consistency(&wb, &cycles))
    } else {
        None
    };
    let verify_ms = t_verify.elapsed().as_millis() as u64;

    if let Some(parent) = opts.output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create output directory {}", parent.display()))?;
    }

    let t_save = Instant::now();
    sheetcore::xlsx::save(&opts.output, &wb)
        .with_context(|| format!("failed to save recalculated workbook {}", opts.output.display()))?;
    sheetcore::xlsx::verify_saved_package(&opts.output)
        .with_context(|| format!("saved package failed verification: {}", opts.output.display()))?;
    let save_ms = t_save.elapsed().as_millis() as u64;

    let load_problems: Vec<String> = diag
        .problems
        .iter()
        .map(|p| {
            format!(
                "[fatal={}] {}:{} {} - {}",
                p.fatal,
                p.sheet.as_deref().unwrap_or("<workbook>"),
                p.part,
                p.what,
                p.detail
            )
        })
        .collect();

    let report = RecalcReport {
        engine: ENGINE_NAME.to_string(),
        engine_version: ENGINE_VERSION.to_string(),
        input: opts.input.display().to_string(),
        output: opts.output.display().to_string(),
        sheets: wb.sheets.len(),
        formula_cells,
        pre_cached_formulas,
        post_cached_formulas,
        post_uncalculated_formulas,
        cycle_cells: cycles.len(),
        dynamic_anchors_before,
        dynamic_anchors_after,
        spill_shapes_after,
        load_ms,
        recalc_ms,
        save_ms,
        verify_ms,
        load_problems,
        incremental_verify,
    };

    if let Some(report_path) = &opts.report {
        if let Some(parent) = report_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(report_path, serde_json::to_string_pretty(&report)?)
            .with_context(|| format!("failed to write report {}", report_path.display()))?;
    }

    Ok(report)
}
