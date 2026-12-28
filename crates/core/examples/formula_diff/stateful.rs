use crate::formula_meta::{
    apply_cell_setup, apply_date_system, apply_defined_names, clear_all_formula_caches,
    collect_volatile_map, diff_workbooks_exact, ensure_sheet, find_sheet_idx, read_grid_result,
};
use crate::schema::{
    ENGINE_NAME, ENGINE_VERSION, SnapshotCell, SnapshotRecord, StatefulOp, StatefulPlan,
    StatefulWatchCell, StatefulWatchRange, ValueObj, canonical_error_code, format_sheet_cell,
    normalize_formula, parse_a1, parse_col_spec, parse_range,
};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use sheetcore::formula::deps::{CellKey, Deps};
use sheetcore::formula::{recalc_all_force, recalc_dirty, take_cycle_cells};
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::structural::Structural;
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub struct StatefulOpts {
    pub plan: PathBuf,
    pub output: PathBuf,
}

#[derive(Clone, Debug, Serialize)]
pub struct StatefulSummary {
    pub engine: String,
    pub engine_version: String,
    pub plan_path: String,
    pub output_path: String,
    pub plans_executed: usize,
    pub snapshots_emitted: usize,
    pub incremental_mismatch_steps: usize,
}

fn parse_plans(path: &Path, raw: &str) -> Result<Vec<StatefulPlan>> {
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    let val: serde_json::Value = serde_json::from_str(trimmed)
        .with_context(|| format!("failed to parse JSON in {}", path.display()))?;
    if val.is_array() {
        let plans: Vec<StatefulPlan> = serde_json::from_value(val)?;
        return Ok(plans);
    }
    if let Some(arr) = val.get("plans").filter(|v| v.is_array()) {
        let plans: Vec<StatefulPlan> = serde_json::from_value(arr.clone())?;
        return Ok(plans);
    }
    let single: StatefulPlan = serde_json::from_value(val)?;
    Ok(vec![single])
}

fn parse_set_value_obj(kind: Option<&str>, raw_val: &serde_json::Value) -> Result<ValueObj> {
    if let Some(k) = kind {
        let v = serde_json::json!({ "type": k, "value": raw_val });
        return Ok(serde_json::from_value::<ValueObj>(v)?);
    }
    if raw_val.is_null() {
        return Ok(ValueObj::Blank);
    }
    if raw_val.is_object() && raw_val.get("type").is_some() {
        return Ok(serde_json::from_value::<ValueObj>(raw_val.clone())?);
    }
    if let Some(b) = raw_val.as_bool() {
        return Ok(ValueObj::Boolean(b));
    }
    if let Some(n) = raw_val.as_f64() {
        return Ok(ValueObj::number(n));
    }
    if let Some(s) = raw_val.as_str() {
        if let Some(err) = canonical_error_code(s) {
            return Ok(ValueObj::Error {
                value: err.to_string(),
                detail: None,
            });
        }
        return Ok(ValueObj::String(s.to_string()));
    }
    bail!("unsupported set_value payload: {raw_val}")
}

fn init_workbook(plan: &StatefulPlan, workbook: Option<&Path>) -> Result<Workbook> {
    let mut wb = if let Some(resolved) = workbook {
        sheetcore::xlsx::load(resolved)
            .with_context(|| format!("failed to load plan workbook {}", resolved.display()))?
    } else if !plan.sheets.is_empty() {
        let mut wb = Workbook::new_blank();
        wb.sheets.clear();
        for sh_spec in &plan.sheets {
            wb.sheets.push(Sheet::new(&sh_spec.name));
        }
        wb
    } else {
        Workbook::new_blank()
    };

    apply_date_system(&mut wb, plan.date_system.as_deref())?;
    apply_defined_names(&mut wb, &plan.names)?;

    for sh_spec in &plan.sheets {
        let si = ensure_sheet(&mut wb, &sh_spec.name);
        for &r1 in &sh_spec.hidden_rows {
            if r1 == 0 || r1 > sheetcore::sync::MAX_ROWS {
                bail!("hidden_rows 1-based row out of range: {r1}");
            }
            wb.sheets[si].hidden_rows_user.insert(r1 - 1);
        }
        for &r1 in &sh_spec.filter_hidden_rows {
            if r1 == 0 || r1 > sheetcore::sync::MAX_ROWS {
                bail!("filter_hidden_rows 1-based row out of range: {r1}");
            }
            wb.sheets[si].hidden_rows.insert(r1 - 1);
        }
        for cell_setup in &sh_spec.cells {
            apply_cell_setup(&mut wb, &sh_spec.name, cell_setup)?;
        }
    }

    Ok(wb)
}

fn capture_snapshot_cells(
    wb: &Workbook,
    watch: &[StatefulWatchCell],
    watch_ranges: &[StatefulWatchRange],
    cycles: &HashSet<CellKey>,
) -> Result<BTreeMap<String, SnapshotCell>> {
    let mut out = BTreeMap::new();

    // 1. Watch ranges: emit all non-blank or formula cells inside each range.
    for wr in watch_ranges {
        let si = find_sheet_idx(wb, &wr.sheet)?;
        let sh = &wb.sheets[si];
        let (r1, c1, r2, c2) = parse_range(&wr.range)?;
        for (cref, cell) in sh.iter_rect((r1, c1, r2, c2)) {
            if cell.is_blank() && !sh.spilled.contains(&cref) {
                continue;
            }
            let is_circ = cycles.contains(&(si, cref.row, cref.col));
            let val = ValueObj::from_model_value(&cell.value, is_circ);
            out.insert(
                format_sheet_cell(&sh.name, cref.row, cref.col),
                SnapshotCell {
                    formula: cell.formula.as_deref().map(str::to_string),
                    result: val,
                    spilled: sh.spilled.contains(&cref),
                },
            );
        }
    }

    // 2. Explicit watched cells: always present (even if blank), and capture full array if spilled/is_array.
    for wc in watch {
        let si = find_sheet_idx(wb, &wc.sheet)?;
        let sh = &wb.sheets[si];
        let (row, col) = parse_a1(&wc.cell)?;
        let is_circ = cycles.contains(&(si, row, col));
        let cref = CellRef::new(row, col);
        let result = if wc.is_array
            || sh
                .spill_shapes
                .get(&cref)
                .is_some_and(|&(sr, sc)| sr > 1 || sc > 1)
        {
            let (val, _, _, _) = read_grid_result(sh, row, col, None, None, is_circ);
            val
        } else {
            ValueObj::from_model_value(&sh.value(row, col), is_circ)
        };
        out.insert(
            format_sheet_cell(&sh.name, row, col),
            SnapshotCell {
                formula: sh.formula_of(row, col).map(str::to_string),
                result,
                spilled: sh.spilled.contains(&cref),
            },
        );
    }

    Ok(out)
}

fn flush_dirty(
    wb: &mut Workbook,
    deps: &mut Deps,
    dirty_seeds: &mut Vec<CellKey>,
    need_deps_rebuild: &mut bool,
    need_full_recalc: &mut bool,
) {
    if *need_full_recalc {
        clear_all_formula_caches(wb);
        recalc_all_force(wb);
        *deps = Deps::build_after_recalc(wb);
        dirty_seeds.clear();
        *need_deps_rebuild = false;
        *need_full_recalc = false;
        return;
    }
    if *need_deps_rebuild {
        *deps = Deps::build(wb);
        *need_deps_rebuild = false;
    }
    if !dirty_seeds.is_empty() {
        dirty_seeds.sort_unstable();
        dirty_seeds.dedup();
        let _ = recalc_dirty(wb, deps, dirty_seeds);
        dirty_seeds.clear();
    }
}

fn apply_op(
    wb: &mut Workbook,
    deps: &mut Deps,
    dirty_seeds: &mut Vec<CellKey>,
    need_deps_rebuild: &mut bool,
    need_full_recalc: &mut bool,
    op: &StatefulOp,
) -> Result<()> {
    match op {
        StatefulOp::SetValue {
            sheet,
            cell,
            kind,
            value,
        } => {
            let si = find_sheet_idx(wb, sheet)?;
            let (row, col) = parse_a1(cell)?;
            let val_obj = parse_set_value_obj(kind.as_deref(), value)?;
            let model_val = val_obj.to_model_value()?;
            wb.sheets[si].set(
                row,
                col,
                Cell {
                    value: model_val,
                    formula: None,
                },
            );
            if !*need_deps_rebuild {
                deps.update_cell(wb, (si, row, col));
            }
            dirty_seeds.push((si, row, col));
        }
        StatefulOp::SetFormula {
            sheet,
            cell,
            formula,
            is_array,
            cse_range,
        } => {
            let si = find_sheet_idx(wb, sheet)?;
            let (row, col) = parse_a1(cell)?;
            let f_norm = normalize_formula(formula);
            if let Some(cse_str) = cse_range.as_deref() {
                let rect = parse_range(cse_str)?;
                let anchor = CellRef::new(row, col);
                wb.sheets[si].arrays.retain(|&(a, _)| a != anchor);
                wb.sheets[si].arrays.push((anchor, rect));
            }
            wb.sheets[si].set_with_dynamic_declaration(
                row,
                col,
                Cell {
                    value: Value::Empty,
                    formula: Some(f_norm.into()),
                },
                *is_array,
            );
            if !*need_deps_rebuild {
                deps.update_cell(wb, (si, row, col));
            }
            dirty_seeds.push((si, row, col));
        }
        StatefulOp::ClearRange { sheet, range } => {
            let si = find_sheet_idx(wb, sheet)?;
            let (r1, c1, r2, c2) = parse_range(range)?;
            let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
            if area <= 4096 {
                for r in r1..=r2 {
                    for c in c1..=c2 {
                        let _ = wb.sheets[si].remove(r, c);
                        if !*need_deps_rebuild {
                            deps.update_cell(wb, (si, r, c));
                        }
                        dirty_seeds.push((si, r, c));
                    }
                }
            } else {
                let _ = wb.sheets[si].clear_cells_rect(r1, c1, r2, c2);
                *need_full_recalc = true;
            }
        }
        StatefulOp::InsertRows { sheet, at, count }
        | StatefulOp::DeleteRows { sheet, at, count }
        | StatefulOp::InsertCols { sheet, at, count }
        | StatefulOp::DeleteCols { sheet, at, count } => {
            if *at == 0 {
                bail!("structural op 'at' must be 1-based (>= 1)");
            }
            if *count == 0 {
                return Ok(());
            }
            flush_dirty(wb, deps, dirty_seeds, need_deps_rebuild, need_full_recalc);
            let si = find_sheet_idx(wb, sheet)?;
            let at0 = *at - 1;
            let sop = match op {
                StatefulOp::InsertRows { .. } => Structural::InsertRows {
                    at: at0,
                    n: *count,
                },
                StatefulOp::DeleteRows { .. } => Structural::DeleteRows {
                    at: at0,
                    n: *count,
                },
                StatefulOp::InsertCols { .. } => Structural::InsertCols {
                    at: at0,
                    n: *count,
                },
                StatefulOp::DeleteCols { .. } => Structural::DeleteCols {
                    at: at0,
                    n: *count,
                },
                _ => unreachable!(),
            };
            sheetcore::structural::apply_structural_wb(wb, si, &sop);
            let cancel = AtomicBool::new(false);
            if let Some(new_deps) = deps.recalc_structural(wb, si, &sop, &cancel) {
                *deps = new_deps;
            } else {
                clear_all_formula_caches(wb);
                recalc_all_force(wb);
                *deps = Deps::build_after_recalc(wb);
            }
        }
        StatefulOp::SortRange {
            sheet,
            range,
            key_col,
            ascending,
            has_header,
        } => {
            flush_dirty(wb, deps, dirty_seeds, need_deps_rebuild, need_full_recalc);
            let si = find_sheet_idx(wb, sheet)?;
            let (r1, c1, r2, c2) = parse_range(range)?;
            let col = parse_col_spec(key_col)?;
            if col < c1 || col > c2 {
                bail!(
                    "sort_range key_col ({}) lies outside range {range}",
                    sheetcore::model::col_label(col)
                );
            }
            let sort_r1 = if *has_header {
                r1.saturating_add(1)
            } else {
                r1
            };
            if sort_r1 < r2 {
                sheetcore::sort_filter::sort_range(
                    &mut wb.sheets[si],
                    sort_r1,
                    c1,
                    r2,
                    c2,
                    col,
                    *ascending,
                )
                .map_err(|e| anyhow!("sort_range failed: {e}"))?;
                *deps = Deps::build(wb);
                for r in sort_r1..=r2 {
                    for c in c1..=c2 {
                        dirty_seeds.push((si, r, c));
                    }
                }
            }
        }
        StatefulOp::CopyPaste {
            src_sheet,
            src_range,
            dst_sheet,
            dst_cell,
            mode,
        } => {
            flush_dirty(wb, deps, dirty_seeds, need_deps_rebuild, need_full_recalc);
            let src_si = find_sheet_idx(wb, src_sheet)?;
            let dst_si = find_sheet_idx(wb, dst_sheet)?;
            let (sr1, sc1, sr2, sc2) = parse_range(src_range)?;
            let (dr0, dc0) = parse_a1(dst_cell)?;
            let src_name = wb.sheets[src_si].name.clone();

            let mut snap: Vec<(u32, u32, Cell, bool)> = Vec::new();
            for r in sr1..=sr2 {
                for c in sc1..=sc2 {
                    let sh = &wb.sheets[src_si];
                    let cell = sh.get(r, c).map(|x| x.into_owned()).unwrap_or_default();
                    let declared = sh.is_declared_dynamic_formula(r, c);
                    snap.push((r - sr1, c - sc1, cell, declared));
                }
            }

            let shift_r = i64::from(dr0) - i64::from(sr1);
            let shift_c = i64::from(dc0) - i64::from(sc1);
            let values_only = mode.eq_ignore_ascii_case("values");

            for (off_r, off_c, cell, declared) in snap {
                let nr = dr0 + off_r;
                let nc = dc0 + off_c;
                if values_only {
                    let new_cell = Cell {
                        value: cell.value.without_character_formatting(),
                        formula: None,
                    };
                    wb.sheets[dst_si].set(nr, nc, new_cell);
                } else if let Some(f) = cell.formula.as_deref() {
                    let translated = sheetcore::refs::translate(f, shift_r, shift_c, &src_name);
                    wb.sheets[dst_si].set_with_dynamic_declaration(
                        nr,
                        nc,
                        Cell {
                            value: Value::Empty,
                            formula: Some(translated.into()),
                        },
                        declared,
                    );
                } else {
                    let new_cell = Cell {
                        value: cell.value.without_character_formatting(),
                        formula: None,
                    };
                    wb.sheets[dst_si].set(nr, nc, new_cell);
                }
                if !*need_deps_rebuild {
                    deps.update_cell(wb, (dst_si, nr, nc));
                }
                dirty_seeds.push((dst_si, nr, nc));
            }
        }
        StatefulOp::SetRowHidden {
            sheet,
            rows,
            row,
            hidden,
            kind,
        } => {
            let si = find_sheet_idx(wb, sheet)?;
            let is_filter = kind
                .as_deref()
                .is_some_and(|k| k.eq_ignore_ascii_case("filter"));
            let mut all_rows = rows.clone();
            if let Some(single) = *row {
                all_rows.push(single);
            }
            for r1 in all_rows {
                if r1 == 0 || r1 > sheetcore::sync::MAX_ROWS {
                    bail!("set_row_hidden 1-based row out of range: {r1}");
                }
                let r0 = r1 - 1;
                let target = if is_filter {
                    &mut wb.sheets[si].hidden_rows
                } else {
                    &mut wb.sheets[si].hidden_rows_user
                };
                if *hidden {
                    target.insert(r0);
                } else {
                    target.remove(&r0);
                }
            }
            if *need_deps_rebuild {
                *need_full_recalc = true;
            } else if let Some(vis_seeds) = deps.visibility_seeds(si) {
                dirty_seeds.extend(vis_seeds);
            } else {
                *need_full_recalc = true;
            }
        }
    }
    Ok(())
}

fn verify_step_against_cold_full(wb: &Workbook, deps: &Deps) -> (bool, Vec<crate::schema::IncrementalDiff>, HashSet<CellKey>) {
    let volatile_map = collect_volatile_map(wb, deps);
    let mut cold_wb = wb.clone();
    clear_all_formula_caches(&mut cold_wb);
    let _ = take_cycle_cells();
    recalc_all_force(&mut cold_wb);
    let cold_cycles = take_cycle_cells();

    let mut skip_cells: HashSet<CellKey> = volatile_map.keys().copied().collect();
    skip_cells.extend(cold_cycles.iter().copied());

    let diffs = diff_workbooks_exact(wb, &cold_wb, &skip_cells, 50);
    (diffs.is_empty(), diffs, cold_cycles)
}

pub fn run_stateful_diff(opts: StatefulOpts) -> Result<StatefulSummary> {
    // The plan is parsed before we know all inputs. Bind the actual bytes
    // parsed here, then compare them once the common input guard is in place.
    use sha2::{Digest, Sha256};
    let raw = std::fs::read_to_string(&opts.plan)
        .with_context(|| format!("failed to read stateful plan {}", opts.plan.display()))?;
    let plan_digest = Sha256::digest(raw.as_bytes()).into();
    let plans = parse_plans(&opts.plan, &raw)?;
    drop(raw);
    let plan_dir = opts
        .plan
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    // Preserve the CLI's working-directory first, plan-relative fallback. Bind every
    // reference before opening any output, including workbooks in later plans.
    let mut workbooks = Vec::with_capacity(plans.len());
    for plan in &plans {
        let path = match plan.workbook.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(name) if Path::new(name).try_exists()? => Some(PathBuf::from(name)),
            Some(name) => Some(plan_dir.join(name)),
            None => None,
        };
        workbooks.push(path);
    }
    let inputs = std::iter::once(opts.plan.as_path()).chain(workbooks.iter().filter_map(Option::as_deref));
    crate::output_paths::write_outputs_with_jsonl(
        inputs,
        &[&opts.output],
        |staged| {
            crate::output_paths::verify_version(&opts.plan, Some(plan_digest), "输入计划")?;
            execute_plans(&opts, &plans, &workbooks, &staged[0])
        },
        |summary| [summary.snapshots_emitted],
    )
}

fn execute_plans(
    opts: &StatefulOpts,
    plans: &[StatefulPlan],
    workbooks: &[Option<PathBuf>],
    output: &Path,
) -> Result<StatefulSummary> {
    let mut writer = BufWriter::new(
        File::create(output)
            .with_context(|| format!("failed to create {}", opts.output.display()))?,
    );

    let mut snapshots_emitted = 0usize;
    let mut incremental_mismatch_steps = 0usize;

    for (plan, workbook) in plans.iter().zip(workbooks) {
        let mut wb = init_workbook(plan, workbook.as_deref())?;
        clear_all_formula_caches(&mut wb);
        let _ = take_cycle_cells();
        recalc_all_force(&mut wb);
        let init_cycles = take_cycle_cells();
        let mut deps = Deps::build_after_recalc(&wb);

        let has_explicit_step0 = plan
            .steps
            .first()
            .is_some_and(|s| s.step == 0 && s.ops.is_empty());

        if !has_explicit_step0 {
            let cells = capture_snapshot_cells(&wb, &plan.watch, &plan.watch_ranges, &init_cycles)?;
            let snap = SnapshotRecord {
                plan_id: plan.plan_id.clone(),
                engine: ENGINE_NAME.to_string(),
                engine_version: ENGINE_VERSION.to_string(),
                step: 0,
                name: "initial".to_string(),
                incremental_matches_full: true,
                incremental_diffs: Vec::new(),
                cells,
            };
            serde_json::to_writer(&mut writer, &snap)?;
            writer.write_all(b"\n")?;
            snapshots_emitted += 1;
        }

        for step in &plan.steps {
            let mut dirty_seeds: Vec<CellKey> = Vec::new();
            let mut need_deps_rebuild = false;
            let mut need_full_recalc = false;

            for op in &step.ops {
                apply_op(
                    &mut wb,
                    &mut deps,
                    &mut dirty_seeds,
                    &mut need_deps_rebuild,
                    &mut need_full_recalc,
                    op,
                )
                .with_context(|| {
                    format!(
                        "plan '{}' step {} ('{}') failed",
                        plan.plan_id, step.step, step.name
                    )
                })?;
            }
            flush_dirty(
                &mut wb,
                &mut deps,
                &mut dirty_seeds,
                &mut need_deps_rebuild,
                &mut need_full_recalc,
            );

            let (inc_ok, inc_diffs, cycles) = verify_step_against_cold_full(&wb, &deps);
            if !inc_ok {
                incremental_mismatch_steps += 1;
            }

            let active_watch = step.watch.as_deref().unwrap_or(&plan.watch);
            let active_ranges = step.watch_ranges.as_deref().unwrap_or(&plan.watch_ranges);
            let cells = capture_snapshot_cells(&wb, active_watch, active_ranges, &cycles)?;

            let snap = SnapshotRecord {
                plan_id: plan.plan_id.clone(),
                engine: ENGINE_NAME.to_string(),
                engine_version: ENGINE_VERSION.to_string(),
                step: step.step,
                name: step.name.clone(),
                incremental_matches_full: inc_ok,
                incremental_diffs: inc_diffs,
                cells,
            };
            serde_json::to_writer(&mut writer, &snap)?;
            writer.write_all(b"\n")?;
            snapshots_emitted += 1;
        }
    }

    writer.flush()?;

    Ok(StatefulSummary {
        engine: ENGINE_NAME.to_string(),
        engine_version: ENGINE_VERSION.to_string(),
        plan_path: opts.plan.display().to_string(),
        output_path: opts.output.display().to_string(),
        plans_executed: plans.len(),
        snapshots_emitted,
        incremental_mismatch_steps,
    })
}
