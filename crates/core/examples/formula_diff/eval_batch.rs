use crate::formula_meta::{
    analyze_formula, apply_cell_setup, apply_date_system, apply_defined_names, apply_hidden_rows,
    clear_all_formula_caches, ensure_sheet, read_grid_result,
};
use crate::schema::{
    ActualMeta, ActualRecord, CaseRecord, ENGINE_NAME, ENGINE_VERSION, format_sheet_cell,
    normalize_formula, parse_a1, parse_range,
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

fn contains_relative_r1c1(lit: &str) -> bool {
    let bytes = lit.as_bytes();
    let len = bytes.len();
    for i in 0..len {
        let b = bytes[i].to_ascii_uppercase();
        if (b == b'R' || b == b'C') && bytes.get(i + 1) == Some(&b'[') {
            return true;
        }
        if b == b'R' && bytes.get(i + 1).map(|c| c.to_ascii_uppercase()) == Some(b'C') {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let next_ok = bytes
                .get(i + 2)
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            if prev_ok && next_ok {
                return true;
            }
        }
    }
    false
}

fn strip_fn_prefixes_ascii(raw: &str) -> String {
    let mut upper = raw.to_ascii_uppercase();
    loop {
        if let Some(rest) = upper.strip_prefix("_XLFN.") {
            upper = rest.to_string();
        } else if let Some(rest) = upper.strip_prefix("_XLWS.") {
            upper = rest.to_string();
        } else {
            break;
        }
    }
    upper
}

fn skip_a1_coord(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    if bytes.get(i) == Some(&b'$') {
        i += 1;
    }
    let col_start = i;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    let col_len = i - col_start;
    if col_len == 0 || col_len > 3 {
        return None;
    }
    if bytes.get(i) == Some(&b'$') {
        i += 1;
    }
    let row_start = i;
    if !bytes.get(i).is_some_and(|b| matches!(b, b'1'..=b'9')) {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let row_str = std::str::from_utf8(&bytes[row_start..i]).ok()?;
    let row_num: u32 = row_str.parse().ok()?;
    if row_num == 0 || row_num > sheetcore::sync::MAX_ROWS {
        return None;
    }
    let col_upper = std::str::from_utf8(&bytes[col_start..col_start + col_len])
        .ok()?
        .to_ascii_uppercase();
    if col_len == 3 && col_upper.as_str() > "XFD" {
        return None;
    }
    Some(i)
}

/// Detect whether evaluating `formula` at a different sheet/row/col coordinate can change
/// its result (implicit intersection `@`/`SINGLE()`, 0-arg `ROW()`/`COLUMN()`/`SHEET()`,
/// 1-arg `CELL(...)`, active-sheet or relative-R1C1 `INDIRECT(...)`, or unqualified A1 cell refs).
pub fn is_position_sensitive_formula(formula: &str) -> bool {
    let bytes = formula.as_bytes();
    let mut stripped = String::with_capacity(formula.len());
    let mut dquote_lits: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                let mut lit = String::new();
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            lit.push('"');
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    let ch = formula[i..].chars().next().unwrap();
                    lit.push(ch);
                    i += ch.len_utf8();
                }
                dquote_lits.push(lit);
                stripped.push_str("\"\"");
            }
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    let ch = formula[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                }
                stripped.push_str("''");
            }
            _ => {
                let ch = formula[i..].chars().next().unwrap();
                stripped.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    if stripped.contains('@') {
        return true;
    }

    let sb = stripped.as_bytes();
    let mut pos = 0usize;
    while pos < sb.len() {
        let b = sb[pos];
        if b == b'!' {
            // Skip qualified cell or range immediately following `!` so `$D$6` in `Data!$D$2:$D$6`
            // is not misclassified as an unqualified active-sheet reference.
            if let Some(after_first) = skip_a1_coord(sb, pos + 1) {
                pos = if sb.get(after_first) == Some(&b':') {
                    skip_a1_coord(sb, after_first + 1).unwrap_or(after_first)
                } else {
                    after_first
                };
                continue;
            }
            pos += 1;
            continue;
        }

        if b.is_ascii_alphabetic() || b == b'_' {
            let prev_ok = pos == 0
                || !(sb[pos - 1].is_ascii_alphanumeric()
                    || matches!(sb[pos - 1], b'_' | b'.' | b'!' | b'$'));
            let start = pos;
            pos += 1;
            while pos < sb.len()
                && (sb[pos].is_ascii_alphanumeric() || matches!(sb[pos], b'_' | b'.'))
            {
                pos += 1;
            }
            let ident = &stripped[start..pos];
            let mut k = pos;
            while k < sb.len() && sb[k].is_ascii_whitespace() {
                k += 1;
            }
            if prev_ok && sb.get(k) == Some(&b'(') {
                let upper_fn = strip_fn_prefixes_ascii(ident);
                if upper_fn == "SINGLE" {
                    return true;
                }
                if matches!(upper_fn.as_str(), "ROW" | "COLUMN" | "SHEET") {
                    let mut m = k + 1;
                    while m < sb.len() && sb[m].is_ascii_whitespace() {
                        m += 1;
                    }
                    if sb.get(m) == Some(&b')') {
                        return true;
                    }
                }
                if upper_fn == "CELL" {
                    let mut depth = 1usize;
                    let mut m = k + 1;
                    let mut has_comma = false;
                    while m < sb.len() && depth > 0 {
                        match sb[m] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            b',' if depth == 1 => has_comma = true,
                            _ => {}
                        }
                        m += 1;
                    }
                    if !has_comma {
                        return true;
                    }
                }
                if upper_fn == "INDIRECT" {
                    if dquote_lits.is_empty()
                        || dquote_lits
                            .iter()
                            .any(|lit| !lit.contains('!') || contains_relative_r1c1(lit))
                    {
                        return true;
                    }
                }
                continue;
            }
            // Check if this bare identifier (possibly preceded by `$`) is an unqualified A1 ref.
            let ref_start = if start > 0 && sb[start - 1] == b'$' {
                start - 1
            } else {
                start
            };
            let ref_prev_ok = ref_start == 0
                || !(sb[ref_start - 1].is_ascii_alphanumeric()
                    || matches!(sb[ref_start - 1], b'_' | b'.' | b'!' | b'$'));
            if let Some(end_ref) = skip_a1_coord(sb, ref_start)
                && ref_prev_ok
            {
                let next_ok = sb.get(end_ref).is_none_or(|c| {
                    !(c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'!' | b'('))
                });
                if next_ok {
                    return true;
                }
            }
            continue;
        }
        pos += 1;
    }
    false
}

/// Resolve the exact pinned `(sheet, row, col)` evaluation coordinate for `case` and whether
/// exact-coordinate isolated evaluation is required (independent of batch position/size).
pub fn resolve_case_coordinate(
    wb: &Workbook,
    case: &CaseRecord,
    formula_norm: &str,
) -> Result<(String, u32, u32, bool)> {
    let target_sheet_name = resolve_default_sheet_name(wb, case.sheet.as_deref());
    let cell_str = case.cell.as_deref().unwrap_or("A1");
    let (row, col) = parse_a1(cell_str)?;
    let is_non_default_coord = case
        .sheet
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty() && !s.trim().eq_ignore_ascii_case("Eval"))
        || row != 0
        || col != 0;
    let requires_exact = case.isolated
        || case.position_sensitive
        || !case.setup.is_empty()
        || !case.hidden_rows.is_empty()
        || !case.names.is_empty()
        || case.date_system.is_some()
        || case.cse_range.is_some()
        || is_non_default_coord
        || is_position_sensitive_formula(formula_norm);
    Ok((target_sheet_name, row, col, requires_exact))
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

        let (target_sheet_name, row, col, requires_exact) =
            resolve_case_coordinate(&wb, case, &formula_norm)?;
        let sheet_existed = wb
            .sheets
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(&target_sheet_name));
        let target_si = ensure_sheet(&mut wb, &target_sheet_name);

        let can_use_fast_dirty = !requires_exact
            && base_deps.is_some()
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
        let eval_coord = Some(format_sheet_cell(&sh.name, row, col));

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
            eval_coord,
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
            eval_coord: None,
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
                eval_coord: None,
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

#[cfg(test)]
mod m5p3d1_tests {
    use super::*;
    use crate::schema::ValueObj;
    use sheetcore::model::Sheet;
    use std::collections::HashMap;
    use tempfile::TempDir;

    fn read_actual_records(path: &Path) -> HashMap<String, ActualRecord> {
        let f = File::open(path).expect("open actual jsonl");
        BufReader::new(f)
            .lines()
            .map(|l| l.expect("read line"))
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let rec: ActualRecord = serde_json::from_str(&l).expect("parse ActualRecord");
                (rec.id.clone(), rec)
            })
            .collect()
    }

    #[test]
    fn m5p3d1_22_detects_position_sensitive_formulas_and_ignores_string_literals() {
        for expr in [
            "=@Data!$D$2:$D$6",
            "=1+@Data!$D$2:$D$6",
            "=SINGLE(Data!$D$2:$D$6)",
            "=_xlfn.SINGLE(Data!$D$2:$D$6)",
            "=ROW()",
            "=COLUMN()",
            "=SHEET()",
            r#"=CELL("row")"#,
            r#"=INDIRECT("R2C4",FALSE)"#,
            r#"=INDIRECT("Data!R[1]C",FALSE)"#,
            "=A1+1",
            "=SUM(A1:A3)",
        ] {
            assert!(
                is_position_sensitive_formula(expr),
                "expected position-sensitive: {expr}"
            );
        }

        for expr in [
            r#"=TEXT(0,"@")"#,
            r#"=TEXT("abc","@")"#,
            "=SUM(Data!$D$2:$D$6)",
            "=ROW(Data!$D$2:$D$6)",
            r#"=INDIRECT("Data!D2")"#,
            r#"=CELL("address",Data!$B$8)"#,
            "=LOG10(100)",
            "=SUM('My Sheet'!$A$1:$B$2)",
        ] {
            assert!(
                !is_position_sensitive_formula(expr),
                "expected NOT position-sensitive: {expr}"
            );
        }
    }

    #[test]
    fn m5p3d1_22_pinned_coordinate_evaluation_invariant_to_batch_order_and_size() {
        let dir = TempDir::new().expect("tempdir");
        let fixture_path = dir.path().join("fixture.xlsx");

        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".to_string();
        for (i, v) in [10.0, 20.0, 30.0, 40.0, 50.0].into_iter().enumerate() {
            // D2:D6 -> rows 1..=5, col 3
            wb.sheets[0].set(
                (i + 1) as u32,
                3,
                Cell {
                    value: Value::Number(v),
                    formula: None,
                },
            );
        }
        wb.sheets.push(Sheet::new("Eval"));
        sheetcore::xlsx::save(&fixture_path, &wb).expect("save fixture");

        let c_sum = r#"{"id":"C_SUM","formula":"=SUM(Data!$D$2:$D$6)","sheet":"Eval","cell":"A1","isolated":false}"#;
        let c_at_a1 = r#"{"id":"C_AT_A1","formula":"=@Data!$D$2:$D$6","sheet":"Eval","cell":"A1","isolated":false}"#;
        let c_at_a2 = r#"{"id":"C_AT_A2","formula":"=@Data!$D$2:$D$6","sheet":"Eval","cell":"A2","isolated":false}"#;
        let c_row_c7 = r#"{"id":"C_ROW_C7","formula":"=ROW()","sheet":"Eval","cell":"C7","isolated":false}"#;

        let run_case_set = |tag: &str, lines: &[&str]| -> HashMap<String, ActualRecord> {
            let cases_path = dir.path().join(format!("cases_{tag}.jsonl"));
            let out_path = dir.path().join(format!("actual_{tag}.jsonl"));
            std::fs::write(&cases_path, lines.join("\n") + "\n").expect("write cases");
            let meta = run_eval_batch(EvalBatchOpts {
                cases: cases_path,
                fixture: Some(fixture_path.clone()),
                output: out_path.clone(),
            })
            .expect("run_eval_batch");
            assert_eq!(meta.error_cases, 0);
            read_actual_records(&out_path)
        };

        let fwd = run_case_set("fwd", &[c_sum, c_at_a1, c_at_a2, c_row_c7]);
        let rev = run_case_set("rev", &[c_row_c7, c_at_a2, c_at_a1, c_sum]);
        let single_a1 = run_case_set("s1", &[c_at_a1]);
        let single_a2 = run_case_set("s2", &[c_at_a2]);

        for id in ["C_SUM", "C_AT_A1", "C_AT_A2", "C_ROW_C7"] {
            assert_eq!(fwd[id].eval_coord, rev[id].eval_coord, "coord drift for {id}");
            assert_eq!(fwd[id].result, rev[id].result, "result drift for {id}");
        }
        assert_eq!(fwd["C_AT_A1"].eval_coord.as_deref(), Some("Eval!A1"));
        assert_eq!(fwd["C_AT_A1"].eval_coord, single_a1["C_AT_A1"].eval_coord);
        assert_eq!(
            fwd["C_AT_A1"].result,
            Some(ValueObj::Error {
                value: "#VALUE!".to_string(),
                detail: None,
            })
        );
        assert_eq!(fwd["C_AT_A1"].result, single_a1["C_AT_A1"].result);

        assert_eq!(fwd["C_AT_A2"].eval_coord.as_deref(), Some("Eval!A2"));
        assert_eq!(fwd["C_AT_A2"].eval_coord, single_a2["C_AT_A2"].eval_coord);
        assert_eq!(fwd["C_AT_A2"].result, Some(ValueObj::Number(10.0)));
        assert_eq!(fwd["C_AT_A2"].result, single_a2["C_AT_A2"].result);

        assert_eq!(fwd["C_ROW_C7"].eval_coord.as_deref(), Some("Eval!C7"));
        assert_eq!(fwd["C_ROW_C7"].result, Some(ValueObj::Number(7.0)));
        assert_eq!(fwd["C_SUM"].result, Some(ValueObj::Number(150.0)));
    }
}
