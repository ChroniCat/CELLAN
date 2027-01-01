//! 大文件压测：生成 → 打开 → 重算 → 保存，全程计时
use sheetcore::{xlsx, Cell, Sheet, Value, Workbook};
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

// Compare both sparse coordinate sets. A deleted spill cell has no counterpart
// in the new iterator, so a single traversal would lose the mismatch.
fn count_differences(incremental: &Workbook, reference: &Workbook) -> usize {
    assert_eq!(incremental.sheets.len(), reference.sheets.len());
    let mut differences = 0;
    for (si, (left, right)) in incremental.sheets.iter().zip(&reference.sheets).enumerate() {
        let mut report = |row: u32, col: u32, a: Option<&Value>, b: Option<&Value>| {
            if differences < 5 {
                println!("  差异 表{} R{}C{}: 增量={a:?} 全量={b:?}", si + 1, row + 1, col + 1);
            }
            differences += 1;
        };
        for (pos, cell) in left.iter() {
            let other = right.get(pos.row, pos.col);
            let after = other.as_ref().map(|v| &v.value);
            if after != Some(&cell.value) {
                report(pos.row, pos.col, Some(&cell.value), after);
            }
        }
        for (pos, cell) in right.iter() {
            if left.get(pos.row, pos.col).is_none() {
                report(pos.row, pos.col, None, Some(&cell.value));
            }
        }
    }
    differences
}

#[derive(Debug, Clone, Copy)]
struct StressLayout {
    base_probe_row: u32,
    detail_rows: u32,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
struct EditReport {
    formula_count: usize,
    detail_recalc_total: usize,
    base_recalc: usize,
    diffs: usize,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
struct CollabReport {
    applied_cells: usize,
    recalculated_cells: usize,
    diffs: usize,
}

fn validate_stress_workbook(wb: &Workbook, mode: &str) -> Result<StressLayout, String> {
    if wb.sheets.len() < 2 {
        return Err(format!(
            "stress {mode}: 需要至少 2 张工作表（sheet 0 为基础数据、sheet 1 为明细），当前仅 {} 张；请先运行 `stress gen <路径> <行数>` 生成兼容工作簿",
            wb.sheets.len()
        ));
    }
    let Some((_, _, base_r2, base_c2)) = wb.sheets[0].used_bounds() else {
        return Err(format!(
            "stress {mode}: 工作表 1（基础数据）为空，至少需要 1 行 4 列（A..D）"
        ));
    };
    if base_c2 < 3 {
        return Err(format!(
            "stress {mode}: 工作表 1（基础数据）至少需要 4 列（含 D 列），当前最大列索引为 {base_c2}"
        ));
    }
    let Some((_, _, detail_r2, detail_c2)) = wb.sheets[1].used_bounds() else {
        return Err(format!(
            "stress {mode}: 工作表 2（明细）为空，至少需要 1 行 4 列（A..D）"
        ));
    };
    if detail_c2 < 3 {
        return Err(format!(
            "stress {mode}: 工作表 2（明细）至少需要 4 列（含 D 列），当前最大列索引为 {detail_c2}"
        ));
    }
    let total_formulas: usize = wb.sheets.iter().map(|s| s.formula_count()).sum();
    if total_formulas == 0 {
        return Err(format!(
            "stress {mode}: 工作簿不包含任何公式，无法测试增量重算；请使用 `stress gen <路径> <行数>`（默认含公式）生成兼容工作簿"
        ));
    }
    Ok(StressLayout {
        base_probe_row: 100u32.min(base_r2),
        detail_rows: (detail_r2 + 1).min(15_000),
    })
}

/// Generate a 2-sheet workbook (`基础数据` + `明细`) compatible with `stress edit` and `stress collab`.
fn generate_workbook(rows: u32, with_formula: bool) -> Workbook {
    let detail_rows = rows.max(1);
    let base_rows = detail_rows.min(1_000);
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "基础数据".into();
    wb.sheets.push(Sheet::new("明细"));

    for r in 0..base_rows {
        wb.sheets[0].set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
        wb.sheets[0].set(r, 1, Cell { value: Value::Text(format!("客户{r}").into()), formula: None });
        wb.sheets[0].set(r, 2, Cell { value: Value::Number(((r % 500) + 1) as f64 * 1.5), formula: None });
        wb.sheets[0].set(r, 3, Cell { value: Value::Number(((r % 37) + 1) as f64), formula: None });
        wb.sheets[0].set(r, 4, Cell { value: Value::Number((r + 1) as f64 * 0.5), formula: None });
    }

    for r in 0..detail_rows {
        let key = (r % base_rows) + 1;
        wb.sheets[1].set(r, 0, Cell { value: Value::Number(key as f64), formula: None });
        wb.sheets[1].set(r, 1, Cell { value: Value::Text(format!("客户{}", r % 1000).into()), formula: None });
        wb.sheets[1].set(r, 2, Cell { value: Value::Number(((r % 500) + 1) as f64 * 1.5), formula: None });
        wb.sheets[1].set(r, 3, Cell { value: Value::Number(((r % 37) + 1) as f64), formula: None });
        if with_formula {
            wb.sheets[1].set(r, 4, Cell {
                value: Value::Number(0.0),
                formula: Some(format!("=C{0}*D{0}", r + 1).into()),
            });
            wb.sheets[1].set(r, 5, Cell {
                value: Value::Number(0.0),
                formula: Some(
                    format!(
                        "=IF(E{0}>100,E{0}*0.9,E{0})+VLOOKUP(A{0},基础数据!$A$1:$D${base_rows},4,FALSE)",
                        r + 1
                    )
                    .into(),
                ),
            });
        } else {
            wb.sheets[1].set(r, 4, Cell { value: Value::Number((r + 1) as f64 * 0.5), formula: None });
        }
    }
    wb
}

fn run_gen(path: &Path, rows: u32, with_formula: bool) -> Result<(), String> {
    if rows == 0 {
        return Err("stress gen: 行数必须 >= 1".into());
    }
    let t = Instant::now();
    let wb = generate_workbook(rows, with_formula);
    let total_cells: usize = wb.sheets.iter().map(|s| s.len()).sum();
    let gen_time = t.elapsed().as_secs_f64();
    let t2 = Instant::now();
    xlsx::save(path, &wb).map_err(|e| format!("保存失败: {e}"))?;
    let save_time = t2.elapsed().as_secs_f64();
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    println!(
        "生成 {} 张表 / {rows} 明细行 ({:.1} 万单元格)  建表 {:.2}s  写盘 {:.2}s  文件 {:.1} MB",
        wb.sheets.len(),
        total_cells as f64 / 10_000.0,
        gen_time,
        save_time,
        size as f64 / 1_048_576.0
    );
    Ok(())
}

fn run_edit(path: &Path) -> Result<EditReport, String> {
    let mut wb = xlsx::load(path).map_err(|e| format!("打开失败: {e}"))?;
    let layout = validate_stress_workbook(&wb, "edit")?;

    let t = Instant::now();
    sheetcore::formula::recalc_all(&mut wb);
    println!("首次全量重算 {:.2}s", t.elapsed().as_secs_f64());
    let t = Instant::now();
    let deps = sheetcore::formula::deps::Deps::build(&wb);
    let formula_count = deps.refs.len();
    println!("建依赖图 {:.2}s，{formula_count} 条公式", t.elapsed().as_secs_f64());

    // 1. 改明细里的数量（只影响本行几条公式）
    let mut worst = 0.0f64;
    let mut detail_recalc_total = 0usize;
    for i in 0..20u32 {
        let r = (i * 731) % layout.detail_rows;
        wb.sheets[1].set(
            r,
            3,
            Cell {
                value: Value::Number((i as f64 + 1.0) * 7.0 + 0.25),
                formula: None,
            },
        );
        let t = Instant::now();
        let n = sheetcore::formula::recalc_dirty(&mut wb, &deps, &[(1, r, 3)]);
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        detail_recalc_total += n;
        worst = worst.max(ms);
        if i < 5 {
            println!("  改 明细!D{:<6} 重算 {:>4} 格  {:>6.1} ms", r + 1, n, ms);
        }
    }
    println!("20 次编辑：最慢 {:.1} ms", worst);

    // 2. 改基础数据里的数量（会被明细的 VLOOKUP 引用）
    let t = Instant::now();
    wb.sheets[0].set(
        layout.base_probe_row,
        3,
        Cell {
            value: Value::Number(999.5),
            formula: None,
        },
    );
    let base_recalc = sheetcore::formula::recalc_dirty(&mut wb, &deps, &[(0, layout.base_probe_row, 3)]);
    println!(
        "改 基础数据!D{}：重算 {base_recalc} 格，{:.1} ms",
        layout.base_probe_row + 1,
        t.elapsed().as_secs_f64() * 1000.0
    );

    // Keep manual-mode incremental semantics, then check against a forced
    // reference outside the measured edit interval, never a second stale cache.
    let mut reference = wb.clone();
    sheetcore::formula::recalc_all_force(&mut reference);
    let diffs = count_differences(&wb, &reference);
    println!("一致性校验：{diffs} 处差异（增量结果与强制全量重算对照）");
    Ok(EditReport {
        formula_count,
        detail_recalc_total,
        base_recalc,
        diffs,
    })
}

fn run_collab(path: &Path, n_ops: u32) -> Result<CollabReport, String> {
    use sheetcore::sync::{Peer, ValueWire};
    if n_ops == 0 {
        return Err("stress collab: 操作数必须 >= 1".into());
    }
    let mut wb = xlsx::load(path).map_err(|e| format!("打开失败: {e}"))?;
    let layout = validate_stress_workbook(&wb, "collab")?;
    sheetcore::formula::recalc_all(&mut wb);
    let mut deps = sheetcore::formula::deps::Deps::build(&wb);

    // 模拟「别人」发来的操作：站点号 7，时间戳递增
    let mut peer = Peer::new(1);
    let mut expected_writes: HashMap<(u32, u32), f64> = HashMap::new();
    for i in 0..n_ops {
        let r = (i * 37) % layout.detail_rows;
        let val = (i as f64 + 1.0) * 3.0 + 0.25;
        let op = sheetcore::sync::Op {
            sheet: 1,
            row: r,
            col: 3,
            value: ValueWire::Number(val),
            formula: None,
            ts: i as u64 + 1,
            site: 7,
        };
        if peer.apply(op) {
            expected_writes.insert((r, 3), val);
        }
    }
    if expected_writes.is_empty() {
        return Err("stress collab: 未生成任何有效远端写入操作".into());
    }
    let mut keys: Vec<(usize, u32, u32)> = expected_writes
        .keys()
        .map(|&(r, c)| (1usize, r, c))
        .collect();
    keys.sort_unstable();

    let t = Instant::now();
    peer.apply_list_to_workbook(&mut wb, &keys);
    for (&(r, c), &want) in &expected_writes {
        let got = wb.sheets[1].value(r, c);
        if got != Value::Number(want) {
            return Err(format!(
                "stress collab: 协作写入未落盘到工作表 2 R{}C{}（期望 {want}，实际 {got:?}）",
                r + 1,
                c + 1
            ));
        }
    }
    let seeds: Vec<sheetcore::formula::deps::CellKey> = keys;
    for k in &seeds {
        deps.update_cell(&wb, *k);
    }
    let cells = sheetcore::formula::recalc_dirty(&mut wb, &deps, &seeds);
    let dt = t.elapsed().as_secs_f64();
    if cells == 0 {
        return Err(
            "stress collab: 协作写入后未触发任何公式重算 (recalc_dirty = 0)；请检查工作表 2 的 D 列是否存在下游公式依赖"
                .into(),
        );
    }
    println!(
        "远端批量 {n_ops} 条操作（落盘 {} 格）→ 重算 {cells} 格，{:.0} ms（全量重算要 ~17000 ms）",
        expected_writes.len(),
        dt * 1000.0
    );
    let mut reference = wb.clone();
    sheetcore::formula::recalc_all_force(&mut reference);
    let diffs = count_differences(&wb, &reference);
    Ok(CollabReport {
        applied_cells: expected_writes.len(),
        recalculated_cells: cells,
        diffs,
    })
}

#[test]
fn difference_count_includes_added_and_removed_spill_cells() {
    let mut short = Workbook::new_blank();
    short.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(2)".into()) });
    sheetcore::formula::recalc_all_force(&mut short);
    let mut long = short.clone();
    long.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(4)".into()) });
    sheetcore::formula::recalc_all_force(&mut long);
    assert_eq!(long.sheet(0).value(3, 0), Value::Number(4.));
    assert_eq!(count_differences(&short, &short), 0);
    assert_eq!(count_differences(&short, &long), 2);
    assert_eq!(count_differences(&long, &short), 2);
    short.sheets[0].set(9, 4, Cell { value: Value::Number(8.), formula: None });
    assert_eq!(count_differences(&short, &long), 3);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m5p3d1_1622_gen_chains_cleanly_into_edit_and_collab() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stress_chain.xlsx");

        run_gen(&path, 150, true).expect("gen should create 2-sheet formula workbook");
        let wb = xlsx::load(&path).expect("load generated workbook");
        assert_eq!(wb.sheets.len(), 2);
        assert_eq!(wb.sheets[0].name, "基础数据");
        assert_eq!(wb.sheets[1].name, "明细");
        assert!(wb.sheets[1].formula_count() >= 300);

        let edit = run_edit(&path).expect("edit should chain cleanly from gen");
        assert!(edit.formula_count >= 300);
        assert!(edit.detail_recalc_total > 0, "detail edits must trigger recalc");
        assert!(edit.base_recalc > 0, "base table edit must trigger VLOOKUP recalc");
        assert_eq!(edit.diffs, 0, "incremental edit must match forced full recalc");

        let collab = run_collab(&path, 60).expect("collab should chain cleanly from gen");
        assert!(collab.applied_cells > 0, "collab writes must land on sheet 1");
        assert!(collab.recalculated_cells > 0, "collab writes must trigger non-zero recalc");
        assert_eq!(collab.diffs, 0, "collab incremental recalc must match forced full recalc");
    }

    #[test]
    fn m5p3d1_1622_edit_and_collab_reject_single_sheet_and_formula_less_inputs() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1) Legacy 1-sheet workbook must be rejected cleanly (no panic in edit, no silent 0-recalc in collab).
        let one_sheet_path = dir.path().join("one_sheet.xlsx");
        let mut one = Workbook::new_blank();
        for r in 0..20u32 {
            one.sheets[0].set(r, 0, Cell { value: Value::Number(r as f64 + 1.0), formula: None });
            one.sheets[0].set(r, 2, Cell { value: Value::Number(2.0), formula: None });
            one.sheets[0].set(r, 3, Cell { value: Value::Number(3.0), formula: None });
            one.sheets[0].set(r, 4, Cell { value: Value::Empty, formula: Some(format!("=C{}*D{}", r + 1, r + 1).into()) });
        }
        xlsx::save(&one_sheet_path, &one).expect("save 1-sheet");

        let edit_err = run_edit(&one_sheet_path).expect_err("edit must reject 1-sheet workbook");
        assert!(edit_err.contains("2 张工作表"), "unexpected edit error: {edit_err}");

        let collab_err = run_collab(&one_sheet_path, 10).expect_err("collab must reject 1-sheet workbook");
        assert!(collab_err.contains("2 张工作表"), "unexpected collab error: {collab_err}");

        // 2) 2-sheet workbook without any formulas must also be rejected instead of silently recalculating 0 cells.
        let no_formula_path = dir.path().join("two_sheet_no_formula.xlsx");
        run_gen(&no_formula_path, 50, false).expect("gen without formulas");
        let no_fml_err = run_collab(&no_formula_path, 10).expect_err("collab must reject formula-less workbook");
        assert!(no_fml_err.contains("不包含任何公式"), "unexpected formula-less error: {no_fml_err}");

        // 3) 2-sheet workbook whose formulas don't depend on sheet 1 col D must fail the non-zero recalc guard.
        let unlinked_path = dir.path().join("two_sheet_unlinked_d.xlsx");
        let mut unlinked = generate_workbook(20, false);
        unlinked.sheets[0].set(0, 5, Cell { value: Value::Empty, formula: Some("=A1+1".into()) });
        xlsx::save(&unlinked_path, &unlinked).expect("save unlinked");
        let zero_recalc_err = run_collab(&unlinked_path, 5).expect_err("collab must fail when 0 cells recalc");
        assert!(zero_recalc_err.contains("recalc_dirty = 0"), "unexpected zero-recalc error: {zero_recalc_err}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().cloned().unwrap_or_else(|| "bench".into());

    if mode == "gen" {
        // gen <路径> <行数> [f|nof]（默认生成含公式的 2 表结构，可直接接入 edit / collab）
        let Some(path) = args.get(1) else {
            eprintln!("用法: stress gen <路径> <行数> [f|nof]");
            std::process::exit(1);
        };
        let rows: u32 = args
            .get(2)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| {
                eprintln!("用法: stress gen <路径> <行数> [f|nof]");
                std::process::exit(1);
            });
        let with_formula = args
            .get(3)
            .map(|s| !matches!(s.as_str(), "nof" | "0" | "false"))
            .unwrap_or(true);
        if let Err(e) = run_gen(Path::new(path), rows, with_formula) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }

    // edit <路径>：模拟用户改格子，测增量重算耗时
    if mode == "edit" {
        let Some(path) = args.get(1) else {
            eprintln!("用法: stress edit <路径>");
            std::process::exit(1);
        };
        match run_edit(Path::new(path)) {
            Ok(report) if report.diffs == 0 => return,
            Ok(report) => {
                eprintln!("一致性校验失败：{} 处差异", report.diffs);
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    }

    // collab <路径> [操作数]：模拟远端批量操作，测增量重算
    if mode == "collab" {
        let Some(path) = args.get(1) else {
            eprintln!("用法: stress collab <路径> [操作数]");
            std::process::exit(1);
        };
        let n_ops: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(500);
        match run_collab(Path::new(path), n_ops) {
            Ok(report) if report.diffs == 0 => return,
            Ok(report) => {
                eprintln!("协作一致性校验失败：{} 处差异", report.diffs);
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    }

    // bench <路径>
    let Some(path) = args.get(1) else {
        eprintln!("用法: stress <gen|edit|collab|bench> <路径> ...");
        std::process::exit(1);
    };
    let t = Instant::now();
    let mut wb = match xlsx::load(Path::new(path)) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("打开失败: {e}");
            std::process::exit(1);
        }
    };
    let open_time = t.elapsed().as_secs_f64();
    let cells: usize = wb.sheets.iter().map(|s| s.len()).sum();

    let t2 = Instant::now();
    sheetcore::formula::recalc_all(&mut wb);
    let recalc_time = t2.elapsed().as_secs_f64();

    let out = format!("{path}.out.xlsx");
    let t3 = Instant::now();
    if let Err(e) = xlsx::save(Path::new(&out), &wb) {
        eprintln!("保存失败: {e}");
        std::process::exit(1);
    }
    let save_time = t3.elapsed().as_secs_f64();

    println!(
        "{cells} 个单元格  打开 {:.2}s  重算 {:.2}s  另存 {:.2}s",
        open_time, recalc_time, save_time
    );
}
