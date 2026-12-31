use crate::formula_meta::{
    apply_cell_setup, apply_date_system, apply_defined_names, clear_all_formula_caches,
    collect_volatile_map, diff_workbooks_exact, ensure_sheet, find_sheet_idx, read_grid_result,
};
use crate::schema::{
    ENGINE_NAME, ENGINE_VERSION, RowHiddenKind, SnapshotCell, SnapshotRecord, StatefulOp,
    StatefulPlan, StatefulWatchCell, StatefulWatchRange, ValueObj, canonical_error_code,
    format_sheet_cell, normalize_formula, parse_a1, parse_col_spec, parse_range,
    parse_row_hidden_kind,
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
            count,
            hidden,
            kind,
        } => {
            let si = find_sheet_idx(wb, sheet)?;
            let hide_kind = parse_row_hidden_kind(kind.as_deref())?;
            let mut all_rows = rows.clone();
            if let Some(single) = *row {
                let cnt = count.unwrap_or(1);
                for offset in 0..cnt {
                    all_rows.push(single.saturating_add(offset));
                }
            }
            for r1 in all_rows {
                if r1 == 0 || r1 > sheetcore::sync::MAX_ROWS {
                    bail!("set_row_hidden 1-based row out of range: {r1}");
                }
                let r0 = r1 - 1;
                let target = match hide_kind {
                    RowHiddenKind::Filter => &mut wb.sheets[si].hidden_rows,
                    RowHiddenKind::User => &mut wb.sheets[si].hidden_rows_user,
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

fn normalize_abs_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve a stateful plan's optional `workbook` path identically to `stateful_oracle.ps1`:
/// 1. Absolute path -> must exist as a file.
/// 2. Relative path -> plan file parent directory first, then working directory fallback.
/// 3. Missing specified path -> fail loudly instead of silently opening a blank workbook.
pub fn resolve_plan_workbook_path_with_cwd(
    plan_path: &Path,
    workbook_spec: Option<&str>,
    cwd_override: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let Some(raw_spec) = workbook_spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let raw = Path::new(raw_spec);
    if raw.is_absolute() {
        let norm = normalize_abs_path(raw);
        if norm.try_exists()? && norm.is_file() {
            return Ok(Some(norm));
        }
        bail!(
            "stateful plan workbook not found: '{}' (checked absolute path: '{}')",
            raw_spec,
            norm.display()
        );
    }

    let cwd = match cwd_override {
        Some(c) => normalize_abs_path(&std::path::absolute(c)?),
        None => normalize_abs_path(&std::env::current_dir()?),
    };
    let plan_abs = if plan_path.is_absolute() {
        normalize_abs_path(plan_path)
    } else {
        normalize_abs_path(&cwd.join(plan_path))
    };
    let plan_dir = plan_abs
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(cwd.as_path());

    let plan_candidate = normalize_abs_path(&plan_dir.join(raw));
    if plan_candidate.try_exists()? && plan_candidate.is_file() {
        return Ok(Some(plan_candidate));
    }

    let cwd_candidate = normalize_abs_path(&cwd.join(raw));
    if cwd_candidate.try_exists()? && cwd_candidate.is_file() {
        return Ok(Some(cwd_candidate));
    }

    bail!(
        "stateful plan workbook not found: '{}' (searched plan directory '{}' and working directory '{}')",
        raw_spec,
        plan_candidate.display(),
        cwd_candidate.display()
    )
}

pub fn resolve_plan_workbook_path(
    plan_path: &Path,
    workbook_spec: Option<&str>,
) -> Result<Option<PathBuf>> {
    resolve_plan_workbook_path_with_cwd(plan_path, workbook_spec, None)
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

    // Resolve every specified workbook with plan-directory-first priority and CWD fallback;
    // fail loudly if any specified workbook path does not exist.
    let mut workbooks = Vec::with_capacity(plans.len());
    for plan in &plans {
        let path = resolve_plan_workbook_path(&opts.plan, plan.workbook.as_deref())?;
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

#[cfg(test)]
mod m5p3d1_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use tempfile::TempDir;

    fn read_snapshots(path: &Path) -> Vec<SnapshotRecord> {
        let f = File::open(path).expect("open snapshots jsonl");
        BufReader::new(f)
            .lines()
            .map(|l| l.expect("read line"))
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<SnapshotRecord>(&l).expect("parse SnapshotRecord"))
            .collect()
    }

    fn save_single_value_workbook(path: &Path, val: f64) {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".to_string();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(val),
                formula: None,
            },
        );
        sheetcore::xlsx::save(path, &wb).expect("save xlsx");
    }

    #[test]
    fn m5p3d1_32_sort_range_omitted_and_null_ascending_defaults_to_ascending() {
        let dir = TempDir::new().expect("tempdir");
        let plan_path = dir.path().join("sort_default.json");
        let snap_path = dir.path().join("sort_default.jsonl");

        let plan_json = r#"{
          "plan_id": "SF-SORT-DEFAULT",
          "sheets": [
            {
              "name": "S1",
              "cells": [
                {"cell": "A1", "type": "string", "value": "Val"},
                {"cell": "A2", "type": "number", "value": 300},
                {"cell": "A3", "type": "number", "value": 100},
                {"cell": "A4", "type": "number", "value": 200}
              ]
            }
          ],
          "watch_ranges": [{"sheet": "S1", "range": "A1:A4"}],
          "steps": [
            {
              "step": 1,
              "name": "sort_omitted_ascending",
              "ops": [
                {"op": "sort_range", "sheet": "S1", "range": "A1:A4", "key_col": "A", "has_header": true}
              ]
            },
            {
              "step": 2,
              "name": "sort_explicit_desc",
              "ops": [
                {"op": "sort_range", "sheet": "S1", "range": "A1:A4", "key_col": "A", "ascending": false, "has_header": true}
              ]
            },
            {
              "step": 3,
              "name": "sort_null_ascending",
              "ops": [
                {"op": "sort_range", "sheet": "S1", "range": "A1:A4", "key_col": "A", "ascending": null, "has_header": true}
              ]
            }
          ]
        }"#;
        std::fs::write(&plan_path, plan_json).expect("write plan");

        let summary = run_stateful_diff(StatefulOpts {
            plan: plan_path,
            output: snap_path.clone(),
        })
        .expect("run_stateful_diff");
        assert_eq!(summary.incremental_mismatch_steps, 0);

        let snaps = read_snapshots(&snap_path);
        assert_eq!(snaps.len(), 4);
        // Step 1 (omitted ascending -> ascending: 100, 200, 300)
        assert_eq!(snaps[1].cells["S1!A2"].result, ValueObj::Number(100.0));
        assert_eq!(snaps[1].cells["S1!A3"].result, ValueObj::Number(200.0));
        assert_eq!(snaps[1].cells["S1!A4"].result, ValueObj::Number(300.0));
        // Step 2 (explicit descending: 300, 200, 100)
        assert_eq!(snaps[2].cells["S1!A2"].result, ValueObj::Number(300.0));
        assert_eq!(snaps[2].cells["S1!A3"].result, ValueObj::Number(200.0));
        assert_eq!(snaps[2].cells["S1!A4"].result, ValueObj::Number(100.0));
        // Step 3 (null ascending -> ascending: 100, 200, 300)
        assert_eq!(snaps[3].cells["S1!A2"].result, ValueObj::Number(100.0));
        assert_eq!(snaps[3].cells["S1!A3"].result, ValueObj::Number(200.0));
        assert_eq!(snaps[3].cells["S1!A4"].result, ValueObj::Number(300.0));
    }

    #[test]
    fn m5p3d1_32_filter_hidden_vs_user_hidden_subtotal_parity() {
        let dir = TempDir::new().expect("tempdir");
        let plan_path = dir.path().join("hide_kind.json");
        let snap_path = dir.path().join("hide_kind.jsonl");

        let plan_json = r#"{
          "plan_id": "SF-HIDE-KIND",
          "sheets": [
            {
              "name": "Vis",
              "cells": [
                {"cell": "A1", "type": "string", "value": "Item"},
                {"cell": "B1", "type": "string", "value": "Val"},
                {"cell": "A2", "type": "string", "value": "R1"},
                {"cell": "B2", "type": "number", "value": 100},
                {"cell": "A3", "type": "string", "value": "R2"},
                {"cell": "B3", "type": "number", "value": 200},
                {"cell": "A4", "type": "string", "value": "R3"},
                {"cell": "B4", "type": "number", "value": 300},
                {"cell": "D2", "formula": "=SUBTOTAL(9,B2:B4)"},
                {"cell": "D3", "formula": "=SUBTOTAL(109,B2:B4)"}
              ]
            }
          ],
          "watch": [
            {"sheet": "Vis", "cell": "D2"},
            {"sheet": "Vis", "cell": "D3"}
          ],
          "steps": [
            {
              "step": 1,
              "name": "manual_hide_row_3",
              "ops": [
                {"op": "set_row_hidden", "sheet": "Vis", "rows": [3], "hidden": true, "kind": "user"}
              ]
            },
            {
              "step": 2,
              "name": "filter_hide_row_4",
              "ops": [
                {"op": "set_row_hidden", "sheet": "Vis", "rows": [4], "hidden": true, "kind": "filter"}
              ]
            },
            {
              "step": 3,
              "name": "unhide_filter_row_4",
              "ops": [
                {"op": "set_row_hidden", "sheet": "Vis", "rows": [4], "hidden": false, "kind": "filter"}
              ]
            }
          ]
        }"#;
        std::fs::write(&plan_path, plan_json).expect("write plan");

        let summary = run_stateful_diff(StatefulOpts {
            plan: plan_path,
            output: snap_path.clone(),
        })
        .expect("run_stateful_diff");
        assert_eq!(summary.incremental_mismatch_steps, 0);

        let snaps = read_snapshots(&snap_path);
        assert_eq!(snaps.len(), 4);
        // Step 0: nothing hidden -> both 600
        assert_eq!(snaps[0].cells["Vis!D2"].result, ValueObj::Number(600.0));
        assert_eq!(snaps[0].cells["Vis!D3"].result, ValueObj::Number(600.0));
        // Step 1: manual hide row 3 (200) -> SUBTOTAL(9)=600, SUBTOTAL(109)=400
        assert_eq!(snaps[1].cells["Vis!D2"].result, ValueObj::Number(600.0));
        assert_eq!(snaps[1].cells["Vis!D3"].result, ValueObj::Number(400.0));
        // Step 2: filter hide row 4 (300) -> SUBTOTAL(9)=300 (skips row 4 only), SUBTOTAL(109)=100 (skips rows 3 & 4)
        assert_eq!(snaps[2].cells["Vis!D2"].result, ValueObj::Number(300.0));
        assert_eq!(snaps[2].cells["Vis!D3"].result, ValueObj::Number(100.0));
        // Step 3: unhide filter row 4 -> SUBTOTAL(9)=600, SUBTOTAL(109)=400 (manual row 3 stays hidden)
        assert_eq!(snaps[3].cells["Vis!D2"].result, ValueObj::Number(600.0));
        assert_eq!(snaps[3].cells["Vis!D3"].result, ValueObj::Number(400.0));

        // Unknown hide kind must fail explicitly
        assert!(parse_row_hidden_kind(Some("bogus")).is_err());
    }

    #[test]
    fn m5p3d1_32_per_step_watch_ranges_and_watches_override() {
        let dir = TempDir::new().expect("tempdir");
        let plan_path = dir.path().join("per_step_observe.json");
        let snap_path = dir.path().join("per_step_observe.jsonl");

        let plan_json = r#"{
          "plan_id": "SF-STEP-OBSERVE",
          "sheets": [
            {
              "name": "S1",
              "cells": [
                {"cell": "A1", "type": "number", "value": 11},
                {"cell": "B1", "type": "number", "value": 22}
              ]
            }
          ],
          "watches": [{"sheet": "S1", "range": "A1:A1"}],
          "steps": [
            {
              "step": 1,
              "name": "observe_b1_only",
              "watches": [{"sheet": "S1", "range": "B1:B1"}],
              "ops": [
                {"op": "set_value", "sheet": "S1", "cell": "B1", "value": {"type": "number", "value": 25}}
              ]
            },
            {
              "step": 2,
              "name": "observe_both",
              "watch_ranges": [{"sheet": "S1", "range": "A1:B1"}],
              "ops": []
            }
          ]
        }"#;
        std::fs::write(&plan_path, plan_json).expect("write plan");

        let summary = run_stateful_diff(StatefulOpts {
            plan: plan_path,
            output: snap_path.clone(),
        })
        .expect("run_stateful_diff");
        assert_eq!(summary.incremental_mismatch_steps, 0);

        let snaps = read_snapshots(&snap_path);
        assert_eq!(snaps.len(), 3);
        // Step 0: inherits plan watches -> A1 only
        assert!(snaps[0].cells.contains_key("S1!A1"));
        assert!(!snaps[0].cells.contains_key("S1!B1"));
        // Step 1: overridden via `watches` -> B1 only
        assert!(!snaps[1].cells.contains_key("S1!A1"));
        assert_eq!(snaps[1].cells["S1!B1"].result, ValueObj::Number(25.0));
        // Step 2: overridden via `watch_ranges` -> both A1 and B1
        assert_eq!(snaps[2].cells["S1!A1"].result, ValueObj::Number(11.0));
        assert_eq!(snaps[2].cells["S1!B1"].result, ValueObj::Number(25.0));
    }

    #[test]
    fn m5p3d1_1690_relative_workbook_prefers_plan_dir_over_cwd_and_fails_on_missing() {
        let dir = TempDir::new().expect("tempdir");
        let plan_dir = dir.path().join("plans");
        let cwd_dir = dir.path().join("cwd");
        std::fs::create_dir_all(&plan_dir).expect("mkdir plan_dir");
        std::fs::create_dir_all(&cwd_dir).expect("mkdir cwd_dir");

        let plan_wb = plan_dir.join("book.xlsx");
        let cwd_wb = cwd_dir.join("book.xlsx");
        let cwd_only = cwd_dir.join("cwd_only.xlsx");
        save_single_value_workbook(&plan_wb, 111.0);
        save_single_value_workbook(&cwd_wb, 222.0);
        save_single_value_workbook(&cwd_only, 333.0);

        let plan_path = plan_dir.join("plan.json");
        std::fs::write(&plan_path, "{}").expect("placeholder plan");

        // 1. Plan directory wins over CWD when both contain `book.xlsx`.
        let resolved_plan =
            resolve_plan_workbook_path_with_cwd(&plan_path, Some("book.xlsx"), Some(&cwd_dir))
                .expect("resolve plan-dir workbook")
                .expect("some path");
        assert_eq!(resolved_plan, normalize_abs_path(&plan_wb));

        // 2. CWD fallback works when file is not in plan directory.
        let resolved_cwd =
            resolve_plan_workbook_path_with_cwd(&plan_path, Some("cwd_only.xlsx"), Some(&cwd_dir))
                .expect("resolve cwd fallback workbook")
                .expect("some path");
        assert_eq!(resolved_cwd, normalize_abs_path(&cwd_only));

        // 3. Missing relative workbook fails loudly instead of opening a blank workbook.
        let err = resolve_plan_workbook_path_with_cwd(
            &plan_path,
            Some("missing_book.xlsx"),
            Some(&cwd_dir),
        )
        .expect_err("missing workbook must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("missing_book.xlsx"), "error should name workbook: {msg}");
        assert!(msg.contains("plan directory"), "error should mention plan dir: {msg}");

        // 4. End-to-end run_stateful_diff loads plan-dir book (111.0) and rejects missing book.
        let ok_plan = r#"{
          "plan_id": "SF-REL-OK",
          "workbook": "book.xlsx",
          "watch": [{"sheet": "Data", "cell": "A1"}],
          "steps": []
        }"#;
        std::fs::write(&plan_path, ok_plan).expect("write ok plan");
        let snap_path = dir.path().join("rel_ok.jsonl");
        run_stateful_diff(StatefulOpts {
            plan: plan_path.clone(),
            output: snap_path.clone(),
        })
        .expect("run_stateful_diff with plan-relative workbook");
        let snaps = read_snapshots(&snap_path);
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].cells["Data!A1"].result, ValueObj::Number(111.0));

        let bad_plan_path = plan_dir.join("bad_plan.json");
        let bad_plan = r#"{
          "plan_id": "SF-REL-MISSING",
          "workbook": "does_not_exist.xlsx",
          "watch": [{"sheet": "Data", "cell": "A1"}],
          "steps": []
        }"#;
        std::fs::write(&bad_plan_path, bad_plan).expect("write bad plan");
        let bad_out = dir.path().join("rel_bad.jsonl");
        let err = run_stateful_diff(StatefulOpts {
            plan: bad_plan_path,
            output: bad_out.clone(),
        })
        .expect_err("missing workbook plan must fail loudly");
        assert!(format!("{err:#}").contains("does_not_exist.xlsx"));
        assert!(!bad_out.exists());
    }
}
