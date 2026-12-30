//! 端到端真实工作簿验收探针（面向外置样本目录，如 `D:\CELLAN-acceptance`）。
//!
//! 覆盖完整链路：
//! 1. `xlsx::load_diag` 打开并统计结构与诊断问题；
//! 2. `formula::recalc_all` 全量重算并核对 `检查点` 工作表 PASS/FAIL 状态；
//! 3. 交互式改动探针（若存在 `控制参数` + `检查点` 深度依赖链，执行修改 → 重算验证增量 → 恢复原值）；
//! 4. 透视表筛选项格式化检查（确认日期列不退化为 44409 类原始序列号）与 `pivot_engine` 实时计算验证；
//! 5. 自动筛选日期列格式化展示检查（验证 `Workbook::display_cell` 生效）；
//! 6. `xlsx::save` 落盘并用 `xlsx::load_diag` 二次重开验证无致命损坏。
//!
//! 用法：
//! `cargo run --offline -p sheetcore --example acceptance_probe -- <in.xlsx> <out.xlsx> [--json <report.json>] [--refresh-pivots]`

#[path = "support/output_paths.rs"]
mod output_paths;

use serde::Serialize;
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::pivot::GroupBy;
use sheetcore::pivot_engine::{
    compute_table_with_styles, distinct_field_items_with_styles, is_date_formatted_col,
    write_table_styled,
};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Serialize)]
struct CheckpointFailure {
    id: String,
    name: String,
    actual: String,
    expected: String,
    status: String,
}

#[derive(Serialize, Default)]
struct CheckpointSummary {
    present: bool,
    ids: Vec<String>,
    total: usize,
    passed: usize,
    failed: usize,
    informational: usize,
    failures: Vec<CheckpointFailure>,
}

#[derive(Serialize)]
struct MutationCheck {
    name: String,
    passed: bool,
    detail: String,
}

#[derive(Serialize)]
struct PivotDateFieldCheck {
    field_name: String,
    col: u32,
    item_count: usize,
    raw_serial_leaks: usize,
    sample_labels: Vec<String>,
}

#[derive(Serialize)]
struct PivotCheck {
    name: String,
    source_sheet: String,
    target_sheet: String,
    compute_ok: bool,
    compute_ms: u128,
    rows: usize,
    cols: usize,
    date_fields: Vec<PivotDateFieldCheck>,
    refreshed_in_place: bool,
    error: Option<String>,
}

#[derive(Serialize)]
struct FilterDateCheck {
    sheet: String,
    col: u32,
    header: String,
    sample_row: u32,
    raw_value: String,
    formatted_display: String,
    ok: bool,
}

#[derive(Serialize)]
struct ProbeReport {
    input: String,
    output: String,
    load_ms: u128,
    load_fatal: bool,
    load_problem_count: usize,
    load_problems_sample: Vec<String>,
    sheets: usize,
    formulas: usize,
    pivots: usize,
    charts: usize,
    tables: usize,
    notes: usize,
    defined_names: usize,
    autofilter_sheets: usize,
    recalc_ms: u128,
    checkpoints: CheckpointSummary,
    reload_checkpoints: CheckpointSummary,
    mutations: Vec<MutationCheck>,
    pivot_checks: Vec<PivotCheck>,
    filter_date_checks: Vec<FilterDateCheck>,
    save_ms: u128,
    output_bytes: u64,
    output_sha256: String,
    reload_ms: u128,
    reload_fatal: bool,
    reload_problem_count: usize,
    reload_sheets: usize,
    reload_pivots: usize,
}

// A numeric label (yyyy, mm, dd, etc.) is only a serial leak when it
// reproduces the input. A legitimate formatted day can equal a small serial.
fn raw_date_leaked(raw: f64, shown: &str, expected: Option<&str>) -> bool {
    let label = shown.trim();
    label.parse::<f64>().ok() == Some(raw)
        && !expected.is_some_and(|formatted| formatted == shown)
}

fn audit_checkpoints(wb: &Workbook) -> CheckpointSummary {
    let Some(si) = wb.sheets.iter().position(|s| s.name == "检查点") else {
        return CheckpointSummary::default();
    };
    let sh = &wb.sheets[si];
    let mut summary = CheckpointSummary {
        present: true,
        ..Default::default()
    };

    // 检查第 5 行（0-based row 4）表头结构，区分 A（编号/项目/实际/基线/容差/状态）与 B（检查ID/位置/内容/预期/实际公式）
    let h5 = wb.display_cell(si, 4, 5);
    let schema_a = h5.contains("状态") || h5.contains("判定");

    for r in 5..=200u32 {
        let id = wb.display_cell(si, r, 0).trim().to_string();
        if id.is_empty() {
            continue;
        }
        if schema_a {
            let name = wb.display_cell(si, r, 1);
            let actual = wb.display_cell(si, r, 2);
            let expected = wb.display_cell(si, r, 3);
            let status = wb.display_cell(si, r, 5).trim().to_string();
            if status.is_empty() {
                continue;
            }
            summary.ids.push(id.clone());
            summary.total += 1;
            if status.eq_ignore_ascii_case("PASS") {
                summary.passed += 1;
            } else {
                summary.failed += 1;
                summary.failures.push(CheckpointFailure {
                    id,
                    name,
                    actual,
                    expected,
                    status,
                });
            }
        } else {
            let location = wb.display_cell(si, r, 1);
            let item = wb.display_cell(si, r, 2);
            let expected_val = sh.value(r, 3);
            let actual_cell = sh.get(r, 4);
            // 只有存在实际公式列（E 列）且预期值为数字时做数值核对，其余记为说明型条目
            if let (Value::Number(exp), Some(ac)) = (expected_val, actual_cell) {
                summary.ids.push(id.clone());
                summary.total += 1;
                match ac.value {
                    Value::Number(act) if (act - exp).abs() <= 0.02 => {
                        summary.passed += 1;
                    }
                    _ => {
                        summary.failed += 1;
                        summary.failures.push(CheckpointFailure {
                            id,
                            name: format!("{location}: {item}"),
                            actual: wb.display_cell(si, r, 4),
                            expected: wb.display_cell(si, r, 3),
                            status: "MISMATCH".into(),
                        });
                    }
                }
            } else {
                summary.informational += 1;
            }
        }
    }
    summary
}

fn run_mutation_checks(wb: &mut Workbook) -> Vec<MutationCheck> {
    let mut out = Vec::new();

    // 探针 1：01_formula_engine.xlsx 的 8192 层深度依赖链（修改 控制参数!B14 +1 -> 检查点!C10 同步 +1 -> 还原）
    if let (Some(ctrl_si), Some(chk_si)) = (
        wb.sheets.iter().position(|s| s.name == "控制参数"),
        wb.sheets.iter().position(|s| s.name == "检查点"),
    ) && wb.sheets.iter().any(|s| s.name == "深度依赖链")
    {
        let b14_cell = wb.sheets[ctrl_si].get(13, 1).map(|c| c.into_owned());
        let c10_before = wb.sheets[chk_si].value(9, 2);
        if let (Some(orig_cell), Value::Number(before_n)) = (b14_cell, c10_before)
            && orig_cell.formula.is_none()
            && let Value::Number(orig_in) = orig_cell.value
        {
            wb.sheets[ctrl_si].set(
                13,
                1,
                Cell {
                    value: Value::Number(orig_in + 1.0),
                    formula: None,
                },
            );
            sheetcore::formula::recalc_all(wb);
            let after_val = wb.sheets[chk_si].value(9, 2);

            // 还原原值并重算
            wb.sheets[ctrl_si].set(13, 1, orig_cell);
            sheetcore::formula::recalc_all(wb);
            let restored_val = wb.sheets[chk_si].value(9, 2);

            let ok = matches!(after_val, Value::Number(a) if (a - (before_n + 1.0)).abs() <= 1e-6)
                && matches!(restored_val, Value::Number(r) if (r - before_n).abs() <= 1e-6);
            out.push(MutationCheck {
                name: "deep_chain_B14_plus_1_and_restore".into(),
                passed: ok,
                detail: format!(
                    "before={before_n}, after={after_val:?}, restored={restored_val:?}"
                ),
            });
        }
    }

    out
}

fn check_pivots(wb: &mut Workbook, refresh_in_place: bool) -> Vec<PivotCheck> {
    let mut results = Vec::new();
    let count = wb.pivots.len();

    for idx in 0..count {
        let model = wb.pivots[idx].clone();
        let target_name = wb
            .sheets
            .get(model.target_sheet)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| format!("#{}", model.target_sheet));
        let Some(src_si) = wb
            .sheets
            .iter()
            .position(|s| s.name == model.source_sheet)
        else {
            results.push(PivotCheck {
                name: model.name,
                source_sheet: model.source_sheet,
                target_sheet: target_name,
                compute_ok: false,
                compute_ms: 0,
                rows: 0,
                cols: 0,
                date_fields: Vec::new(),
                refreshed_in_place: false,
                error: Some("source sheet not found".into()),
            });
            continue;
        };

        // 检查透视表所有筛选/行/列字段中，日期列去重标签是否已正确格式化（绝不泄露 44409 类原始序列号）
        let mut cols_to_check: Vec<(u32, GroupBy)> = Vec::new();
        for f in &model.spec.filters {
            cols_to_check.push((f.col, GroupBy::None));
        }
        for r in &model.spec.rows {
            cols_to_check.push((r.col, r.group.clone()));
        }
        for c in &model.spec.cols {
            cols_to_check.push((c.col, c.group.clone()));
        }

        let mut seen_cols = std::collections::HashSet::new();
        let mut date_fields = Vec::new();
        for (col, group) in cols_to_check {
            if !seen_cols.insert(col) {
                continue;
            }
            if group != GroupBy::None {
                continue;
            }
            let src_sh = &wb.sheets[src_si];
            let is_date = is_date_formatted_col(src_sh, &wb.styles, model.spec.source, col);
            if !is_date {
                continue;
            }
            let field_name = wb.display_cell(src_si, model.spec.source.0, col);
            let items = sheetcore::formula::with_date_system(wb.date_system, || {
                distinct_field_items_with_styles(
                    src_sh,
                    Some(&wb.styles),
                    model.spec.source,
                    col,
                    &group,
                )
            });
            let mut leaks = 0usize;
            for it in &items {
                // Pivot labels use typed member keys. Only inspect date members,
                // even if a text member looks like a serial.
                if let Some(raw) = sheetcore::pivot::member_date(&it.key)
                    && raw_date_leaked(raw, &it.label, None)
                {
                    leaks += 1;
                }
            }
            let sample_labels = items
                .iter()
                .filter(|it| !it.label.is_empty())
                .take(5)
                .map(|it| it.label.clone())
                .collect();
            date_fields.push(PivotDateFieldCheck {
                field_name,
                col,
                item_count: items.len(),
                raw_serial_leaks: leaks,
                sample_labels,
            });
        }

        // 执行实时透视表计算验证
        let t0 = Instant::now();
        let computed = sheetcore::formula::with_date_system(wb.date_system, || {
            compute_table_with_styles(&wb.sheets[src_si], &wb.styles, &model)
        });
        let compute_ms = t0.elapsed().as_millis();
        let rows = computed.grid.rows.len();
        let cols = computed
            .grid
            .headers
            .len()
            .max(computed.grid.rows.first().map(|r| r.len()).unwrap_or(0));

        let mut did_refresh = false;
        if refresh_in_place && rows > 0 && cols > 0 && model.target_sheet < wb.sheets.len() {
            let anchor = (model.rect.0, model.rect.1);
            let new_rect = write_table_styled(
                &mut wb.sheets[model.target_sheet],
                &mut wb.styles,
                anchor,
                &computed,
                &model,
            );
            wb.pivots[idx].rect = new_rect;
            wb.pivots[idx].modified = true;
            did_refresh = true;
        }

        results.push(PivotCheck {
            name: model.name,
            source_sheet: model.source_sheet,
            target_sheet: target_name,
            compute_ok: rows > 0 && cols > 0,
            compute_ms,
            rows,
            cols,
            date_fields,
            refreshed_in_place: did_refresh,
            error: if rows == 0 || cols == 0 {
                Some("computed empty pivot grid".into())
            } else {
                None
            },
        });
    }

    results
}

fn check_autofilter_dates(wb: &Workbook) -> Vec<FilterDateCheck> {
    let mut out = Vec::new();
    for (si, sh) in wb.sheets.iter().enumerate() {
        let Some(flt) = &sh.filter else { continue };
        let (r1, c1, r2, c2) = flt.range;
        let sample_limit = (r1 + 200).min(r2);
        for col in c1..=c2 {
            if !is_date_formatted_col(sh, &wb.styles, flt.range, col) {
                continue;
            }
            // 扫描该日期列前 200 行，找到首个数值日期单元格
            let mut found = None;
            for r in (r1 + 1)..=sample_limit {
                let v = sh.value(r, col);
                if let Value::Number(n) = v
                    && (1.0..=100_000.0).contains(&n)
                {
                    found = Some((r, n, v.display()));
                    break;
                }
            }
            if let Some((sample_row, serial, raw_value)) = found {
                let header = wb.display_cell(si, r1, col);
                let formatted_display = wb.display_cell(si, sample_row, col);
                let style = wb.styles.get(sh.style_of(sample_row, col));
                let expected = sheetcore::style::is_calendar_format(&style.format).then(|| {
                    sheetcore::style::format_value_in(
                        wb.date_system, &Value::Number(serial), &style.format,
                    )
                });
                let ok = !raw_date_leaked(serial, &formatted_display, expected.as_deref());
                out.push(FilterDateCheck {
                    sheet: sh.name.clone(),
                    col,
                    header,
                    sample_row,
                    raw_value,
                    formatted_display,
                    ok,
                });
            }
        }
    }
    out
}

fn main() -> anyhow::Result<()> {
    // Windows 默认主线程栈仅 1MB，在 debug 模式下加载/重算 8192 层深度依赖链会栈溢出；
    // 与 `formula::pool` 对齐，使用独立工作线程（16MB 栈）执行探针。
    let handle = std::thread::Builder::new()
        .name("acceptance-probe".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(run_probe)?;
    match handle.join() {
        Ok(res) => res,
        Err(panic_val) => std::panic::resume_unwind(panic_val),
    }
}

fn run_probe() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        anyhow::bail!(
            "用法: acceptance_probe <in.xlsx> <out.xlsx> [--json <report.json>] [--refresh-pivots]"
        );
    }
    let input = PathBuf::from(&args[0]);
    let output = PathBuf::from(&args[1]);
    let mut json_out: Option<PathBuf> = None;
    let mut refresh_pivots = false;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                i += 1;
                json_out = Some(PathBuf::from(args.get(i).expect("--json requires a path")));
            }
            "--refresh-pivots" => {
                refresh_pivots = true;
            }
            other => anyhow::bail!("未知参数: {other}"),
        }
        i += 1;
    }

    let mut outputs = vec![output.as_path()];
    outputs.extend(json_out.as_deref());
    let json = output_paths::write_outputs([input.as_path()], &outputs, |staged| {
        let report = probe_workbook(&input, &output, &staged[0], refresh_pivots)?;
        let text = serde_json::to_string_pretty(&report)?;
        if let Some(path) = staged.get(1) {
            std::fs::write(path, &text)?;
        }
        Ok(text)
    })?;
    if json_out.is_none() {
        println!("{json}");
    }
    Ok(())
}

fn probe_workbook(
    input: &Path,
    output: &Path,
    staged: &Path,
    refresh_pivots: bool,
) -> anyhow::Result<ProbeReport> {
    // 1. 打开并采集结构诊断
    let t_load = Instant::now();
    let (mut wb, diag) = sheetcore::xlsx::load_diag(input)?;
    let load_ms = t_load.elapsed().as_millis();
    wb.path = Some(input.to_owned());

    let formulas: usize = wb
        .sheets
        .iter()
        .map(|s| s.iter().filter(|(_, c)| c.formula.is_some()).count())
        .sum();
    let charts: usize = wb.sheets.iter().map(|s| s.charts.len()).sum();
    let tables: usize = wb.sheets.iter().map(|s| s.tables.len()).sum();
    let notes: usize = wb.sheets.iter().map(|s| s.notes.len()).sum();
    let autofilter_sheets: usize = wb.sheets.iter().filter(|s| s.filter.is_some()).count();

    // 2. 全量重算 + 检查点核对
    let t_recalc = Instant::now();
    sheetcore::formula::recalc_all(&mut wb);
    let recalc_ms = t_recalc.elapsed().as_millis();

    let checkpoints = audit_checkpoints(&wb);

    // 3. 交互式编辑传播探针
    let mutations = run_mutation_checks(&mut wb);

    // 4. 透视表日期筛选格式化与计算引擎校验
    let pivot_checks = check_pivots(&mut wb, refresh_pivots);

    // 5. 自动筛选日期列格式化校验
    let filter_date_checks = check_autofilter_dates(&wb);

    // 6. 保存副本 + 二次重开验证
    let t_save = Instant::now();
    sheetcore::xlsx::save(staged, &wb)?;
    let save_ms = t_save.elapsed().as_millis();
    let output_bytes = std::fs::metadata(staged)?.len();

    let t_reload = Instant::now();
    let (reloaded, reload_diag) = sheetcore::xlsx::load_diag(staged)?;
    let reload_ms = t_reload.elapsed().as_millis();
    // Bind the receipt to the exact copy reopened above. Reuse its package
    // revision when available. The only fallback read is the staged file.
    let output_sha256 = sheetcore::xlsx::SaveTarget::for_workbook(&reloaded, staged)?
        .expected_digest()
        .ok_or_else(|| anyhow::anyhow!("保存副本已移走，无法生成验收回执"))?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    Ok(ProbeReport {
        input: input.display().to_string(),
        output: output.display().to_string(),
        load_ms,
        load_fatal: diag.has_fatal(),
        load_problem_count: diag.problems.len(),
        load_problems_sample: diag
            .problems
            .iter()
            .take(10)
            .map(|p| {
                format!(
                    "[fatal={}] {}: {} ({})",
                    p.fatal,
                    p.sheet.as_deref().unwrap_or("workbook"),
                    p.what,
                    p.detail
                )
            })
            .collect(),
        sheets: wb.sheets.len(),
        formulas,
        pivots: wb.pivots.len(),
        charts,
        tables,
        notes,
        defined_names: wb.names.len(),
        autofilter_sheets,
        recalc_ms,
        checkpoints,
        reload_checkpoints: audit_checkpoints(&reloaded),
        mutations,
        pivot_checks,
        filter_date_checks,
        save_ms,
        output_bytes,
        output_sha256,
        reload_ms,
        reload_fatal: reload_diag.has_fatal(),
        reload_problem_count: reload_diag.problems.len(),
        reload_sheets: reloaded.sheets.len(),
        reload_pivots: reloaded.pivots.len(),
    })
}

#[cfg(test)]
#[path = "acceptance_probe/m5p2d_qa_dates.rs"]
mod m5p2d_qa_dates;
